//! Long sessions: the newest part of a replay, and older pages in front of it.

use aionui_db::models::{ConversationRow, MessageRow};
use aionui_db::{
    AcpTranscriptApply, AcpTranscriptPage, AcpTranscriptRow, Database, IAcpSessionRepository, IConversationRepository,
    MessagePageCursor, MessagePageDirection, MessagePageParams, NativeMessageKey, SqliteAcpSessionRepository,
    SqliteConversationRepository, init_database_memory,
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

fn page_of(ranges: &mut impl Iterator<Item = std::ops::RangeInclusive<i64>>) -> AcpTranscriptPage {
    page("chat", ranges.next().expect("the agent has no more pages"))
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

/// One page as a client gets it, and whether there is more in front of it.
async fn listed(
    repo: &SqliteConversationRepository,
    chat: &str,
    limit: u32,
    direction: MessagePageDirection,
) -> (Vec<MessageRow>, bool) {
    let params = MessagePageParams { limit, direction };
    let page = repo.list_messages_page(OWNER, chat, &params).await.unwrap();
    (page.items, page.has_more_before)
}

fn ids(rows: &[MessageRow]) -> Vec<&str> {
    rows.iter().map(|row| row.id.as_str()).collect()
}

/// A row that only the Host has.
async fn insert_own(repo: &SqliteConversationRepository, chat: &str, id: &str, kind: &str, created_at: i64) {
    let mut row = message(chat, id, "left");
    (row.r#type, row.created_at) = (kind.into(), created_at);
    if kind == "text" {
        row.content = json!({"content": id, "teammate_message": true}).to_string();
    }
    repo.insert_message(OWNER, &row).await.unwrap();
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
async fn rows_of_the_host_in_the_older_part_come_with_the_messages_around_them() {
    let (repo, db) = setup().await;
    create(&repo, &db, "complete").await;
    for chat in ["chat", "complete"] {
        insert_own(&repo, chat, &format!("{chat}-card"), "tips", 2_500).await;
        insert_own(&repo, chat, &format!("{chat}-teammate-a"), "text", 12_500).await;
        insert_own(&repo, chat, &format!("{chat}-teammate-b"), "text", 22_500).await;
    }
    replay(&repo, "chat", 31..=40).await;
    let newest = listed(&repo, "chat", 50, MessagePageDirection::InitialLatest).await;
    assert_eq!(
        (newest.0.len(), newest.0[0].id.as_str(), newest.1),
        (10, "chat-31", true)
    );
    // Nothing shows such a row next to messages that are not its neighbours.
    let first = MessagePageCursor::from(&newest.0[0]);
    let own = MessagePageCursor {
        created_at: 12_500,
        id: "chat-teammate-a".into(),
    };
    let anchor = |id: &str| MessagePageDirection::Anchor { message_id: id.into() };
    for (direction, rows) in [
        (MessagePageDirection::Before { cursor: first.clone() }, 0),
        (MessagePageDirection::Before { cursor: own.clone() }, 0),
        (anchor("chat-teammate-a"), 0),
        (anchor("chat-31"), 10),
        (MessagePageDirection::After { cursor: own }, 10),
    ] {
        let page = listed(&repo, "chat", 50, direction.clone()).await;
        assert_eq!((page.0.len(), page.1), (rows, true), "{direction:?}");
    }

    // A client reads up from the newest message. Its cursor skips nothing.
    let (mut rows, mut more) = listed(&repo, "chat", 7, MessagePageDirection::InitialLatest).await;
    let mut pages = [21..=30, 11..=20, 1..=10].into_iter();
    while more {
        let cursor = MessagePageCursor::from(&rows[0]);
        let mut page = listed(
            &repo,
            "chat",
            7,
            MessagePageDirection::Before { cursor: cursor.clone() },
        )
        .await;
        if page.0.is_empty() {
            let next = page_of(&mut pages);
            assert!(repo.prepend_acp_transcript(OWNER, "chat", next).await.unwrap());
            page = listed(&repo, "chat", 7, MessagePageDirection::Before { cursor }).await;
        }
        more = page.1;
        rows.splice(0..0, page.0);
    }
    assert_eq!((pages.next(), older(&repo, "chat").await), (None, None));
    let read: Vec<_> = rows.into_iter().map(|row| (row.id, row.created_at)).collect();
    assert_eq!(read, shown(&db, "chat").await);

    // Everything is where a complete replay puts it.
    repo.apply_acp_transcript(OWNER, "complete", "acp-complete", entries("complete", 1..=40))
        .await
        .unwrap();
    let complete = shown(&db, "complete").await;
    assert_eq!(complete.len(), 43);
    let complete: Vec<_> = complete
        .into_iter()
        .map(|(id, time)| (id.replace("complete", "chat"), time))
        .collect();
    assert_eq!(read, complete);
    let around = listed(&repo, "chat", 3, anchor("chat-teammate-b")).await;
    assert_eq!(ids(&around.0), ["chat-22", "chat-teammate-b", "chat-23"]);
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

/// The agent keeps the entry IDs in a fork, so it can return the same pages.
#[tokio::test]
async fn a_fork_has_the_older_messages_of_its_parent() {
    let (repo, db) = setup().await;
    let sessions = SqliteAcpSessionRepository::new(db.pool().clone());
    replay(&repo, "chat", 11..=20).await;
    insert_own(&repo, "chat", "chat-card", "tips", 21_000).await;
    sqlx::query("UPDATE messages SET created_at = 7500 WHERE id = 'chat-card'")
        .execute(db.pool())
        .await
        .unwrap();

    // As the fork API does it: the session of the child is not known yet.
    let mut parent = "chat".to_owned();
    let mut start = "chat-11".to_owned();
    for child in ["child", "grandchild"] {
        create(&repo, &db, child).await;
        sessions.clear_session_id_for_user(OWNER, child).await.unwrap();
        let cut: String =
            sqlx::query_scalar("SELECT id FROM messages WHERE conversation_id = ? AND created_at = 16000")
                .bind(&parent)
                .fetch_one(db.pool())
                .await
                .unwrap();
        repo.copy_messages_up_to(OWNER, &parent, child, (16_000, &cut), true)
            .await
            .unwrap();
        assert_eq!(older(&repo, child).await.as_deref(), Some("e11"));
        let (rows, more) = listed(&repo, child, 50, MessagePageDirection::InitialLatest).await;
        assert_eq!((rows.len(), more), (6, true));
        assert_ne!(rows[0].id, start);
        assert!(
            sessions
                .update_session_id_for_user(OWNER, child, &format!("acp-{child}"))
                .await
                .unwrap()
        );
        assert_eq!(older(&repo, child).await.as_deref(), Some("e11"));
        (parent, start) = (child.to_owned(), rows[0].id.clone());
    }

    // Its own agent returns the page. The card of the parent has its place there.
    assert!(
        repo.prepend_acp_transcript(OWNER, "child", page("child", 6..=10))
            .await
            .unwrap()
    );
    assert_eq!(older(&repo, "child").await.as_deref(), Some("e6"));
    let times: Vec<_> = shown(&db, "child").await.into_iter().map(|(_, time)| time).collect();
    let mut expected_times: Vec<_> = expected("child", 6..=16).into_iter().map(|(_, time)| time).collect();
    expected_times.insert(1, 7_500);
    assert_eq!(times, expected_times);

    // Its next load replaces the copies and keeps the page.
    assert_eq!(
        replay(&repo, "child", 9..=18).await,
        AcpTranscriptApply::Applied {
            displayed: 10,
            archived: 6
        }
    );
    assert_eq!(older(&repo, "child").await.as_deref(), Some("e6"));
    let mut rows = expected("child", 6..=18);
    rows.insert(1, (shown(&db, "child").await[1].0.clone(), 7_500));
    assert_eq!(shown(&db, "child").await, rows);

    // The context was reset: another session does not have these messages.
    sessions.clear_session_id_for_user(OWNER, "grandchild").await.unwrap();
    assert_eq!(older(&repo, "grandchild").await, None);
    sessions
        .update_session_id_for_user(OWNER, "grandchild", "fresh")
        .await
        .unwrap();
    assert_eq!(older(&repo, "grandchild").await, None);

    // Without the hidden inputs of its parent, a fork does not get their pages.
    create(&repo, &db, "unguarded").await;
    repo.copy_messages_up_to(OWNER, "chat", "unguarded", (16_000, "chat-16"), false)
        .await
        .unwrap();
    assert_eq!(older(&repo, "unguarded").await, None);
}

/// Only the Host's own messages prove which rules text a user did not type.
#[tokio::test]
async fn a_fork_knows_the_questions_that_its_parent_submitted_in_the_older_part() {
    let (repo, db) = setup().await;
    for (id, created_at) in [("typed in Studio", 1_000), ("asked after the fork point", 17_500)] {
        let mut question = message("chat", id, "right");
        question.created_at = created_at;
        repo.insert_message(OWNER, &question).await.unwrap();
    }
    replay(&repo, "chat", 11..=20).await;
    create(&repo, &db, "child").await;
    repo.copy_messages_up_to(OWNER, "chat", "child", (16_000, "chat-16"), true)
        .await
        .unwrap();
    assert!(shown(&db, "child").await.iter().all(|(id, _)| id != "typed in Studio"));
    for (text, in_parent, in_child) in [
        ("typed in Studio", true, true),
        ("asked after the fork point", true, false),
        ("chat-1", false, false),
    ] {
        for (chat, submitted) in [("chat", in_parent), ("child", in_child)] {
            let known = repo.acp_input_was_submitted(OWNER, chat, text).await.unwrap();
            assert_eq!(known, submitted, "{chat}: {text}");
        }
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
    // Like a row of the Host, the notice comes with the messages around it.
    for (range, first) in [(31..=40, "chat-31"), (11..=30, "chat-11")] {
        let (rows, _) = listed(&repo, "chat", 50, MessagePageDirection::InitialLatest).await;
        assert!(!ids(&rows).contains(&"notice"));
        assert!(
            repo.prepend_acp_transcript(OWNER, "chat", page("chat", range))
                .await
                .unwrap()
        );
        let (rows, more) = listed(&repo, "chat", 50, MessagePageDirection::InitialLatest).await;
        assert_eq!((rows[0].id.as_str(), more), (first, true));
    }
    let (rows, _) = listed(&repo, "chat", 50, MessagePageDirection::InitialLatest).await;
    assert_eq!(ids(&rows)[9..12], ["chat-20", "notice", "chat-21"]);
}
