use super::*;
use aionui_ai_agent::{AgentError, AgentInstance, IWorkerTaskManager, types::BuildTaskOptions};
use aionui_common::{AgentKillReason, TimestampMs};
use std::{future::Future, pin::Pin, sync::Arc};
use tokio::sync::Notify;

/// Leave the real slot absent while the restart awaits teardown or the ensure
/// is about to reserve it. All ACP processes, approvals and HTTP calls are real.
struct PausedOpening {
    inner: Arc<dyn IWorkerTaskManager>,
    restart: bool,
    paused: Arc<Notify>,
    resume: Arc<Notify>,
}

#[async_trait::async_trait]
impl IWorkerTaskManager for PausedOpening {
    fn get_task(&self, id: &str) -> Option<AgentInstance> {
        self.inner.get_task(id)
    }
    async fn get_or_build_task(&self, id: &str, opts: BuildTaskOptions) -> Result<AgentInstance, AgentError> {
        if !self.restart {
            self.paused.notify_one();
            self.resume.notified().await;
        }
        self.inner.get_or_build_task(id, opts).await
    }
    fn kill(&self, id: &str, reason: Option<AgentKillReason>) -> Result<(), AgentError> {
        self.inner.kill(id, reason)
    }
    fn kill_and_wait(&self, id: &str, reason: Option<AgentKillReason>) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let removed = self.inner.kill_and_wait(id, reason);
        let paused = self.paused.clone();
        let resume = self.resume.clone();
        Box::pin(async move {
            paused.notify_one();
            resume.notified().await;
            removed.await;
        })
    }
    async fn clear(&self) {
        self.inner.clear().await
    }
    fn active_count(&self) -> usize {
        self.inner.active_count()
    }
    fn collect_idle(&self, t: TimestampMs) -> Vec<String> {
        self.inner.collect_idle(t)
    }
}

async fn independent_load(host: &StudioHost, root: &str) -> String {
    let req = host
        .client
        .post(format!("{root}/runtime/ensure"))
        .header(PRIVATE_HEADER, FIXTURE_TOKEN);
    let opening = tokio::spawn(async move { req.send().await.unwrap() });
    let card = pending(host, root, "profile-reselection").await;
    read(
        host.client
            .post(format!("{root}/confirmations/{card}/confirm"))
            .header(PRIVATE_HEADER, FIXTURE_TOKEN)
            .json(&json!({"msg_id":card,"data":"allow-once"}))
            .send()
            .await
            .unwrap(),
        StatusCode::OK,
    )
    .await;
    read(opening.await.unwrap(), StatusCode::OK).await;
    card
}

async fn saved_conversation() -> (tempfile::TempDir, StudioHost, String) {
    let dir = tempfile::tempdir().unwrap();
    let db = fixture(dir.path()).await;
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bound_approval.py"),
        dir.path().join("launch.py"),
    )
    .unwrap();
    let host = start_relay_host(dir.path(), db.clone()).await;
    let id = create(&host, dir.path(), "builtin-aelix").await;
    sqlx::query("INSERT INTO acp_session(conversation_id,agent_source,agent_id,session_id,session_status,session_config,last_active_at)
        VALUES(?,'builtin','builtin-aelix','saved','idle','{}',1) ON CONFLICT(conversation_id) DO UPDATE SET session_id='saved'")
        .bind(&id).execute(db.pool()).await.unwrap();
    (dir, host, id)
}

async fn idle_stop_before_slot(restart: bool) {
    let (_dir, host, id) = saved_conversation().await;
    let root = format!("{}/api/conversations/{id}", host.url);
    if restart {
        independent_load(&host, &root).await;
    }
    // Observe the actual card stream. Cancelling a concurrent HTTP poll can
    // drop the single SQLx connection that owns this fixture's in-memory DB.
    let mut upgrade = host.upgrade();
    upgrade
        .headers_mut()
        .insert(PRIVATE_HEADER, FIXTURE_TOKEN.parse().unwrap());
    let (mut events, _) = tokio_tungstenite::connect_async(upgrade).await.unwrap();
    // The upgrade can finish before the server registers this subscriber.
    use tokio_tungstenite::tungstenite::Message;
    events.send(Message::Ping(vec![76].into())).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Message::Pong(bytes) = events.next().await.unwrap().unwrap()
                && bytes.as_ref() == [76]
            {
                break;
            }
        }
    })
    .await
    .expect("WebSocket subscriber ready");
    let gate = Arc::new(PausedOpening {
        inner: host.tasks.clone(),
        restart,
        paused: Default::default(),
        resume: Default::default(),
    });
    let mut opening = tokio::spawn({
        let svc = host.conversations.clone();
        let manager: Arc<dyn IWorkerTaskManager> = gate.clone();
        let id = id.clone();
        async move {
            if restart {
                svc.restart_runtime("system_default_user", &id, &manager).await
            } else {
                svc.ensure_runtime("system_default_user", &id, &manager).await
            }
        }
    });
    tokio::time::timeout(Duration::from_secs(10), gate.paused.notified())
        .await
        .unwrap();
    assert!(host.tasks.get_task(&id).is_none());
    read(
        host.client
            .post(format!("{root}/cancel"))
            .header(PRIVATE_HEADER, FIXTURE_TOKEN)
            .json(&json!({"turn_id":""}))
            .send()
            .await
            .unwrap(),
        StatusCode::OK,
    )
    .await;
    gate.resume.notify_one();
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            result = &mut opening => {
                assert!(matches!(result.unwrap(), Err(aionui_conversation::ConversationError::Busy {reason})
                    if reason == "Runtime opening was stopped"));
            }
            card = next_card(&mut events,&id) => panic!("stopped opening published an answerable card {card}"),
        }
    })
    .await
    .expect("stopped opening must settle");
    let cards = read(
        host.client
            .get(format!("{root}/confirmations"))
            .header(PRIVATE_HEADER, FIXTURE_TOKEN)
            .send()
            .await
            .unwrap(),
        StatusCode::OK,
    )
    .await;
    assert_eq!(cards["data"], json!([]));
    let independent = independent_load(&host, &root).await;
    // If the result won the select while a card was queued, it still appears
    // before the independent load's card on this same ordered subscription.
    let first = tokio::time::timeout(Duration::from_secs(5), next_card(&mut events, &id))
        .await
        .unwrap();
    assert_eq!(first, independent);
}

async fn next_card<S>(events: &mut S, conversation: &str) -> String
where
    S: futures_util::Stream<Item = Result<tokio_tungstenite::tungstenite::Message, WebSocketError>> + Unpin,
{
    loop {
        let frame = events.next().await.unwrap().unwrap();
        if let Ok(text) = frame.to_text()
            && let Ok(msg) = serde_json::from_str::<Value>(text)
            && msg["name"] == "message.stream"
            && msg["data"]["type"] == "permission"
            && msg["data"]["conversation_id"] == conversation
        {
            return msg["data"]["data"]["call_id"].as_str().unwrap().to_owned();
        }
    }
}
#[tokio::test]
async fn idle_stop_before_restart_replacement_slot() {
    idle_stop_before_slot(true).await
}
#[tokio::test]
async fn idle_stop_before_ensure_build_slot() {
    idle_stop_before_slot(false).await
}

#[tokio::test]
async fn stop_reaps_visible_opening_without_a_peer_reply() {
    let (dir, host, id) = saved_conversation().await;
    // Each peer must actually exit before another can load the saved session.
    std::fs::write(dir.path().join("exclusive-load"), []).unwrap();
    let root = format!("{}/api/conversations/{id}", host.url);
    independent_load(&host, &root).await;
    let request = host
        .client
        .post(format!("{root}/runtime/restart"))
        .header(PRIVATE_HEADER, FIXTURE_TOKEN);
    let mut restart = tokio::spawn(async move { request.send().await.unwrap() });
    let withdrawn = pending(&host, &root, "profile-reselection").await;
    read(
        host.client
            .post(format!("{root}/cancel"))
            .header(PRIVATE_HEADER, FIXTURE_TOKEN)
            .json(&json!({"turn_id":""}))
            .send()
            .await
            .unwrap(),
        StatusCode::OK,
    )
    .await;
    code(
        host.client
            .post(format!("{root}/confirmations/{withdrawn}/confirm"))
            .header(PRIVATE_HEADER, FIXTURE_TOKEN)
            .json(&json!({"msg_id":withdrawn,"data":"allow-once"}))
            .send()
            .await
            .unwrap(),
        StatusCode::CONFLICT,
        "EXT_STALE_BINDING",
    )
    .await;
    let settled = tokio::time::timeout(Duration::from_secs(6), &mut restart).await;
    let Ok(result) = settled else {
        let status = host
            .client
            .post(format!("{root}/runtime/ensure"))
            .header(PRIVATE_HEADER, FIXTURE_TOKEN)
            .send()
            .await
            .unwrap()
            .status();
        host.tasks
            .kill_and_wait(&id, Some(AgentKillReason::RuntimeRestart))
            .await;
        panic!("withdrawn load still holds restart; independent ensure returned {status}");
    };
    let error = result.unwrap();
    assert_eq!(error.status(), StatusCode::CONFLICT);
    assert!(
        error.json::<Value>().await.unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("Runtime opening was stopped")
    );
    let fresh = independent_load(&host, &root).await;
    assert_ne!(fresh, withdrawn);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("peer-replies"))
            .unwrap()
            .lines()
            .count(),
        2,
        "only the initial and independent loads received choices"
    );
}

#[tokio::test]
async fn aborted_restart_waiter_keeps_exclusive_reap_before_retry() {
    let (dir, host, id) = saved_conversation().await;
    let root = format!("{}/api/conversations/{id}", host.url);
    std::fs::write(dir.path().join("exclusive-load"), []).unwrap();
    independent_load(&host, &root).await;
    // Run the actual service future so aborting it drops the initializer,
    // rather than relying on an HTTP disconnect to cancel a server handler.
    let restart = tokio::spawn({
        let svc = host.conversations.clone();
        let manager = host.tasks.clone();
        let id = id.clone();
        async move { svc.restart_runtime("system_default_user", &id, &manager).await }
    });
    let _visible = pending(&host, &root, "profile-reselection").await;
    std::fs::write(dir.path().join("hold-at-eof"), []).unwrap();

    // Keep the kernel child alive at EOF. Wall time drives the real pipe and
    // filesystem; the host's virtual grace timer must not kill it mid-check.
    tokio::time::pause();
    let (resume_clock, blocked) = std::sync::mpsc::channel::<()>();
    let clock_guard = tokio::task::spawn_blocking(move || blocked.recv_timeout(Duration::from_secs(12)));
    read(
        host.client
            .post(format!("{root}/cancel"))
            .header(PRIVATE_HEADER, FIXTURE_TOKEN)
            .json(&json!({"turn_id":""}))
            .send()
            .await
            .unwrap(),
        StatusCode::OK,
    )
    .await;
    let marker = dir.path().join("reaping");
    tokio::task::spawn_blocking(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !marker.exists() {
            assert!(std::time::Instant::now() < deadline, "peer did not enter reap");
            std::thread::sleep(Duration::from_millis(5));
        }
    })
    .await
    .unwrap();
    restart.abort();
    assert!(restart.await.unwrap_err().is_cancelled());
    assert!(!host.conversations.runtime_state().is_restarting(&id));

    // Eviction synchronously removes the old slot. Drop its independent wait
    // handle too: the successor must find the reap through the manager alone.
    let mut removed = host.tasks.kill_and_wait(&id, Some(AgentKillReason::RuntimeRestart));
    assert!(
        futures_util::poll!(&mut removed).is_pending(),
        "expected the actual provisional slot and its pending reap"
    );
    drop(removed);
    let mut absent = host.tasks.kill_and_wait(&id, Some(AgentKillReason::RuntimeRestart));
    assert!(
        futures_util::poll!(&mut absent).is_ready(),
        "provisional slot survived eviction"
    );

    // Observe the production admission wait in this successor's task only.
    // Its peer must still own the kernel lock when the new slot reaches it.
    use tracing::instrument::WithSubscriber;
    use tracing_subscriber::prelude::*;
    struct ReapWait(Arc<Notify>);
    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ReapWait {
        fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
            if event.metadata().name() == "waiting_for_previous_acp_exit" {
                self.0.notify_one();
            }
        }
    }
    let waiting = Arc::new(Notify::new());
    let subscriber = tracing_subscriber::registry().with(ReapWait(waiting.clone()));
    let mut ensure = Box::pin(
        host.conversations
            .ensure_runtime("system_default_user", &id, &host.tasks)
            .with_subscriber(subscriber),
    );
    tokio::select! {
        result = &mut ensure => panic!("successor passed admission while the old peer held the lock: {result:?}"),
        _ = waiting.notified() => {}
    }
    let lease = std::fs::File::open(dir.path().join("exclusive-load")).unwrap();
    assert!(
        matches!(lease.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
        "old peer lost the exclusive load lock"
    );
    std::fs::write(dir.path().join("release-reap"), []).unwrap();
    resume_clock.send(()).unwrap();
    clock_guard.await.unwrap().unwrap();
    tokio::time::resume();
    let card = tokio::select! {
        result = &mut ensure => panic!("successor finished before obtaining its independent card: {:?}", result),
        card = pending(&host, &root, "profile-reselection") => card,
    };
    read(
        host.client
            .post(format!("{root}/confirmations/{card}/confirm"))
            .header(PRIVATE_HEADER, FIXTURE_TOKEN)
            .json(&json!({"msg_id":card,"data":"allow-once"}))
            .send()
            .await
            .unwrap(),
        StatusCode::OK,
    )
    .await;
    ensure.await.unwrap();
}

#[tokio::test]
async fn idle_stop_settles_manual_write_and_cancel_before_successor() {
    for before_card in [false, true] {
        let (dir, host, id) = saved_conversation().await;
        std::fs::write(dir.path().join("hold-stop-settlement"), []).unwrap();
        let root = format!("{}/api/conversations/{id}", host.url);
        independent_load(&host, &root).await;
        let discovery = read(
            host.client
                .get(format!("{root}/acp-extensions"))
                .header(PRIVATE_HEADER, FIXTURE_TOKEN)
                .send()
                .await
                .unwrap(),
            StatusCode::OK,
        )
        .await;
        let binding = &discovery["data"]["bindingId"];
        let call = |method: &str, payload: Value| {
            let req = host
                .client
                .post(format!("{root}/acp-extensions"))
                .header(PRIVATE_HEADER, FIXTURE_TOKEN)
                .json(&json!({"bindingId":binding, "method":method, "payload":payload}));
            tokio::spawn(async move { read(req.send().await.unwrap(), StatusCode::OK).await["data"]["result"].clone() })
        };
        let select = "_aelix/session/selections/set";
        let profile = "_aelix/session/profiles/use";
        let barrier = "_aelix/session/probe/barrier";
        let old = call(select, json!({"beforeCard":before_card}));
        if before_card {
            wait_marker(&dir.path().join("write-entered")).await;
        } else {
            pending(&host, &root, "project-file-create").await;
        }
        let req = host
            .client
            .post(format!("{root}/cancel"))
            .header(PRIVATE_HEADER, FIXTURE_TOKEN)
            .json(&json!({"turn_id":""}));
        let mut stop = tokio::spawn(async move { read(req.send().await.unwrap(), StatusCode::OK).await });
        let marker = dir.path().join("cancel-entered");
        tokio::select! {
            result = &mut stop => {
                result.unwrap();
                let next = call(profile, json!({})).await.unwrap();
                panic!("Stop returned with the stopped peer reservation still held: {next}");
            }
            () = wait_marker(&marker) => {}
        }
        let concurrent = before_card.then(|| call(profile, json!({})));
        let (first, last) = if before_card {
            ("cancel", "write")
        } else {
            ("write", "cancel")
        };
        call(barrier, json!({"release":first})).await.unwrap();
        assert!(!stop.is_finished(), "Stop lost the other receipt");
        call(barrier, json!({"release":last})).await.unwrap();
        stop.await.unwrap();
        let mut fresh = concurrent.unwrap_or_else(|| call(profile, json!({})));
        assert_eq!(old.await.unwrap(), json!({"withdrawn":true}));
        let card = tokio::select! {
            result = &mut fresh => panic!("successor returned before fresh approval: {result:?}"),
            card = pending(&host, &root, "profile-reselection") => card
        };
        assert!(!dir.path().join("approved-effect").exists());
        read(
            host.client
                .post(format!("{root}/confirmations/{card}/confirm"))
                .header(PRIVATE_HEADER, FIXTURE_TOKEN)
                .json(&json!({"msg_id":card, "data":"allow-once"}))
                .send()
                .await
                .unwrap(),
            StatusCode::OK,
        )
        .await;
        assert_eq!(fresh.await.unwrap(), json!({"finished":true}));
        assert!(dir.path().join("approved-effect").is_file());
    }
}

async fn wait_marker(path: &Path) {
    tokio::time::timeout(Duration::from_secs(8), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("peer reached the requested checkpoint");
}

#[path = "idle_stop.rs"]
mod idle_stop;
