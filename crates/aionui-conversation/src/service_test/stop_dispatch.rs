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
    let (svc, broadcaster, _, _) = make_service();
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
        svc.complete_turn("user_1", &conv.id, "turn").await;
        let events = broadcaster.take_events();
        let done = events.iter().find(|e| e.name == "turn.completed").unwrap();
        assert_eq!(done.data["runtime"]["can_send_message"], false);
        assert_eq!(done.data["canSendMessage"], false);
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
