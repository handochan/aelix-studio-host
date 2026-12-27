use std::sync::Arc;
use std::{
    future::{Future, poll_fn},
    pin::Pin,
    task::Poll,
    time::Duration,
};

use aionui_api_types::WebSocketMessage;
use aionui_common::WsSessionGuard;
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use axum::extract::{Extension, WebSocketUpgrade};
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use futures_util::{Sink, SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::manager::{TokenValidator, WebSocketManager};
use crate::router::MessageRouter;
use crate::scoped::ScopedQueue;
use crate::types::{ConnectionId, PER_CONNECTION_BUFFER, RealtimeError, WebSocketCloseCode, WsOutbound};

/// Extracts a JWT token from WebSocket upgrade request headers.
///
/// Injected by `aionui-app` — wraps `aionui_auth::extract_token_from_ws_headers`
/// so that `aionui-realtime` does not depend on `aionui-auth` directly.
pub type TokenExtractor = Arc<dyn Fn(&HeaderMap) -> Option<String> + Send + Sync>;

/// Resolves a verified JWT token to the active internal user ID it represents.
pub type TokenUserResolver = Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = Option<String>> + Send>> + Send + Sync>;

/// Shared state required by the WebSocket upgrade handler.
#[derive(Clone)]
pub struct WsHandlerState {
    pub manager: Arc<WebSocketManager>,
    pub router: Arc<dyn MessageRouter>,
    pub token_validator: TokenValidator,
    pub token_user_resolver: TokenUserResolver,
    pub token_extractor: TokenExtractor,
}

/// Axum handler for HTTP → WebSocket upgrade.
///
/// Extracts a JWT token from the request headers, validates it,
/// and upgrades the connection to WebSocket on success.
/// On authentication failure, sends `realtime.error` and closes with 1008.
///
/// When the token is carried via `Sec-WebSocket-Protocol`, the server
/// echoes the protocol header back so the client handshake succeeds.
pub async fn ws_upgrade_handler(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    session: Option<Extension<WsSessionGuard>>,
    axum::extract::State(state): axum::extract::State<WsHandlerState>,
) -> impl IntoResponse {
    let token = (state.token_extractor)(&headers);

    // Echo Sec-WebSocket-Protocol so clients using it for auth
    // receive a valid subprotocol negotiation response.
    let ws = if let Some(protocol) = headers
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_owned())
    {
        ws.protocols([protocol])
    } else {
        ws
    };

    ws.on_upgrade(move |socket| async move {
        handle_socket(socket, token, state, session.map(|Extension(guard)| guard)).await;
    })
}

/// Post-upgrade connection handler.
///
/// Validates the token, registers the client, spawns send/recv loops.
async fn handle_socket(
    socket: WebSocket,
    token: Option<String>,
    state: WsHandlerState,
    session: Option<WsSessionGuard>,
) {
    let Some(token) = token else {
        send_realtime_error_and_close(socket, RealtimeError::AuthMissing, "authentication required").await;
        return;
    };

    if !(state.token_validator)(&token) {
        send_realtime_error_and_close(socket, RealtimeError::AuthExpired, "authentication failed").await;
        return;
    }

    let Some(user_id) = (state.token_user_resolver)(token.clone()).await else {
        send_realtime_error_and_close(socket, RealtimeError::AuthExpired, "authentication failed").await;
        return;
    };

    let (tx, rx) = mpsc::channel::<WsOutbound>(PER_CONNECTION_BUFFER);
    let conn_id = state.manager.add_client_for_user(user_id.clone(), token, tx);
    let scoped = state.manager.scoped_queue(conn_id).unwrap_or_default();

    info!(%conn_id, user_id = %user_id, "websocket connection established");

    let (ws_sender, ws_receiver) = socket.split();

    let mut send_handle = tokio::spawn(send_loop(conn_id, rx, scoped, ws_sender, session.clone()));
    tokio::select! {
        _ = &mut send_handle => {},
        _ = recv_loop(conn_id, &user_id, ws_receiver, &state, session.as_ref()) => {
            send_handle.abort();
        }
    }
    state.manager.remove_client(conn_id);
    // Let stateful routers release per-connection state (e.g. fs subscriptions).
    state.router.on_disconnect(conn_id);
    info!(%conn_id, user_id = %user_id, "websocket connection closed");
}

/// Send a realtime boundary error event, then close with 1008.
async fn send_realtime_error_and_close(mut socket: WebSocket, error: RealtimeError, reason: &str) {
    if let Ok(text) = serde_json::to_string(&error.into_event()) {
        let _ = socket.send(Message::Text(text.into())).await;
    }
    let close = Message::Close(Some(CloseFrame {
        code: WebSocketCloseCode::PolicyViolation.as_u16(),
        reason: reason.into(),
    }));
    let _ = socket.send(close).await;
}

// -------------------------------------------------------------------
// Send loop
// -------------------------------------------------------------------

type WsSender = futures_util::stream::SplitSink<WebSocket, Message>;

/// Reads `WsOutbound` from the per-connection channel and frames from the
/// scoped queue, and forwards them to the WebSocket sink.
async fn send_loop(
    conn_id: ConnectionId,
    mut rx: mpsc::Receiver<WsOutbound>,
    scoped: Arc<ScopedQueue>,
    mut sender: WsSender,
    session: Option<WsSessionGuard>,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let aborted = scoped.aborted();
    tokio::pin!(aborted);
    // Neither queue may starve the other on a slow link.
    let mut scoped_next = true;
    // A write that ends drops the session check that ran beside it.
    let mut unchecked = false;
    loop {
        let outgoing = tokio::select! {
            // A due session check comes before the next queued frame.
            biased;
            () = &mut aborted => {
                warn!(%conn_id, "closing a socket that cannot take a resync notice");
                break;
            }
            () = async {
                if !unchecked {
                    interval.tick().await;
                }
            }, if session.is_some() => {
                unchecked = false;
                if let Some(guard) = &session
                    && !guard.recheck().await
                {
                    close_expired_session(&mut sender).await;
                    break;
                }
                continue;
            },
            () = scoped.ready(), if scoped_next => None,
            msg = rx.recv() => match msg {
                Some(outbound) => Some(outbound),
                None => break,
            },
            () = scoped.ready(), if !scoped_next => None,
        };
        scoped_next = outgoing.is_some();
        if session.as_ref().is_some_and(|guard| !guard.valid()) {
            close_expired_session(&mut sender).await;
            break;
        }
        let close = matches!(outgoing, Some(WsOutbound::Close(..) | WsOutbound::TextThenClose(..)));
        // A stalled socket must not hold back the end of its connection.
        let sent = tokio::select! {
            biased;
            () = &mut aborted => {
                warn!(%conn_id, "closing a stalled socket that cannot take a resync notice");
                break;
            }
            () = session_ended(&mut interval, &mut unchecked, session.as_ref()) => {
                // Its error cannot follow a frame that is still on its way.
                info!(%conn_id, "closing a stalled socket whose session ended");
                break;
            }
            sent = async {
                match outgoing {
                    Some(outbound) => send_outbound(&mut sender, outbound).await,
                    None => send_scoped(&mut sender, &scoped, session.as_ref()).await,
                }
            } => sent,
        };
        if sent.is_err() {
            debug!(%conn_id, "send loop: socket write failed, exiting");
            break;
        }
        if close {
            break;
        }
    }
}

/// Resolves once a browser session is no longer valid. If this is dropped
/// during a check, `unchecked` stays set.
async fn session_ended(interval: &mut tokio::time::Interval, unchecked: &mut bool, session: Option<&WsSessionGuard>) {
    let Some(session) = session else {
        return std::future::pending().await;
    };
    loop {
        interval.tick().await;
        *unchecked = true;
        if !session.recheck().await {
            return;
        }
        *unchecked = false;
    }
}

async fn send_outbound(sender: &mut WsSender, outbound: WsOutbound) -> Result<(), axum::Error> {
    let close = |code: WebSocketCloseCode, reason: String| {
        Message::Close(Some(CloseFrame {
            code: code.as_u16(),
            reason: reason.into(),
        }))
    };
    match outbound {
        WsOutbound::Text(text) => sender.send(Message::Text(text.into())).await,
        WsOutbound::Close(code, reason) => sender.send(close(code, reason)).await,
        WsOutbound::TextThenClose(text, code, reason) => {
            sender.send(Message::Text(text.into())).await?;
            sender.send(close(code, reason)).await
        }
    }
}

/// Send one scoped frame. The hand-off runs under the token issuer's
/// revocation fence and the queue's lock, so a logout, a closed binding or an
/// unsubscribe comes either before it, and the frame is never sent, or after
/// it. Each write to the socket runs under the fence as well, so an ended
/// session stops a frame that is still being written.
async fn send_scoped(
    sender: &mut WsSender,
    scoped: &ScopedQueue,
    session: Option<&WsSessionGuard>,
) -> Result<(), axum::Error> {
    let fenced = |mut write: &mut dyn FnMut()| match session {
        Some(guard) => guard.while_current(&mut write),
        None => write(),
    };
    poll_fn(|cx| Pin::new(&mut *sender).poll_ready(cx)).await?;
    let mut handed = None;
    fenced(&mut || scoped.take(|text| handed = Some(Pin::new(&mut *sender).start_send(Message::Text(text)))));
    // Nothing to send: the frame was withdrawn, or the session ended, which
    // the send loop reports to the client.
    let Some(handed) = handed else { return Ok(()) };
    handed?;
    poll_fn(|cx| {
        let mut flushed = Poll::Ready(Err(axum::Error::new("session ended during a write")));
        fenced(&mut || flushed = Pin::new(&mut *sender).poll_flush(cx));
        flushed
    })
    .await
}

/// How long a client may take to receive the notice of its ended session.
const CLOSE_LIMIT: Duration = Duration::from_secs(5);

async fn close_expired_session(sender: &mut (impl Sink<Message> + Unpin)) {
    let notice = async {
        if let Ok(text) = serde_json::to_string(&RealtimeError::AuthExpired.into_event()) {
            let _ = sender.send(Message::Text(text.into())).await;
        }
        let _ = sender
            .send(Message::Close(Some(CloseFrame {
                code: WebSocketCloseCode::PolicyViolation.as_u16(),
                reason: "session expired".into(),
            })))
            .await;
    };
    // The connection ends with or without it.
    let _ = tokio::time::timeout(CLOSE_LIMIT, notice).await;
}

// -------------------------------------------------------------------
// Receive loop
// -------------------------------------------------------------------

/// How long the receive loop leaves the end of a connection to the send loop
/// after a failed session check. The send loop checks every second, so within
/// this time the client gets the session error and the close frame.
const SESSION_END_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Reads messages from the WebSocket stream, parses JSON, routes.
async fn recv_loop(
    conn_id: ConnectionId,
    user_id: &str,
    mut receiver: futures_util::stream::SplitStream<WebSocket>,
    state: &WsHandlerState,
    session: Option<&WsSessionGuard>,
) {
    while let Some(result) = receiver.next().await {
        if let Some(guard) = session
            && !guard.recheck().await
        {
            tokio::time::sleep(SESSION_END_GRACE).await;
            // The send loop's own check can succeed, for example when only this
            // database read failed. The client then reconnects and is checked again.
            break;
        }
        let msg = match result {
            Ok(m) => m,
            Err(e) => {
                debug!(%conn_id, error = %e, "recv error, closing");
                break;
            }
        };

        match msg {
            Message::Text(text) => {
                handle_text_message(conn_id, user_id, &text, state);
            }
            Message::Close(_) => {
                debug!(%conn_id, "received close frame");
                break;
            }
            // Ping/Pong at the WebSocket protocol level are handled
            // automatically by axum/tungstenite. Binary frames are ignored.
            _ => {}
        }
    }
}

/// Process a text message: parse JSON, dispatch to built-in or router.
fn handle_text_message(conn_id: ConnectionId, user_id: &str, text: &str, state: &WsHandlerState) {
    let parsed: Result<WebSocketMessage<Value>, _> = serde_json::from_str(text);

    let msg = match parsed {
        Ok(m) => m,
        Err(_) => {
            send_error_response(state, conn_id);
            return;
        }
    };

    if msg.name.trim().is_empty() {
        send_error_response(state, conn_id);
        return;
    }

    match msg.name.as_str() {
        "pong" => {
            state.manager.update_last_ping(conn_id);
        }
        "subscribe-show-open" => {
            handle_subscribe_show_open(state, conn_id, msg.data);
        }
        name => {
            if !state.router.route(conn_id, user_id, name, msg.data) {
                send_realtime_error(state, conn_id, RealtimeError::UnsupportedMessage);
            }
        }
    }
}

/// Send an error response for invalid message format.
fn send_error_response(state: &WsHandlerState, conn_id: ConnectionId) {
    send_realtime_error(state, conn_id, RealtimeError::InvalidMessage);
}

fn send_realtime_error(state: &WsHandlerState, conn_id: ConnectionId, error: RealtimeError) {
    state.manager.send_to(conn_id, error.into_event());
}

/// Handle `subscribe-show-open`: reply with `show-open-request`.
///
/// The inbound `data` is the @office-ai/platform bridge envelope
/// `{ id, data: <user-params> }`. The renderer awaits a callback whose event
/// name embeds `id` (`subscribe.callback-show-open<id>`), so we must echo it
/// back; without it, the frontend's `useDirectorySelection` hook builds the
/// wrong callback name and the original `invoke()` Promise never resolves.
///
/// `isFileMode` is `true` when `properties` contains `openFile`
/// but NOT `openDirectory`.
fn handle_subscribe_show_open(state: &WsHandlerState, conn_id: ConnectionId, data: Value) {
    let id = data.get("id").and_then(|v| v.as_str()).unwrap_or("").to_owned();
    let inner = data.get("data").unwrap_or(&Value::Null);

    let properties = inner
        .get("properties")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let has_open_file = properties.iter().any(|v| v.as_str() == Some("openFile"));
    let has_open_directory = properties.iter().any(|v| v.as_str() == Some("openDirectory"));

    let is_file_mode = has_open_file && !has_open_directory;

    let response = WebSocketMessage::new(
        "show-open-request",
        json!({
            "id": id,
            "properties": properties,
            "isFileMode": is_file_mode,
        }),
    );

    state.manager.send_to(conn_id, response);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_state(manager: Arc<WebSocketManager>) -> WsHandlerState {
        WsHandlerState {
            manager,
            router: Arc::new(crate::router::NoopMessageRouter),
            token_validator: Arc::new(|_| true),
            token_user_resolver: Arc::new(|_| Box::pin(async { Some("system_default_user".into()) })),
            token_extractor: Arc::new(|_| None),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_notice_of_an_ended_session_has_a_time_limit() {
        // A client that takes nothing.
        let mut sink = Box::pin(futures_util::sink::unfold((), |(), _: Message| {
            std::future::pending::<Result<(), axum::Error>>()
        }));
        tokio::time::timeout(2 * CLOSE_LIMIT, close_expired_session(&mut sink))
            .await
            .expect("the connection stays open");
    }

    fn assert_invalid_message_error(text: &str) {
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["name"], "realtime.error");
        assert_eq!(parsed["data"]["code"], "REALTIME_INVALID_MESSAGE");
        assert!(parsed["data"]["message"].is_string());
        assert_eq!(parsed["data"]["recoverable"], true);
        assert_eq!(
            parsed["data"]["details"]["expected"],
            r#"{ "name": "event-name", "data": {...} }"#
        );
    }

    fn assert_unsupported_message_error(text: &str) {
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["name"], "realtime.error");
        assert_eq!(parsed["data"]["code"], "REALTIME_UNSUPPORTED_MESSAGE");
        assert_eq!(parsed["data"]["recoverable"], true);
        assert!(parsed["data"]["message"].is_string());
        assert!(parsed["data"]["details"].is_object());
    }

    #[test]
    fn subscribe_show_open_file_mode() {
        let manager = Arc::new(WebSocketManager::new());
        let (tx, mut rx) = mpsc::channel(PER_CONNECTION_BUFFER);
        let conn_id = manager.add_client("tok".into(), tx);
        let state = test_state(manager);

        let data = json!({"id": "abc123", "data": {"properties": ["openFile"]}});
        handle_subscribe_show_open(&state, conn_id, data);

        let msg = rx.try_recv().unwrap();
        match msg {
            WsOutbound::Text(text) => {
                let parsed: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(parsed["name"], "show-open-request");
                assert_eq!(parsed["data"]["id"], "abc123");
                assert_eq!(parsed["data"]["isFileMode"], true);
                assert_eq!(parsed["data"]["properties"], json!(["openFile"]));
            }
            _ => panic!("expected Text"),
        }
    }

    #[test]
    fn subscribe_show_open_directory_mode() {
        let manager = Arc::new(WebSocketManager::new());
        let (tx, mut rx) = mpsc::channel(PER_CONNECTION_BUFFER);
        let conn_id = manager.add_client("tok".into(), tx);
        let state = test_state(manager);

        let data = json!({"id": "dir1", "data": {"properties": ["openDirectory"]}});
        handle_subscribe_show_open(&state, conn_id, data);

        let msg = rx.try_recv().unwrap();
        match msg {
            WsOutbound::Text(text) => {
                let parsed: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(parsed["data"]["id"], "dir1");
                assert_eq!(parsed["data"]["isFileMode"], false);
            }
            _ => panic!("expected Text"),
        }
    }

    #[test]
    fn subscribe_show_open_mixed_mode() {
        let manager = Arc::new(WebSocketManager::new());
        let (tx, mut rx) = mpsc::channel(PER_CONNECTION_BUFFER);
        let conn_id = manager.add_client("tok".into(), tx);
        let state = test_state(manager);

        let data = json!({"id": "mixed", "data": {"properties": ["openFile", "openDirectory"]}});
        handle_subscribe_show_open(&state, conn_id, data);

        let msg = rx.try_recv().unwrap();
        match msg {
            WsOutbound::Text(text) => {
                let parsed: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(parsed["data"]["id"], "mixed");
                assert_eq!(parsed["data"]["isFileMode"], false);
            }
            _ => panic!("expected Text"),
        }
    }

    #[test]
    fn subscribe_show_open_empty_properties() {
        let manager = Arc::new(WebSocketManager::new());
        let (tx, mut rx) = mpsc::channel(PER_CONNECTION_BUFFER);
        let conn_id = manager.add_client("tok".into(), tx);
        let state = test_state(manager);

        let data = json!({"id": "empty", "data": {"properties": []}});
        handle_subscribe_show_open(&state, conn_id, data);

        let msg = rx.try_recv().unwrap();
        match msg {
            WsOutbound::Text(text) => {
                let parsed: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(parsed["data"]["id"], "empty");
                assert_eq!(parsed["data"]["isFileMode"], false);
            }
            _ => panic!("expected Text"),
        }
    }

    #[test]
    fn subscribe_show_open_missing_properties() {
        let manager = Arc::new(WebSocketManager::new());
        let (tx, mut rx) = mpsc::channel(PER_CONNECTION_BUFFER);
        let conn_id = manager.add_client("tok".into(), tx);
        let state = test_state(manager);

        handle_subscribe_show_open(&state, conn_id, json!({"id": "noprops", "data": {}}));

        let msg = rx.try_recv().unwrap();
        match msg {
            WsOutbound::Text(text) => {
                let parsed: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(parsed["data"]["id"], "noprops");
                assert_eq!(parsed["data"]["isFileMode"], false);
                assert_eq!(parsed["data"]["properties"], json!([]));
            }
            _ => panic!("expected Text"),
        }
    }

    #[test]
    fn subscribe_show_open_missing_id_falls_back_to_empty_string() {
        let manager = Arc::new(WebSocketManager::new());
        let (tx, mut rx) = mpsc::channel(PER_CONNECTION_BUFFER);
        let conn_id = manager.add_client("tok".into(), tx);
        let state = test_state(manager);

        handle_subscribe_show_open(&state, conn_id, json!({}));

        let msg = rx.try_recv().unwrap();
        match msg {
            WsOutbound::Text(text) => {
                let parsed: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(parsed["data"]["id"], "");
                assert_eq!(parsed["data"]["isFileMode"], false);
                assert_eq!(parsed["data"]["properties"], json!([]));
            }
            _ => panic!("expected Text"),
        }
    }

    #[test]
    fn text_message_pong_updates_last_ping() {
        let manager = Arc::new(WebSocketManager::new());
        let (tx, _rx) = mpsc::channel(PER_CONNECTION_BUFFER);
        let conn_id = manager.add_client("tok".into(), tx);
        let state = test_state(manager);

        std::thread::sleep(std::time::Duration::from_millis(5));

        handle_text_message(conn_id, "user-1", r#"{"name":"pong","data":{}}"#, &state);
        // No panic = success (update_last_ping was called)
    }

    #[test]
    fn text_message_invalid_json_sends_error() {
        let manager = Arc::new(WebSocketManager::new());
        let (tx, mut rx) = mpsc::channel(PER_CONNECTION_BUFFER);
        let conn_id = manager.add_client("tok".into(), tx);
        let state = test_state(manager);

        handle_text_message(conn_id, "user-1", "not json", &state);

        let msg = rx.try_recv().unwrap();
        match msg {
            WsOutbound::Text(text) => {
                assert_invalid_message_error(&text);
            }
            _ => panic!("expected error text"),
        }
    }

    #[test]
    fn text_message_missing_fields_sends_error() {
        let manager = Arc::new(WebSocketManager::new());
        let (tx, mut rx) = mpsc::channel(PER_CONNECTION_BUFFER);
        let conn_id = manager.add_client("tok".into(), tx);
        let state = test_state(manager);

        handle_text_message(conn_id, "user-1", r#"{"foo":"bar"}"#, &state);

        let msg = rx.try_recv().unwrap();
        match msg {
            WsOutbound::Text(text) => {
                assert_invalid_message_error(&text);
            }
            _ => panic!("expected error text"),
        }
    }

    #[test]
    fn text_message_empty_name_sends_error() {
        let manager = Arc::new(WebSocketManager::new());
        let (tx, mut rx) = mpsc::channel(PER_CONNECTION_BUFFER);
        let conn_id = manager.add_client("tok".into(), tx);
        let state = test_state(manager);

        handle_text_message(conn_id, "user-1", r#"{"name":"","data":{}}"#, &state);

        let msg = rx.try_recv().unwrap();
        match msg {
            WsOutbound::Text(text) => {
                assert_invalid_message_error(&text);
            }
            _ => panic!("expected error text"),
        }
    }

    #[test]
    fn text_message_routes_unknown_to_router() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct TestRouter {
            called: AtomicBool,
        }
        impl MessageRouter for TestRouter {
            fn route(&self, _conn_id: ConnectionId, _user_id: &str, _name: &str, _data: Value) -> bool {
                self.called.store(true, Ordering::Relaxed);
                true
            }
        }

        let manager = Arc::new(WebSocketManager::new());
        let (tx, _rx) = mpsc::channel(PER_CONNECTION_BUFFER);
        let conn_id = manager.add_client("tok".into(), tx);

        let router = Arc::new(TestRouter {
            called: AtomicBool::new(false),
        });
        let state = WsHandlerState {
            manager,
            router: router.clone(),
            token_validator: Arc::new(|_| true),
            token_user_resolver: Arc::new(|_| Box::pin(async { Some("system_default_user".into()) })),
            token_extractor: Arc::new(|_| None),
        };

        handle_text_message(
            conn_id,
            "user-1",
            r#"{"name":"conversation.send-message","data":{"text":"hi"}}"#,
            &state,
        );

        assert!(router.called.load(Ordering::Relaxed));
    }

    #[test]
    fn text_message_unhandled_by_router_sends_unsupported_error() {
        let manager = Arc::new(WebSocketManager::new());
        let (tx, mut rx) = mpsc::channel(PER_CONNECTION_BUFFER);
        let conn_id = manager.add_client("tok".into(), tx);
        let state = test_state(manager);

        handle_text_message(
            conn_id,
            "user-1",
            r#"{"name":"conversation.send-message","data":{"text":"hi"}}"#,
            &state,
        );

        let msg = rx.try_recv().unwrap();
        match msg {
            WsOutbound::Text(text) => {
                assert_unsupported_message_error(&text);
            }
            _ => panic!("expected unsupported message error"),
        }
    }

    #[test]
    fn error_response_to_disconnected_client_is_noop() {
        let manager = Arc::new(WebSocketManager::new());
        let (tx, rx) = mpsc::channel(PER_CONNECTION_BUFFER);
        let conn_id = manager.add_client("tok".into(), tx);
        drop(rx); // close channel

        let state = test_state(manager.clone());

        // Should not panic — client will be removed
        send_error_response(&state, conn_id);
        assert_eq!(manager.client_count(), 0);
    }
}
