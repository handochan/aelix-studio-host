use super::*;
use crate::protocol::acp_relay::{IncomingFrame, META_KEY, OpenAttempt, STDIO_LINE_LIMIT};
use crate::protocol::acp_transcript::TranscriptCapture;
use crate::protocol::bound_approval::{ApprovalContext, BoundApprovals};
use agent_client_protocol::schema::v1::{RequestId, SessionId};
use aionui_realtime::BroadcastEventBus;
use std::time::Duration;

const NOTIFY: &str = "_aelix/session/fixture/changed";
const CALL: &str = "_aelix/session/fixture/read";
const SOCKET: ConnectionId = ConnectionId(1);

fn connected(notifications: &[&str]) -> RelayConnection {
    let mut relay = RelayConnection::new(true, true);
    relay.approvals = Arc::new(BoundApprovals::new(Some(ApprovalContext::new(
        "owner",
        "conversation",
        Arc::new(BroadcastEventBus::new(16)),
    ))));
    relay.negotiate(
        &serde_json::from_value(
            json!({"protocolVersion":1,"agentInfo":{"name":"aelix-acp","version":"1"},
            "agentCapabilities":{"_meta":{(META_KEY):{"version":1,"requests":[CALL],"notifications":notifications}}}}),
        )
        .unwrap(),
    );
    relay
}

fn admit(relay: &RelayConnection, line: String) -> Vec<IncomingFrame> {
    relay.admit_incoming(line, &TranscriptCapture::default())
}

/// Send one `session/new` and let the peer answer it with `echo`.
fn open(relay: &RelayConnection, echo: impl FnOnce(&str) -> Value) -> (String, OpenAttempt) {
    let mut meta = None;
    let attempt = relay.prepare_open(&mut meta, None);
    let nonce = meta.unwrap()[META_KEY]["bindingId"].as_str().unwrap().to_owned();
    relay.register_test_open(RequestId::Number(1), "session/new", &attempt);
    let reply = json!({"jsonrpc":"2.0","id":1,"result":{"sessionId":"s","_meta":{(META_KEY):echo(&nonce)}}});
    assert_eq!(admit(relay, reply.to_string()).len(), 1);
    (nonce, attempt)
}

fn live() -> (RelayConnection, String) {
    let relay = connected(&[NOTIFY]);
    let (binding, _) = open(
        &relay,
        |nonce| json!({"bindingId":nonce,"requests":[CALL],"notifications":[NOTIFY]}),
    );
    (relay, binding)
}

fn subscribed(relay: &RelayConnection, binding: &str) -> Arc<ScopedQueue> {
    let queue = Arc::new(ScopedQueue::default());
    relay.subscribe(binding, SOCKET, &queue).unwrap();
    assert_eq!(received(&queue)[0]["name"], "conversation.acpExtensionsSubscribed");
    queue
}

fn received(queue: &ScopedQueue) -> Vec<Value> {
    let mut frames = Vec::new();
    loop {
        let mut next = None;
        queue.take(|text| next = Some(serde_json::from_str(&text).unwrap()));
        match next {
            Some(frame) => frames.push(frame),
            None => return frames,
        }
    }
}

fn notification(binding: &str, payload: Value) -> Value {
    json!({"jsonrpc":"2.0","method":NOTIFY,"params":{"sessionId":"s","bindingId":binding,"payload":payload}})
}

fn resync(binding: &str) -> Value {
    json!({"name":"conversation.acpExtensionError","data":{
        "conversationId":"conversation","bindingId":binding,"code":"EXT_RESYNC_REQUIRED"}})
}

#[test]
fn the_echo_binds_before_the_next_line_and_payloads_cross_unread() {
    let relay = connected(&[NOTIFY]);
    let mut meta = None;
    let attempt = relay.prepare_open(&mut meta, None);
    let binding = meta.unwrap()[META_KEY]["bindingId"].as_str().unwrap().to_owned();
    relay.register_test_open(RequestId::Number(1), "session/new", &attempt);
    // Nothing is live before the reply, whatever nonce a frame carries.
    assert!(admit(&relay, notification(&binding, json!({})).to_string()).is_empty());
    assert_eq!(relay.discovery().err(), Some(RelayError::NoLiveTask));
    let reply = json!({"jsonrpc":"2.0","id":1,"result":{"sessionId":"s","_meta":{(META_KEY):{
        "bindingId":binding,"requests":[CALL],"notifications":[NOTIFY]}}}});
    admit(&relay, reply.to_string());
    let queue = Arc::new(ScopedQueue::default());
    relay.subscribe(&binding, SOCKET, &queue).unwrap();
    let payload = json!({"values":[null,"별",{"futureKey":true}],"integer":9007199254740991_i64,"real":1.5e10});
    assert!(admit(&relay, notification(&binding, payload.clone()).to_string()).is_empty());
    // The awaiting caller runs later and changes nothing.
    relay.opened(SessionId::new("another"), attempt, None);
    admit(&relay, notification(&binding, Value::Null).to_string());
    let relayed = |sequence: u64, payload: Value| {
        json!({"name":"conversation.acpExtension","data":{"conversationId":"conversation","bindingId":binding,
            "relaySeq":sequence,"method":NOTIFY,"payload":payload}})
    };
    assert_eq!(
        received(&queue),
        [
            json!({"name":"conversation.acpExtensionsSubscribed",
                "data":{"conversationId":"conversation","bindingId":binding,"relaySeq":0}}),
            relayed(1, payload),
            relayed(2, Value::Null),
        ]
    );
}

#[test]
fn an_open_reply_without_a_valid_echo_leaves_the_relay_unavailable() {
    for echo in [
        |nonce: &str| json!({"bindingId":nonce}),
        |nonce: &str| json!({"bindingId":nonce,"requests":[CALL]}),
        |nonce: &str| json!({"bindingId":nonce,"requests":[CALL,CALL],"notifications":[]}),
        |nonce: &str| json!({"bindingId":nonce,"requests":[CALL],"notifications":[CALL]}),
        |_: &str| json!({"bindingId":"foreign","requests":[CALL],"notifications":[NOTIFY]}),
        |_: &str| json!({"requests":[CALL],"notifications":[NOTIFY]}),
    ] {
        let relay = connected(&[NOTIFY]);
        let (nonce, _attempt) = open(&relay, echo);
        assert_eq!(relay.discovery().err(), Some(RelayError::Unavailable));
        for binding in [nonce.as_str(), "foreign"] {
            let queue = Arc::new(ScopedQueue::default());
            assert_eq!(relay.subscribe(binding, SOCKET, &queue), Err(RelayError::Unavailable));
            admit(&relay, notification(binding, json!({})).to_string());
            assert!(received(&queue).is_empty());
        }
    }
}

#[test]
fn a_binding_without_notifications_has_nothing_to_subscribe_to() {
    // The parent has no children, and the request-only peer never had any.
    for (advertised, lists) in [(&[NOTIFY][..], true), (&[][..], false)] {
        let relay = connected(advertised);
        let (binding, _attempt) = open(&relay, |nonce| {
            let mut echo = json!({"bindingId":nonce});
            if lists {
                echo["requests"] = json!([CALL]);
                echo["notifications"] = json!([]);
            }
            echo
        });
        let discovery = relay.discovery().unwrap();
        assert_eq!(discovery.requests, [CALL]);
        assert!(discovery.notifications.is_empty());
        let queue = Arc::new(ScopedQueue::default());
        assert_eq!(relay.subscribe(&binding, SOCKET, &queue), Err(RelayError::Unavailable));
        assert!(admit(&relay, notification(&binding, json!({})).to_string()).is_empty());
        assert!(received(&queue).is_empty());
    }
}

#[test]
fn frames_of_another_generation_or_an_unlisted_method_leave_no_trace() {
    let (relay, binding) = live();
    let queue = subscribed(&relay, &binding);
    let mut foreign_session = notification(&binding, json!({}));
    foreign_session["params"]["sessionId"] = json!("another");
    let mut unlisted = notification(&binding, json!({}));
    for method in ["_aelix/session/fixture/other", CALL] {
        unlisted["method"] = json!(method);
        admit(&relay, unlisted.to_string());
    }
    for frame in [notification("retired", json!({})), foreign_session] {
        admit(&relay, frame.to_string());
    }
    assert!(received(&queue).is_empty());
    admit(&relay, notification(&binding, json!({"kept":true})).to_string());
    assert_eq!(received(&queue)[0]["data"]["relaySeq"], 1);
}

#[test]
fn a_frame_that_cannot_be_relayed_whole_ends_the_subscription_once() {
    let valid = |binding: &str| notification(binding, json!({"value":1}));
    let with = |binding: &str, pointer: &str, key: &str, value: Value| {
        let mut frame = valid(binding);
        frame.pointer_mut(pointer).unwrap()[key] = value;
        frame.to_string()
    };
    let without = |binding: &str, key: &str| {
        let mut frame = valid(binding);
        frame["params"].as_object_mut().unwrap().remove(key);
        frame.to_string()
    };
    let nested = |depth: usize| format!("{}1{}", "[".repeat(depth), "]".repeat(depth));
    type Malformed<'a> = Box<dyn Fn(&str) -> String + 'a>;
    let malformed: Vec<Malformed> = vec![
        Box::new(|binding| with(binding, "", "extra", json!(1))),
        Box::new(|binding| with(binding, "", "id", Value::Null)),
        Box::new(|binding| with(binding, "", "id", json!("request"))),
        Box::new(|binding| with(binding, "", "jsonrpc", json!("1.0"))),
        Box::new(|binding| with(binding, "/params", "extra", json!(1))),
        Box::new(|binding| with(binding, "/params", "sessionId", json!(1))),
        Box::new(|binding| with(binding, "", "params", json!([]))),
        Box::new(|binding| without(binding, "bindingId")),
        Box::new(|binding| without(binding, "payload")),
        Box::new(|binding| {
            valid(binding)
                .to_string()
                .replace("\"value\":1", "\"value\":1,\"value\":2")
        }),
        Box::new(|binding| {
            valid(binding)
                .to_string()
                .replace("\"value\":1", "\"value\":9007199254740992")
        }),
        Box::new(move |binding| valid(binding).to_string().replace("1}", &format!("{}}}", nested(32)))),
        Box::new(|_| "not json".into()),
        Box::new(|_| "x".repeat(STDIO_LINE_LIMIT + 1)),
        Box::new(|binding| format!("[{}]", valid(binding))),
    ];
    for (case, line) in malformed.iter().enumerate() {
        let (relay, binding) = live();
        let queue = subscribed(&relay, &binding);
        admit(&relay, valid(&binding).to_string());
        assert_eq!(received(&queue).len(), 1);
        for _ in 0..2 {
            admit(&relay, line(&binding));
        }
        admit(&relay, valid(&binding).to_string());
        assert_eq!(received(&queue), [resync(&binding)], "case {case}");
        // The binding itself is intact.
        subscribed(&relay, &binding);
    }
}

#[test]
fn the_frame_limit_counts_the_line_as_the_agent_wrote_it() {
    for (over, delivered) in [(0, 1), (1, 0)] {
        for bytes in [EXT_FRAME_LIMIT - 1, EXT_FRAME_LIMIT] {
            let (relay, binding) = live();
            let queue = subscribed(&relay, &binding);
            // ACP writes ", " and ": " separators and raw UTF-8.
            let head = format!(
                r#"{{"jsonrpc": "2.0", "method": "{NOTIFY}", "params": {{"sessionId": "s", "bindingId": "{binding}", "payload": {{"value": "별"#
            );
            let tail = r#""}}}"#;
            let bytes = if over == 1 { EXT_FRAME_LIMIT + 1 } else { bytes };
            let line = format!("{head}{}{tail}", "x".repeat(bytes - head.len() - tail.len()));
            assert_eq!(line.len(), bytes);
            admit(&relay, line);
            let frames = received(&queue);
            assert_eq!(frames.len(), 1);
            assert_eq!(
                frames[0]["name"] == "conversation.acpExtension",
                delivered == 1,
                "{bytes}"
            );
            if delivered == 0 {
                assert_eq!(frames, [resync(&binding)]);
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_binding_relays_a_burst_of_sixty_and_thirty_per_second() {
    let (relay, binding) = live();
    let queue = subscribed(&relay, &binding);
    let send = |count: usize| {
        let mut frames = Vec::new();
        for _ in 0..count {
            admit(&relay, notification(&binding, json!({})).to_string());
            frames.extend(received(&queue));
        }
        frames
    };
    let burst = send(60);
    assert_eq!(burst.len(), 60);
    assert_eq!(burst[59]["data"]["relaySeq"], 60);
    // The lost frame takes no number, so the next ACK is still consistent.
    assert_eq!(send(2), [resync(&binding)]);
    tokio::time::advance(Duration::from_millis(1000)).await;
    relay.subscribe(&binding, SOCKET, &queue).unwrap();
    assert_eq!(received(&queue)[0]["data"]["relaySeq"], 60);
    let refilled = send(31);
    assert_eq!(refilled.len(), 31);
    assert_eq!(refilled[29]["data"]["relaySeq"], 90);
    assert_eq!(refilled[30], resync(&binding));
}

#[test]
fn a_replaced_binding_withdraws_what_waits_and_starts_a_new_sequence() {
    let end: [fn(&RelayConnection); 3] = [
        |relay| drop(relay.prepare_open(&mut None, None)),
        RelayConnection::invalidate,
        RelayConnection::disconnected,
    ];
    for end in end {
        let (relay, old) = live();
        let queue = subscribed(&relay, &old);
        admit(&relay, notification(&old, json!({})).to_string());
        end(&relay);
        admit(&relay, notification(&old, json!({})).to_string());
        assert!(received(&queue).is_empty());
        let (new, _attempt) = open(
            &relay,
            |nonce| json!({"bindingId":nonce,"requests":[CALL],"notifications":[NOTIFY]}),
        );
        assert_ne!(new, old);
        // The same session is open again, yet the old nonce stays dead.
        admit(&relay, notification(&old, json!({})).to_string());
        assert_eq!(relay.subscribe(&old, SOCKET, &queue), Err(RelayError::StaleBinding));
        relay.subscribe(&new, SOCKET, &queue).unwrap();
        admit(&relay, notification(&new, json!({})).to_string());
        let frames = received(&queue);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0]["data"]["relaySeq"], 0);
        assert_eq!(frames[1]["data"]["bindingId"], new);
        assert_eq!(frames[1]["data"]["relaySeq"], 1);
    }
}

#[test]
fn a_late_reply_of_an_earlier_open_binds_nothing() {
    let relay = connected(&[NOTIFY]);
    let mut meta = None;
    let first = relay.prepare_open(&mut meta, None);
    let old = meta.take().unwrap()[META_KEY]["bindingId"].clone();
    relay.register_test_open(RequestId::Number(1), "session/new", &first);
    let second = relay.prepare_open(&mut meta, None);
    relay.register_test_open(RequestId::Number(2), "session/new", &second);
    let reply = |id: i64, nonce: &Value| {
        json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":"s","_meta":{(META_KEY):{
            "bindingId":nonce,"requests":[CALL],"notifications":[NOTIFY]}}}})
        .to_string()
    };
    admit(&relay, reply(1, &old));
    assert_eq!(relay.discovery().err(), Some(RelayError::NoLiveTask));
    let new = meta.unwrap()[META_KEY]["bindingId"].clone();
    admit(&relay, reply(2, &new));
    assert_eq!(relay.discovery().unwrap().binding_id, new);
}

/// The reader that admits the reply runs outside the span of the caller, and
/// a lost subscription has to be explained without a payload.
#[tokio::test]
async fn binding_and_loss_are_logged_with_their_conversation() {
    use std::io::Write;
    const ALONE: &str = "HOST73_LOG_TEST_CHILD";
    if std::env::var_os(ALONE).is_none() {
        // Tests that run beside this one can hide log lines from it.
        let name = concat!(module_path!(), "::binding_and_loss_are_logged_with_their_conversation");
        let mut child = aionui_runtime::Builder::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", name.split_once("::").unwrap().1])
            .env(ALONE, "1");
        let output = child.output().await.unwrap();
        let shown = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && shown.contains("1 passed"), "{shown}");
        return;
    }
    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);
    impl Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        let relay = connected(&[NOTIFY]);
        let open = |id: i64, echo: fn(&Value) -> Value| {
            let mut meta = None;
            let caller = tracing::info_span!("open", conversation_id = "conversation");
            let attempt = caller.in_scope(|| relay.prepare_open(&mut meta, None));
            relay.register_test_open(RequestId::Number(id), "session/new", &attempt);
            let nonce = meta.unwrap()[META_KEY]["bindingId"].clone();
            let result = json!({"sessionId":"s","_meta":{(META_KEY):echo(&nonce)}});
            admit(&relay, json!({"jsonrpc":"2.0","id":id,"result":result}).to_string());
            (nonce, attempt)
        };
        let (_, _refused) = open(1, |nonce| json!({"bindingId":nonce}));
        let (binding, _opened) = open(
            2,
            |nonce| json!({"bindingId":nonce,"requests":[CALL],"notifications":[NOTIFY]}),
        );
        let _queue = subscribed(&relay, binding.as_str().unwrap());
        admit(&relay, "private-canary".into());
    });
    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    let line = |text: &str| {
        log.lines()
            .find(|line| line.contains(text))
            .unwrap_or_else(|| panic!("{log}"))
    };
    for phase in ["binding echo was refused", "binding opened"] {
        assert!(line(phase).contains("conversation_id=\"conversation\""), "{log}");
    }
    let lost = line("subscription lost");
    for field in [
        "conversation_id=conversation",
        "conn_id=",
        "reason=\"unreadable input\"",
    ] {
        assert!(lost.contains(field), "{lost}");
    }
    assert!(!log.contains("private-canary"));
}

#[test]
fn a_reply_that_nobody_waits_for_opens_nothing() {
    let relay = connected(&[NOTIFY]);
    let mut meta = None;
    let attempt = relay.prepare_open(&mut meta, None);
    let nonce = meta.unwrap()[META_KEY]["bindingId"].clone();
    relay.register_test_open(RequestId::Number(1), "session/new", &attempt);
    drop(attempt);
    let reply = json!({"jsonrpc":"2.0","id":1,"result":{"sessionId":"s","_meta":{(META_KEY):{
        "bindingId":nonce,"requests":[CALL],"notifications":[NOTIFY]}}}});
    admit(&relay, reply.to_string());
    assert_eq!(relay.discovery().err(), Some(RelayError::NoLiveTask));
    assert_eq!(relay.binding_id(), None);
}

#[test]
fn a_task_without_a_conversation_offers_no_notifications() {
    // A team member has no approval context and keeps the request-only relay.
    let relay = RelayConnection::new(true, false);
    assert!(!relay.offers_notifications());
    assert!(!RelayConnection::new(false, true).offers_notifications());
    assert!(connected(&[]).offers_notifications());
}

/// Two windows share one reader. One of them takes a frame now and then, so
/// it never loses its subscription and never catches up.
#[tokio::test(start_paused = true)]
async fn a_slow_socket_does_not_set_the_pace_of_the_reader() {
    let (relay, binding) = live();
    let queue = subscribed(&relay, &binding);
    let relay = Arc::new(relay);
    let fill = || {
        while relay.backlog() < Pace::BACKLOG {
            let session = relay.session.lock().unwrap();
            let feed = session.binding.as_ref().unwrap().feed.as_ref().unwrap();
            feed.publish("fixture", json!({}));
        }
    };
    let link = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(60)).await;
            queue.take(|_| ());
        }
    });
    let mut pace = Pace::new(relay.clone());
    let started = Instant::now();
    for _ in 0..200 {
        fill();
        pace.let_sockets_send().await;
    }
    assert!(
        started.elapsed() < Duration::from_millis(150),
        "{:?}",
        started.elapsed()
    );

    // After a quiet second it can wait for a burst again, but not for a
    // socket that takes nothing at all.
    link.abort();
    tokio::time::sleep(Duration::from_secs(1)).await;
    fill();
    let started = Instant::now();
    pace.let_sockets_send().await;
    let paused = started.elapsed().as_millis();
    assert!((90..=110).contains(&paused), "{paused} ms");
}
