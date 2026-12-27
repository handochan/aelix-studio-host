use aionui_db::models::{ConversationRow, MessageRow};
use aionui_db::{
    AcpTranscriptRow, DbError, IConversationRepository, MessagePageCursor, NativeForkPoint, NativeForkReference,
    NativeMessageKey, SqliteConversationRepository, init_database_memory,
};

const OWNER: &str = "system_default_user";
const CONVERSATION: &str = "conversation";

fn message(id: &str, kind: &str, position: &str) -> MessageRow {
    MessageRow {
        id: id.into(),
        conversation_id: CONVERSATION.into(),
        msg_id: Some(id.into()),
        r#type: kind.into(),
        content: r#"{"content":"text"}"#.into(),
        position: Some(position.into()),
        status: Some("finish".into()),
        hidden: false,
        created_at: 0,
        backend_turn_id: None,
    }
}

fn entry(id: &str) -> NativeForkReference {
    NativeForkReference::Entry(NativeMessageKey {
        session_id: "native".into(),
        entry_id: id.into(),
    })
}

#[tokio::test]
async fn a_message_resolves_to_the_native_end_of_its_turn() {
    let db = init_database_memory().await.unwrap();
    let repo = SqliteConversationRepository::new(db.pool().clone());
    repo.create(&ConversationRow {
        id: CONVERSATION.into(),
        user_id: OWNER.into(),
        name: "parent".into(),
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
    // A replayed history: one turn with a tool call, one that ends in a tool
    // call, and a card that only the adapter knows.
    let replayed = [
        ("ask-1", "text", "right", Some("e1")),
        ("checking", "text", "left", Some("e2")),
        ("tool-1", "acp_tool_call", "left", Some("e2")),
        ("answer-1", "text", "left", Some("e4")),
        ("ask-2", "text", "right", Some("e5")),
        ("answer-2", "text", "left", Some("e6")),
        ("tool-2", "acp_tool_call", "left", Some("e7")),
        ("adapter", "text", "left", None),
    ];
    let rows = replayed
        .iter()
        .map(|(id, kind, position, native)| AcpTranscriptRow {
            message: message(id, kind, position),
            native: native.map(|entry| NativeMessageKey {
                session_id: "native".into(),
                entry_id: entry.into(),
            }),
        })
        .collect();
    repo.apply_acp_transcript(OWNER, CONVERSATION, "acp-session", rows)
        .await
        .unwrap();
    // A later turn that has not been replayed yet.
    for (id, kind, position, turn) in [
        ("ask-3", "text", "right", None),
        ("live-3", "text", "left", Some("turn-3")),
        ("tool-3", "acp_tool_call", "left", Some("turn-3")),
    ] {
        repo.insert_message(
            OWNER,
            &MessageRow {
                created_at: aionui_common::now_ms() + 1,
                backend_turn_id: turn.map(str::to_owned),
                ..message(id, kind, position)
            },
        )
        .await
        .unwrap();
    }

    let stored = async |id: &str| repo.get_message(OWNER, CONVERSATION, id).await.unwrap().unwrap();
    for (id, expected) in [
        ("ask-1", Some((entry("e1"), "ask-1"))),
        ("checking", Some((entry("e4"), "answer-1"))),
        ("answer-1", Some((entry("e4"), "answer-1"))),
        ("ask-2", Some((entry("e5"), "ask-2"))),
        // The agent keeps the result of e7. The adapter's card belongs to the turn too.
        ("answer-2", Some((entry("e7"), "adapter"))),
        ("adapter", None),
        ("ask-3", None),
        ("live-3", Some((NativeForkReference::Turn("turn-3".into()), "tool-3"))),
    ] {
        let expected = match expected {
            None => None,
            Some((reference, through)) => Some(NativeForkPoint {
                reference,
                through: MessagePageCursor::from(&stored(through).await),
            }),
        };
        assert_eq!(
            repo.native_fork_point(OWNER, &stored(id).await).await.unwrap(),
            expected,
            "{id}"
        );
    }

    let ids = ["ask-1", "answer-1", "adapter", "live-3", "unknown"];
    let mut native = repo.native_message_ids(OWNER, CONVERSATION, &ids).await.unwrap();
    native.sort();
    assert_eq!(native, ["answer-1", "ask-1"]);
    let foreign = repo.native_fork_point("someone-else", &stored("answer-1").await).await;
    assert!(matches!(foreign, Err(DbError::NotFound(_))));

    // A replay replaced the row after the user had chosen it.
    let gone = stored("live-3").await;
    repo.delete_messages_by_conversation(OWNER, CONVERSATION).await.unwrap();
    assert_eq!(repo.native_fork_point(OWNER, &gone).await.unwrap(), None);
}
