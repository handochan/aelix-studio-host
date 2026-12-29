//! An assistant with an Aelix profile (handochan/aelix-studio#146). The profile
//! reaches `conversation.extra` from the assistant only, and no request gets a
//! conversation of such an assistant without it.

use super::*;
use crate::ConversationCreateError;
use aionui_api_types::{AelixProfileRef, BUILTIN_AELIX_AGENT_ID, ConversationCreateRequest};
use aionui_db::SqliteAgentMetadataRepository;

const USER: &str = "user_1";
const CODEX: &str = "8e1acf31";

fn profile(fill: &str) -> serde_json::Value {
    json!({ "name": "quiet", "scope": "user", "revision": format!("sha256:{}", fill.repeat(32)) })
}

struct Fixture {
    svc: ConversationService,
    repo: Arc<MockRepo>,
    definitions: SqliteAssistantDefinitionRepository,
    preferences: Arc<dyn IAssistantPreferenceRepository>,
    tasks: Arc<dyn IWorkerTaskManager>,
}

/// `quiet` has a profile, `plain` has none. Both run on builtin Aelix, from the
/// catalog that the migrations seed, and both leave every default on `auto`.
async fn fixture() -> Fixture {
    let db = init_database_memory().await.unwrap();
    seed_test_user(db.pool(), USER).await;
    let repo = Arc::new(MockRepo::new());
    let tasks: Arc<dyn IWorkerTaskManager> = Arc::new(MockTaskManager::new());
    let svc = ConversationService::new(
        std::env::temp_dir(),
        Arc::new(MockBroadcaster::new()),
        Arc::new(FixedSkillResolver { names: vec![] }),
        Arc::clone(&tasks),
        repo.clone(),
        Arc::new(SqliteAgentMetadataRepository::new(db.pool().clone())),
        Arc::new(StubAcpSessionRepo::default()),
    );
    let preferences: Arc<dyn IAssistantPreferenceRepository> =
        Arc::new(SqliteAssistantPreferenceRepository::new(db.pool().clone()));
    svc.with_assistant_definition_repo(Arc::new(SqliteAssistantDefinitionRepository::new(db.pool().clone())));
    svc.with_assistant_state_repo(Arc::new(SqliteAssistantOverlayRepository::new(db.pool().clone())));
    svc.with_assistant_preference_repo(preferences.clone());
    let fx = Fixture {
        svc,
        repo,
        definitions: SqliteAssistantDefinitionRepository::new(db.pool().clone()),
        preferences,
        tasks,
    };
    fx.define("quiet", BUILTIN_AELIX_AGENT_ID, None, Some(profile("1d")))
        .await;
    fx.define("plain", BUILTIN_AELIX_AGENT_ID, None, None).await;
    fx
}

impl Fixture {
    async fn define(&self, id: &str, agent_id: &str, model: Option<&str>, profile: Option<serde_json::Value>) {
        let mode = if model.is_some() { "fixed" } else { "auto" };
        self.definitions
            .upsert_for_user_with_aelix_profile(
                USER,
                &UpsertAssistantDefinitionParams {
                    id: &format!("def-{id}"),
                    assistant_id: id,
                    source: "user",
                    owner_type: "user",
                    source_ref: Some(id),
                    name: id,
                    name_i18n: "{}",
                    description: None,
                    description_i18n: "{}",
                    avatar_type: "none",
                    avatar_value: None,
                    agent_id,
                    rule_resource_type: "none",
                    rule_resource_ref: None,
                    recommended_prompts: "[]",
                    recommended_prompts_i18n: "{}",
                    default_model_mode: mode,
                    default_model_value: model,
                    default_permission_mode: "auto",
                    default_permission_value: None,
                    default_thought_level_mode: mode,
                    default_thought_level_value: model.map(|_| "medium"),
                    default_skills_mode: "auto",
                    default_skill_ids: "[]",
                    custom_skill_names: "[]",
                    default_disabled_builtin_skill_ids: "[]",
                    default_mcps_mode: "auto",
                    default_mcp_ids: "[]",
                },
                profile.map(|profile| profile.to_string()).as_deref(),
            )
            .await
            .unwrap();
    }

    async fn remove(&self, id: &str) {
        let definition = format!("def-{id}");
        assert!(
            self.definitions
                .soft_delete_for_user(USER, &definition, 1)
                .await
                .unwrap()
        );
    }

    async fn create(&self, body: serde_json::Value) -> Result<ConversationResponse, ConversationError> {
        let mut body = body;
        body["extra"]["workspace"] = json!(ensure_test_workspace_path());
        let request = serde_json::from_value(body).unwrap();
        self.svc
            .create_started_by(USER, request, crate::chat_starter::ChatStarter::Person)
            .await
    }

    async fn stored_extra(&self, id: &str) -> serde_json::Value {
        let row = self.repo.get(USER, id).await.unwrap().unwrap();
        serde_json::from_str(&row.extra).unwrap()
    }

    fn conversations(&self) -> usize {
        self.repo.rows.lock().unwrap().len()
    }
}

#[tokio::test]
async fn create_takes_the_profile_from_the_assistant_and_never_from_the_client() {
    let fx = fixture().await;
    for (body, expected) in [
        (json!({ "assistant": { "id": "quiet" } }), Some(profile("1d"))),
        (json!({ "assistant": { "id": "plain" } }), None),
        (json!({ "type": "acp", "extra": { "backend": "aelix" } }), None),
    ] {
        for sent in [json!(null), profile("ff"), json!("quiet")] {
            let mut body = body.clone();
            body["extra"]["aelix_profile"] = sent;
            let created = fx.create(body).await.unwrap();
            assert_eq!(created.extra.get("aelix_profile"), expected.as_ref());
            let stored = fx.stored_extra(&created.id).await;
            assert_eq!(stored.get("aelix_profile"), expected.as_ref());
        }
    }
    // The first session/new reads it back through the build options.
    let created = fx.create(json!({ "assistant": { "id": "quiet" } })).await.unwrap();
    let options: aionui_api_types::AcpBuildExtra = serde_json::from_value(fx.stored_extra(&created.id).await).unwrap();
    let expected: AelixProfileRef = serde_json::from_value(profile("1d")).unwrap();
    assert_eq!(options.aelix_profile, Some(expected));
}

#[tokio::test]
async fn no_update_can_clear_or_replace_the_profile() {
    let fx = fixture().await;
    let quiet = fx.create(json!({ "assistant": { "id": "quiet" } })).await.unwrap();
    let plain = fx.create(json!({ "assistant": { "id": "plain" } })).await.unwrap();
    for (id, expected) in [(&quiet.id, Some(profile("1d"))), (&plain.id, None)] {
        for sent in [json!(null), profile("ff")] {
            let patch = json!({ "aelix_profile": sent, "note": "kept" });
            let request = serde_json::from_value(json!({ "extra": patch })).unwrap();
            fx.svc.update(USER, id, request, &fx.tasks).await.unwrap();
            fx.svc.update_extra(USER, id, patch).await.unwrap();
            let stored = fx.stored_extra(id).await;
            assert_eq!(stored.get("aelix_profile"), expected.as_ref());
            assert_eq!(stored["note"], "kept");
        }
    }
}

#[tokio::test]
async fn auto_leaves_the_model_and_reasoning_level_to_the_profile() {
    let fx = fixture().await;
    fx.define(
        "fixed",
        BUILTIN_AELIX_AGENT_ID,
        Some("fixed-model"),
        Some(profile("1d")),
    )
    .await;
    for id in ["quiet", "plain", "fixed"] {
        fx.preferences
            .upsert_for_user(
                USER,
                &UpsertAssistantPreferenceParams {
                    assistant_definition_id: &format!("def-{id}"),
                    last_model_id: Some("last-model"),
                    last_permission_value: Some("default"),
                    last_thought_level_value: Some("high"),
                    last_skill_ids: "[]",
                    last_disabled_builtin_skill_ids: "[]",
                    last_mcp_ids: "[]",
                },
            )
            .await
            .unwrap();
    }
    let picked = json!({ "model": "picked-model", "thought_level": "low" });
    for (id, overrides, model, thought_level) in [
        ("plain", json!({}), Some("last-model"), Some("high")),
        ("quiet", json!({}), None, None),
        ("quiet", picked, Some("picked-model"), Some("low")),
        ("fixed", json!({}), Some("fixed-model"), Some("medium")),
    ] {
        let assistant = json!({ "id": id, "conversation_overrides": overrides });
        let created = fx.create(json!({ "assistant": assistant })).await.unwrap();
        let sent = |key: &str| created.extra.get(key).and_then(serde_json::Value::as_str);
        assert_eq!(
            (sent("current_model_id"), sent("thought_level")),
            (model, thought_level),
            "{id}"
        );
        // Ask or Yolo belongs to the session, not to the profile.
        assert_eq!(sent("current_mode_id"), Some("default"), "{id}");
    }
}

#[tokio::test]
async fn a_deleted_assistant_with_a_profile_opens_no_plain_conversation() {
    let fx = fixture().await;
    fx.remove("quiet").await;
    fx.remove("plain").await;
    let typed = |id: &str| json!({ "type": "acp", "assistant": { "id": id }, "extra": { "backend": "aelix" } });
    let legacy = json!({ "type": "acp", "extra": { "backend": "aelix", "preset_assistant_id": "quiet" } });
    for body in [typed("quiet"), legacy, json!({ "assistant": { "id": "quiet" } })] {
        let refused = fx.create(body).await;
        assert!(
            matches!(refused, Err(ConversationError::BadRequest { .. })),
            "{refused:?}"
        );
    }
    assert_eq!(fx.conversations(), 0);
    // Other assistants keep the fallback to the explicit type.
    fx.create(typed("plain")).await.unwrap();
}

#[tokio::test]
async fn a_profile_on_another_agent_opens_no_conversation() {
    let fx = fixture().await;
    fx.define("quiet", CODEX, None, Some(profile("1d"))).await;
    let refused = fx.create(json!({ "assistant": { "id": "quiet" } })).await;
    assert!(
        matches!(refused, Err(ConversationError::BadRequest { .. })),
        "{refused:?}"
    );
    assert_eq!(fx.conversations(), 0);
}

#[tokio::test]
async fn the_helper_mirrors_a_caller_with_its_profile_or_refuses() {
    let fx = fixture().await;
    let caller = fx.create(json!({ "assistant": { "id": "quiet" } })).await.unwrap();
    let request = ConversationCreateRequest {
        name: "follow-up".into(),
        workspace: None,
        assistant_id: None,
    };
    let created = fx
        .svc
        .create_for_conversation_helper(USER, &caller.id, &request)
        .await
        .unwrap();
    assert_eq!(fx.stored_extra(&created.id).await["aelix_profile"], profile("1d"));

    // Without the assistant only the caller's agent would be left to copy.
    fx.remove("quiet").await;
    let before = fx.conversations();
    let refused = fx.svc.create_for_conversation_helper(USER, &caller.id, &request).await;
    assert!(
        matches!(&refused, Err(ConversationCreateError::AssistantNotFound { id }) if id == "quiet"),
        "{refused:?}"
    );
    assert_eq!(fx.conversations(), before);
}
