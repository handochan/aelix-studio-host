//! Which chats begin with the permission mode that an assistant remembers, and
//! which of them change it.

use super::*;
use crate::chat_starter::ChatStarter;
use aionui_api_types::ConversationCreateRequest;

const USER: &str = "user_1";

struct Fixture {
    svc: ConversationService,
    preferences: Arc<dyn IAssistantPreferenceRepository>,
    tasks: Arc<MockTaskManager>,
}

/// `one` and `other` remember a mode, `fixed` always has full auto.
async fn fixture() -> Fixture {
    let tasks = Arc::new(MockTaskManager::new());
    let (svc, _, _, definitions, _, preferences) =
        make_service_with_mock_task_manager_and_assistant_support(tasks.clone()).await;
    for (id, mode, value) in [
        ("one", "auto", None),
        ("other", "auto", None),
        ("fixed", "fixed", Some("yolo")),
    ] {
        definitions
            .upsert(&UpsertAssistantDefinitionParams {
                id: &format!("def-{id}"),
                assistant_id: id,
                source: "builtin",
                owner_type: "system",
                source_ref: Some(id),
                name: id,
                name_i18n: "{}",
                description: None,
                description_i18n: "{}",
                avatar_type: "none",
                avatar_value: None,
                agent_id: "claude",
                rule_resource_type: "none",
                rule_resource_ref: None,
                recommended_prompts: "[]",
                recommended_prompts_i18n: "{}",
                default_model_mode: "auto",
                default_model_value: None,
                default_permission_mode: mode,
                default_permission_value: value,
                default_thought_level_mode: "auto",
                default_thought_level_value: None,
                default_skills_mode: "auto",
                default_skill_ids: "[]",
                custom_skill_names: "[]",
                default_disabled_builtin_skill_ids: "[]",
                default_mcps_mode: "auto",
                default_mcp_ids: "[]",
            })
            .await
            .unwrap();
        preferences
            .upsert_for_user(
                USER,
                &UpsertAssistantPreferenceParams {
                    assistant_definition_id: &format!("def-{id}"),
                    last_model_id: Some("last-model"),
                    last_permission_value: Some("plan"),
                    last_thought_level_value: None,
                    last_skill_ids: "[]",
                    last_disabled_builtin_skill_ids: "[]",
                    last_mcp_ids: "[]",
                },
            )
            .await
            .unwrap();
    }
    Fixture {
        svc,
        preferences,
        tasks,
    }
}

impl Fixture {
    async fn chat(&self, assistant: &str, starter: ChatStarter, more: serde_json::Value) -> ConversationResponse {
        let mut body = json!({ "assistant": { "id": assistant }, "extra": {} });
        for (key, value) in more.as_object().unwrap() {
            body[key] = value.clone();
        }
        body["extra"]["workspace"] = json!(ensure_test_workspace_path());
        let request = serde_json::from_value(body).unwrap();
        let created = match starter {
            // What tasks, channels and teams call.
            ChatStarter::Other => self.svc.create(USER, request).await,
            _ => self.svc.create_started_by(USER, request, starter).await,
        };
        created.unwrap()
    }

    /// The agent of a chat runs and is in this mode. Empty: it has told none.
    fn run_agent(&self, chat: &str, mode: &str) {
        let agent = MockAgent::new(chat);
        *agent.mode.lock().unwrap() = mode.to_owned();
        self.tasks.insert_agent(chat, AgentInstance::Mock(Arc::new(agent)));
    }

    /// The agent of `caller` starts a chat. Returns the mode of the new one.
    async fn mode_of_chat_made_by(&self, caller: &str, assistant: Option<&str>) -> Option<String> {
        let request = ConversationCreateRequest {
            name: "made by an agent".into(),
            workspace: None,
            assistant_id: assistant.map(str::to_owned),
        };
        let created = self.svc.create_for_conversation_helper(USER, caller, &request).await;
        mode_of(&self.svc.get(USER, &created.unwrap().id).await.unwrap())
    }

    async fn remembered(&self, assistant: &str) -> (Option<String>, Option<String>) {
        let definition = format!("def-{assistant}");
        let row = self.preferences.get_for_user(USER, &definition).await.unwrap().unwrap();
        (row.last_permission_value, row.last_model_id)
    }
}

fn mode_of(chat: &ConversationResponse) -> Option<String> {
    let text = |key: &str| {
        chat.extra
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    assert!(text("current_mode_id").is_none() || text("current_mode_id") == text("session_mode"));
    text("session_mode")
}

fn known(mode: &str, model: &str) -> (Option<String>, Option<String>) {
    (Some(mode.into()), Some(model.into()))
}

#[tokio::test]
async fn only_a_chat_of_a_person_begins_with_the_remembered_mode() {
    let fx = fixture().await;
    let person = fx.chat("one", ChatStarter::Person, json!({})).await;
    assert_eq!(mode_of(&person).as_deref(), Some("plan"));

    let team = json!({ "extra": { "teamId": "team-1", "session_mode": "yolo" } });
    let model = json!({ "assistant": { "id": "one", "conversation_overrides": { "model": "new-model" } } });
    for (name, more, mode, model) in [
        (
            "task",
            json!({ "extra": { "cron_job_id": "job-1" } }),
            None,
            "last-model",
        ),
        ("channel", json!({ "source": "telegram" }), None, "last-model"),
        (
            "team without a mode",
            json!({ "extra": { "teamId": "team-1" } }),
            None,
            "last-model",
        ),
        ("team with its own mode", team, Some("yolo"), "last-model"),
        ("everything else is remembered", model, None, "new-model"),
    ] {
        let chat = fx.chat("one", ChatStarter::Other, more).await;
        assert_eq!(mode_of(&chat).as_deref(), mode, "{name}");
        assert_eq!(chat.extra["current_model_id"], model, "{name}");
        assert_eq!(fx.remembered("one").await, known("plan", model), "{name}");
    }
}

#[tokio::test]
async fn a_fixed_mode_counts_in_every_chat() {
    let fx = fixture().await;
    for starter in [ChatStarter::Person, ChatStarter::Other] {
        let chat = fx.chat("fixed", starter, json!({})).await;
        assert_eq!(mode_of(&chat).as_deref(), Some("yolo"));
        assert_eq!(fx.remembered("fixed").await, known("plan", "last-model"));
    }
}

#[tokio::test]
async fn only_a_change_in_a_chat_of_a_person_is_remembered() {
    let fx = fixture().await;
    let team = json!({ "extra": { "teamId": "team-1" } });
    for (name, starter, more, remembered) in [
        ("task", ChatStarter::Other, json!({}), "plan"),
        ("team", ChatStarter::Other, team.clone(), "plan"),
        ("team of an older version", ChatStarter::Person, team, "plan"),
        (
            "channel of an older version",
            ChatStarter::Person,
            json!({ "source": "lark" }),
            "plan",
        ),
        ("person", ChatStarter::Person, json!({}), "acceptEdits"),
    ] {
        let chat = fx.chat("one", starter, more).await;
        fx.run_agent(&chat.id, "default");
        let request = SetConfigOptionRequest {
            value: "acceptEdits".into(),
        };
        let changed = fx.svc.set_config_option(USER, &chat.id, "mode", request).await.unwrap();
        assert_eq!(changed.confirmation, ConfigOptionConfirmation::Observed);
        assert_eq!(fx.remembered("one").await, known(remembered, "last-model"), "{name}");
    }
}

#[tokio::test]
async fn a_chat_made_by_an_agent_takes_the_mode_of_its_chat() {
    let fx = fixture().await;
    let caller = fx.chat("one", ChatStarter::Person, json!({})).await.id;
    for (current, same_fixed) in [("default", None), ("yolo", Some("yolo"))] {
        fx.run_agent(&caller, current);
        for same in [None, Some("one")] {
            assert_eq!(fx.mode_of_chat_made_by(&caller, same).await.as_deref(), Some(current));
        }
        assert_eq!(fx.mode_of_chat_made_by(&caller, Some("other")).await, None);
        let fixed = fx.mode_of_chat_made_by(&caller, Some("fixed")).await;
        assert_eq!(fixed.as_deref(), same_fixed);
    }
    for assistant in ["one", "other", "fixed"] {
        assert_eq!(fx.remembered(assistant).await, known("plan", "last-model"));
    }
}

/// A chat with a fixed mode was switched to asking. Its agent gets no more.
#[tokio::test]
async fn a_chat_made_by_an_agent_gets_full_auto_only_if_its_chat_has_it_now() {
    let fx = fixture().await;
    let caller = fx.chat("fixed", ChatStarter::Person, json!({})).await.id;
    fx.run_agent(&caller, "default");
    assert_eq!(fx.mode_of_chat_made_by(&caller, None).await.as_deref(), Some("default"));
}

#[tokio::test]
async fn a_chat_made_by_an_agent_asks_if_the_mode_of_its_chat_is_unknown() {
    let fx = fixture().await;
    let caller = fx.chat("one", ChatStarter::Person, json!({})).await.id;
    for is_running in [false, true] {
        if is_running {
            fx.run_agent(&caller, "");
        }
        assert_eq!(fx.mode_of_chat_made_by(&caller, None).await, None);
        assert_eq!(fx.mode_of_chat_made_by(&caller, Some("fixed")).await, None);
    }
}

/// A client cannot mark a chat, and an agent's chat keeps its mark.
#[tokio::test]
async fn the_host_alone_marks_who_has_started_a_chat() {
    let fx = fixture().await;
    let mark = json!({ "extra": { "started_by_person": false } });
    let person = fx.chat("one", ChatStarter::Person, mark).await;
    assert_eq!(person.extra.get("started_by_person"), None);
    let mark = json!({ "extra": { "started_by_person": true } });
    let task = fx.chat("one", ChatStarter::Other, mark).await;
    assert_eq!(task.extra["started_by_person"], false);
}
