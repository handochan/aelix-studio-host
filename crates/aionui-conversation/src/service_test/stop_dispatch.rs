use super::*;
use aionui_ai_agent::session_agent::SessionAgentTask;
use aionui_session::{Admission, BackendError, Capabilities, Command, CommandReceipt, SessionBackend, SessionEnvelope};
use futures_util::stream::BoxStream;

#[derive(Default)]
struct HeldBackend {
    send_entered: Notify,
    cancel_entered: Notify,
    send_receipt: Notify,
    cancel_receipt: Notify,
    terminations: AtomicUsize,
}

#[async_trait::async_trait]
impl SessionBackend for HeldBackend {
    async fn dispatch(&self, cmd: Command) -> Result<CommandReceipt, BackendError> {
        let admission = match cmd {
            Command::Send { .. } => {
                self.send_entered.notify_one();
                self.send_receipt.notified().await;
                Admission::Started
            }
            Command::Cancel { .. } => {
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
    let claim = svc.runtime_state().try_claim_turn(&conv.id, "turn").unwrap();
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
    peer.send_entered.notified().await;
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
    peer.cancel_receipt.notify_one();
    stop.await.unwrap().unwrap();
    assert!(!send.is_finished());
    peer.send_receipt.notify_one();
    assert!(send.await.unwrap().unwrap());
    drop(claim);
}
