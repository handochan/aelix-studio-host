//! Where a displayed reply can be cut in the agent's own session.

use sqlx::SqlitePool;

use super::acp_transcript::NativeMessageKey;
use super::conversation::MessagePageCursor;
use crate::DbError;
use crate::models::MessageRow;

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

/// Resolve the cut for one row of a conversation the caller owns.
///
/// A user message is a cut of its own. A reply stands for its whole turn, so
/// the copy and the native session end at the same place and no tool call is
/// separated from its result.
pub(super) async fn resolve(pool: &SqlitePool, row: &MessageRow) -> Result<Option<NativeForkPoint>, DbError> {
    let native: Option<(String, String)> = sqlx::query_as(
        "SELECT acp_native_session_id, acp_native_entry_id FROM messages
         WHERE conversation_id = ? AND id = ? AND acp_transcript_source = 'native'",
    )
    .bind(&row.conversation_id)
    .bind(&row.id)
    .fetch_optional(pool)
    .await?;
    let entry = |(session_id, entry_id)| NativeForkReference::Entry(NativeMessageKey { session_id, entry_id });

    if row.r#type == "text" && row.position.as_deref() == Some("right") {
        return Ok(native.map(|key| NativeForkPoint {
            reference: entry(key),
            through: row.into(),
        }));
    }
    if native.is_none() {
        let Some(turn) = row.backend_turn_id.as_ref().filter(|turn| !turn.is_empty()) else {
            return Ok(None);
        };
        let last: Position = sqlx::query_as(
            "SELECT created_at, id FROM messages WHERE conversation_id = ? AND backend_turn_id = ?
             ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(&row.conversation_id)
        .bind(turn)
        .fetch_one(pool)
        .await?;
        return Ok(Some(NativeForkPoint {
            reference: NativeForkReference::Turn(turn.clone()),
            through: last.into(),
        }));
    }

    let next: Option<Position> = sqlx::query_as(
        "SELECT created_at, id FROM messages
         WHERE conversation_id = ? AND type = 'text' AND position = 'right' AND (created_at, id) > (?, ?)
         ORDER BY created_at, id LIMIT 1",
    )
    .bind(&row.conversation_id)
    .bind(row.created_at)
    .bind(&row.id)
    .fetch_optional(pool)
    .await?;
    let (next_at, next_id) = next.map_or((i64::MAX, String::new()), |next| (next.created_at, next.id));
    let last: Position = sqlx::query_as(
        "SELECT created_at, id FROM messages WHERE conversation_id = ? AND (created_at, id) < (?, ?)
         ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(&row.conversation_id)
    .bind(next_at)
    .bind(&next_id)
    .fetch_one(pool)
    .await?;
    let key: (String, String) = sqlx::query_as(
        "SELECT acp_native_session_id, acp_native_entry_id FROM messages
         WHERE conversation_id = ? AND acp_transcript_source = 'native'
           AND (created_at, id) >= (?, ?) AND (created_at, id) < (?, ?)
         ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(&row.conversation_id)
    .bind(row.created_at)
    .bind(&row.id)
    .bind(next_at)
    .bind(&next_id)
    .fetch_one(pool)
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
