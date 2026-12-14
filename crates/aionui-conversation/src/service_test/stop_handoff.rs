use super::*;

// The build and Cancel run on different executor threads. Both blocking
// checkpoints have bounded waits so a broken implementation fails the test.
struct Checkpoint {
    entered: Notify,
    resume: Mutex<std::sync::mpsc::Receiver<()>>,
}
impl Checkpoint {
    fn new() -> (Self, std::sync::mpsc::Sender<()>) {
        let (tx, rx) = std::sync::mpsc::channel();
        (
            Self {
                entered: Notify::new(),
                resume: Mutex::new(rx),
            },
            tx,
        )
    }
    fn pause(&self) {
        self.entered.notify_one();
        self.resume
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10))
            .expect("checkpoint not released");
    }
}

struct HandoffAgent {
    id: String,
    before_send: Checkpoint,
    sent: AtomicUsize,
    events: broadcast::Sender<AgentStreamEvent>,
}
#[async_trait::async_trait]
impl IAgentTask for HandoffAgent {
    fn agent_type(&self) -> AgentType {
        AgentType::Acp
    }
    fn conversation_id(&self) -> &str {
        &self.id
    }
    fn workspace(&self) -> &str {
        self.before_send.pause();
        "/tmp/stop-handoff"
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
        self.sent.fetch_add(1, Ordering::SeqCst);
        let _ = self.events.send(AgentStreamEvent::Finish(Default::default()));
        Ok(())
    }
    async fn cancel(&self) -> Result<(), AgentError> {
        Ok(())
    }
    fn kill(&self, _: Option<AgentKillReason>) -> Result<(), AgentError> {
        Ok(())
    }
}
impl IMockAgent for HandoffAgent {}

struct HandoffTasks {
    build_started: Notify,
    release_build: Notify,
    published: Notify,
    ready: AtomicBool,
    stop_lookup: AtomicBool,
    empty_lookup: Checkpoint,
    opening_stop: Mutex<Option<Arc<AtomicBool>>>,
    agent: Arc<HandoffAgent>,
}
#[async_trait::async_trait]
impl IWorkerTaskManager for HandoffTasks {
    fn get_task(&self, _: &str) -> Option<AgentInstance> {
        let ready = self.ready.load(Ordering::Acquire);
        if !ready && self.stop_lookup.swap(false, Ordering::AcqRel) {
            self.empty_lookup.pause();
        }
        ready.then(|| AgentInstance::Mock(self.agent.clone()))
    }
    async fn get_or_build_task(&self, _: &str, opts: BuildTaskOptions) -> Result<AgentInstance, AgentError> {
        *self.opening_stop.lock().unwrap() = opts.opening_turn_stop;
        self.build_started.notify_one();
        self.release_build.notified().await;
        self.ready.store(true, Ordering::Release);
        self.published.notify_one();
        Ok(AgentInstance::Mock(self.agent.clone()))
    }
    fn kill(&self, _: &str, _: Option<AgentKillReason>) -> Result<(), AgentError> {
        Ok(())
    }
    fn kill_and_wait(&self, _: &str, _: Option<AgentKillReason>) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(std::future::ready(()))
    }
    async fn clear(&self) {}
    fn active_count(&self) -> usize {
        usize::from(self.ready.load(Ordering::Acquire))
    }
    fn collect_idle(&self, _: TimestampMs) -> Vec<String> {
        Vec::new()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_after_empty_lookup_prevents_first_prompt() {
    stop_at_readiness(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_of_ready_agent_during_workspace_prep_prevents_first_prompt() {
    stop_at_readiness(false).await;
}

async fn stop_at_readiness(pause_empty: bool) {
    let (svc, _, _, _) = make_service();
    let conv = svc.create("user_1", make_create_req()).await.unwrap();
    let (empty_lookup, resume_cancel) = Checkpoint::new();
    let (before_send, resume_send) = Checkpoint::new();
    let tasks = Arc::new(HandoffTasks {
        build_started: Notify::new(),
        release_build: Notify::new(),
        published: Notify::new(),
        ready: false.into(),
        stop_lookup: false.into(),
        empty_lookup,
        opening_stop: Mutex::new(None),
        agent: Arc::new(HandoffAgent {
            id: conv.id.clone(),
            before_send,
            sent: 0.into(),
            events: broadcast::channel(4).0,
        }),
    });
    let manager: Arc<dyn IWorkerTaskManager> = tasks.clone();
    let send = svc
        .send_message("user_1", &conv.id, make_send_req(), &manager)
        .await
        .unwrap();
    tasks.build_started.notified().await;
    tasks.stop_lookup.store(pause_empty, Ordering::Release);
    if !pause_empty {
        tasks.release_build.notify_one();
        tasks.agent.before_send.entered.notified().await;
    }
    let cancel = tokio::spawn({
        let svc = svc.clone();
        let id = conv.id.clone();
        async move { svc.cancel("user_1", &id, &send.turn_id, &manager).await }
    });
    if pause_empty {
        tokio::time::timeout(Duration::from_secs(5), tasks.empty_lookup.entered.notified())
            .await
            .unwrap();
        tasks.release_build.notify_one();
        tasks.published.notified().await;
        // An implementation may have fenced the turn before looking up the agent.
        // Otherwise put its sender *past* the post-build check, in workspace prep.
        if !tasks
            .opening_stop
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .load(Ordering::Acquire)
        {
            tokio::time::timeout(Duration::from_secs(5), tasks.agent.before_send.entered.notified())
                .await
                .unwrap();
        }
        resume_cancel.send(()).unwrap();
    }
    cancel.await.unwrap().unwrap();
    resume_send.send(()).unwrap();
    wait_for_turn_released(&svc, &conv.id).await;
    assert_eq!(
        tasks.agent.sent.load(Ordering::Acquire),
        0,
        "acknowledged Stop was followed by a prompt"
    );
}

#[tokio::test]
async fn stop_handoff_pins_successor_and_preserves_acknowledged_watchdog() {
    use crate::runtime_state::{ConversationRuntimeStateService, StopAction};
    let state = Arc::new(ConversationRuntimeStateService::default());
    let mut claim = state.try_claim_turn("conv", "old").unwrap();
    let agent = AgentInstance::Mock(Arc::new(MockAgent::new("conv")));
    let ready = || match state.admit_stop("conv", "old", true, |_| Some(agent.clone())) {
        StopAction::Ready(_, lease) => lease,
        _ => panic!("expected ready Stop"),
    };
    let accepted = ready();
    let failed = ready();
    accepted.acknowledge();
    drop(accepted);
    drop(failed);
    assert!(
        state.is_cancelling("conv"),
        "a failed duplicate erased an acknowledged Stop"
    );
    let outstanding = ready();
    claim.release();
    assert!(
        matches!(state.try_claim_turn("conv","new"),Err(ConversationError::Busy{reason}) if reason.contains("already running a Stop handoff"))
    );
    let summary = state.summary_from_parts("conv", Some(ConversationStatus::Finished), true, 0, false);
    assert_eq!(
        summary.state,
        aionui_api_types::ConversationRuntimeStateKind::Cancelling
    );
    assert!(!summary.can_send_message);
    let mut wait = std::pin::pin!(state.wait_until_unclaimed("conv"));
    assert!(futures_util::poll!(&mut wait).is_pending());
    drop(outstanding);
    wait.await;
    assert!(state.summary_from_parts("conv", None, false, 0, false).can_send_message);
    let _next = state.try_claim_turn("conv", "new").unwrap();
    assert!(!state.turn_dispatch("conv", "new").is_stopped());
}

#[test]
fn stop_targets_the_actual_sender_after_registry_removal() {
    use crate::runtime_state::{ConversationRuntimeStateService, StopAction};
    let state = Arc::new(ConversationRuntimeStateService::default());
    let _claim = state.try_claim_turn("conv", "t").unwrap();
    let sender = AgentInstance::Mock(Arc::new(MockAgent::new("conv")));
    let gate = state.turn_dispatch("conv", "t");
    assert!(state.register_sender("conv", &gate, &sender));
    match state.admit_stop("conv", "t", true, |_| None) {
        StopAction::Ready(agent, _) => {
            assert!(std::ptr::addr_eq(agent.as_task(), sender.as_task()));
            assert!(gate.is_stopped());
        }
        _ => panic!("the live sender must receive Cancel even after eviction"),
    }
}
