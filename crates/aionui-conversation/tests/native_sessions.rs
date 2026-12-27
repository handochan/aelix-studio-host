//! Conversations bound to sessions that an agent created outside Studio.

use std::sync::{Arc, Mutex};

use aionui_ai_agent::types::BuildTaskOptions;
use aionui_ai_agent::{
    AgentError, AgentInstance, IWorkerTaskManager, NativeSession, NativeSessionCatalog, NativeSessionList,
};
use aionui_api_types::{ListConversationsQuery, WebSocketMessage};
use aionui_common::{AgentKillReason, TimestampMs};
use aionui_conversation::skill_resolver::SkillResolver;
use aionui_conversation::{ConversationError, ConversationService};
use aionui_db::{
    IAcpSessionRepository, IAssistantDefinitionRepository, IAssistantPreferenceRepository, SqliteAcpSessionRepository,
    SqliteAgentMetadataRepository, SqliteAssistantDefinitionRepository, SqliteAssistantOverlayRepository,
    SqliteAssistantPreferenceRepository, SqliteConversationRepository, UpsertAssistantDefinitionParams,
    UpsertAssistantPreferenceParams, init_database_memory,
};
use aionui_realtime::EventBroadcaster;

const USER_ID: &str = "system_default_user";

struct Silent;

impl EventBroadcaster for Silent {
    fn broadcast(&self, _: WebSocketMessage<serde_json::Value>) {}
}

#[async_trait::async_trait]
impl IWorkerTaskManager for Silent {
    fn get_task(&self, _: &str) -> Option<AgentInstance> {
        None
    }
    async fn get_or_build_task(&self, _: &str, _: BuildTaskOptions) -> Result<AgentInstance, AgentError> {
        Err(AgentError::internal("not used"))
    }
    fn kill(&self, _: &str, _: Option<AgentKillReason>) -> Result<(), AgentError> {
        Ok(())
    }
    fn kill_and_wait(
        &self,
        _: &str,
        _: Option<AgentKillReason>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(std::future::ready(()))
    }
    async fn clear(&self) {}
    fn active_count(&self) -> usize {
        0
    }
    fn collect_idle(&self, _: TimestampMs) -> Vec<String> {
        vec![]
    }
}

#[async_trait::async_trait]
impl SkillResolver for Silent {
    async fn auto_inject_names(&self) -> Vec<String> {
        Vec::new()
    }
    async fn resolve_skills(&self, _: &[String]) -> Vec<aionui_extension::ResolvedAgentSkill> {
        Vec::new()
    }
}

struct Catalog(Mutex<Option<Vec<NativeSession>>>);

#[async_trait::async_trait]
impl NativeSessionCatalog for Catalog {
    fn agent_id(&self) -> &str {
        "builtin-aelix"
    }
    async fn list(&self, user_id: &str) -> Result<Option<NativeSessionList>, AgentError> {
        let sessions = self.0.lock().unwrap().clone();
        Ok(sessions
            .filter(|_| user_id == USER_ID)
            .map(|sessions| NativeSessionList {
                partial: sessions.len() == 1,
                sessions: sessions.into(),
            }))
    }
}

fn generated_assistant(agent_id: &str) -> UpsertAssistantDefinitionParams<'_> {
    UpsertAssistantDefinitionParams {
        id: "aelix-definition",
        assistant_id: "bare:builtin-aelix",
        source: "generated",
        owner_type: "user",
        source_ref: Some(agent_id),
        name: "Aelix",
        name_i18n: "{}",
        description: None,
        description_i18n: "{}",
        avatar_type: "none",
        avatar_value: None,
        agent_id,
        rule_resource_type: "user_file",
        rule_resource_ref: Some("bare:builtin-aelix"),
        recommended_prompts: "[]",
        recommended_prompts_i18n: "{}",
        default_model_mode: "auto",
        default_model_value: None,
        default_permission_mode: "auto",
        default_permission_value: None,
        default_thought_level_mode: "auto",
        default_thought_level_value: None,
        default_skills_mode: "auto",
        default_skill_ids: "[]",
        custom_skill_names: "[]",
        default_disabled_builtin_skill_ids: "[]",
        default_mcps_mode: "auto",
        default_mcp_ids: "[]",
    }
}

#[tokio::test]
async fn a_listed_session_gets_exactly_one_conversation() {
    let db = init_database_memory().await.unwrap();
    let acp_sessions = Arc::new(SqliteAcpSessionRepository::new(db.pool().clone()));
    let service = ConversationService::new(
        std::env::temp_dir(),
        Arc::new(Silent),
        Arc::new(Silent),
        Arc::new(Silent),
        Arc::new(SqliteConversationRepository::new(db.pool().clone())),
        Arc::new(SqliteAgentMetadataRepository::new(db.pool().clone())),
        acp_sessions.clone(),
    );
    // The assistant that Studio starts for this agent.
    let definitions = Arc::new(SqliteAssistantDefinitionRepository::new(db.pool().clone()));
    definitions
        .upsert_for_user(USER_ID, &generated_assistant("builtin-aelix"))
        .await
        .unwrap();
    let preferences = Arc::new(SqliteAssistantPreferenceRepository::new(db.pool().clone()));
    let preference = UpsertAssistantPreferenceParams {
        assistant_definition_id: "aelix-definition",
        last_model_id: None,
        last_permission_value: Some("ask"),
        last_thought_level_value: None,
        last_skill_ids: "[]",
        last_disabled_builtin_skill_ids: "[]",
        last_mcp_ids: "[]",
    };
    preferences.upsert_for_user(USER_ID, &preference).await.unwrap();
    service.with_assistant_definition_repo(definitions);
    service.with_assistant_state_repo(Arc::new(SqliteAssistantOverlayRepository::new(db.pool().clone())));
    service.with_assistant_preference_repo(preferences);
    let without_catalog = service.list_native_sessions(USER_ID).await.unwrap();
    assert!(!without_catalog.supported);

    let workspace = tempfile::Builder::new().prefix("한글 폴더 ").tempdir().unwrap();
    let session = |id: &str, title: &str, updated_at: &str| NativeSession {
        id: id.into(),
        title: title.into(),
        workspace: workspace.path().to_string_lossy().into_owned(),
        updated_at: updated_at.into(),
    };
    let catalog = Arc::new(Catalog(Mutex::new(Some(vec![
        session("native-1", "터미널 질문", "2026-12-20T00:00:00+00:00"),
        session("native-2", "", "not a time"),
    ]))));
    service.with_native_session_catalog(catalog.clone());

    let listed = service.list_native_sessions(USER_ID).await.unwrap();
    assert!(listed.supported && !listed.partial);
    let rows: Vec<_> = listed
        .sessions
        .iter()
        .map(|row| (row.session_id.as_str(), row.title.as_str(), row.updated_at))
        .collect();
    assert_eq!(
        rows,
        [("native-1", "터미널 질문", 1_797_724_800_000), ("native-2", "", 0)]
    );

    let missing = service.open_native_session(USER_ID, "native-3").await.unwrap_err();
    assert!(
        matches!(missing, ConversationError::NotFoundReason { reason } if reason.starts_with("NATIVE_SESSION_NOT_FOUND"))
    );

    // Two windows open the same session at once.
    let (first, second) = tokio::join!(
        service.open_native_session(USER_ID, "native-1"),
        service.open_native_session(USER_ID, "native-1"),
    );
    let (opened, same) = (first.unwrap(), second.unwrap());
    assert_eq!(opened.id, same.id);
    assert_eq!(
        (opened.name.as_str(), opened.modified_at),
        ("터미널 질문", 1_797_724_800_000)
    );
    let bound = acp_sessions.get_for_user(USER_ID, &opened.id).await.unwrap().unwrap();
    assert_eq!(
        (bound.session_id.as_deref(), bound.agent_id.as_str()),
        (Some("native-1"), "builtin-aelix")
    );
    let page = service.list(USER_ID, ListConversationsQuery::default()).await.unwrap();
    assert_eq!(page.total, 1);

    // It is an ordinary conversation of that assistant. The agent's own model
    // wins when the session loads.
    assert_eq!(
        opened.assistant.as_ref().map(|assistant| assistant.id.as_str()),
        Some("bare:builtin-aelix")
    );
    assert_eq!(opened.extra["current_mode_id"], "ask");

    // It is listed again only once Studio no longer has a conversation for it.
    let ids = async || {
        let listed = service.list_native_sessions(USER_ID).await.unwrap();
        listed
            .sessions
            .into_iter()
            .map(|row| row.session_id)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids().await, ["native-2"]);
    service.delete(USER_ID, &opened.id).await.unwrap();
    assert_eq!(ids().await, ["native-1", "native-2"]);

    catalog.0.lock().unwrap().as_mut().unwrap().truncate(1);
    assert!(service.list_native_sessions(USER_ID).await.unwrap().partial);

    let foreign = service.list_native_sessions("another-user").await.unwrap();
    assert!(!foreign.supported && foreign.sessions.is_empty());
    *catalog.0.lock().unwrap() = None;
    assert!(!service.list_native_sessions(USER_ID).await.unwrap().supported);
}
