//! Host #68: requests whose expected model cannot be used at all. The checks
//! against a running ACP worker are in aionui-app's `expected_model` tests.

use super::*;

fn request_expecting(model: &str) -> SendMessageRequest {
    let mut request = make_send_req();
    request.expected_model = Some(model.to_owned());
    request
}

#[tokio::test]
async fn a_blank_expected_model_is_a_bad_request() {
    let (svc, _broadcaster, repo, tasks) = make_service();
    let conv = svc.create("user_1", make_create_req()).await.unwrap();
    for blank in ["", "  "] {
        let refused = svc.send_message("user_1", &conv.id, request_expecting(blank), &tasks);
        let error = refused.await.unwrap_err();
        assert!(
            matches!(&error, ConversationError::BadRequest { reason } if reason == "expected_model must not be empty"),
            "{error:?}"
        );
    }
    assert!(!svc.runtime_state().is_claimed(&conv.id));
    assert!(repo.messages.lock().unwrap().is_empty(), "a refused request was stored");
}

#[tokio::test]
async fn an_agent_that_cannot_confirm_a_model_gets_no_prompt() {
    let (svc, _broadcaster, repo, _) = make_service();
    let conv = svc.create("user_1", make_create_req()).await.unwrap();
    let agent = Arc::new(ScriptedAgent::new(&conv.id, vec![]).with_agent_type(AgentType::Aionrs));
    let tasks = Arc::new(MockTaskManager::new());
    tasks.insert_agent(&conv.id, AgentInstance::Mock(agent.clone()));
    let tasks: Arc<dyn IWorkerTaskManager> = tasks;

    svc.send_message("user_1", &conv.id, request_expecting("fixture/picked"), &tasks)
        .await
        .unwrap();
    wait_for_turn_released(&svc, &conv.id).await;

    assert!(agent.sent_contents().is_empty(), "the prompt reached the agent");
    let messages = repo.messages.lock().unwrap();
    let tips: Vec<_> = messages.iter().filter(|row| row.r#type == "tips").collect();
    assert_eq!(tips.len(), 1);
    let tip: serde_json::Value = serde_json::from_str(&tips[0].content).unwrap();
    assert_eq!(tip["error"]["code"], "USER_AGENT_UNSUPPORTED_METHOD", "{tip}");
    assert_eq!(tip["error"]["retryable"], false);
}
