//! Host #84: a user Stop covers the inputs that were on their way into the
//! stopped turn. They must reach neither the backend nor a turn of their own.

use super::*;
use aionui_ai_agent::session_agent::SessionAgentTask;
use aionui_api_types::SendMessageResponse;
use aionui_session::{
    Admission, BackendError, Capabilities, Command, CommandReceipt, SessionBackend, SessionEnvelope, SessionEvent,
    TurnOutcome,
};
use futures_util::stream::BoxStream;

/// A mid-turn capable session backend that counts what reaches its wire.
struct MidturnBackend {
    steers: Mutex<Vec<String>>,
    sends: AtomicUsize,
    /// Rejects the next steer as codex does once its turn is over
    /// (`steer_rejection_is_turn_ended`), after the test resumes it.
    rejected_steer: Mutex<Option<Arc<HeldInsert>>>,
    events: broadcast::Sender<SessionEnvelope>,
}

#[async_trait::async_trait]
impl SessionBackend for MidturnBackend {
    async fn dispatch(&self, command: Command) -> Result<CommandReceipt, BackendError> {
        self.dispatch_with_admission(command, &|| true).await
    }

    async fn dispatch_with_admission(
        &self,
        command: Command,
        admit: &(dyn Fn() -> bool + Sync),
    ) -> Result<CommandReceipt, BackendError> {
        if !admit() {
            return Ok(CommandReceipt::suppressed(1));
        }
        match command {
            Command::Steer { client_msg_id, .. } => {
                self.steers.lock().unwrap().push(client_msg_id.unwrap());
                let rejected = self.rejected_steer.lock().unwrap().take();
                if let Some(rejected) = rejected {
                    rejected.entered.notify_one();
                    rejected.resume.notified().await;
                    return Err(BackendError::Transport("no active turn to steer".into()));
                }
            }
            Command::Send { .. } => {
                self.sends.fetch_add(1, Ordering::SeqCst);
                let _ = self.events.send(SessionEnvelope {
                    session_id: "session".into(),
                    turn_gen: 1,
                    event: SessionEvent::TurnResult {
                        is_error: false,
                        api_error_status: None,
                        result_text: "done".into(),
                        epoch: 1,
                        outcome: TurnOutcome::EndTurn,
                    },
                });
            }
            Command::Cancel { .. } => {}
            _ => panic!("unexpected fixture command"),
        }
        Ok(CommandReceipt {
            accepted: true,
            admission: Admission::NoTurn,
            turn_gen: 1,
        })
    }

    fn events(&self) -> BoxStream<'static, SessionEnvelope> {
        let events = self.events.subscribe();
        Box::pin(futures_util::stream::unfold(events, |mut events| async move {
            events.recv().await.ok().map(|event| (event, events))
        }))
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_midturn_delivery: true,
            ..Default::default()
        }
    }
}

struct Rig {
    svc: ConversationService,
    repo: Arc<MockRepo>,
    broadcaster: Arc<MockBroadcaster>,
    backend: Arc<MidturnBackend>,
    tasks: Arc<dyn IWorkerTaskManager>,
    conversation: String,
}

impl Rig {
    async fn new() -> Self {
        let (svc, broadcaster, repo, _) = make_service();
        let conversation = svc.create("user_1", make_create_req()).await.unwrap().id;
        let backend = Arc::new(MidturnBackend {
            steers: Mutex::default(),
            sends: AtomicUsize::new(0),
            rejected_steer: Mutex::default(),
            events: broadcast::channel(16).0,
        });
        let task = SessionAgentTask::new(
            AgentType::Acp,
            conversation.clone(),
            "user_1".into(),
            "/tmp".into(),
            backend.clone(),
            None,
        );
        let tasks = Arc::new(MockTaskManager::new());
        tasks.insert_agent(&conversation, AgentInstance::Session(task));
        Self {
            svc,
            repo,
            broadcaster,
            backend,
            tasks,
            conversation,
        }
    }

    fn claim(&self, turn: &str) -> crate::runtime_state::TurnClaim {
        self.svc
            .runtime_state()
            .try_claim_turn(&self.conversation, turn)
            .unwrap()
    }

    fn send(&self) -> tokio::task::JoinHandle<Result<SendMessageResponse, ConversationError>> {
        let (svc, id, tasks) = (self.svc.clone(), self.conversation.clone(), self.tasks.clone());
        tokio::spawn(async move { svc.send_message("user_1", &id, make_send_req(), &tasks).await })
    }

    async fn stop(&self, turn: &str) {
        self.svc
            .cancel("user_1", &self.conversation, turn, &self.tasks)
            .await
            .unwrap();
    }

    /// The input stays in the conversation, reached no backend and opened no
    /// turn; the next input is unaffected.
    async fn assert_withheld(&self, response: &SendMessageResponse, steers: usize) {
        assert_eq!(
            self.backend.steers.lock().unwrap().len(),
            steers,
            "steers after the Stop"
        );
        assert_eq!(
            self.backend.sends.load(Ordering::SeqCst),
            0,
            "the stopped input was sent"
        );
        assert!(!self.svc.runtime_state().is_claimed(&self.conversation));
        assert_eq!(response.turn_id, "stopped", "a stopped input must not get a turn");
        assert!(!response.delivered_midturn);
        let status = |id: &str| {
            let messages = self.repo.messages.lock().unwrap();
            let rows: Vec<_> = messages
                .iter()
                .filter(|row| row.msg_id.as_deref() == Some(id) && row.position.as_deref() == Some("right"))
                .collect();
            assert_eq!(rows.len(), 1);
            rows[0].status.clone()
        };
        assert_eq!(
            status(&response.msg_id).as_deref(),
            Some("finish"),
            "no receipt is pending"
        );
        assert!(
            self.broadcaster
                .take_events()
                .iter()
                .any(|event| event.name == "message.statusChanged"
                    && event.data["msg_id"] == response.msg_id.as_str()
                    && event.data["status"] == "finish")
        );

        let next = self.send().await.unwrap().unwrap();
        assert_ne!(next.turn_id, "stopped");
        wait_for_turn_released(&self.svc, &self.conversation).await;
        assert_eq!(
            self.backend.sends.load(Ordering::SeqCst),
            1,
            "an independent input still runs"
        );
    }
}

#[tokio::test]
async fn an_input_stored_across_a_stop_reaches_neither_the_turn_nor_a_new_one() {
    let rig = Rig::new().await;
    let mut claim = rig.claim("stopped");
    let held = Arc::new(HeldInsert::default());
    *rig.repo.held_insert.lock().unwrap() = Some(held.clone());
    let send = rig.send();
    held.entered.notified().await;
    rig.stop("stopped").await;
    claim.release();
    held.resume.notify_one();
    let response = send.await.unwrap().unwrap();
    rig.assert_withheld(&response, 0).await;
}

#[tokio::test]
async fn a_steer_rejected_because_of_a_stop_does_not_open_a_new_turn() {
    let rig = Rig::new().await;
    let mut claim = rig.claim("stopped");
    let rejected = Arc::new(HeldInsert::default());
    *rig.backend.rejected_steer.lock().unwrap() = Some(rejected.clone());
    let send = rig.send();
    rejected.entered.notified().await;
    rig.stop("stopped").await;
    claim.release();
    rejected.resume.notify_one();
    let response = send.await.unwrap().unwrap();
    // The one steer was handed off before the Stop.
    rig.assert_withheld(&response, 1).await;
}

#[tokio::test]
async fn an_input_that_follows_the_stop_is_not_withheld() {
    let rig = Rig::new().await;
    let _winding_down = rig.claim("stopped");
    rig.stop("stopped").await;
    let response = rig.send().await.unwrap().unwrap();
    assert!(response.delivered_midturn);
    assert_eq!(rig.backend.steers.lock().unwrap().as_slice(), [response.msg_id]);
}

#[tokio::test]
async fn an_input_outlives_a_turn_that_ends_without_a_stop() {
    let rig = Rig::new().await;
    let mut claim = rig.claim("finished");
    let held = Arc::new(HeldInsert::default());
    *rig.repo.held_insert.lock().unwrap() = Some(held.clone());
    let send = rig.send();
    held.entered.notified().await;
    claim.release();
    let _successor = rig.claim("successor");
    held.resume.notify_one();
    let response = send.await.unwrap().unwrap();
    assert!(response.delivered_midturn);
    assert_eq!(rig.backend.steers.lock().unwrap().as_slice(), [response.msg_id]);
}
