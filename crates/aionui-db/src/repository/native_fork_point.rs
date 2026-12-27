//! Where a displayed reply can be cut in the agent's own session.

use sqlx::SqlitePool;

use super::acp_transcript::NativeMessageKey;
use super::conversation::MessagePageCursor;
use crate::DbError;

/// The agent-side name of a cut. A replayed row is one native entry. A live row
/// only knows the turn that produced it until the next replay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NativeForkReference {
    Entry(NativeMessageKey),
    Turn(String),
}

/// A native cut together with the last display row it covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeForkPoint {
    pub reference: NativeForkReference,
    pub through: MessagePageCursor,
}

#[derive(sqlx::FromRow)]
struct Position {
    created_at: i64,
    id: String,
}

impl From<Position> for MessagePageCursor {
    fn from(row: Position) -> Self {
        Self {
            created_at: row.created_at,
            id: row.id,
        }
    }
}

#[derive(sqlx::FromRow)]
struct Selected {
    #[sqlx(flatten)]
    row: Position,
    is_input: bool,
    turn: Option<String>,
    session_id: Option<String>,
    entry_id: Option<String>,
}

/// Resolve the cut for one row of a conversation the caller owns.
///
/// A user message is a cut of its own. A reply stands for its whole turn, so
/// the copy and the native session end at the same place and no tool call is
/// separated from its result.
///
/// Every query sees the same state, because a replay can replace all rows.
/// `None` also means that the row is gone.
pub(super) async fn resolve(
    pool: &SqlitePool,
    conversation_id: &str,
    message_id: &str,
) -> Result<Option<NativeForkPoint>, DbError> {
    let mut tx = pool.begin().await?;
    let selected: Option<Selected> = sqlx::query_as(
        "SELECT created_at, id, type = 'text' AND position IS 'right' AS is_input,
                NULLIF(backend_turn_id, '') AS turn,
                CASE acp_transcript_source WHEN 'native' THEN acp_native_session_id END AS session_id,
                CASE acp_transcript_source WHEN 'native' THEN acp_native_entry_id END AS entry_id
         FROM messages WHERE conversation_id = ? AND id = ?",
    )
    .bind(conversation_id)
    .bind(message_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(Selected {
        row,
        is_input,
        turn,
        session_id,
        entry_id,
    }) = selected
    else {
        return Ok(None);
    };
    let entry = |(session_id, entry_id)| NativeForkReference::Entry(NativeMessageKey { session_id, entry_id });
    let native = session_id.zip(entry_id);

    if is_input {
        return Ok(native.map(|key| NativeForkPoint {
            reference: entry(key),
            through: row.into(),
        }));
    }
    if native.is_none() {
        let Some(turn) = turn else {
            return Ok(None);
        };
        let last: Position = sqlx::query_as(
            "SELECT created_at, id FROM messages WHERE conversation_id = ? AND backend_turn_id = ?
             ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(conversation_id)
        .bind(&turn)
        .fetch_one(&mut *tx)
        .await?;
        return Ok(Some(NativeForkPoint {
            reference: NativeForkReference::Turn(turn),
            through: last.into(),
        }));
    }

    let next: Option<Position> = sqlx::query_as(
        "SELECT created_at, id FROM messages
         WHERE conversation_id = ? AND type = 'text' AND position = 'right' AND (created_at, id) > (?, ?)
         ORDER BY created_at, id LIMIT 1",
    )
    .bind(conversation_id)
    .bind(row.created_at)
    .bind(&row.id)
    .fetch_optional(&mut *tx)
    .await?;
    let (next_at, next_id) = next.map_or((i64::MAX, String::new()), |next| (next.created_at, next.id));
    let last: Position = sqlx::query_as(
        "SELECT created_at, id FROM messages WHERE conversation_id = ? AND (created_at, id) < (?, ?)
         ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(conversation_id)
    .bind(next_at)
    .bind(&next_id)
    .fetch_one(&mut *tx)
    .await?;
    let key: (String, String) = sqlx::query_as(
        "SELECT acp_native_session_id, acp_native_entry_id FROM messages
         WHERE conversation_id = ? AND acp_transcript_source = 'native'
           AND (created_at, id) >= (?, ?) AND (created_at, id) < (?, ?)
         ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(conversation_id)
    .bind(row.created_at)
    .bind(&row.id)
    .bind(next_at)
    .bind(&next_id)
    .fetch_one(&mut *tx)
    .await?;
    Ok(Some(NativeForkPoint {
        reference: entry(key),
        through: last.into(),
    }))
}

/// The given rows that hold a native entry of their own.
pub(super) async fn native_rows(
    pool: &SqlitePool,
    conversation_id: &str,
    message_ids: &[&str],
) -> Result<Vec<String>, DbError> {
    let ids = serde_json::to_string(message_ids).expect("string IDs serialize");
    Ok(sqlx::query_scalar(
        "SELECT id FROM messages WHERE conversation_id = ? AND acp_transcript_source = 'native'
         AND id IN (SELECT value FROM json_each(?))",
    )
    .bind(conversation_id)
    .bind(&ids)
    .fetch_all(pool)
    .await?)
}
