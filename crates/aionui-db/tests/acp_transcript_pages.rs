//! Long sessions: the newest part of a replay, and older pages in front of it.

use aionui_db::models::{ConversationRow, MessageRow};
use aionui_db::{
    AcpTranscriptApply, AcpTranscriptPage, AcpTranscriptRow, Database, IAcpSessionRepository, IConversationRepository,
    NativeMessageKey, SqliteAcpSessionRepository, SqliteConversationRepository, init_database_memory,
};
use serde_json::json;

const OWNER: &str = "system_default_user";

async fn setup() -> (SqliteConversationRepository, Database) {
    let db = init_database_memory().await.unwrap();
    let repo = SqliteConversationRepository::new(db.pool().clone());
    create(&repo, &db, "chat").await;
    (repo, db)
}

async fn create(repo: &SqliteConversationRepository, db: &Database, id: &str) {
    repo.create(&ConversationRow {
        id: id.into(),
        user_id: OWNER.into(),
        name: id.into(),
        r#type: "acp".into(),
        extra: "{}".into(),
        model: None,
        status: Some("finished".into()),
        source: Some("aionui".into()),
        channel_chat_id: None,
        pinned: false,
        pinned_at: None,
        created_at: 1,
        updated_at: 1,
        project_id: None,
        folder_id: None,
        name_source: None,
    })
    .await
    .unwrap();
    sqlx::query("INSERT INTO acp_session (conversation_id, agent_source, agent_id, session_id) VALUES (?, 'builtin', 'fixture', ?)")
        .bind(id)
        .bind(format!("acp-{id}"))
        .execute(db.pool())
        .await
        .unwrap();
}

fn message(chat: &str, id: &str, position: &str) -> MessageRow {
    MessageRow {
        id: id.into(),
        conversation_id: chat.into(),
        msg_id: Some(id.into()),
        r#type: "text".into(),
        content: json!({"content": id}).to_string(),
        position: Some(position.into()),
        status: Some("finish".into()),
        hidden: false,
        created_at: 0,
        backend_turn_id: None,
    }
}

/// Entries of the native session. Odd ones are questions, for which native has
/// no time. Entry `n` was written `n` seconds after the epoch.
fn entries(chat: &str, range: std::ops::RangeInclusive<i64>) -> Vec<AcpTranscriptRow> {
    range
        .map(|n| {
            let question = n % 2 == 1;
            let mut message = message(chat, &format!("{chat}-{n}"), if question { "right" } else { "left" });
            message.created_at = if question { 0 } else { n * 1000 };
            AcpTranscriptRow {
                message,
                native: Some(NativeMessageKey {
                    session_id: format!("native-{chat}"),
                    entry_id: format!("e{n}"),
                }),
            }
        })
        .collect()
}

fn page(chat: &str, range: std::ops::RangeInclusive<i64>) -> AcpTranscriptPage {
    AcpTranscriptPage {
        before: format!("e{}", range.end() + 1),
        first_entry: (*range.start() > 1).then(|| format!("e{}", range.start())),
        rows: entries(chat, range),
    }
}

async fn replay(
    repo: &SqliteConversationRepository,
    chat: &str,
    range: std::ops::RangeInclusive<i64>,
) -> AcpTranscriptApply {
    let first = format!("e{}", range.start());
    repo.apply_partial_acp_transcript(OWNER, chat, &format!("acp-{chat}"), entries(chat, range), &first)
        .await
        .unwrap()
}

async fn older(repo: &SqliteConversationRepository, chat: &str) -> Option<String> {
    repo.older_acp_history(OWNER, chat).await.unwrap()
}

/// The stored rows in display order, with their times.
async fn shown(db: &Database, chat: &str) -> Vec<(String, i64)> {
    sqlx::query_as("SELECT id, created_at FROM messages WHERE conversation_id = ? ORDER BY created_at, id")
        .bind(chat)
        .fetch_all(db.pool())
        .await
        .unwrap()
}

async fn hidden(db: &Database, chat: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT id FROM messages WHERE conversation_id = ? AND hidden = 1 ORDER BY created_at")
        .bind(chat)
        .fetch_all(db.pool())
        .await
        .unwrap()
}

/// A question goes right in front of its answer.
fn expected(chat: &str, range: std::ops::RangeInclusive<i64>) -> Vec<(String, i64)> {
    let time = |n: i64| if n % 2 == 1 { (n + 1) * 1000 - 1 } else { n * 1000 };
    range.map(|n| (format!("{chat}-{n}"), time(n))).collect()
}

const STORED: AcpTranscriptApply = AcpTranscriptApply::Applied {
    displayed: 10,
    archived: 0,
};

#[tokio::test]
async fn a_long_session_is_stored_from_its_newest_part_to_its_front() {
    let (repo, db) = setup().await;
    assert_eq!(older(&repo, "chat").await, None);
    assert_eq!(replay(&repo, "chat", 11..=20).await, STORED);
    assert_eq!(older(&repo, "chat").await.as_deref(), Some("e11"));
    assert_eq!(shown(&db, "chat").await, expected("chat", 11..=20));
    // The chat is as old as its newest message, not as the replay.
    let updated_at = repo.get(OWNER, "chat").await.unwrap().unwrap().updated_at;
    assert_eq!(updated_at, 20_000);

    assert!(
        repo.prepend_acp_transcript(OWNER, "chat", page("chat", 6..=10))
            .await
            .unwrap()
    );
    assert_eq!(older(&repo, "chat").await.as_deref(), Some("e6"));
    // Another window asked for the same page.
    assert!(
        !repo
            .prepend_acp_transcript(OWNER, "chat", page("chat", 6..=10))
            .await
            .unwrap()
    );
    assert!(
        repo.prepend_acp_transcript(OWNER, "chat", page("chat", 1..=5))
            .await
            .unwrap()
    );
    assert_eq!(older(&repo, "chat").await, None);
    assert_eq!(shown(&db, "chat").await, expected("chat", 1..=20));
    assert_eq!(replay(&repo, "chat", 11..=20).await, AcpTranscriptApply::Unchanged);
    assert_eq!(older(&repo, "chat").await, None);
}

#[tokio::test]
async fn a_later_replay_keeps_the_rows_in_front_of_a_known_entry() {
    let (repo, db) = setup().await;
    replay(&repo, "chat", 11..=20).await;
    repo.prepend_acp_transcript(OWNER, "chat", page("chat", 6..=10))
        .await
        .unwrap();
    // A terminal client went on. The replay starts at a stored entry.
    assert_eq!(replay(&repo, "chat", 15..=24).await, STORED);
    assert_eq!(shown(&db, "chat").await, expected("chat", 6..=24));
    assert_eq!(older(&repo, "chat").await.as_deref(), Some("e6"));

    // A turn of this app run is not known by its entries yet.
    for (id, position) in [("live-question", "right"), ("live-answer", "left")] {
        let mut row = message("chat", id, position);
        row.created_at = 30_000;
        repo.insert_message(OWNER, &row).await.unwrap();
    }
    replay(&repo, "chat", 17..=26).await;
    assert_eq!(shown(&db, "chat").await, expected("chat", 6..=26));

    // Nothing in common: the rest is with the agent again.
    replay(&repo, "chat", 41..=50).await;
    assert_eq!(shown(&db, "chat").await, expected("chat", 41..=50));
    assert_eq!(older(&repo, "chat").await.as_deref(), Some("e41"));
}

#[tokio::test]
async fn a_complete_replay_of_an_older_host_voids_the_stored_start() {
    let (repo, db) = setup().await;
    replay(&repo, "chat", 11..=20).await;
    let config = "SELECT session_config FROM acp_session WHERE conversation_id = 'chat'";
    let before: String = sqlx::query_scalar(config).fetch_one(db.pool()).await.unwrap();
    repo.apply_acp_transcript(OWNER, "chat", "acp-chat", entries("chat", 1..=20))
        .await
        .unwrap();
    assert_eq!(older(&repo, "chat").await, None);
    // An older Host does not know the record and leaves it.
    sqlx::query("UPDATE acp_session SET session_config = ? WHERE conversation_id = 'chat'")
        .bind(before)
        .execute(db.pool())
        .await
        .unwrap();
    assert_eq!(older(&repo, "chat").await, None);
    assert!(
        !repo
            .prepend_acp_transcript(OWNER, "chat", page("chat", 1..=10))
            .await
            .unwrap()
    );
    assert_eq!(replay(&repo, "chat", 11..=20).await, AcpTranscriptApply::Unchanged);
    assert_eq!(shown(&db, "chat").await.len(), 20);
}

#[tokio::test]
async fn older_history_belongs_to_its_user_and_session() {
    let (repo, db) = setup().await;
    replay(&repo, "chat", 11..=20).await;
    assert_eq!(repo.older_acp_history("someone-else", "chat").await.unwrap(), None);
    let foreign = repo
        .prepend_acp_transcript("someone-else", "chat", page("chat", 1..=10))
        .await;
    assert!(!foreign.unwrap());

    // The agent had to start a new session for this chat.
    let sessions = SqliteAcpSessionRepository::new(db.pool().clone());
    sessions
        .update_session_id_for_user(OWNER, "chat", "another")
        .await
        .unwrap();
    assert_eq!(older(&repo, "chat").await, None);
    sessions
        .update_session_id_for_user(OWNER, "chat", "acp-chat")
        .await
        .unwrap();
    assert_eq!(older(&repo, "chat").await.as_deref(), Some("e11"));

    // The user cleared the display while a page was on its way.
    repo.delete_messages_by_conversation(OWNER, "chat").await.unwrap();
    assert_eq!(older(&repo, "chat").await, None);
    assert!(
        !repo
            .prepend_acp_transcript(OWNER, "chat", page("chat", 1..=10))
            .await
            .unwrap()
    );
    assert!(shown(&db, "chat").await.is_empty());
}

#[tokio::test]
async fn hidden_inputs_stay_hidden_in_older_pages_and_in_forks() {
    let (repo, db) = setup().await;
    let mut input = message("chat", "live-hidden", "right");
    (input.hidden, input.created_at) = (true, 3_000);
    repo.insert_message(OWNER, &input).await.unwrap();
    let key = entries("chat", 3..=3).remove(0).native.unwrap();
    repo.bind_acp_hidden_input(OWNER, "chat", &input.id, &key)
        .await
        .unwrap();
    replay(&repo, "chat", 11..=20).await;

    // Forked while the input has only a receipt, and again when its row is stored.
    for (stored, child) in [(false, "early"), (true, "late")] {
        if stored {
            assert!(
                repo.prepend_acp_transcript(OWNER, "chat", page("chat", 1..=10))
                    .await
                    .unwrap()
            );
            assert_eq!(hidden(&db, "chat").await, ["chat-3"]);
        }
        create(&repo, &db, child).await;
        repo.copy_messages_up_to(OWNER, "chat", child, (20_000, "chat-20"), true)
            .await
            .unwrap();
        let applied = replay(&repo, child, 11..=20).await;
        assert!(
            matches!(applied, AcpTranscriptApply::Applied { displayed: 10, .. }),
            "{applied:?}"
        );
        assert!(hidden(&db, child).await.is_empty());
        assert!(
            repo.prepend_acp_transcript(OWNER, child, page(child, 1..=10))
                .await
                .unwrap()
        );
        assert_eq!(hidden(&db, child).await, [format!("{child}-3")]);
        assert_eq!(shown(&db, child).await, expected(child, 1..=20));
    }
}

#[tokio::test]
async fn rows_of_the_adapter_and_a_question_in_flight_keep_their_place() {
    let (repo, db) = setup().await;
    let notice = |chat: &str| AcpTranscriptRow {
        message: message(chat, "notice", "left"),
        native: None,
    };
    let mut rows = entries("chat", 11..=20);
    rows.push(notice("chat"));
    repo.apply_partial_acp_transcript(OWNER, "chat", "acp-chat", rows, "e11")
        .await
        .unwrap();
    // It has no time, so it follows the newest message.
    assert_eq!(shown(&db, "chat").await.last(), Some(&("notice".to_owned(), 20_001)));

    // The notice is in front of the next replay, which does not change where the stored part starts.
    let mut question = message("chat", "question", "right");
    question.created_at = 45_000;
    let _guard = repo.protect_acp_transcript_input(&question.id);
    repo.insert_message(OWNER, &question).await.unwrap();
    replay(&repo, "chat", 41..=50).await;
    let rows: Vec<_> = shown(&db, "chat").await.into_iter().map(|(id, _)| id).collect();
    assert_eq!(
        (rows[0].as_str(), rows[1].as_str(), rows[11].as_str()),
        ("notice", "chat-41", "question")
    );
    assert_eq!(older(&repo, "chat").await.as_deref(), Some("e41"));
    assert!(
        repo.prepend_acp_transcript(OWNER, "chat", page("chat", 31..=40))
            .await
            .unwrap()
    );
    assert_eq!(shown(&db, "chat").await[0].0, "chat-31");
}
