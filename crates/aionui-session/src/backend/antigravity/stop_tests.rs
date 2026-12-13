#[cfg(unix)]
use serde_json::json;

use super::tests::{backend_for_permissions, send};
use super::*;

#[tokio::test]
async fn cancel_cannot_acknowledge_an_empty_slot_during_spawn() {
    struct HeldSpawn(tokio::sync::Notify);
    #[async_trait::async_trait]
    impl aionui_process::Spawner for HeldSpawn {
        async fn spawn(
            &self,
            _: CommandSpec,
            _: &[(String, String)],
            _: &str,
        ) -> Result<Arc<aionui_process::ManagedProcess>, aionui_process::ProcessError> {
            self.0.notified().await;
            Err(aionui_process::ProcessError::internal("held spawn failed"))
        }
    }
    let spawn = Arc::new(HeldSpawn(Default::default()));
    let mut backend = backend_for_permissions().await;
    Arc::get_mut(&mut backend).unwrap().spawner = spawn.clone();
    let mut send = std::pin::pin!(backend.dispatch(send("first")));
    assert!(futures_util::poll!(&mut send).is_pending());
    let mut cancel = std::pin::pin!(backend.dispatch(Command::Cancel {
        target: CancelTarget::Turn
    }));
    assert!(
        futures_util::poll!(&mut cancel).is_pending(),
        "Cancel acknowledged an empty target during spawn"
    );
    spawn.0.notify_one();
    assert!(matches!(send.await, Err(BackendError::Transport(message)) if message.contains("held spawn failed")));
    assert!(cancel.await.unwrap().accepted);
}

#[cfg(unix)]
#[tokio::test]
async fn cancel_during_antigravity_queue_promotion_reaches_the_promoted_child() {
    struct Children {
        next: Mutex<tokio::sync::mpsc::Receiver<Arc<aionui_process::ManagedProcess>>>,
        spawning: tokio::sync::mpsc::UnboundedSender<CommandSpec>,
    }
    #[async_trait::async_trait]
    impl Spawner for Children {
        async fn spawn(
            &self,
            spec: CommandSpec,
            _: &[(String, String)],
            _: &str,
        ) -> Result<Arc<aionui_process::ManagedProcess>, aionui_process::ProcessError> {
            self.spawning.send(spec).unwrap();
            self.next
                .lock()
                .await
                .recv()
                .await
                .ok_or_else(|| aionui_process::ProcessError::internal("fixture finished"))
        }
    }
    async fn child(id: &str) -> Arc<aionui_process::ManagedProcess> {
        Arc::new(
            aionui_process::ManagedProcess::spawn(
                CommandSpec {
                    command: "/bin/sh".into(),
                    args: vec![
                        "-c".into(),
                        r#"echo "$1"; exec /bin/sleep 60"#.into(),
                        "fixture".into(),
                        json!({"event":"init","conversation_id":id,"init":{"cwd":"/w"}}).to_string(),
                    ],
                    cwd: None,
                    env: vec![],
                },
                &[],
            )
            .await
            .unwrap(),
        )
    }
    let (publish, next) = tokio::sync::mpsc::channel(1);
    let (spawned, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let children = Arc::new(Children {
        next: Mutex::new(next),
        spawning: spawned,
    });
    let mut b = backend_for_permissions().await;
    Arc::get_mut(&mut b).unwrap().spawner = children.clone();
    b.weak_self.set(Arc::downgrade(&b)).unwrap();
    let first = child("first-anchor").await;
    publish.send(first.clone()).await.unwrap();
    b.dispatch(send("first")).await.unwrap();
    requests.recv().await.unwrap();
    assert_eq!(b.dispatch(send("second")).await.unwrap().admission, Admission::Queued);
    first.kill(std::time::Duration::from_millis(10)).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), requests.recv())
        .await
        .expect("queued Send reached spawn")
        .unwrap();
    let mut cancel = std::pin::pin!(b.dispatch(Command::Cancel {
        target: CancelTarget::Turn
    }));
    assert!(
        futures_util::poll!(&mut cancel).is_pending(),
        "Cancel missed the promoted Send"
    );
    let mut events = b.event_tx.subscribe();
    let promoted = child("promoted-anchor").await;
    publish.send(promoted.clone()).await.unwrap();
    // Drive Cancel into the promoted child's kill grace, then register a
    // callback. Stop must withdraw even this late permission on return.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !matches!(events.recv().await.unwrap().event, SessionEvent::BackendBound { backend_session_id: Some(id) } if id == "promoted-anchor") {}
    }).await.expect("reader received the promoted child's anchor");
    let anchor = b.anchor.lock().await;
    assert!(futures_util::poll!(&mut cancel).is_pending());
    let mut callback = std::pin::pin!(b.request_external_permission("fixture".into(), json!({})));
    assert!(futures_util::poll!(&mut callback).is_pending());
    cancel.await.unwrap();
    assert!(
        b.pending_permission_requests().is_empty(),
        "late callback survived Stop"
    );
    assert_eq!(callback.await, PermissionDecision::Denied);
    assert!(
        promoted.exit_status().is_some(),
        "Cancel did not reach the promoted child"
    );
    // Hold the old reader before it publishes its resume anchor. A fresh
    // Send must queue for that reader even though Stop observed child exit.
    assert_eq!(
        b.dispatch(send("successor")).await.unwrap().admission,
        Admission::Queued
    );
    drop(anchor);
    let successor = tokio::time::timeout(std::time::Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        successor
            .args
            .windows(2)
            .any(|pair| pair == ["--conversation", "promoted-anchor"])
    );
    drop(publish);
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn failed_antigravity_kill_withdraws_pending_permissions() {
    // Park only the exit monitor's executor. The real child is killed but its
    // exit receipt cannot arrive before the backend's existing deadline.
    let (proc_tx, proc_rx) = tokio::sync::oneshot::channel();
    let (resume, held) = std::sync::mpsc::channel::<()>();
    let monitor = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let proc = Arc::new(
            rt.block_on(aionui_process::ManagedProcess::spawn(
                CommandSpec {
                    command: "/bin/sleep".into(),
                    args: vec!["60".into()],
                    cwd: None,
                    env: vec![],
                },
                &[],
            ))
            .unwrap(),
        );
        assert!(proc_tx.send(proc.clone()).is_ok());
        let _ = held.recv_timeout(std::time::Duration::from_secs(15));
        rt.block_on(proc.wait_for_exit())
    });
    let proc = proc_rx.await.unwrap();
    let b = backend_for_permissions().await;
    *b.current.lock().await = Some(proc.clone());
    let mut callback = std::pin::pin!(b.request_external_permission("fixture".into(), json!({})));
    assert!(futures_util::poll!(&mut callback).is_pending());
    assert_eq!(b.pending_permission_requests().len(), 1);
    let err = b
        .dispatch(Command::Cancel {
            target: CancelTarget::Turn,
        })
        .await
        .unwrap_err();
    resume.send(()).unwrap();
    assert!(monitor.join().unwrap().is_some());
    assert!(
        matches!(err, BackendError::Transport(ref message) if message.contains("did not exit after SIGKILL")),
        "{err:?}"
    );
    assert!(b.current.lock().await.as_ref().is_some_and(|p| Arc::ptr_eq(p, &proc)));
    assert!(
        b.pending_permission_requests().is_empty(),
        "failed kill left a permission answerable"
    );
    assert_eq!(callback.await, PermissionDecision::Denied);
}
