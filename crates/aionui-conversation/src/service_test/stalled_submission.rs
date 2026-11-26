use super::*;
use aionui_ai_agent::{WorkerTaskManagerImpl, session_agent::SessionAgentTask};
use aionui_session::{Admission, BackendError, Capabilities, Command, CommandReceipt, SessionBackend, SessionEnvelope};
use futures_util::{FutureExt, stream::BoxStream};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stalled {
    Send,
    Cancel,
}

struct Peer {
    stall: Stalled,
    writing: Notify,
    cancelling: Notify,
    terminating: Notify,
    release_exit: Notify,
    terminations: AtomicUsize,
    cancels: AtomicUsize,
    dropped: AtomicBool,
}
struct Writing<'a>(&'a AtomicBool);
impl Drop for Writing<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[async_trait::async_trait]
impl SessionBackend for Peer {
    async fn dispatch(&self, command: Command) -> Result<CommandReceipt, BackendError> {
        match command {
            Command::Send { .. } => {
                self.writing.notify_one();
                if self.stall == Stalled::Cancel {
                    return Ok(CommandReceipt {
                        accepted: true,
                        admission: Admission::Started,
                        turn_gen: 1,
                    });
                }
            }
            Command::Cancel { .. } => {
                self.cancels.fetch_add(1, Ordering::SeqCst);
                assert!(
                    self.stall == Stalled::Cancel,
                    "Cancel was appended to an incomplete Send"
                );
                self.cancelling.notify_one();
            }
            _ => panic!("unexpected fixture command"),
        }
        let _partial = Writing(&self.dropped);
        std::future::pending().await
    }
    fn events(&self) -> BoxStream<'static, SessionEnvelope> {
        Box::pin(futures_util::stream::pending())
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }
    async fn terminate(&self) {
        self.terminations.fetch_add(1, Ordering::SeqCst);
        self.terminating.notify_one();
        self.release_exit.notified().await;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    StalledSend,
    DisconnectedCancel,
    UnconfirmedExit,
    ReplacedSender,
}

async fn stalled_stop(case: Case) {
    let stall = if case == Case::DisconnectedCancel {
        Stalled::Cancel
    } else {
        Stalled::Send
    };
    let disconnect = matches!(case, Case::DisconnectedCancel | Case::UnconfirmedExit);
    let hold_exit = case == Case::UnconfirmedExit;
    let (svc, _, _, _) = make_service();
    let conv = svc.create("user_1", make_create_req()).await.unwrap();
    let peer = Arc::new(Peer {
        stall,
        writing: Default::default(),
        cancelling: Default::default(),
        terminating: Default::default(),
        release_exit: Default::default(),
        terminations: 0.into(),
        cancels: 0.into(),
        dropped: false.into(),
    });
    let first = AgentInstance::Session(SessionAgentTask::new(
        AgentType::Acp,
        conv.id.clone(),
        "user_1".into(),
        "/tmp".into(),
        peer.clone(),
        None,
    ));
    let builds = Arc::new(AtomicUsize::new(0));
    let manager: Arc<dyn IWorkerTaskManager> = Arc::new(WorkerTaskManagerImpl::new(Arc::new({
        let builds = builds.clone();
        move |opts: BuildTaskOptions| {
            let agent = if builds.fetch_add(1, Ordering::SeqCst) == 0 {
                first.clone()
            } else {
                AgentInstance::Mock(Arc::new(MockAgent::new(opts.conversation_id())))
            };
            async move { Ok(agent) }.boxed()
        }
    })));
    let turn = svc
        .send_message("user_1", &conv.id, make_send_req(), &manager)
        .await
        .unwrap();
    peer.writing.notified().await;
    let replacement = if case == Case::ReplacedSender {
        // Idle eviction drops the slot while the original Session task is
        // still held by the sender. Install an unrelated ready task under it.
        manager.kill(&conv.id, None).unwrap();
        svc.ensure_runtime("user_1", &conv.id, &manager).await.unwrap();
        Some(manager.get_task(&conv.id).unwrap())
    } else {
        None
    };

    let stop = || {
        let svc = svc.clone();
        let manager = manager.clone();
        let id = conv.id.clone();
        let turn = turn.turn_id.clone();
        tokio::spawn(async move { svc.cancel("user_1", &id, &turn, &manager).await })
    };
    let first = stop();
    tokio::task::yield_now().await;
    assert!(svc.runtime_state().is_cancelling(&conv.id));
    if stall == Stalled::Cancel {
        peer.cancelling.notified().await;
    }
    if disconnect {
        first.abort();
    }
    tokio::time::advance(Duration::from_secs(2)).await;
    let second = stop();
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(13)).await;
    tokio::time::timeout(Duration::from_secs(1), peer.terminating.notified())
        .await
        .expect("retirement must start at the first Stop deadline");
    if let Some(next) = replacement {
        let current = manager.get_task(&conv.id).expect("replacement slot must survive");
        assert!(std::ptr::addr_eq(current.as_task(), next.as_task()));
    } else {
        assert!(manager.get_task(&conv.id).is_none());
    }
    assert!(!second.is_finished(), "Stop acknowledged unfinished transport teardown");
    if !disconnect {
        assert!(!first.is_finished());
    }
    if !hold_exit {
        peer.release_exit.notify_one();
    }

    let result = tokio::time::timeout(Duration::from_secs(18), second)
        .await
        .expect("Stop lease remained stranded")
        .unwrap();
    if hold_exit {
        assert!(
            matches!(result, Err(ConversationError::Timeout { .. })),
            "expected unconfirmed teardown: {result:?}"
        );
    } else {
        result.unwrap();
    }
    if !disconnect {
        first.await.unwrap().unwrap();
    }

    assert_eq!(peer.terminations.load(Ordering::Acquire), 1);
    assert_eq!(
        peer.cancels.load(Ordering::Acquire),
        usize::from(stall == Stalled::Cancel)
    );
    assert!(
        peer.dropped.load(Ordering::Acquire),
        "the stalled backend write survived retirement"
    );
    wait_for_turn_released(&svc, &conv.id).await;
    svc.send_message("user_1", &conv.id, make_send_req(), &manager)
        .await
        .unwrap();
    wait_for_turn_released(&svc, &conv.id).await;
    assert_eq!(builds.load(Ordering::SeqCst), 2);
    if hold_exit {
        peer.release_exit.notify_one();
    }
}

#[tokio::test(start_paused = true)]
async fn stop_retires_a_sender_whose_receipt_never_arrives() {
    stalled_stop(Case::StalledSend).await;
}
#[tokio::test(start_paused = true)]
async fn stalled_cancel_is_retired_after_http_disconnect() {
    stalled_stop(Case::DisconnectedCancel).await;
}
#[tokio::test(start_paused = true)]
async fn unconfirmed_teardown_times_out_without_stranding_the_stop_lease() {
    stalled_stop(Case::UnconfirmedExit).await;
}

#[tokio::test(start_paused = true)]
async fn stalled_sender_retirement_preserves_a_replacement_slot() {
    stalled_stop(Case::ReplacedSender).await;
}
