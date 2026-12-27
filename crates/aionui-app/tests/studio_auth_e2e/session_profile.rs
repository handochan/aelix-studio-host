//! An assistant with an Aelix profile (handochan/aelix-studio#146, host #92):
//! every path that opens one of its conversations names the profile in the first
//! session/new, and a path that cannot does not open the conversation.

use super::*;
use aionui_channel::channel_settings::ChannelSettingsService;
use aionui_channel::message_service::ChannelMessageService;
use aionui_channel::types::PluginType;
use aionui_db::models::AssistantSessionRow;
use aionui_db::{
    IClientPreferenceRepository, SqliteAgentMetadataRepository, SqliteAssistantDefinitionRepository,
    SqliteAssistantOverlayRepository, SqliteClientPreferenceRepository,
};
use std::sync::Arc;

const USER: &str = "system_default_user";

fn quiet() -> Value {
    json!({ "name": "quiet", "scope": "user", "revision": format!("sha256:{}", "1d".repeat(32)) })
}

fn unenforceable() -> Value {
    json!({ "kind": "restrictions_unenforceable", "methods": ["agents/use"] })
}

/// What the agent received so far: each open and each prompt, in order, with the
/// value of `_meta["aelix/sessionProfile"]`.
fn requests(dir: &Path) -> Vec<(String, Value)> {
    std::fs::read_to_string(dir.join("relay-calls.requests"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn opened_under_quiet() -> (String, Value) {
    ("session/new".into(), json!({ "version": 1, "profile": quiet() }))
}

async fn send(host: &StudioHost, method: reqwest::Method, path: &str, body: Value, status: StatusCode) -> Value {
    let request = host
        .client
        .request(method, format!("{}{path}", host.url))
        .header(PRIVATE_HEADER, FIXTURE_TOKEN)
        .json(&body);
    read(request.send().await.unwrap(), status).await
}

async fn post(host: &StudioHost, path: &str, body: Value, status: StatusCode) -> Value {
    send(host, reqwest::Method::POST, path, body, status).await
}

async fn get(host: &StudioHost, path: &str) -> Value {
    let request = host
        .client
        .get(format!("{}{path}", host.url))
        .header(PRIVATE_HEADER, FIXTURE_TOKEN);
    read(request.send().await.unwrap(), StatusCode::OK).await
}

/// Whether Studio offers each Aelix assistant, `quiet` and the plain one, for use.
async fn availability(host: &StudioHost) -> Vec<Value> {
    let assistants = get(host, "/api/assistants").await["data"].clone();
    let aelix = assistants
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["agent_id"] == "builtin-aelix");
    aelix
        .map(|row| json!([row["id"], row["agent_status"], row["team_selectable"]]))
        .collect()
}

async fn ensure(host: &StudioHost, id: &str, status: StatusCode) -> Value {
    post(
        host,
        &format!("/api/conversations/{id}/runtime/ensure"),
        json!({}),
        status,
    )
    .await
}

/// A Host whose agent takes profiles if `offered`, with the assistant `quiet`.
async fn profile_host(dir: &Path, offered: bool) -> (StudioHost, aionui_db::Database) {
    if offered {
        std::fs::write(dir.join("relay-calls.session-profile"), "").unwrap();
    }
    // A Team starts an Aelix member only once its permission mode is confirmed.
    std::fs::write(dir.join("relay-calls.permission-option"), "").unwrap();
    let db = fixture(dir).await;
    sqlx::query(
        r#"UPDATE agent_metadata SET behavior_policy = '{"supports_team":true}' WHERE agent_id = 'builtin-aelix'"#,
    )
    .execute(db.pool())
    .await
    .unwrap();
    let host = start_relay_host(dir, db.clone()).await;
    let assistant = json!({ "id": "quiet", "name": "Quiet", "agent_id": "builtin-aelix", "aelix_profile": quiet() });
    let created = post(&host, "/api/assistants", assistant, StatusCode::CREATED).await;
    assert_eq!(created["data"]["aelix_profile"], quiet());
    (host, db)
}

async fn chat(host: &StudioHost, dir: &Path) -> String {
    let body = json!({
        "assistant": { "id": "quiet" },
        "extra": { "workspace": dir, "custom_workspace": true, "aelix_profile": null }
    });
    let created = post(host, "/api/conversations", body, StatusCode::CREATED).await;
    assert_eq!(created["data"]["extra"]["aelix_profile"], quiet());
    created["data"]["id"].as_str().unwrap().to_owned()
}

fn channel(host: &StudioHost, db: &aionui_db::Database) -> (ChannelMessageService, AssistantSessionRow) {
    let pool = || db.pool().clone();
    let settings = ChannelSettingsService::new(Arc::new(SqliteClientPreferenceRepository::new(pool())))
        .with_agent_metadata_repo(Arc::new(SqliteAgentMetadataRepository::new(pool())))
        .with_assistant_repos(
            Arc::new(SqliteAssistantDefinitionRepository::new(pool())),
            Arc::new(SqliteAssistantOverlayRepository::new(pool())),
        );
    let service = ChannelMessageService::new(
        Arc::new(host.conversations.clone()),
        host.tasks.clone(),
        Arc::new(settings),
    );
    let session = AssistantSessionRow {
        id: "channel-session".into(),
        user_id: "channel-user".into(),
        agent_type: "acp".into(),
        conversation_id: None,
        workspace: None,
        chat_id: Some("channel-chat".into()),
        created_at: 1,
        last_activity: 1,
    };
    (service, session)
}

async fn bind_channel(db: &aionui_db::Database) {
    SqliteClientPreferenceRepository::new(db.pool().clone())
        .upsert_batch(
            USER,
            &[("assistant.weixin.agent", r#"{"assistant_id":"quiet","name":"Quiet"}"#)],
        )
        .await
        .unwrap();
}

fn schedule() -> Value {
    json!({
        "name": "Nightly review", "message": "Review the folder", "conversation_id": "", "created_by": "user",
        "execution_mode": "new_conversation",
        "schedule": { "kind": "every", "every_ms": 86_400_000, "description": "daily" },
        "agent_config": { "name": "Quiet", "assistant_id": "quiet" }
    })
}

#[tokio::test]
async fn every_path_opens_its_first_session_under_the_assistants_profile() {
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    let (host, db) = profile_host(dir, true).await;
    // Each step waits for the opens it caused. No other session may appear.
    let mut expected = Vec::new();
    let opens = || -> Vec<_> {
        requests(dir)
            .into_iter()
            .filter(|(method, _)| method != "session/prompt")
            .collect()
    };
    let runtime_call = |path: &str, conversation: &str, scope, body: Value| {
        let token = host
            .runtime_tokens
            .issue(USER, conversation, TEAM_RUNTIME_TOKEN_SESSION_GENERATION, [scope])
            .token;
        host.client
            .post(format!("{}{path}", host.url))
            .header("x-aionui-runtime-token", token)
            .header("x-aionui-user-id", USER)
            .header("x-aionui-conversation-id", conversation)
            .json(&body)
    };

    // A chat.
    let chat = chat(&host, dir).await;
    ensure(&host, &chat, StatusCode::OK).await;
    expected.push(opened_under_quiet());
    assert_eq!(opens(), expected);

    // The conversation helper, called from that chat.
    let call = runtime_call(
        "/api/runtime/conversations/create",
        &chat,
        RuntimeTokenScope::ConversationHelper,
        json!({ "name": "Follow-up" }),
    );
    let helped = read(call.send().await.unwrap(), StatusCode::OK).await;
    ensure(&host, helped["data"]["id"].as_str().unwrap(), StatusCode::OK).await;
    expected.push(opened_under_quiet());
    assert_eq!(opens(), expected);

    // A Team, and a member that its leader adds.
    let team_launches = dir.join("relay-calls.team-launches");
    std::fs::write(&team_launches, "").unwrap();
    let member =
        |name: &str, role: &str| json!({ "name": name, "role": role, "model": "default", "assistant_id": "quiet" });
    let body = json!({ "name": "Reviewers", "workspace": dir, "agents": [member("Lead", "lead"), member("Second", "teammate")] });
    let team = post(&host, "/api/teams", body, StatusCode::CREATED).await["data"].clone();
    let root = format!("/api/teams/{}", team["id"].as_str().unwrap());
    for member in team["assistants"].as_array().unwrap() {
        let slot = member["slot_id"].as_str().unwrap();
        let attached = host
            .client
            .post(format!("{}{root}/agents/{slot}/attach", host.url))
            .header(PRIVATE_HEADER, FIXTURE_TOKEN)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert!(attached.status().is_success(), "{}", attached.text().await.unwrap());
        expected.push(opened_under_quiet());
        wait_until(|| opens().len() >= expected.len()).await;
    }
    assert_eq!(opens(), expected);
    let leader = team["assistants"][0]["conversation_id"].as_str().unwrap();
    let call = runtime_call(
        "/api/runtime/team-tools/call",
        leader,
        RuntimeTokenScope::TeamCall,
        json!({ "tool": "team_spawn_agent", "arguments": { "name": "Third", "assistant_id": "quiet" } }),
    );
    read(call.send().await.unwrap(), StatusCode::OK).await;
    expected.push(opened_under_quiet());
    wait_until(|| opens().len() >= expected.len()).await;
    assert_eq!(opens(), expected);
    std::fs::remove_file(team_launches).unwrap();
    let roster = get(&host, &root).await["data"]["assistants"].clone();
    let spawned = roster
        .as_array()
        .unwrap()
        .iter()
        .find(|member| member["name"] == "Third")
        .unwrap();
    // The leader names no model, so the profile's own one stays.
    let stored: String = sqlx::query_scalar("SELECT extra FROM conversations WHERE id = ?")
        .bind(spawned["conversation_id"].as_str().unwrap())
        .fetch_one(db.pool())
        .await
        .unwrap();
    let stored: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(stored["current_model_id"], "", "{stored}");

    // A schedule. The Host also sends its first turn.
    let job = post(&host, "/api/cron/jobs", schedule(), StatusCode::CREATED).await;
    let run = format!("/api/cron/jobs/{}/run", job["data"]["id"].as_str().unwrap());
    post(&host, &run, json!({}), StatusCode::OK).await;
    expected.push(opened_under_quiet());
    wait_until(|| opens().len() >= expected.len() && requests(dir).last().unwrap().0 == "session/prompt").await;
    assert_eq!(opens(), expected);

    // A channel message.
    bind_channel(&db).await;
    let (service, session) = channel(&host, &db);
    let sent = service
        .send_to_agent(USER, &session, "Review the folder", PluginType::Weixin)
        .await;
    expected.push(opened_under_quiet());
    assert_eq!(opens(), expected);
    let channel_conversation = sent.unwrap().conversation_id;

    // A replacement for a session that the agent lost.
    host.tasks.kill_and_wait(&chat, None).await;
    let lost = r#"{"jsonrpc":"2.0","id":"fixture-rpc-id","error":{"code":-32002,"message":"Session not found"}}"#;
    std::fs::write(dir.join("relay-calls.load-refusal"), lost).unwrap();
    ensure(&host, &chat, StatusCode::OK).await;
    expected.extend([("session/load".into(), Value::Null), opened_under_quiet()]);
    assert_eq!(opens(), expected);

    for id in [chat.as_str(), channel_conversation.as_str()] {
        host.tasks.kill_and_wait(id, None).await;
    }
}

#[tokio::test]
async fn an_agent_that_takes_no_profile_opens_nothing_on_any_path() {
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    let (host, db) = profile_host(dir, false).await;
    let available = availability(&host).await;
    assert_eq!(available.len(), 2, "{available:?}");
    assert!(available.iter().all(|row| row[1] != "offline"), "{available:?}");

    let chat = chat(&host, dir).await;
    for _ in 0..2 {
        let refused = ensure(&host, &chat, StatusCode::BAD_GATEWAY).await;
        assert_eq!(refused["details"]["code"], "USER_AGENT_OPERATION_REFUSED");
        assert_eq!(refused["details"]["retryable"], false);
        assert_eq!(refused["details"]["data"], unenforceable());
    }

    let job = post(&host, "/api/cron/jobs", schedule(), StatusCode::CREATED).await;
    let job = format!("/api/cron/jobs/{}", job["data"]["id"].as_str().unwrap());
    post(&host, &format!("{job}/run"), json!({}), StatusCode::OK).await;
    let mut status = Value::Null;
    for _ in 0..1500 {
        status = get(&host, &job).await["data"]["state"]["last_status"].clone();
        if !status.is_null() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(status, "error");

    bind_channel(&db).await;
    let (service, session) = channel(&host, &db);
    let sent = service
        .send_to_agent(USER, &session, "Review the folder", PluginType::Weixin)
        .await;
    assert!(sent.is_err());

    // The agent saw no session and no prompt, with or without the profile. It
    // still works for other assistants, so no refusal may mark it offline.
    assert_eq!(requests(dir), []);
    assert_eq!(availability(&host).await, available);
}

#[tokio::test]
async fn a_changed_or_missing_profile_is_reported_and_never_replaced_by_plain_aelix() {
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    let (host, _db) = profile_host(dir, true).await;
    let chat = chat(&host, dir).await;
    let mut expected = Vec::new();
    for data in [
        json!({ "kind": "profile_reselection_required", "reason": "unanswered",
                "recovery": { "action": "restore-original-and-reopen", "original": quiet() } }),
        json!({ "kind": "profile_unavailable", "profile": "quiet" }),
    ] {
        let refusal = json!({ "jsonrpc": "2.0", "id": "fixture-rpc-id",
                              "error": { "code": -32004, "message": "refused", "data": data } });
        std::fs::write(dir.join("relay-calls.new-refusal"), refusal.to_string()).unwrap();
        for _ in 0..2 {
            let refused = ensure(&host, &chat, StatusCode::BAD_GATEWAY).await;
            assert_eq!(refused["details"]["data"], data);
            expected.push(opened_under_quiet());
            assert_eq!(requests(dir), expected);
        }
    }
    // Once the profile is back, the same conversation opens under it.
    std::fs::remove_file(dir.join("relay-calls.new-refusal")).unwrap();
    ensure(&host, &chat, StatusCode::OK).await;
    expected.push(opened_under_quiet());
    assert_eq!(requests(dir), expected);
    host.tasks.kill_and_wait(&chat, None).await;
}

#[tokio::test]
async fn a_client_cannot_shed_the_profile_before_the_first_open() {
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    let (host, _db) = profile_host(dir, true).await;
    let id = chat(&host, dir).await;
    let path = format!("/api/conversations/{id}");
    let patch = async |extra: Value| {
        let body = json!({ "extra": extra });
        send(&host, reqwest::Method::PATCH, &path, body, StatusCode::OK).await["data"]["extra"]["aelix_profile"].clone()
    };
    assert_eq!(patch(json!({ "aelix_profile": null })).await, quiet());

    // Another agent would never hear of the profile.
    for (agent_id, backend) in [("2d23ff1c", "claude"), ("8e1acf31", "codex")] {
        assert_eq!(
            patch(json!({ "agent_id": agent_id, "backend": backend })).await,
            quiet()
        );
        let refused = ensure(&host, &id, StatusCode::BAD_GATEWAY).await;
        assert_eq!(refused["details"]["data"], unenforceable());
    }
    assert_eq!(requests(dir), []);

    patch(json!({ "agent_id": "builtin-aelix", "backend": "aelix" })).await;
    ensure(&host, &id, StatusCode::OK).await;
    assert_eq!(requests(dir), [opened_under_quiet()]);
    host.tasks.kill_and_wait(&id, None).await;
}
