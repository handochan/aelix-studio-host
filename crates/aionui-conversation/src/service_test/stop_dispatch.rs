use super::*;
use aionui_ai_agent::session_agent::SessionAgentTask;
use aionui_session::{Admission, BackendError, Capabilities, Command, CommandReceipt, SessionBackend, SessionEnvelope};
use futures_util::stream::BoxStream;

#[derive(Default)]
struct HeldBackend {
    preparing: Notify,
    allow_admission: Notify,
    target: Mutex<Option<String>>,
    cancelled: Mutex<Option<String>>,
    send_entered: Notify,
    cancel_entered: Notify,
    send_receipt: Notify,
    cancel_receipt: Notify,
    terminations: AtomicUsize,
}

#[async_trait::async_trait]
impl SessionBackend for HeldBackend {
    async fn dispatch(&self, cmd: Command) -> Result<CommandReceipt, BackendError> {
        self.dispatch_with_admission(cmd, &|| true).await
    }
    async fn dispatch_with_admission(
        &self,
        cmd: Command,
        admit: &(dyn Fn() -> bool + Sync),
    ) -> Result<CommandReceipt, BackendError> {
        let admission = match cmd {
            Command::Send { metadata, .. } => {
                self.preparing.notify_one();
                self.allow_admission.notified().await;
                {
                    let mut target = self.target.lock().unwrap();
                    if !admit() {
                        return Ok(CommandReceipt::suppressed(1));
                    }
                    *target = metadata.client_msg_id;
                }
                self.send_entered.notify_one();
                self.send_receipt.notified().await;
                Admission::Started
            }
            Command::Cancel { .. } => {
                *self.cancelled.lock().unwrap() = self.target.lock().unwrap().take();
                self.cancel_entered.notify_one();
                self.cancel_receipt.notified().await;
                Admission::NoTurn
            }
            _ => panic!("unexpected fixture command"),
        };
        Ok(CommandReceipt {
            accepted: true,
            admission,
            turn_gen: 1,
        })
    }
    fn events(&self) -> BoxStream<'static, SessionEnvelope> {
        Box::pin(futures_util::stream::pending())
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }
    async fn terminate(&self) {
        self.terminations.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test(start_paused = true)]
async fn dispatched_send_does_not_delay_or_interrupt_backend_cancel() {
    stop_session_send(true).await
}

#[tokio::test(start_paused = true)]
async fn matching_stop_before_backend_admission_suppresses_the_first_send() {
    stop_session_send(false).await
}

async fn stop_session_send(admitted: bool) {
    let (svc, _, _, _) = make_service();
    let conv = svc.create("user_1", make_create_req()).await.unwrap();
    let manager = Arc::new(MockTaskManager::new());
    let peer = Arc::new(HeldBackend::default());
    let task = SessionAgentTask::new(
        AgentType::Acp,
        conv.id.clone(),
        "user_1".into(),
        "/tmp".into(),
        peer.clone(),
        None,
    );
    manager.insert_agent(&conv.id, AgentInstance::Session(task.clone()));
    let manager: Arc<dyn IWorkerTaskManager> = manager;
    let mut claim = svc.runtime_state().try_claim_turn(&conv.id, "turn").unwrap();
    let gate = svc.runtime_state().turn_dispatch(&conv.id, "turn");
    let send = tokio::spawn(async move {
        task.send_with_dispatch(
            SendMessageData {
                msg_id: "message".into(),
                turn_id: Some("turn".into()),
                content: "test".into(),
                files: vec![],
                attachments: vec![],
                inject_skills: vec![],
                hidden_input_id: None,
            },
            &gate,
        )
        .await
    });
    peer.preparing.notified().await;
    if admitted {
        peer.allow_admission.notify_one();
        peer.send_entered.notified().await;
    }
    let stop = tokio::spawn({
        let svc = svc.clone();
        let id = conv.id.clone();
        let manager = manager.clone();
        async move { svc.cancel("user_1", &id, "turn", &manager).await }
    });
    tokio::time::timeout(Duration::from_secs(1), peer.cancel_entered.notified())
        .await
        .expect("Cancel was blocked behind the dispatched Send receipt");
    tokio::time::advance(Duration::from_secs(20)).await;
    tokio::task::yield_now().await;
    assert!(!stop.is_finished(), "host interrupted an in-progress backend Cancel");
    assert_eq!(peer.terminations.load(Ordering::SeqCst), 0);
    if admitted {
        claim.release();
        let blocked = svc.runtime_summary_for(&conv.id).await;
        assert_eq!(
            blocked.state,
            aionui_api_types::ConversationRuntimeStateKind::Cancelling
        );
        assert!(!blocked.can_send_message);
    }
    peer.cancel_receipt.notify_one();
    stop.await.unwrap().unwrap();
    assert_eq!(peer.cancelled.lock().unwrap().as_deref(), admitted.then_some("message"));
    assert!(!send.is_finished());
    if !admitted {
        peer.allow_admission.notify_one();
    }
    peer.send_receipt.notify_one();
    assert_eq!(send.await.unwrap().unwrap(), admitted);
    assert!(
        peer.target.lock().unwrap().is_none(),
        "stopped Send registered a late target"
    );
    drop(claim);
}

#[tokio::test(start_paused = true)]
async fn stop_before_raw_acp_session_binding_preserves_the_next_first_prompt() {
    use aionui_ai_agent::types::TurnDispatch;
    use aionui_session::{AcpSessionBackend, testing::FakeAgentIo};

    let io = FakeAgentIo::never_exits(vec![]).with_gated_tail(vec![]);
    let written = io.captured_stdin();
    let backend = Arc::new(AcpSessionBackend::build_with_io("saved", Box::new(io)).await);
    backend.set_pending_preamble_for_test("one-shot rules").await;
    let task = SessionAgentTask::new(
        AgentType::Acp,
        "conv".into(),
        "user".into(),
        "/tmp".into(),
        backend.clone(),
        None,
    );
    let message = |text: &str| SendMessageData {
        msg_id: text.into(),
        content: text.into(),
        turn_id: Some("turn".into()),
        files: vec![],
        attachments: vec![],
        inject_skills: vec![],
        hidden_input_id: None,
    };
    let gate = TurnDispatch::default();
    let mut send = std::pin::pin!(task.send_with_dispatch(message("withdrawn"), &gate));
    assert!(futures_util::poll!(&mut send).is_pending());
    gate.stop();
    backend.bind_for_test("saved").await;
    task.cancel().await.unwrap();
    let submitted = send.await.unwrap();
    assert!(
        task.send_with_dispatch(message("successor"), &TurnDispatch::default())
            .await
            .unwrap()
    );
    let bytes = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let bytes = written.lock().await;
            if bytes.ends_with(b"\n") && bytes.windows(9).any(|part| part == b"successor") {
                break bytes.clone();
            }
            drop(bytes);
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("complete successor prompt on stdin");
    let frames = std::str::from_utf8(&bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    let prompts: Vec<_> = frames.iter().filter(|f| f["method"] == "session/prompt").collect();
    assert_eq!(prompts.len(), 1, "a stopped first prompt was written after Cancel");
    assert_eq!(prompts[0]["params"]["prompt"][0]["text"], "one-shot rules");
    assert_eq!(prompts[0]["params"]["prompt"][1]["text"], "successor");
    assert!(!submitted);
}

fn stop_service(
    bus: Arc<aionui_realtime::BroadcastEventBus>,
    manager: Arc<dyn IWorkerTaskManager>,
) -> ConversationService {
    ConversationService::new(
        std::env::temp_dir(),
        bus,
        Arc::new(FixedSkillResolver { names: vec![] }),
        manager,
        Arc::new(MockRepo::new()),
        Arc::new(StubAgentMetadataRepo),
        Arc::new(StubAcpSessionRepo::default()),
    )
}

#[tokio::test(start_paused = true)]
async fn restart_recycles_codex_after_an_unconfirmed_user_stop() {
    use aionui_session::{CodexSessionBackend, ContentBlock, testing::FakeAgentIo};

    let prefix = b"{\"jsonrpc\":\"2.0\",\"method\":\"thread/started\",\"params\":{\"thread\":{\"id\":\"th-1\"}}}\n";
    let io = FakeAgentIo::never_exits(prefix.to_vec()).with_gated_tail(vec![]);
    let backend = Arc::new(CodexSessionBackend::build_with_io("session", Box::new(io)).await);
    let initial = Mutex::new(Some(backend.clone()));
    let manager: Arc<dyn IWorkerTaskManager> =
        Arc::new(aionui_ai_agent::WorkerTaskManagerImpl::new(Arc::new(move |opts| {
            let id = opts.conversation_id().to_owned();
            let agent = match initial.lock().unwrap().take() {
                Some(backend) => AgentInstance::Session(SessionAgentTask::new(
                    AgentType::Acp,
                    id,
                    "user_1".into(),
                    "/tmp".into(),
                    backend,
                    None,
                )),
                None => AgentInstance::Mock(Arc::new(MockAgent::new(&id))),
            };
            Box::pin(std::future::ready(Ok(agent)))
        })));
    let svc = stop_service(Arc::new(aionui_realtime::BroadcastEventBus::new(16)), manager.clone());
    let conv = svc.create("user_1", make_create_req()).await.unwrap();
    svc.warmup("user_1", &conv.id, &manager).await.unwrap();
    let old = manager.get_task(&conv.id).unwrap();
    let _claim = svc.runtime_state().try_claim_turn(&conv.id, "unbound").unwrap();
    backend
        .dispatch(Command::Send {
            content: vec![ContentBlock::Text("work".into())],
            metadata: Default::default(),
        })
        .await
        .unwrap();
    let err = svc.cancel("user_1", &conv.id, "unbound", &manager).await.unwrap_err();
    assert!(
        err.to_string().contains("cancellation target is still unconfirmed"),
        "{err}"
    );
    assert_ne!(old.status(), Some(ConversationStatus::Finished));
    let restarted = svc
        .restart_runtime("user_1", &conv.id, &manager)
        .await
        .expect("explicit Restart reached teardown and rebuild");
    assert_eq!(
        old.status(),
        Some(ConversationStatus::Finished),
        "old task never reached teardown"
    );
    assert!(matches!(manager.get_task(&conv.id), Some(AgentInstance::Mock(_))));
    assert!(restarted.recovered && restarted.runtime.can_send_message);
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn restart_recycles_antigravity_after_an_unconfirmed_child_exit() {
    use aionui_session::testing::{OneChildSpawner, WithheldExit};
    use aionui_session::{AntigravityConnection, BackendConnection, ContentBlock, SessionConfig, SessionSpec};

    // The turn's child is killed, but its exit cannot be observed until release.
    let child = WithheldExit::spawn().await;
    let backend = AntigravityConnection::new(Arc::new(OneChildSpawner::new("withheld-turn", child.process())))
        .open_session(
            SessionSpec::Fresh {
                session_id: "session".into(),
            },
            SessionConfig::default(),
        )
        .await
        .unwrap();
    let initial = Mutex::new(Some(backend.clone()));
    let manager: Arc<dyn IWorkerTaskManager> =
        Arc::new(aionui_ai_agent::WorkerTaskManagerImpl::new(Arc::new(move |opts| {
            let id = opts.conversation_id().to_owned();
            let agent = match initial.lock().unwrap().take() {
                Some(backend) => AgentInstance::Session(SessionAgentTask::new(
                    AgentType::Antigravity,
                    id,
                    "user_1".into(),
                    "/tmp".into(),
                    backend,
                    None,
                )),
                None => AgentInstance::Mock(Arc::new(MockAgent::new(&id))),
            };
            Box::pin(std::future::ready(Ok(agent)))
        })));
    let svc = stop_service(Arc::new(aionui_realtime::BroadcastEventBus::new(16)), manager.clone());
    let conv = svc.create("user_1", make_create_req()).await.unwrap();
    svc.warmup("user_1", &conv.id, &manager).await.unwrap();
    let old = manager.get_task(&conv.id).unwrap();
    let _claim = svc.runtime_state().try_claim_turn(&conv.id, "turn").unwrap();
    backend
        .dispatch(Command::Send {
            content: vec![ContentBlock::Text("withheld-turn".into())],
            metadata: Default::default(),
        })
        .await
        .unwrap();
    let err = svc.cancel("user_1", &conv.id, "turn", &manager).await.unwrap_err();
    assert!(err.to_string().contains("did not exit after SIGKILL"), "{err}");
    assert_ne!(old.status(), Some(ConversationStatus::Finished));
    let restarted = svc
        .restart_runtime("user_1", &conv.id, &manager)
        .await
        .expect("explicit Restart reached teardown and rebuild");
    assert_eq!(
        old.status(),
        Some(ConversationStatus::Finished),
        "old task never reached teardown"
    );
    assert!(matches!(manager.get_task(&conv.id), Some(AgentInstance::Mock(_))));
    assert!(restarted.recovered && restarted.runtime.can_send_message);
    assert!(child.release(), "the withheld child exited");
}

#[tokio::test(start_paused = true)]
async fn passive_subscriber_receives_send_availability_when_last_stop_settles() {
    let bus = Arc::new(aionui_realtime::BroadcastEventBus::new(16));
    let tasks = Arc::new(MockTaskManager::new());
    let manager: Arc<dyn IWorkerTaskManager> = tasks.clone();
    let svc = stop_service(bus.clone(), manager.clone());
    let conv = svc.create("user_1", make_create_req()).await.unwrap();
    let mut observer = bus.subscribe();
    let peer = Arc::new(HeldBackend::default());
    tasks.insert_agent(
        &conv.id,
        AgentInstance::Session(SessionAgentTask::new(
            AgentType::Acp,
            conv.id.clone(),
            "user_1".into(),
            "/tmp".into(),
            peer.clone(),
            None,
        )),
    );
    let state = svc.runtime_state();
    let mut claim = state.try_claim_turn(&conv.id, "turn").unwrap();
    let cancel = || {
        let svc = svc.clone();
        let manager = manager.clone();
        let id = conv.id.clone();
        tokio::spawn(async move { svc.cancel("user_1", &id, "turn", &manager).await })
    };
    let first = cancel();
    peer.cancel_entered.notified().await;
    let last = cancel();
    peer.cancel_entered.notified().await;
    claim.release();
    let mut completion = std::pin::pin!(svc.complete_turn("user_1", &conv.id, "turn"));
    assert!(
        futures_util::poll!(&mut completion).is_pending(),
        "terminal snapshot escaped before Stop settled"
    );
    peer.cancel_receipt.notify_one();
    first.await.unwrap().unwrap();
    assert!(futures_util::poll!(&mut completion).is_pending());
    assert!(!svc.runtime_summary_for(&conv.id).await.can_send_message);
    assert!(matches!(
        observer.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
    peer.cancel_receipt.notify_one();
    last.await.unwrap().unwrap();
    completion.await;
    let event = observer.recv().await.unwrap();
    assert_eq!(event.name, "turn.completed");
    assert_eq!(event.data["user_id"], "user_1");
    assert_eq!(event.data["conversation_id"], conv.id);
    assert_eq!(event.data["turn_id"], "turn");
    assert_eq!(
        event.data["runtime"]["can_send_message"], true,
        "passive view was left disabled"
    );
    assert_eq!(event.data["canSendMessage"], true);
    assert!(observer.try_recv().is_err(), "only one terminal event");
}
