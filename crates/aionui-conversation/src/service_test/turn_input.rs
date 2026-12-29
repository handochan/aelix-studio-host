//! What became of the input of a turn that has ended. A Team sends its rules
//! again unless the agent has them for sure, and delivers a message again only
//! if the agent certainly never got it.

use super::*;
use crate::service::{
    ConversationAgentTurnOutcome, ConversationAgentTurnStarted, ConversationAgentTurnStartedCallback, TurnInput,
};
use TurnInput::{Kept, Uncertain, Undelivered};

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
        ("it answers", vec![text(), finish], Stop::Never, Kept, 1),
        (
            "stopped before it gets anything",
            vec![],
            Stop::AtTheStart,
            Undelivered,
            0,
        ),
        ("stopped while it thinks", vec![], Stop::OnceTheAgentWorks, Uncertain, 1),
        (
            "stopped while it writes",
            vec![text()],
            Stop::OnceTheAgentWorks,
            Uncertain,
            1,
        ),
        (
            "stopped after a tool call",
            vec![text(), tool()],
            Stop::OnceTheAgentWorks,
            Kept,
            1,
        ),
    ];
    for (name, before_stop, stop, input, prompts) in cases {
        let turn = run(before_stop, stop);
        let (outcome, got) = tokio::time::timeout(Duration::from_secs(5), turn).await.expect(name);
        assert_eq!(outcome.status, ConversationAgentTurnStatus::Completed, "{name}");
        assert_eq!(outcome.input, input, "{name}");
        assert_eq!(got, prompts, "{name}");
    }
}

/// Only what the agent refused or never got may be sent again. An error without
/// a known code says nothing about that: the process of the agent can be gone.
#[tokio::test]
async fn a_failed_turn_tells_whether_the_agent_got_its_input() {
    // Without any sign of the agent, and after it has written something.
    for (code, silent, after_text) in [
        (Some(AgentErrorCode::UserAgentOperationRefused), Undelivered, Uncertain),
        (Some(AgentErrorCode::UserAgentSessionLocked), Undelivered, Uncertain),
        (Some(AgentErrorCode::UserAgentBusy), Undelivered, Uncertain),
        (Some(AgentErrorCode::AionuiStateInconsistent), Undelivered, Uncertain),
        (Some(AgentErrorCode::UserAgentDisconnected), Uncertain, Uncertain),
        (
            Some(AgentErrorCode::UserAgentPromptOutcomeUnknown),
            Uncertain,
            Uncertain,
        ),
        (Some(AgentErrorCode::UnknownUpstreamError), Uncertain, Uncertain),
        // The Host has ended the process, for example to restart it.
        (None, Uncertain, Uncertain),
        (Some(AgentErrorCode::UserAgentTurnFailedAfterDispatch), Kept, Kept),
        (Some(AgentErrorCode::UserLlmProviderAuthFailed), Kept, Kept),
    ] {
        for (seen, input) in [(vec![], silent), (vec![text()], after_text), (vec![tool()], Kept)] {
            let mut error = ErrorEventData::legacy("failed", code);
            error.retryable = Some(false);
            let events = seen.into_iter().chain([AgentStreamEvent::Error(error)]).collect();
            let (outcome, _) = run(events, Stop::Never).await;
            assert_eq!(outcome.status, ConversationAgentTurnStatus::Failed, "{code:?}");
            assert_eq!(outcome.input, input, "{code:?}");
        }
    }
}

/// The Host repeats a prompt once if the connection was lost and nothing was
/// seen. What the second attempt did not deliver, the first one may have.
#[test]
fn an_earlier_attempt_leaves_the_input_uncertain() {
    assert_eq!(Undelivered.after(Undelivered), Undelivered);
    assert_eq!(Undelivered.after(Uncertain), Uncertain);
    assert_eq!(Undelivered.after(Kept), Uncertain);
    assert_eq!(Kept.after(Uncertain), Kept);
    assert_eq!(Uncertain.after(Kept), Uncertain);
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
    assert_eq!(outcome.input, Undelivered);
}
