use super::*;
use crate::protocol::acp_relay::{META_KEY, RelayConnection};
use aionui_realtime::BroadcastEventBus;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const SELECT: &str = "_aelix/session/selections/set";
const OVERRIDE: &str = "_aelix/session/extensions/overrides/set";

fn admission() -> RelayWriteAdmission {
    RelayWriteAdmission::new(None, Instant::now() + TTL, |write| write())
}

fn connected() -> RelayConnection {
    let mut relay = RelayConnection::new(true, true);
    relay.approvals = Arc::new(BoundApprovals::new(Some(ApprovalContext::new(
        "owner",
        "conversation",
        Arc::new(BroadcastEventBus::new(16)),
    ))));
    relay.negotiate(&serde_json::from_value(json!({"protocolVersion":1,"agentInfo":{"name":"aelix-acp","version":"1"},
        "agentCapabilities":{"_meta":{(META_KEY):{"version":1,"requests":[SELECT, OVERRIDE],"notifications":[]},(META):{"version":1}}}})).unwrap());
    relay
}

fn card(binding: &str) -> Value {
    json!({"jsonrpc":"2.0","id":"wire-card","method":"session/request_permission","params":{
        "sessionId":"saved","_meta":{(META):{"bindingId":binding,"operation":"load","purpose":"profile-reselection","nonce":"bb".repeat(32)}},
        "toolCall":{"toolCallId":"reused-tool","title":"mcp__aionui-team__change","rawInput":{"description":"Changed profile"}},
        "options":[{"kind":"allow_once","optionId":"allow-once","name":"Allow once"},{"kind":"reject_once","optionId":"reject-once","name":"Decline"}]}})
}

fn register(relay: &RelayConnection, frame: &Value) {
    assert!(relay.incoming(frame.to_string()).is_none());
}

#[tokio::test(start_paused = true)]
async fn queued_manual_reply_never_crosses_pipe_after_withdrawal() {
    for reason in [
        "retire",
        "replace-binding",
        "replace-card",
        "stop",
        "withdraw",
        "expire",
        "failed-load",
        "bad-echo",
        "disconnect",
    ] {
        let relay = connected();
        let mut meta = None;
        let mut open = Some(relay.prepare_open(&mut meta, Some(&SessionId::new("saved"))));
        let frame = card(meta.as_ref().unwrap()[META_KEY]["bindingId"].as_str().unwrap());
        let (tx, mut rx) = mpsc::channel(1);
        relay.approvals.attach_writer(tx.downgrade());
        register(&relay, &frame);
        let old = relay.approvals.confirmations()[0].id.clone();
        let reply = relay.approvals.confirm(&old, "allow-once", admission()).unwrap();
        let queued = rx.recv().await.unwrap();
        let (mut writer, mut peer) = tokio::io::duplex(1);
        writer.write_all(b"x").await.unwrap();
        let delivery = queued
            .answer
            .unwrap()
            .write(&mut writer, &*relay.approvals, &queued.line);
        tokio::pin!(delivery);
        assert!(futures_util::poll!(&mut delivery).is_pending(), "pipe must be blocked");
        match reason {
            "retire" => relay.invalidate(),
            "replace-binding" => {
                let _new = relay.prepare_open(&mut None, Some(&SessionId::new("saved")));
                register(&relay, &frame);
            }
            "replace-card" => register(&relay, &frame),
            "stop" => {
                relay.stop_approvals();
                register(&relay, &frame);
            }
            "withdraw" => {
                relay.incoming(
                    json!({"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":"wire-card"}}).to_string(),
                );
            }
            "expire" => tokio::time::advance(TTL).await,
            "failed-load" => drop(open.take()),
            "bad-echo" => relay.opened(SessionId::new("saved"), open.take().unwrap(), None),
            "disconnect" => relay.disconnected(),
            _ => unreachable!(),
        }
        let mut filler = [0];
        peer.read_exact(&mut filler).await.unwrap();
        assert_eq!(filler, *b"x");
        delivery.await.unwrap();
        assert!(reply.await.is_err(), "{reason}");
        assert_eq!(
            relay.approvals.confirm(&old, "allow-once", admission()).unwrap_err(),
            RelayError::StaleBinding
        );
        assert!(!relay.approvals.confirmations().iter().any(|c| c.id == old));
        assert!(
            futures_util::poll!(std::pin::pin!(peer.read(&mut filler))).is_pending(),
            "{reason} leaked bytes"
        );
    }
}

#[tokio::test]
async fn manual_reply_echoes_only_the_bound_card_nonce_and_choice() {
    let relay = connected();
    let (tx, mut rx) = mpsc::channel(1);
    relay.approvals.attach_writer(tx.downgrade());
    let mut meta = None;
    let _attempt = relay.prepare_open(&mut meta, Some(&SessionId::new("saved")));
    let meta = meta.unwrap();
    let binding = meta[META_KEY]["bindingId"].as_str().unwrap();
    assert!(meta.get(META).is_none());
    let good = card(binding);
    for (pointer, value) in [
        ("/params/sessionId", "elsewhere"),
        ("/params/_meta/aelix~1manualApproval/bindingId", "elsewhere"),
        ("/params/_meta/aelix~1manualApproval/purpose", "project-file-create"),
        ("/params/options/0/kind", "allow_always"),
    ] {
        let mut bad = good.clone();
        *bad.pointer_mut(pointer).unwrap() = json!(value);
        register(&relay, &bad);
        assert!(relay.approvals.confirmations().is_empty());
    }
    register(&relay, &good);
    assert!(rx.try_recv().is_err(), "MCP policy must not answer");
    let id = relay.approvals.confirmations()[0].id.clone();
    assert_eq!(
        relay.approvals.confirm(&id, "allow-always", admission()).unwrap_err(),
        RelayError::MethodDenied
    );
    let receipt = relay.approvals.confirm(&id, "allow-once", admission()).unwrap();
    let frame = rx.recv().await.unwrap();
    let mut bytes = Vec::new();
    frame
        .answer
        .unwrap()
        .write(&mut bytes, &*relay.approvals, &frame.line)
        .await
        .unwrap();
    receipt.await.unwrap();
    assert_eq!(bytes.last(), Some(&b'\n'));
    let answer: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        answer,
        json!({"jsonrpc":"2.0","id":"wire-card","result":{
        "outcome":{"outcome":"selected","optionId":"allow-once"},"_meta":{(META):{"nonce":"bb".repeat(32)}}}})
    );
}

#[tokio::test]
async fn malformed_current_replacement_withdraws_queued_reply() {
    for damage in [
        "purpose",
        "missing-operation",
        "invalid-options",
        "oversized",
        "duplicate-tool-call",
        "tool-only",
        "malformed-id",
        "missing-id",
        "bad-version",
        "hybrid",
    ] {
        let relay = connected();
        let mut meta = None;
        let _attempt = relay.prepare_open(&mut meta, Some(&SessionId::new("saved")));
        let mut replacement = card(meta.as_ref().unwrap()[META_KEY]["bindingId"].as_str().unwrap());
        let (tx, mut rx) = mpsc::channel(1);
        relay.approvals.attach_writer(tx.downgrade());
        register(&relay, &replacement);
        let id = relay.approvals.confirmations()[0].id.clone();
        let receipt = relay.approvals.confirm(&id, "allow-once", admission()).unwrap();
        match damage {
            "duplicate-tool-call" => (),
            "malformed-id" => replacement["id"] = json!(true),
            "missing-id" => {
                replacement.as_object_mut().unwrap().remove("id");
            }
            "bad-version" => replacement["jsonrpc"] = json!("1.0"),
            "hybrid" => replacement["result"] = json!({}),
            "tool-only" => {
                replacement["id"] = json!("a-different-rpc");
                replacement["params"]["options"] = json!(42);
            }
            "purpose" => replacement["params"]["_meta"][META]["purpose"] = json!("project-file-create"),
            "missing-operation" => {
                replacement["params"]["_meta"][META]
                    .as_object_mut()
                    .unwrap()
                    .remove("operation");
            }
            "invalid-options" => replacement["params"]["options"] = json!(23),
            "oversized" => replacement["params"]["toolCall"]["title"] = json!("x".repeat(65536)),
            _ => unreachable!(),
        }
        let mut frame = replacement.to_string();
        if damage == "duplicate-tool-call" {
            frame = frame.replace(r#""toolCall":{"#, r#""toolCall":null,"toolCall":{"#);
        }
        assert!(relay.incoming(frame).is_none());
        assert!(
            relay.approvals.confirmations().is_empty(),
            "{damage} published a fresh card"
        );
        let f = rx.recv().await.unwrap();
        let mut bytes = Vec::new();
        f.answer
            .unwrap()
            .write(&mut bytes, &*relay.approvals, &f.line)
            .await
            .unwrap();
        assert!(bytes.is_empty(), "{damage} delivered the previous selection");
        assert!(receipt.await.is_err());
    }
}

// Force exactly the JSON body into the real child stdin. The transport still
// owns the handle and must close it on revocation before the newline.
struct HoldNewline {
    pipe: crate::capability::cli_process::AgentStdin,
    parked: Arc<tokio::sync::Notify>,
    release: Arc<std::sync::atomic::AtomicBool>,
}

impl AsyncWrite for HoldNewline {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
        if bytes == b"\n" && !self.release.load(std::sync::atomic::Ordering::Acquire) {
            self.parked.notify_one();
            return Poll::Pending;
        }
        let part = if bytes.len() > 1 {
            bytes.strip_suffix(b"\n").unwrap_or(bytes)
        } else {
            bytes
        };
        Pin::new(&mut self.pipe).poll_write(cx, part)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_shutdown(cx)
    }
}

const CHILD_DIR: &str = "AELIX_HOST76_TEST_PIPE_DIR";

#[test]
fn manual_approval_lf_reader_fixture() {
    use std::io::BufRead;
    let Some(dir) = std::env::var_os(CHILD_DIR) else { return };
    let dir = std::path::PathBuf::from(dir);
    let mut input = std::io::stdin().lock();
    let mut frame = Vec::new();
    input.read_until(b'\n', &mut frame).unwrap();
    std::fs::write(dir.join("raw"), &frame).unwrap();
    if frame.ends_with(b"\n") {
        let value: Value = serde_json::from_slice(&frame).unwrap();
        std::fs::write(
            dir.join("choice"),
            value["result"]["outcome"]["optionId"].as_str().unwrap(),
        )
        .unwrap();
    }
}

// The existing Windows MSVC staging job selects acp_relay_windows_child_stdin_.
// Also exercise the same production driver and child on the development OS.
#[tokio::test]
async fn acp_relay_windows_child_stdin_manual_reply_requires_authority_through_lf() {
    use crate::capability::cli_process::CliAgentProcess;
    use crate::protocol::acp_relay_writer::{finish, sink_with_reverse};
    use aionui_common::{CommandSpec, EnvVar, WsSessionGuard};
    use std::sync::atomic::{AtomicBool, Ordering};

    for scenario in ["retire", "revoke", "confirmed"] {
        let dir = tempfile::tempdir().unwrap();
        let process = CliAgentProcess::spawn_sdk(
            CommandSpec {
                command: std::env::current_exe().unwrap(),
                args: vec![
                    "--exact".into(),
                    "protocol::bound_approval::tests::manual_approval_lf_reader_fixture".into(),
                ],
                env: vec![EnvVar {
                    name: CHILD_DIR.into(),
                    value: dir.path().to_str().unwrap().into(),
                }],
                cwd: None,
            },
            true,
            false,
        )
        .await
        .unwrap();
        let (pipe, _stdout) = process.take_stdio().await.unwrap();
        let relay = Arc::new(connected());
        let mut meta = None;
        let _opening = relay.prepare_open(&mut meta, Some(&SessionId::new("saved")));
        let parked = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let (local, mut error) = mpsc::unbounded_channel();
        let (sink, driver) = sink_with_reverse(
            HoldNewline {
                pipe,
                parked: parked.clone(),
                release: release.clone(),
            },
            relay.clone(),
            local,
            alive.clone(),
            mpsc::channel(1).1,
        );
        register(
            &relay,
            &card(meta.as_ref().unwrap()[META_KEY]["bindingId"].as_str().unwrap()),
        );
        let id = relay.approvals.confirmations()[0].id.clone();
        let valid = Arc::new(AtomicBool::new(true));
        let token = valid.clone();
        let guard = WsSessionGuard::new(move || token.load(Ordering::Acquire), || std::future::ready(true));
        let access = RelayWriteAdmission::new(Some(guard.clone()), Instant::now() + TTL, move |write| {
            guard.while_current(write)
        });
        let receipt = relay.approvals.confirm(&id, "allow-once", access).unwrap();
        tokio::time::timeout(Duration::from_secs(10), parked.notified())
            .await
            .unwrap();
        match scenario {
            "retire" => relay.invalidate(),
            "revoke" => valid.store(false, Ordering::Release),
            _ => (),
        }
        release.store(true, Ordering::Release);
        let accepted = scenario == "confirmed";
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), receipt)
                .await
                .unwrap()
                .is_ok(),
            accepted
        );
        if !accepted {
            let err = tokio::time::timeout(Duration::from_secs(10), error.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
            assert_eq!(err.to_string(), "ACP approval retired during write");
        }
        drop(sink);
        finish(driver, true).await;
        assert!(
            tokio::time::timeout(Duration::from_secs(10), process.wait_for_exit())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
        let bytes = std::fs::read(dir.path().join("raw")).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["result"]["_meta"][META]["nonce"],
            "bb".repeat(32)
        );
        assert_eq!(bytes.ends_with(b"\n"), accepted);
        let choice = dir.path().join("choice");
        assert_eq!(choice.exists(), accepted);
        if accepted {
            assert_eq!(std::fs::read_to_string(choice).unwrap(), "allow-once");
        }
    }
}

#[tokio::test]
async fn idle_stop_revokes_unsent_bytes_and_cannot_cancel_a_replacement_binding() {
    use crate::protocol::acp_relay::{OutgoingFrame, RelayError};
    use aionui_api_types::AcpExtensionRequest;
    use std::task::Poll;

    for disconnect in [false, true] {
        let relay = connected();
        let mut meta = None;
        let open = relay.prepare_open(&mut meta, None);
        relay.opened(SessionId::new("saved"), open, meta.as_ref());
        let request = || AcpExtensionRequest {
            binding_id: relay.discovery().unwrap().binding_id,
            method: "_aelix/session/selections/set".into(),
            payload: Default::default(),
        };
        let (tx, mut rx) = mpsc::channel(4);
        relay.approvals.attach_writer(tx.downgrade());
        let submit = |id: i64| {
            let rpc: RequestId = serde_json::from_value(json!(id)).unwrap();
            let call = relay.dispatch(request(), admission(), |_| rpc.clone()).unwrap();
            let OutgoingFrame::Relay(frame) = relay
                .outgoing(json!({"id":rpc,"method":"_aelix/session/selections/set"}).to_string())
                .unwrap()
            else {
                panic!("expected H1 frame")
            };
            (call, frame)
        };

        let (unsent, frame) = submit(51);
        assert!(relay.stop_idle_approvals().is_none());
        assert!(frame.revoked.is_cancelled());
        assert!(
            relay
                .first_write(&frame.id, frame.generation, || panic!(
                    "withdrawn write reached the pipe"
                ))
                .is_none()
        );
        relay.reject_unsent(&frame.id, RelayError::StaleBinding);
        assert_eq!(unsent.reply.await.unwrap(), Err(RelayError::StaleBinding));
        assert!(rx.try_recv().is_err());

        let (_sent, frame) = submit(52);
        assert!(matches!(
            relay.first_write(&frame.id, frame.generation, || Poll::Ready(Ok(1))),
            Some(Poll::Ready(Ok(1)))
        ));
        drop(relay.stop_idle_approvals().unwrap()); // HTTP requester disconnect
        let duplicate = relay.stop_idle_approvals().unwrap();
        let cancel = rx.recv().await.unwrap();
        assert!(rx.try_recv().is_err(), "duplicate Stop sent a second cancel");
        assert!(matches!(
            relay.dispatch(request(), admission(), |_| panic!("new SDK handoff during Stop")),
            Err(RelayError::Unavailable)
        ));
        if disconnect {
            relay.disconnected();
        } else {
            relay.invalidate();
        }
        assert_eq!(
            duplicate.wait().await,
            Err(if disconnect {
                RelayError::TransportUnknown
            } else {
                RelayError::BindingUnknown
            })
        );
        let mut meta = None;
        let open = relay.prepare_open(&mut meta, None);
        relay.opened(SessionId::new("saved"), open, meta.as_ref());
        let (mut writer, mut peer) = tokio::io::duplex(256);
        cancel
            .idle_cancel
            .unwrap()
            .write(&mut writer, &relay, &cancel.line)
            .await
            .unwrap();
        drop(writer);
        let mut received = Vec::new();
        peer.read_to_end(&mut received).await.unwrap();
        assert!(
            received.is_empty(),
            "old cancel reached a new binding for the same session"
        );
    }
}

#[tokio::test]
async fn idle_stop_waits_for_every_admitted_request_and_a_delimited_cancel_reply() {
    use crate::protocol::acp_relay::OutgoingFrame;
    use aionui_api_types::AcpExtensionRequest;
    use std::task::Poll;

    let relay = connected();
    let mut meta = None;
    let open = relay.prepare_open(&mut meta, None);
    relay.opened(SessionId::new("saved"), open, meta.as_ref());
    let (tx, mut rx) = mpsc::channel(2);
    relay.approvals.attach_writer(tx.downgrade());
    for n in [41, 42] {
        let id: RequestId = serde_json::from_value(json!(n)).unwrap();
        let request = AcpExtensionRequest {
            binding_id: relay.discovery().unwrap().binding_id,
            method: "_aelix/session/selections/set".into(),
            payload: Default::default(),
        };
        relay.dispatch(request, admission(), |_| id.clone()).unwrap();
        let OutgoingFrame::Relay(frame) = relay
            .outgoing(json!({"id":n,"method":"_aelix/session/selections/set"}).to_string())
            .unwrap()
        else {
            panic!("expected H1 frame")
        };
        assert!(matches!(
            relay.first_write(&id, frame.generation, || Poll::Ready(Ok(1))),
            Some(Poll::Ready(Ok(1)))
        ));
    }
    let mut waiting = std::pin::pin!(relay.stop_idle_approvals().unwrap().wait());
    let frame = rx.recv().await.unwrap();
    let wire: Value = serde_json::from_str(&frame.line).unwrap();
    assert_eq!(wire["params"], json!({"sessionId":"saved"}));
    let reply = json!({"jsonrpc":"2.0","id":wire["id"],"result":{}}).to_string();
    let (mut writer, mut peer) = tokio::io::duplex(1);
    let mut writing = std::pin::pin!(frame.idle_cancel.unwrap().write(&mut writer, &relay, &frame.line));
    assert!(futures_util::poll!(&mut writing).is_pending());
    assert!(relay.incoming(reply.clone()).is_none());
    let mut bytes = vec![0; frame.line.len()];
    let (written, received) = tokio::join!(&mut writing, peer.read_exact(&mut bytes));
    written.unwrap();
    received.unwrap();
    assert_eq!(bytes, frame.line.as_bytes());
    relay.incoming(json!({"jsonrpc":"2.0","id":41,"result":{}}).to_string());
    assert!(futures_util::poll!(&mut waiting).is_pending());
    relay.incoming(json!({"jsonrpc":"2.0","id":42,"error":{"code":-32602,"message":"refused"}}).to_string());
    assert!(
        futures_util::poll!(&mut waiting).is_pending(),
        "a reply before LF was counted"
    );
    assert!(relay.incoming(reply).is_none());
    waiting.await.unwrap();
}

async fn stopped_with_started_write(
    relay: &RelayConnection,
    write: i64,
) -> (crate::protocol::acp_relay::ManualStopWait, Value) {
    stopped_with_started(relay, write, SELECT).await
}

/// A live binding with one manual write whose first byte reached the pipe,
/// stopped while idle. Returns the receipt and the cancel's RPC ID after its LF.
async fn stopped_with_started(
    relay: &RelayConnection,
    write: i64,
    method: &str,
) -> (crate::protocol::acp_relay::ManualStopWait, Value) {
    use crate::protocol::acp_relay::OutgoingFrame;
    use std::task::Poll;

    let mut meta = None;
    let open = relay.prepare_open(&mut meta, None);
    relay.opened(SessionId::new("saved"), open, meta.as_ref());
    let (tx, mut rx) = mpsc::channel(2);
    relay.approvals.attach_writer(tx.downgrade());
    let id: RequestId = serde_json::from_value(json!(write)).unwrap();
    relay
        .dispatch(request(relay, method), admission(), |_| id.clone())
        .unwrap();
    let OutgoingFrame::Relay(frame) = relay.outgoing(json!({"id":write,"method":method}).to_string()).unwrap() else {
        panic!("expected H1 frame")
    };
    assert!(matches!(
        relay.first_write(&id, frame.generation, || Poll::Ready(Ok(1))),
        Some(Poll::Ready(Ok(1)))
    ));
    let stop = relay.stop_idle_approvals().expect("Stop captures the started write");
    let cancel = rx.recv().await.unwrap();
    let cancel_id = serde_json::from_str::<Value>(&cancel.line).unwrap()["id"].clone();
    let (mut writer, mut peer) = tokio::io::duplex(1024);
    cancel
        .idle_cancel
        .unwrap()
        .write(&mut writer, relay, &cancel.line)
        .await
        .unwrap();
    let mut bytes = vec![0; cancel.line.len()];
    peer.read_exact(&mut bytes).await.unwrap();
    assert!(rx.try_recv().is_err());
    (stop, cancel_id)
}

fn selection(relay: &RelayConnection) -> aionui_api_types::AcpExtensionRequest {
    request(relay, SELECT)
}

fn request(relay: &RelayConnection, method: &str) -> aionui_api_types::AcpExtensionRequest {
    aionui_api_types::AcpExtensionRequest {
        binding_id: relay.discovery().unwrap().binding_id,
        method: method.into(),
        payload: Default::default(),
    }
}

fn tagged(binding: &str, operation: &str, purpose: &str) -> Value {
    let mut frame = card(binding);
    let tag = &mut frame["params"]["_meta"][META];
    tag["operation"] = json!(operation);
    tag["purpose"] = json!(purpose);
    frame
}

/// aelix-acp #80: the card for a per-conversation extension override.
#[tokio::test]
async fn extension_override_card_belongs_to_its_live_call() {
    use crate::protocol::acp_relay::OutgoingFrame;

    let relay = connected();
    let mut meta = None;
    let open = relay.prepare_open(&mut meta, None);
    relay.opened(SessionId::new("saved"), open, meta.as_ref());
    let binding = relay.discovery().unwrap().binding_id;
    let id: RequestId = serde_json::from_value(json!(91)).unwrap();
    relay
        .dispatch(request(&relay, OVERRIDE), admission(), |_| id.clone())
        .unwrap();
    let OutgoingFrame::Relay(frame) = relay.outgoing(json!({"id":91,"method":OVERRIDE}).to_string()).unwrap() else {
        panic!("expected H1 frame")
    };
    let wire: Value = serde_json::from_str(&frame.line).unwrap();
    let token = wire["params"]["_meta"][META]["operation"]
        .as_str()
        .expect("the live call carries an operation token");
    for (operation, purpose) in [
        (token, "project-file-create"),
        (token, "profile-reselection"),
        ("load", "extension-override"),
        ("another-operation", "extension-override"),
    ] {
        register(&relay, &tagged(&binding, operation, purpose));
        assert!(
            relay.approvals.confirmations().is_empty(),
            "{purpose} card for operation {operation}"
        );
    }
    let sent = relay.first_write(&id, frame.generation, || std::task::Poll::Ready(Ok(1)));
    assert!(sent.is_some());
    register(&relay, &tagged(&binding, token, "extension-override"));
    assert_eq!(relay.approvals.confirmations().len(), 1, "the call's own card");
    relay.incoming(json!({"jsonrpc":"2.0","id":91,"result":{}}).to_string());
    assert!(
        relay.approvals.confirmations().is_empty(),
        "the card ends with its call"
    );
}

#[tokio::test]
async fn a_loading_session_publishes_no_extension_override_card() {
    let relay = connected();
    let mut meta = None;
    let _open = relay.prepare_open(&mut meta, Some(&SessionId::new("saved")));
    let binding = meta.as_ref().unwrap()[META_KEY]["bindingId"].as_str().unwrap();
    register(&relay, &tagged(binding, "load", "extension-override"));
    assert!(relay.approvals.confirmations().is_empty());
    register(&relay, &tagged(binding, "load", "profile-reselection"));
    assert_eq!(relay.approvals.confirmations().len(), 1, "the load's own card");
}

#[tokio::test]
async fn idle_stop_holds_and_captures_extension_override_writes() {
    let relay = connected();
    let (stop, cancel_id) = stopped_with_started(&relay, 92, OVERRIDE).await;
    let held = relay
        .manual_write_wait(&request(&relay, OVERRIDE))
        .expect("the write waits behind the Stop");
    assert!(matches!(
        relay.dispatch(request(&relay, OVERRIDE), admission(), |_| panic!(
            "a held write reached the SDK"
        )),
        Err(RelayError::Unavailable)
    ));
    relay.incoming(json!({"jsonrpc":"2.0","id":92,"result":{"withdrawn":true}}).to_string());
    relay.incoming(json!({"jsonrpc":"2.0","id":cancel_id,"result":{}}).to_string());
    assert_eq!(stop.wait().await, Ok(()));
    assert_eq!(held.wait().await, Ok(()));
    let id: RequestId = serde_json::from_value(json!(93)).unwrap();
    relay
        .dispatch(request(&relay, OVERRIDE), admission(), |_| id.clone())
        .unwrap();
}

#[tokio::test]
async fn unconfirmed_idle_stop_refuses_writes_and_prompts_until_replacement() {
    use crate::protocol::acp_relay::RelayError;

    let sid = SessionId::new("saved");
    for (reply, reason) in [
        (
            json!({"error":{"code":-32603,"message":"Native cancel failed"}}),
            RelayError::Agent(-32603),
        ),
        (json!({"result":{"cancelled":true}}), RelayError::TransportUnknown),
    ] {
        let relay = connected();
        let (stop, cancel_id) = stopped_with_started_write(&relay, 71).await;
        // The captured write settles normally. Only the cancel reply fails.
        relay.incoming(json!({"jsonrpc":"2.0","id":71,"result":{"withdrawn":true}}).to_string());
        let mut frame = reply.clone();
        frame["jsonrpc"] = json!("2.0");
        frame["id"] = cancel_id;
        assert!(relay.incoming(frame.to_string()).is_none());
        assert_eq!(stop.wait().await, Err(reason), "{reply}");
        assert!(relay.refuses_prompts());
        assert_eq!(relay.prompt_stop_wait(&sid).unwrap().wait().await, Err(reason));
        assert_eq!(
            relay.manual_write_wait(&selection(&relay)).unwrap().wait().await,
            Err(reason)
        );
        assert!(matches!(
            relay.dispatch(selection(&relay), admission(), |_| panic!(
                "refused write reached the SDK"
            )),
            Err(RelayError::Unavailable)
        ));
        let repeated = relay.stop_idle_approvals().expect("a second Stop shares the receipt");
        assert_eq!(repeated.wait().await, Err(reason));

        let mut meta = None;
        let open = relay.prepare_open(&mut meta, None);
        relay.opened(sid.clone(), open, meta.as_ref());
        assert!(!relay.refuses_prompts(), "replacement admits prompts");
        assert!(relay.prompt_stop_wait(&sid).is_none());
        assert!(relay.manual_write_wait(&selection(&relay)).is_none());
        let fresh: RequestId = serde_json::from_value(json!(72)).unwrap();
        relay
            .dispatch(selection(&relay), admission(), |_| fresh.clone())
            .unwrap();
    }
}

#[tokio::test]
async fn idle_stop_fails_when_a_captured_write_is_lost() {
    use crate::protocol::acp_relay::RelayError;

    let sid = SessionId::new("saved");
    let relay = connected();
    let (stop, cancel_id) = stopped_with_started_write(&relay, 73).await;
    // The SDK lost the started write, so its outcome is unknown.
    relay.discard_request(&serde_json::from_value(json!(73)).unwrap());
    assert!(
        relay
            .incoming(json!({"jsonrpc":"2.0","id":cancel_id,"result":{}}).to_string())
            .is_none()
    );
    assert_eq!(stop.wait().await, Err(RelayError::TransportUnknown));
    assert!(relay.refuses_prompts());
    assert_eq!(
        relay.prompt_stop_wait(&sid).unwrap().wait().await,
        Err(RelayError::TransportUnknown)
    );
}

#[tokio::test(start_paused = true)]
async fn idle_stop_deadline_refuses_until_a_late_confirmation() {
    use crate::protocol::acp_relay::{DEADLINE, RelayError};

    let sid = SessionId::new("saved");
    let relay = connected();
    let (stop, cancel_id) = stopped_with_started_write(&relay, 81).await;
    // The captured write settles within its own deadline; only the cancel is late.
    relay.incoming(json!({"jsonrpc":"2.0","id":81,"result":{"withdrawn":true}}).to_string());
    assert!(!relay.refuses_prompts(), "a pending Stop holds rather than refuses");
    tokio::time::advance(DEADLINE).await;
    assert!(relay.refuses_prompts());
    let bound = std::time::Duration::from_secs(1);
    assert_eq!(
        tokio::time::timeout(bound, stop.wait()).await,
        Ok(Err(RelayError::DeadlineUnknown))
    );
    let prompt = relay.prompt_stop_wait(&sid).expect("prompt is refused, not admitted");
    assert_eq!(
        tokio::time::timeout(bound, prompt.wait()).await,
        Ok(Err(RelayError::DeadlineUnknown))
    );
    let repeated = relay
        .stop_idle_approvals()
        .expect("a second Stop returns the expired receipt");
    assert_eq!(
        tokio::time::timeout(bound, repeated.wait()).await,
        Ok(Err(RelayError::DeadlineUnknown))
    );
    // A late confirmation still settles the receipt.
    assert!(
        relay
            .incoming(json!({"jsonrpc":"2.0","id":cancel_id,"result":{}}).to_string())
            .is_none()
    );
    assert!(!relay.refuses_prompts());
    assert!(relay.prompt_stop_wait(&sid).is_none());
    assert!(relay.manual_write_wait(&selection(&relay)).is_none());
    let fresh: RequestId = serde_json::from_value(json!(82)).unwrap();
    relay
        .dispatch(selection(&relay), admission(), |_| fresh.clone())
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn idle_stop_fails_when_a_captured_write_expires() {
    use crate::protocol::acp_relay::RelayError;

    let relay = connected();
    let (stop, cancel_id) = stopped_with_started_write(&relay, 83).await;
    assert!(
        relay
            .incoming(json!({"jsonrpc":"2.0","id":cancel_id,"result":{}}).to_string())
            .is_none()
    );
    // The relay retires the write at its own deadline: its outcome is unknown.
    tokio::time::advance(TTL).await;
    let expired: Value = serde_json::from_str(&relay.next_timeout().await).unwrap();
    assert_eq!(expired["id"], 83);
    let bound = std::time::Duration::from_secs(1);
    assert_eq!(
        tokio::time::timeout(bound, stop.wait()).await,
        Ok(Err(RelayError::DeadlineUnknown))
    );
    assert!(relay.refuses_prompts());
    // Its late reply correlates with nothing and changes nothing.
    assert!(
        relay
            .incoming(json!({"jsonrpc":"2.0","id":83,"result":{"withdrawn":true}}).to_string())
            .is_none()
    );
    assert!(relay.refuses_prompts());
}

#[tokio::test(start_paused = true)]
async fn idle_stop_ignores_a_wrong_version_cancel_reply() {
    let relay = connected();
    let (stop, cancel_id) = stopped_with_started_write(&relay, 84).await;
    relay.incoming(json!({"jsonrpc":"2.0","id":84,"result":{"withdrawn":true}}).to_string());
    for reply in [
        json!({"jsonrpc":"1.0","id":cancel_id,"result":{}}),
        json!({"jsonrpc":"1.0","id":cancel_id,"error":{"code":-32603,"message":"refused"}}),
    ] {
        assert!(relay.incoming(reply.to_string()).is_none());
    }
    let bound = std::time::Duration::from_secs(1);
    assert!(
        tokio::time::timeout(bound, stop.clone().wait()).await.is_err(),
        "a rejected envelope settles nothing"
    );
    assert!(!relay.refuses_prompts());
    assert!(
        relay
            .incoming(json!({"jsonrpc":"2.0","id":cancel_id,"result":{}}).to_string())
            .is_none()
    );
    assert_eq!(tokio::time::timeout(bound, stop.wait()).await, Ok(Ok(())));
}

#[tokio::test]
async fn idle_stop_reports_a_revoked_unsent_write_as_unavailable() {
    use crate::protocol::acp_relay::RelayError;
    use futures_util::SinkExt as _;

    struct HeldLock;
    impl aionui_db::AcpRelayWriteLock for HeldLock {}

    let relay = Arc::new(connected());
    let mut meta = None;
    let open = relay.prepare_open(&mut meta, None);
    relay.opened(SessionId::new("saved"), open, meta.as_ref());
    // Park the write in its database fence, before its first byte.
    let entered = Arc::new(tokio::sync::Notify::new());
    let fence = {
        let entered = entered.clone();
        move || {
            let entered = entered.clone();
            async move {
                entered.notify_one();
                std::future::pending::<()>().await;
                Ok::<_, aionui_db::DbError>(aionui_db::AcpRelayWriteFence::Granted(Box::new(HeldLock)))
            }
        }
    };
    let admission = admission().with_database_fence(fence);
    let call = relay
        .dispatch(selection(&relay), admission, |_| RequestId::Number(91))
        .unwrap();
    let (writer, mut peer) = tokio::io::duplex(1024);
    let (local, _completion) = mpsc::unbounded_channel();
    let (sink, driver) = super::super::acp_relay_writer::sink_with_reverse(
        writer,
        relay.clone(),
        local,
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        mpsc::channel(1).1,
    );
    let mut sink = Box::pin(sink);
    sink.send(json!({"jsonrpc":"2.0","id":91,"method":"_aelix/session/selections/set","params":{}}).to_string())
        .await
        .unwrap();
    entered.notified().await;
    assert!(
        relay.stop_idle_approvals().is_none(),
        "nothing reached the pipe, so no cancel is sent"
    );
    let reply = tokio::time::timeout(std::time::Duration::from_secs(2), call.reply)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply, Err(RelayError::Unavailable), "the binding did not change");
    drop(sink);
    driver.await.unwrap();
    let mut received = Vec::new();
    peer.read_to_end(&mut received).await.unwrap();
    assert!(received.is_empty(), "the revoked write reached the pipe");
}
