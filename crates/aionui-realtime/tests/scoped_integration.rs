//! Scoped frames over real sockets: a stalled reader, a full notice slot and a
//! session revoked while frames wait.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use aionui_common::WsSessionGuard;
use aionui_realtime::{
    ConnectionId, NoopMessageRouter, SCOPED_QUEUE_BYTES, ScopedFeed, ScopedQueue, WebSocketManager, WsHandlerState,
    ws_upgrade_handler,
};
use axum::routing::get;
use axum::{Extension, Router};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// A few frames of this size fill the socket buffers of a client that does
/// not read, and then the queue by its byte limit.
const FILL: usize = 48 * 1024;

struct Server {
    addr: SocketAddr,
    manager: Arc<WebSocketManager>,
    next: u64,
}

impl Server {
    async fn start(guard: Option<WsSessionGuard>) -> Self {
        let manager = Arc::new(WebSocketManager::new());
        let state = WsHandlerState {
            manager: manager.clone(),
            router: Arc::new(NoopMessageRouter),
            token_validator: Arc::new(|_| true),
            token_user_resolver: Arc::new(|_| Box::pin(async { Some("owner".to_owned()) })),
            token_extractor: Arc::new(|_| Some("token".into())),
        };
        let mut app = Router::new().route("/ws", get(ws_upgrade_handler)).with_state(state);
        if let Some(guard) = guard {
            app = app.layer(Extension(guard));
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { addr, manager, next: 1 }
    }

    async fn connect(&mut self) -> (Client, ConnectionId, Arc<ScopedQueue>) {
        let (client, _) = tokio_tungstenite::connect_async(format!("ws://{}/ws", self.addr))
            .await
            .unwrap();
        let conn = ConnectionId(self.next);
        self.next += 1;
        let queue = until(|| self.manager.scoped_queue(conn)).await;
        (client, conn, queue)
    }
}

async fn until<T>(mut poll: impl FnMut() -> Option<T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(value) = poll() {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("condition was not reached")
}

fn feed() -> Arc<ScopedFeed> {
    ScopedFeed::new("fixture", json!({"name":"resync"}).to_string())
}

fn ack(sequence: u64) -> String {
    json!({"name":"ack","sequence":sequence}).to_string()
}

fn publish(feed: &ScopedFeed) {
    feed.publish_next(|sequence| json!({"name":"frame","sequence":sequence,"fill":"x".repeat(FILL)}).to_string());
}

/// Publish until the socket takes nothing more, and return how many frames it
/// took. The last of them is still being written.
async fn stall(feed: &ScopedFeed) -> u64 {
    let (mut published, mut taken, mut unchanged) = (0_u64, 0, 0);
    // Twenty turns of the runtime without progress mean a blocked socket.
    while unchanged < 20 {
        if feed.backlog() < 4 {
            assert!(published < 2_000, "the unread socket never filled up");
            publish(feed);
            published += 1;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
        // At first the ACK can still wait too.
        let now = published.saturating_sub(feed.backlog() as u64);
        unchanged = if now == taken && feed.backlog() >= 4 {
            unchanged + 1
        } else {
            0
        };
        taken = now;
    }
    taken
}

/// Every scoped frame until `last` or the end of the connection.
async fn read(client: &mut Client, last: impl Fn(&Value) -> bool) -> Vec<Value> {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut frames = Vec::new();
        while let Some(Ok(message)) = client.next().await {
            let tungstenite::Message::Text(text) = message else {
                continue;
            };
            let frame: Value = serde_json::from_str(&text).unwrap();
            if frame["name"] == "ping" {
                continue;
            }
            let done = last(&frame);
            frames.push(frame);
            if done {
                break;
            }
        }
        frames
    })
    .await
    .expect("the socket neither ended nor delivered the expected frame")
}

fn sequences(frames: &[Value]) -> Vec<u64> {
    frames
        .iter()
        .filter(|frame| frame["name"] == "frame")
        .map(|frame| frame["sequence"].as_u64().unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_socket_is_resynced_while_the_other_keeps_receiving() {
    let mut server = Server::start(None).await;
    let (mut slow, slow_id, slow_queue) = server.connect().await;
    let (mut fast, fast_id, fast_queue) = server.connect().await;
    let feed = feed();
    feed.subscribe(slow_id, &slow_queue, ack).unwrap();
    feed.subscribe(fast_id, &fast_queue, ack).unwrap();

    let mut published = 0;
    while feed.subscriber_count() == 2 {
        assert!(published < 2_000, "the unread socket never filled up");
        publish(&feed);
        published += 1;
        // The fast client has the frame before the next one is published.
        let frames = read(&mut fast, |frame| frame["name"] == "frame").await;
        assert_eq!(sequences(&frames), [published]);
    }
    publish(&feed);
    published += 1;
    assert_eq!(
        sequences(&read(&mut fast, |frame| frame["name"] == "frame").await),
        [published]
    );

    let frames = read(&mut slow, |frame| frame["name"] == "resync").await;
    let delivered = sequences(&frames);
    assert_eq!(delivered, (1..=delivered.len() as u64).collect::<Vec<_>>());
    // The frames that were waiting went with the subscription.
    assert!(delivered.len() + SCOPED_QUEUE_BYTES / (FILL + 64) < published as usize);

    // The socket recovers with a fresh subscription and misses nothing after it.
    feed.subscribe(slow_id, &slow_queue, ack).unwrap();
    publish(&feed);
    let frames = read(&mut slow, |frame| frame["name"] == "frame").await;
    assert_eq!(frames[0], json!({"name":"ack","sequence":published}));
    assert_eq!(sequences(&frames), [published + 1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_socket_without_a_free_notice_slot_is_closed() {
    let mut server = Server::start(None).await;
    let (mut slow, slow_id, slow_queue) = server.connect().await;
    let feeds = [feed(), feed()];
    for feed in &feeds {
        feed.subscribe(slow_id, &slow_queue, ack).unwrap();
    }
    for feed in &feeds {
        for _ in 0..2_000 {
            if feed.subscriber_count() == 0 {
                break;
            }
            publish(feed);
            tokio::task::yield_now().await;
        }
        assert_eq!(feed.subscriber_count(), 0);
    }
    // The client has not read a byte, so only the host can end this.
    until(|| (server.manager.client_count() == 0).then_some(())).await;
    let frames = read(&mut slow, |_| false).await;
    assert!(frames.iter().all(|frame| frame["name"] != "resync"));
}

/// The client does not read, so one frame is still being written.
#[tokio::test(flavor = "multi_thread")]
async fn a_logout_stops_waiting_frames_and_the_one_being_written() {
    let valid = Arc::new(AtomicBool::new(true));
    let revocation = Arc::new(RwLock::new(()));
    let guard = WsSessionGuard::new(
        {
            let valid = valid.clone();
            move || valid.load(Ordering::Acquire)
        },
        || async { true },
    )
    .with_revocation_fence({
        let revocation = revocation.clone();
        move |write| {
            let _current = revocation.read().unwrap();
            write();
        }
    });
    let mut server = Server::start(Some(guard)).await;
    let (mut client, conn, queue) = server.connect().await;
    let feed = feed();
    feed.subscribe(conn, &queue, ack).unwrap();
    let taken = stall(&feed).await;
    {
        let _revoking = revocation.write().unwrap();
        valid.store(false, Ordering::Release);
    }
    let frames = read(&mut client, |_| false).await;
    assert_eq!(sequences(&frames), (1..taken).collect::<Vec<_>>());
}

/// The logout commits after the send loop checked the session and before it
/// hands the frame over. Only the check under the fence can see it.
#[tokio::test(flavor = "multi_thread")]
async fn a_frame_is_handed_over_under_the_revocation_fence() {
    let valid = Arc::new(AtomicBool::new(true));
    let logout = Arc::new(AtomicBool::new(false));
    let guard = WsSessionGuard::new(
        {
            let valid = valid.clone();
            move || valid.load(Ordering::Acquire)
        },
        || async { true },
    )
    .with_revocation_fence({
        let logout = logout.clone();
        move |write| {
            if logout.load(Ordering::Acquire) {
                valid.store(false, Ordering::Release);
            }
            write();
        }
    });
    let mut server = Server::start(Some(guard)).await;
    let (mut client, conn, queue) = server.connect().await;
    let feed = feed();
    feed.subscribe(conn, &queue, ack).unwrap();
    read(&mut client, |frame| frame["name"] == "ack").await;
    logout.store(true, Ordering::Release);
    publish(&feed);
    let frames = read(&mut client, |_| false).await;
    assert!(sequences(&frames).is_empty());
    assert_eq!(frames.last().unwrap()["data"]["code"], "REALTIME_AUTH_EXPIRED");
}

/// Another process ends the session. The client does not read, so the send
/// loop waits inside a write and still has to notice.
#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_socket_ends_with_its_session() {
    let current = Arc::new(AtomicBool::new(true));
    let guard = WsSessionGuard::new(|| true, {
        let current = current.clone();
        move || {
            let current = current.clone();
            async move { current.load(Ordering::Acquire) }
        }
    });
    let mut server = Server::start(Some(guard)).await;
    let (mut client, conn, queue) = server.connect().await;
    let feed = feed();
    feed.subscribe(conn, &queue, ack).unwrap();
    let taken = stall(&feed).await;
    assert_eq!(server.manager.client_count(), 1);
    current.store(false, Ordering::Release);
    until(|| (feed.subscriber_count() == 0).then_some(())).await;
    assert_eq!(server.manager.client_count(), 0);
    // It ended in the middle of a frame, so no error could follow.
    let frames = read(&mut client, |_| false).await;
    assert_eq!(sequences(&frames), (1..taken).collect::<Vec<_>>());
    assert!(frames.iter().all(|frame| frame["name"] != "realtime.error"));
}

/// A write ends while a session check is still running, which drops the check.
/// It is repeated before the next frame.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_check_that_a_write_interrupts_is_repeated() {
    let slow = Arc::new(AtomicBool::new(false));
    let ended = Arc::new(AtomicBool::new(false));
    let guard = WsSessionGuard::new(|| true, {
        let (slow, ended) = (slow.clone(), ended.clone());
        move || {
            let (slow, ended) = (slow.clone(), ended.clone());
            async move {
                if slow.load(Ordering::Acquire) && !ended.swap(true, Ordering::AcqRel) {
                    // This check gets no answer before the write ends.
                    std::future::pending::<()>().await;
                }
                !ended.load(Ordering::Acquire)
            }
        }
    });
    let mut server = Server::start(Some(guard)).await;
    let (mut client, conn, queue) = server.connect().await;
    let feed = feed();
    feed.subscribe(conn, &queue, ack).unwrap();
    let taken = stall(&feed).await;
    slow.store(true, Ordering::Release);
    until(|| ended.load(Ordering::Acquire).then_some(())).await;
    // The write ends as soon as the client reads. Four frames still wait.
    let frames = read(&mut client, |_| false).await;
    assert_eq!(sequences(&frames), (1..=taken).collect::<Vec<_>>());
    assert_eq!(frames.last().unwrap()["data"]["code"], "REALTIME_AUTH_EXPIRED");
}

/// Ordinary frames and scoped frames wait for the same slow client.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_client_gets_both_kinds_of_frames_in_turn() {
    let mut server = Server::start(None).await;
    let (mut client, conn, queue) = server.connect().await;
    let feed = feed();
    feed.subscribe(conn, &queue, ack).unwrap();
    let taken = stall(&feed).await;
    for _ in 0..4 {
        let ordinary = aionui_api_types::WebSocketMessage::new("ordinary", Value::Null);
        server.manager.send_to(conn, ordinary);
    }
    let last = |frame: &Value| frame["name"] == "frame" && frame["sequence"] == taken + 4;
    let frames = read(&mut client, last).await;
    let waited: Vec<_> = frames
        .iter()
        .skip_while(|frame| frame["sequence"] != taken)
        .skip(1)
        .map(|frame| frame["name"].as_str().unwrap())
        .collect();
    assert_eq!(waited, ["ordinary", "frame"].repeat(4));
}
