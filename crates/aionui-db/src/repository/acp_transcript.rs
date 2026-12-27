use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use sqlx::{QueryBuilder, Sqlite, SqliteConnection, Transaction};

use super::conversation::MessagePageCursor;
use crate::models::MessageRow;
use crate::{DbError, SqlitePool};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct NativeMessageKey {
    pub session_id: String,
    pub entry_id: String,
}

/// The order of these rows is the adapter's display order. A row without a
/// native key has a stable adapter event identity instead. `created_at` is the
/// time of the native message, or 0 when the adapter does not send it.
pub struct AcpTranscriptRow {
    pub message: MessageRow,
    pub native: Option<NativeMessageKey>,
}

/// Messages in front of the stored part of a long session.
pub struct AcpTranscriptPage {
    /// The native entry that these messages lie in front of.
    pub before: String,
    pub rows: Vec<AcpTranscriptRow>,
    /// The first entry of the page, when the agent has more in front of it.
    pub first_entry: Option<String>,
}

/// Where the stored part of a long session starts. The agent replays only the
/// newest part and returns the messages in front of it on request.
///
/// It is kept in `acp_session.session_config`, so it needs no migration. A Host
/// without paging leaves the record and stores a complete replay, which puts
/// another row in front and so voids it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct StoredStart {
    /// The ACP session that has the messages in front. Empty for a fork whose
    /// session is not published yet.
    session_id: String,
    /// The first replayed native entry.
    entry_id: String,
    /// The oldest stored row of the session. It can belong to a later entry,
    /// because an entry can have nothing to display.
    pub(super) message_id: String,
}

const STORED_START: &str = "$.aelix_stored_start";

#[derive(Debug, PartialEq, Eq)]
pub enum AcpTranscriptApply {
    Applied { displayed: usize, archived: usize },
    Unchanged,
    UnidentifiedHiddenInput,
    DisplayReset,
}

pub(super) type ActiveInputs = Arc<Mutex<HashSet<String>>>;

/// Retains the composer echo while a new turn opens its session. The claim
/// is in memory only: after a restart an unsettled hidden input fails closed.
#[derive(Debug)]
pub struct AcpTranscriptInputGuard {
    inputs: ActiveInputs,
    message_id: String,
}

impl AcpTranscriptInputGuard {
    pub(super) fn new(inputs: &ActiveInputs, message_id: &str) -> Self {
        inputs.lock().unwrap().insert(message_id.to_owned());
        Self {
            inputs: inputs.clone(),
            message_id: message_id.to_owned(),
        }
    }
}

impl Drop for AcpTranscriptInputGuard {
    fn drop(&mut self) {
        self.inputs.lock().unwrap().remove(&self.message_id);
    }
}

#[derive(sqlx::FromRow)]
pub(super) struct StoredDisplayRow {
    #[sqlx(flatten)]
    pub(super) message: MessageRow,
    acp_transcript_source: Option<String>,
    acp_native_session_id: Option<String>,
    acp_native_entry_id: Option<String>,
}

impl StoredDisplayRow {
    fn is_hidden_input(&self) -> bool {
        self.message.hidden && is_input(&self.message)
    }

    // Guarded ACP HEAD forks keep entry IDs, and the child has a new
    // native session ID. Copy only the entry ID until a child load proves it.
    pub(super) fn fork_hidden_entry(&self) -> Option<&str> {
        self.acp_native_entry_id.as_deref().filter(|_| self.is_hidden_input())
    }

    fn native_key(&self) -> Option<NativeMessageKey> {
        Some(NativeMessageKey {
            session_id: self.acp_native_session_id.clone()?,
            entry_id: self.acp_native_entry_id.clone()?,
        })
    }

    fn matches(&self, message: &MessageRow, native: Option<&NativeMessageKey>) -> bool {
        self.message == *message && self.native_key().as_ref() == native
    }
}

/// Apply a completed replay and move the superseded display rows atomically.
/// Plan under a read transaction, then retry if a concurrent write made its
/// snapshot stale. A writer-first transaction is the contention fallback.
///
/// `first_entry` is set for a replay that starts in the middle of the session.
pub(super) async fn apply(
    pool: &SqlitePool,
    inputs: &ActiveInputs,
    user_id: &str,
    conversation_id: &str,
    session_id: &str,
    rows: Vec<AcpTranscriptRow>,
    first_entry: Option<&str>,
) -> Result<AcpTranscriptApply, DbError> {
    let tx = pool.begin().await?;
    match apply_snapshot(tx, inputs, user_id, conversation_id, session_id, &rows, first_entry).await {
        Err(err) if err.is_busy() => {
            let tx = pool.begin_with("BEGIN IMMEDIATE").await?;
            apply_snapshot(tx, inputs, user_id, conversation_id, session_id, &rows, first_entry).await
        }
        result => result,
    }
}

/// The native entry in front of which only the agent has messages.
pub(super) async fn older_history(
    pool: &SqlitePool,
    user_id: &str,
    conversation_id: &str,
) -> Result<Option<String>, DbError> {
    let mut connection = pool.acquire().await?;
    let start = stored_start(&mut connection, user_id, conversation_id).await?;
    Ok(start.map(|(start, _)| start.entry_id))
}

/// The oldest stored row of a session whose agent has more in front of it.
///
/// Rows of the Host can lie in front of that row, such as an error card or a
/// message of a teammate. They belong between messages that only the agent has.
pub(super) async fn front(
    connection: &mut SqliteConnection,
    user_id: &str,
    conversation_id: &str,
) -> Result<Option<MessagePageCursor>, DbError> {
    let start = stored_start(connection, user_id, conversation_id).await?;
    Ok(start.map(|(start, created_at)| MessagePageCursor {
        created_at,
        id: start.message_id,
    }))
}

/// The recorded start and the display time of its row.
pub(super) async fn stored_start(
    connection: &mut SqliteConnection,
    user_id: &str,
    conversation_id: &str,
) -> Result<Option<(StoredStart, i64)>, DbError> {
    let stored: Option<(Option<String>, String)> = sqlx::query_as(
        "SELECT json_extract(CASE WHEN json_valid(a.session_config) THEN a.session_config ELSE '{}' END, ?),
                COALESCE(a.session_id, '')
         FROM acp_session a JOIN conversations c ON c.id = a.conversation_id
         WHERE c.id = ? AND c.user_id = ?",
    )
    .bind(STORED_START)
    .bind(conversation_id)
    .bind(user_id)
    .fetch_optional(&mut *connection)
    .await?;
    let Some((Some(start), session_id)) = stored else {
        return Ok(None);
    };
    let start = serde_json::from_str::<StoredStart>(&start).ok();
    let Some(start) = start.filter(|start| start.session_id == session_id) else {
        return Ok(None);
    };
    let created_at: Option<i64> = sqlx::query_scalar(
        "SELECT first.created_at FROM messages first WHERE first.conversation_id = ?1 AND first.id = ?2
         AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.conversation_id = ?1 AND m.acp_transcript_source = 'native'
                         AND (m.created_at, m.id) < (first.created_at, first.id))",
    )
    .bind(conversation_id)
    .bind(&start.message_id)
    .fetch_optional(connection)
    .await?;
    Ok(created_at.map(|created_at| (start, created_at)))
}

async fn remember_start(
    connection: &mut SqliteConnection,
    conversation_id: &str,
    start: Option<&StoredStart>,
) -> Result<(), DbError> {
    sqlx::query(
        "UPDATE acp_session SET session_config = CASE WHEN ?2 IS NULL THEN json_remove(session_config, ?1)
             ELSE json_set(session_config, ?1, json(?2)) END
         WHERE conversation_id = ?3 AND json_valid(session_config)",
    )
    .bind(STORED_START)
    .bind(start.map(|start| serde_json::to_string(start).expect("string IDs serialize")))
    .bind(conversation_id)
    .execute(connection)
    .await?;
    Ok(())
}

/// Give a fork the start of its parent, whose row it has as `message_id`. The
/// agent keeps the entry IDs, so the fork's own session has the messages in front.
pub(super) async fn inherit_start(
    connection: &mut SqliteConnection,
    conversation_id: &str,
    parent: &StoredStart,
    message_id: String,
) -> Result<(), DbError> {
    let session_id: Option<Option<String>> =
        sqlx::query_scalar("SELECT session_id FROM acp_session WHERE conversation_id = ?")
            .bind(conversation_id)
            .fetch_optional(&mut *connection)
            .await?;
    let start = StoredStart {
        session_id: session_id.flatten().unwrap_or_default(),
        entry_id: parent.entry_id.clone(),
        message_id,
    };
    remember_start(connection, conversation_id, Some(&start)).await
}

/// The fork's session has an ID now. Only a record without one is inherited.
pub(super) async fn bind_inherited_start(
    connection: &mut SqliteConnection,
    conversation_id: &str,
    session_id: &str,
) -> Result<(), DbError> {
    sqlx::query(
        "UPDATE acp_session SET session_config = json_set(session_config, ?1 || '.session_id', ?2)
         WHERE conversation_id = ?3
           AND json_extract(CASE WHEN json_valid(session_config) THEN session_config ELSE '{}' END,
                            ?1 || '.session_id') = ''",
    )
    .bind(STORED_START)
    .bind(session_id)
    .bind(conversation_id)
    .execute(connection)
    .await?;
    Ok(())
}

/// Store a page in front of the stored part of the session. Its messages keep
/// their own times, so rows of the Host in the older part get their place
/// between them. Returns false when the stored part starts somewhere else by
/// now: another request was faster, or the display was replaced or cleared.
pub(super) async fn prepend(
    pool: &SqlitePool,
    user_id: &str,
    conversation_id: &str,
    page: AcpTranscriptPage,
) -> Result<bool, DbError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let Some((mut start, first_at)) = stored_start(&mut tx, user_id, conversation_id)
        .await?
        .filter(|(start, _)| start.entry_id == page.before)
    else {
        return Ok(false);
    };
    let hidden = archived_hidden_inputs(&mut tx, conversation_id, &page.rows).await?;
    let changes: Vec<_> = page
        .rows
        .iter()
        .zip(display_times(&page.rows, i64::MIN, first_at - 1))
        .map(|(row, created_at)| {
            let mut message = row.message.clone();
            message.created_at = created_at;
            message.hidden = is_input(&message) && row.native.as_ref().is_some_and(|native| hidden.contains(native));
            (message, row.native.as_ref())
        })
        .collect();
    write_changes(&mut tx, conversation_id, &changes).await?;
    if let Some(row) = page.rows.iter().find(|row| row.native.is_some()) {
        start.message_id.clone_from(&row.message.id);
    }
    let start = page.first_entry.map(|entry_id| StoredStart { entry_id, ..start });
    remember_start(&mut tx, conversation_id, start.as_ref()).await?;
    tx.commit().await?;
    Ok(true)
}

/// Strictly increasing display times after `after` and up to `until`, a span
/// that must have room for every row. A row keeps the time of its message where
/// the order allows it.
///
/// Native stores no time for a user message. Such a row goes right in front of
/// the next one: the answer follows soon, but the message before can be from
/// another day.
fn display_times(rows: &[AcpTranscriptRow], after: i64, until: i64) -> Vec<i64> {
    let mut limit = until;
    let mut times: Vec<i64> = rows
        .iter()
        .rev()
        .map(|row| {
            let time = message_time(row).map_or(limit, |time| time.min(limit));
            limit = time - 1;
            time
        })
        .collect();
    times.reverse();
    let mut free = after.saturating_add(1);
    for time in &mut times {
        *time = free.max(*time);
        free = *time + 1;
    }
    times
}

fn message_time(row: &AcpTranscriptRow) -> Option<i64> {
    Some(row.message.created_at).filter(|time| *time > 0)
}

/// The end of the newest rows. No row follows the ones without a time there, so
/// they go behind the row in front of them, or behind `after`.
fn newest_time(rows: &[AcpTranscriptRow], after: i64, until: i64) -> i64 {
    let untimed = rows.iter().rev().take_while(|row| message_time(row).is_none()).count();
    let time = rows
        .iter()
        .rev()
        .nth(untimed)
        .map_or(after, |row| row.message.created_at);
    if time == i64::MIN {
        return until;
    }
    until.min(time.saturating_add(untimed as i64))
}

fn is_input(message: &MessageRow) -> bool {
    message.r#type == "text" && message.position.as_deref() == Some("right")
}

/// Receipts of hidden inputs that are no longer displayed. A fork inherits them
/// before its native session has an ID, so a missing one means the session of
/// the replayed `rows`.
async fn archived_hidden_inputs(
    connection: &mut SqliteConnection,
    conversation_id: &str,
    rows: &[AcpTranscriptRow],
) -> Result<HashSet<NativeMessageKey>, DbError> {
    let session = rows
        .iter()
        .find_map(|row| row.native.as_ref())
        .map(|key| &key.session_id);
    let keys: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT COALESCE(acp_native_session_id, ?1, ''), acp_native_entry_id
         FROM acp_transcript_display_archive
         WHERE conversation_id = ?2 AND hidden = 1 AND type = 'text' AND position = 'right'
           AND acp_native_entry_id IS NOT NULL",
    )
    .bind(session)
    .bind(conversation_id)
    .fetch_all(connection)
    .await?;
    Ok(keys
        .into_iter()
        .map(|(session_id, entry_id)| NativeMessageKey { session_id, entry_id })
        .collect())
}

async fn apply_snapshot(
    mut tx: Transaction<'_, Sqlite>,
    inputs: &ActiveInputs,
    user_id: &str,
    conversation_id: &str,
    session_id: &str,
    rows: &[AcpTranscriptRow],
    first_entry: Option<&str>,
) -> Result<AcpTranscriptApply, DbError> {
    let owned: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM conversations WHERE id = ? AND user_id = ?)")
        .bind(conversation_id)
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await?;
    if !owned {
        return Err(DbError::NotFound("Conversation not found".into()));
    }

    let display_reset: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM acp_transcript_display_resets
                       WHERE conversation_id = ? AND session_id IN ('', ?))",
    )
    .bind(conversation_id)
    .bind(session_id)
    .fetch_one(&mut *tx)
    .await?;
    if display_reset {
        return Ok(AcpTranscriptApply::DisplayReset);
    }

    // Preserve app-owned messages, including teammate text.
    let mut existing: Vec<StoredDisplayRow> = sqlx::query_as(
        "SELECT * FROM messages WHERE conversation_id = ?
         AND (acp_transcript_source IS NOT NULL OR type IN ('text', 'thinking', 'acp_tool_call'))
         AND (type != 'text' OR (
            json_extract(CASE WHEN json_valid(content) THEN content ELSE '{}' END, '$.teammate_message') IS NOT 1
            AND json_extract(CASE WHEN json_valid(content) THEN content ELSE '{}' END, '$.teammateMessage') IS NOT 1
         ))
         ORDER BY created_at, id",
    )
    .bind(conversation_id)
    .fetch_all(&mut *tx)
    .await?;

    let protected = inputs.lock().unwrap().clone();
    let now = aionui_common::now_ms();
    let before_input = existing
        .iter()
        .filter(|row| protected.contains(&row.message.id))
        .map(|row| row.message.created_at.saturating_sub(1))
        .min();
    let end_limit = before_input.map_or(now, |limit| limit.min(now));

    let prior_start = stored_start(&mut tx, user_id, conversation_id).await?;
    let prior_start = prior_start.map(|(start, _)| start);
    let first_row = rows.iter().find(|row| row.native.is_some());
    let mut start = first_entry.zip(first_row).map(|(entry_id, row)| StoredStart {
        session_id: session_id.to_owned(),
        entry_id: entry_id.to_owned(),
        message_id: row.message.id.clone(),
    });
    let mut floor = i64::MIN;
    if let Some(first) = &start
        && let Some(joint) = existing.iter().position(|row| row.message.id == first.message_id)
        && joint > 0
        && existing[..=joint].iter().all(|row| row.acp_transcript_source.is_some())
        && end_limit.saturating_sub(existing[joint].message.created_at) >= rows.len() as i64
    {
        // The ancestors of an entry never change. The replay starts at a stored
        // entry, so the stored rows in front of it are still its history.
        floor = existing[joint].message.created_at - 1;
        existing.drain(..joint);
        start.clone_from(&prior_start);
    }

    let Some((mut hidden, inherited_session)) = hidden_inputs(&existing, rows, &protected, first_entry.is_some())
    else {
        return Ok(AcpTranscriptApply::UnidentifiedHiddenInput);
    };
    hidden.extend(archived_hidden_inputs(&mut tx, conversation_id, rows).await?);

    let incoming: HashSet<_> = rows.iter().map(|row| row.message.id.as_str()).collect();
    let mut prior = HashMap::new();
    let mut prior_order = Vec::new();
    let mut superseded = Vec::new();
    let mut earliest = now;
    let mut latest = None;
    let mut fork_head = None;
    for row in &existing {
        if let Some(head) = row.message.backend_turn_id.as_deref() {
            fork_head = Some(head);
        }
        if protected.contains(&row.message.id) {
            continue;
        }
        if row.acp_transcript_source.is_some() && incoming.contains(row.message.id.as_str()) {
            let timestamp = row.message.created_at;
            earliest = earliest.min(timestamp);
            latest = Some(timestamp);
            prior_order.push(row.message.id.as_str());
            prior.insert(row.message.id.as_str(), row);
        } else if row.acp_transcript_source.as_deref() != Some("adapter") {
            let timestamp = row.message.created_at;
            earliest = earliest.min(timestamp);
            latest = Some(timestamp);
            superseded.push(row.message.id.as_str());
        }
    }

    let displayed = rows.len();
    let appended = displayed.saturating_sub(prior_order.len()) as i64;
    let prefix_tail = prior_order
        .last()
        .and_then(|id| prior.get(id))
        .map(|row| row.message.created_at);
    let append_head = prefix_tail.and_then(|tail| tail.checked_add(appended));
    let keep_prefix = superseded.is_empty()
        && prior_order
            .iter()
            .copied()
            .eq(rows.iter().take(prior_order.len()).map(|row| row.message.id.as_str()))
        && append_head.is_some_and(|head| before_input.is_none_or(|limit| head <= limit));

    // When the projection is reordered, fit it into the previous display
    // span. Pure appends keep the existing cursor slots, with new slots
    // after the old head and before any in-flight composer echo.
    let steps = displayed.saturating_sub(1) as i64;
    let last = latest.unwrap_or(end_limit).min(end_limit);
    let first = earliest.min(last.saturating_sub(steps)).max(floor.saturating_add(1));
    let last = last.max(first + steps);
    let append_first = prefix_tail.unwrap_or(last).saturating_add(1);
    // Where the adapter sends the times of the messages, those are the slots.
    let timed = rows.iter().any(|row| message_time(row).is_some());
    let times = match prefix_tail.filter(|_| keep_prefix) {
        _ if !timed => Vec::new(),
        Some(tail) => {
            let rows = &rows[prior_order.len()..];
            display_times(rows, tail, newest_time(rows, tail, end_limit.max(tail + appended)))
        }
        None => display_times(rows, floor, newest_time(rows, floor, end_limit)),
    };
    let mut active_at = now;
    let mut changes = Vec::new();
    for (offset, row) in rows.iter().enumerate() {
        let mut message = row.message.clone();
        let previous = prior.get(message.id.as_str()).copied();
        if keep_prefix {
            if let Some(previous) = previous {
                message.created_at = previous.message.created_at;
                message.backend_turn_id.clone_from(&previous.message.backend_turn_id);
            } else {
                let slot = offset - prior_order.len();
                message.created_at = times.get(slot).copied().unwrap_or(append_first + slot as i64);
            }
        } else {
            message.created_at = if let Some(time) = times.get(offset) {
                *time
            } else if steps == 0 {
                last
            } else {
                let span = i128::from(last) - i128::from(first);
                (i128::from(first) + span * offset as i128 / i128::from(steps)) as i64
            };
        }
        // Keep the last optimistic fork reference for the display head.
        // The adapter verifies its saved native digest before forking.
        if offset + 1 == displayed {
            message.backend_turn_id = fork_head.map(str::to_owned);
            if timed {
                active_at = message.created_at;
            }
        }
        if is_input(&message) {
            message.hidden = row.native.as_ref().is_some_and(|native| hidden.contains(native));
        }
        if let Some(previous) = previous {
            if message.r#type == "acp_tool_call" {
                preserve_verified_meta(&previous.message, &mut message)?;
            }
            if previous.matches(&message, row.native.as_ref()) {
                continue;
            }
        }
        changes.push((message, row.native.as_ref()));
    }

    // All planning is complete before upgrading to a write transaction.
    if !superseded.is_empty() {
        let ids = serde_json::to_string(&superseded).expect("string IDs serialize");
        sqlx::query(
            "INSERT INTO acp_transcript_display_archive
             (conversation_id, message_id, msg_id, type, content, position, status, hidden, created_at,
              backend_turn_id, acp_transcript_source, acp_native_session_id, acp_native_entry_id)
             SELECT conversation_id, id, msg_id, type, content, position, status, hidden, created_at,
                    backend_turn_id, acp_transcript_source,
                    CASE WHEN hidden = 1 AND type = 'text' AND position = 'right' AND acp_native_entry_id IS NOT NULL
                         THEN COALESCE(acp_native_session_id, ?) ELSE acp_native_session_id END,
                    acp_native_entry_id
             FROM messages WHERE conversation_id = ? AND id IN (SELECT value FROM json_each(?))",
        )
        .bind(inherited_session)
        .bind(conversation_id)
        .bind(&ids)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM messages WHERE conversation_id = ? AND id IN (SELECT value FROM json_each(?))")
            .bind(conversation_id)
            .bind(&ids)
            .execute(&mut *tx)
            .await?;
    }

    write_changes(&mut tx, conversation_id, &changes).await?;
    if start != prior_start {
        remember_start(&mut tx, conversation_id, start.as_ref()).await?;
    }
    let changed = !superseded.is_empty() || !changes.is_empty();
    if changed {
        sqlx::query("UPDATE conversations SET updated_at = MAX(updated_at, ?) WHERE id = ?")
            .bind(active_at)
            .bind(conversation_id)
            .execute(&mut *tx)
            .await?;
    }

    tx.commit().await?;
    Ok(if changed {
        AcpTranscriptApply::Applied {
            displayed,
            archived: superseded.len(),
        }
    } else {
        AcpTranscriptApply::Unchanged
    })
}

/// Resolve pending inherited entry IDs against verified child user messages.
/// The child native session ID is stored when the inherited rows are archived.
///
/// A `partial` replay can start behind an inherited input. It cannot prove the
/// entry, but it names the session, and the receipt hides an older page's row.
fn hidden_inputs<'a>(
    existing: &[StoredDisplayRow],
    rows: &'a [AcpTranscriptRow],
    protected: &HashSet<String>,
    partial: bool,
) -> Option<(HashSet<NativeMessageKey>, Option<&'a str>)> {
    let mut hidden = HashSet::new();
    let mut child_keys = None;
    let mut child_session = None;
    for row in existing.iter().filter(|row| row.is_hidden_input()) {
        if let Some(native) = row.native_key() {
            hidden.insert(native);
        } else if let Some(entry) = row.fork_hidden_entry() {
            let keys: &HashMap<_, _> = child_keys.get_or_insert_with(|| {
                rows.iter()
                    .filter(|row| row.message.r#type == "text" && row.message.position.as_deref() == Some("right"))
                    .filter_map(|row| row.native.as_ref().map(|key| (key.entry_id.as_str(), key)))
                    .collect()
            });
            let child = keys.get(entry).copied();
            let session = child
                .or_else(|| rows.iter().find_map(|row| row.native.as_ref()).filter(|_| partial))
                .map(|key| key.session_id.as_str())?;
            if child_session.is_some_and(|known| known != session) {
                return None;
            }
            child_session = Some(session);
            hidden.insert(NativeMessageKey {
                session_id: session.to_owned(),
                entry_id: entry.to_owned(),
            });
        } else if !protected.contains(&row.message.id) {
            return None;
        }
    }
    Some((hidden, child_session))
}

async fn write_changes(
    tx: &mut Transaction<'_, Sqlite>,
    conversation_id: &str,
    changes: &[(MessageRow, Option<&NativeMessageKey>)],
) -> Result<(), DbError> {
    // At most 832 bound values, below SQLite's original 999 limit.
    for chunk in changes.chunks(64) {
        let mut query = QueryBuilder::<Sqlite>::new(
            "INSERT INTO messages
               (id, conversation_id, msg_id, type, content, position, status, hidden, created_at,
                backend_turn_id, acp_transcript_source, acp_native_session_id, acp_native_entry_id) ",
        );
        query.push_values(chunk, |mut values, (message, native)| {
            values
                .push_bind(&message.id)
                .push_bind(conversation_id)
                .push_bind(&message.msg_id)
                .push_bind(&message.r#type)
                .push_bind(&message.content)
                .push_bind(&message.position)
                .push_bind(&message.status)
                .push_bind(message.hidden)
                .push_bind(message.created_at)
                .push_bind(&message.backend_turn_id)
                .push_bind(if native.is_some() { "native" } else { "adapter" })
                .push_bind(native.map(|key| &key.session_id))
                .push_bind(native.map(|key| &key.entry_id));
        });
        query.push(
            " ON CONFLICT(id) DO UPDATE SET
                content = excluded.content, status = excluded.status, hidden = excluded.hidden,
                created_at = excluded.created_at, backend_turn_id = excluded.backend_turn_id
              WHERE messages.conversation_id = excluded.conversation_id
                AND messages.acp_transcript_source = excluded.acp_transcript_source
                AND messages.acp_native_session_id IS excluded.acp_native_session_id
                AND messages.acp_native_entry_id IS excluded.acp_native_entry_id",
        );
        if query.build().execute(&mut **tx).await?.rows_affected() != chunk.len() as u64 {
            return Err(DbError::Conflict("ACP transcript display identity conflicted".into()));
        }
    }
    Ok(())
}

fn preserve_verified_meta(previous: &MessageRow, message: &mut MessageRow) -> Result<(), DbError> {
    let previous: serde_json::Value = serde_json::from_str(&previous.content)
        .map_err(|_| DbError::Conflict("Persisted ACP tool card is invalid".into()))?;
    let Some(meta) = previous.get("_meta").and_then(serde_json::Value::as_object) else {
        return Ok(());
    };
    let mut current: serde_json::Value = serde_json::from_str(&message.content)
        .map_err(|_| DbError::Conflict("Replayed ACP tool card is invalid".into()))?;
    if let Some(current_meta) = current["_meta"].as_object_mut() {
        // These rows share the same stable ACP replay identity. Prefer the
        // current adapter fields and keep only missing opaque fields.
        for (key, value) in meta {
            if key != "aelix/transcript" && !current_meta.contains_key(key) {
                current_meta.insert(key.clone(), value.clone());
            }
        }
        message.content = current.to_string();
    }
    Ok(())
}

/// Whether the messages that the Host stored for this conversation itself,
/// displayed or archived, include a submitted one with exactly this text.
/// Replayed rows are no evidence: they repeat what the agent stored.
pub(super) async fn input_was_submitted(
    pool: &SqlitePool,
    user_id: &str,
    conversation_id: &str,
    text: &str,
) -> Result<bool, DbError> {
    let submitted = sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM (
                SELECT conversation_id, content FROM messages
                WHERE conversation_id = ?1 AND type = 'text' AND position = 'right' AND acp_transcript_source IS NULL
                UNION ALL
                SELECT conversation_id, content FROM acp_transcript_display_archive
                WHERE conversation_id = ?1 AND type = 'text' AND position = 'right' AND acp_transcript_source IS NULL
            ) own
            JOIN conversations c ON c.id = own.conversation_id AND c.user_id = ?2
            WHERE json_extract(CASE WHEN json_valid(own.content) THEN own.content ELSE '{}' END, '$.content') = ?3)",
    )
    .bind(conversation_id)
    .bind(user_id)
    .bind(text)
    .fetch_one(pool)
    .await?;
    Ok(submitted)
}

pub(super) async fn bind_hidden_input(
    pool: &SqlitePool,
    user_id: &str,
    conversation_id: &str,
    message_id: &str,
    native: &NativeMessageKey,
) -> Result<(), DbError> {
    let written = sqlx::query(
        "UPDATE messages SET acp_native_session_id = ?, acp_native_entry_id = ?
         WHERE conversation_id = ? AND id = ? AND type = 'text' AND position = 'right' AND hidden = 1
           AND acp_transcript_source IS NULL
           AND ((acp_native_session_id IS NULL AND acp_native_entry_id IS NULL)
                OR (acp_native_session_id = ? AND acp_native_entry_id = ?))
           AND EXISTS (SELECT 1 FROM conversations WHERE id = messages.conversation_id AND user_id = ?)",
    )
    .bind(&native.session_id)
    .bind(&native.entry_id)
    .bind(conversation_id)
    .bind(message_id)
    .bind(&native.session_id)
    .bind(&native.entry_id)
    .bind(user_id)
    .execute(pool)
    .await?;
    if written.rows_affected() == 0 {
        return Err(DbError::Conflict("ACP hidden input could not be bound".into()));
    }
    Ok(())
}
