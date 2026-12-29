//! Whether the agent still has the input of a turn that has ended. A Team
//! sends its rules again if they were in an input that the agent has lost.

use super::*;
use crate::service::{
    ConversationAgentTurnOutcome, ConversationAgentTurnStarted, ConversationAgentTurnStartedCallback,
};

/// Shows some events after each prompt and ends the turn when it is stopped.
struct StoppableAgent {
    conversation_id: String,
    before_stop: Vec<AgentStreamEvent>,
    prompts: AtomicUsize,
    prompted: tokio::sync::Notify,
    events: broadcast::Sender<AgentStreamEvent>,
}

#[async_trait::async_trait]
impl IAgentTask for StoppableAgent {
    fn agent_type(&self) -> AgentType {
        AgentType::Acp
    }
    fn conversation_id(&self) -> &str {
        &self.conversation_id
    }
    fn workspace(&self) -> &str {
        "/tmp"
    }
    fn status(&self) -> Option<ConversationStatus> {
        None
    }
    fn last_activity_at(&self) -> TimestampMs {
        0
    }
    fn subscribe(&self) -> broadcast::Receiver<AgentStreamEvent> {
        self.events.subscribe()
    }
    async fn send_message(&self, _: SendMessageData) -> Result<(), AgentSendError> {
        self.prompts.fetch_add(1, Ordering::SeqCst);
        for event in &self.before_stop {
            let _ = self.events.send(event.clone());
        }
        self.prompted.notify_one();
        Ok(())
    }
    async fn cancel(&self) -> Result<(), AgentError> {
        let _ = self.events.send(AgentStreamEvent::Finish(FinishEventData::default()));
        Ok(())
    }
    fn kill(&self, _: Option<AgentKillReason>) -> Result<(), AgentError> {
        Ok(())
    }
}

impl IMockAgent for StoppableAgent {}

#[derive(Clone, Copy, PartialEq)]
enum Stop {
    Never,
    /// As a Team does if the Stop came before the turn began.
    AtTheStart,
    OnceTheAgentWorks,
}

fn text() -> AgentStreamEvent {
    AgentStreamEvent::Text(TextEventData {
        content: "I will".into(),
    })
}

fn tool() -> AgentStreamEvent {
    AgentStreamEvent::ToolCall(ToolCallEventData {
        call_id: "call-1".into(),
        name: "write_file".into(),
        args: serde_json::json!({ "path": "a.txt" }),
        status: ToolCallStatus::Running,
        input: None,
        output: None,
        description: None,
        parent_call_id: None,
    })
}

/// Runs one turn. Returns how it ended and how many prompts the agent got.
async fn run(before_stop: Vec<AgentStreamEvent>, stop: Stop) -> (ConversationAgentTurnOutcome, usize) {
    let agent = Arc::new(StoppableAgent {
        conversation_id: "placeholder".into(),
        before_stop,
        prompts: AtomicUsize::new(0),
        prompted: tokio::sync::Notify::new(),
        events: broadcast::channel(16).0,
    });
    let tasks: Arc<dyn IWorkerTaskManager> = Arc::new(RebuildingScriptedTaskManager::new(vec![AgentInstance::Mock(
        agent.clone(),
    )]));
    let service = ConversationService::new(
        std::env::temp_dir(),
        Arc::new(MockBroadcaster::new()),
        Arc::new(FixedSkillResolver { names: vec![] }),
        tasks.clone(),
        Arc::new(MockRepo::new()),
        Arc::new(StubAgentMetadataRepo),
        Arc::new(StubAcpSessionRepo::default()),
    );
    let conversation = service.create("user_1", make_create_req()).await.unwrap().id;
    let started = Arc::new(Mutex::new(String::new()));
    let on_started: ConversationAgentTurnStartedCallback = {
        let (service, tasks, started) = (service.clone(), tasks.clone(), started.clone());
        Arc::new(move |turn: ConversationAgentTurnStarted| {
            let (service, tasks) = (service.clone(), tasks.clone());
            *started.lock().unwrap() = turn.turn_id.clone();
            Box::pin(async move {
                if stop == Stop::AtTheStart {
                    let stopped = service.cancel("user_1", &turn.conversation_id, &turn.turn_id, &tasks);
                    stopped.await.unwrap();
                }
            })
        })
    };
    let turn = service.run_agent_turn(ConversationAgentTurnRequest {
        user_id: "user_1".into(),
        conversation_id: conversation.clone(),
        content: "the rules, then the message".into(),
        files: Vec::new(),
        inject_skills: Vec::new(),
        required_runtime_mode: None,
        persist_user_message: false,
        user_message_hidden: false,
        on_started: Some(on_started),
    });
    let stopper = async {
        if stop == Stop::OnceTheAgentWorks {
            agent.prompted.notified().await;
            let turn_id = started.lock().unwrap().clone();
            let stopped = service.cancel("user_1", &conversation, &turn_id, &tasks);
            stopped.await.unwrap();
        }
    };
    let (outcome, ()) = tokio::join!(turn, stopper);
    (outcome.unwrap(), agent.prompts.load(Ordering::SeqCst))
}

#[tokio::test]
async fn a_stopped_agent_keeps_its_input_only_after_a_tool_call() {
    let finish = AgentStreamEvent::Finish(FinishEventData::default());
    let cases = [
        ("it answers", vec![text(), finish], Stop::Never, true, 1),
        ("stopped before it gets anything", vec![], Stop::AtTheStart, false, 0),
        ("stopped while it thinks", vec![], Stop::OnceTheAgentWorks, false, 1),
        (
            "stopped while it writes",
            vec![text()],
            Stop::OnceTheAgentWorks,
            false,
            1,
        ),
        (
            "stopped after a tool call",
            vec![text(), tool()],
            Stop::OnceTheAgentWorks,
            true,
            1,
        ),
    ];
    for (name, before_stop, stop, kept_input, prompts) in cases {
        let turn = run(before_stop, stop);
        let (outcome, got) = tokio::time::timeout(Duration::from_secs(5), turn).await.expect(name);
        assert_eq!(outcome.status, ConversationAgentTurnStatus::Completed, "{name}");
        assert_eq!(outcome.kept_input, kept_input, "{name}");
        assert_eq!(got, prompts, "{name}");
    }
}

/// Aelix keeps the input of a turn that fails later, for example because of a
/// wrong key. It has none if it refused the prompt.
#[tokio::test]
async fn a_refused_prompt_is_no_input() {
    for (code, kept_input) in [
        (AgentErrorCode::UserAgentOperationRefused, false),
        (AgentErrorCode::UserAgentSessionLocked, false),
        (AgentErrorCode::UserAgentBusy, false),
        (AgentErrorCode::UserAgentDisconnected, false),
        (AgentErrorCode::AionuiStateInconsistent, false),
        (AgentErrorCode::UserAgentTurnFailedAfterDispatch, true),
        (AgentErrorCode::UserAgentPromptOutcomeUnknown, true),
        (AgentErrorCode::UserLlmProviderAuthFailed, true),
    ] {
        let mut error = ErrorEventData::legacy("failed", Some(code));
        error.retryable = Some(false);
        let (outcome, _) = run(vec![AgentStreamEvent::Error(error)], Stop::Never).await;
        assert_eq!(outcome.status, ConversationAgentTurnStatus::Failed, "{code:?}");
        assert_eq!(outcome.kept_input, kept_input, "{code:?}");
    }
}

#[tokio::test]
async fn an_agent_that_cannot_start_has_no_input() {
    let service = ConversationService::new(
        std::env::temp_dir(),
        Arc::new(MockBroadcaster::new()),
        Arc::new(FixedSkillResolver { names: vec![] }),
        Arc::new(RebuildingScriptedTaskManager::new(vec![])),
        Arc::new(MockRepo::new()),
        Arc::new(StubAgentMetadataRepo),
        Arc::new(StubAcpSessionRepo::default()),
    );
    let conversation = service.create("user_1", make_create_req()).await.unwrap().id;
    let outcome = service.run_agent_turn(ConversationAgentTurnRequest {
        user_id: "user_1".into(),
        conversation_id: conversation,
        content: "the rules, then the message".into(),
        files: Vec::new(),
        inject_skills: Vec::new(),
        required_runtime_mode: None,
        persist_user_message: false,
        user_message_hidden: false,
        on_started: None,
    });
    let outcome = outcome.await.unwrap();
    assert_eq!(outcome.status, ConversationAgentTurnStatus::Failed);
    assert!(!outcome.kept_input);
}
