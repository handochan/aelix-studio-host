use super::*;
use crate::protocol::acp_relay::{META_KEY, RelayConnection};
use aionui_realtime::BroadcastEventBus;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
        "agentCapabilities":{"_meta":{(META_KEY):{"version":1,"requests":[],"notifications":[]},(META):{"version":1}}}})).unwrap());
    relay
}

fn card(binding: &str) -> Value {
    json!({"jsonrpc":"2.0","id":"wire-card","method":"session/request_permission","params":{
        "sessionId":"saved","_meta":{(META):{"bindingId":binding,"operation":"load","purpose":"profile-reselection","nonce":"bb".repeat(32)}},
        "toolCall":{"toolCallId":"reused-tool","title":"mcp__aionui-team__change","rawInput":{"description":"Changed profile"}},
        "options":[{"kind":"allow_once","optionId":"allow-once","name":"Allow once"},{"kind":"reject_once","optionId":"reject-once","name":"Decline"}]}})
}

fn register(relay: &RelayConnection, frame: &Value) {
    assert!(relay.classify_incoming(frame.to_string()).is_none());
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
            .manual
            .unwrap()
            .write(&mut writer, &relay.approvals, &queued.line);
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
                relay.classify_incoming(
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
        .manual
        .unwrap()
        .write(&mut bytes, &relay.approvals, &frame.line)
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
        assert!(relay.classify_incoming(frame).is_none());
        assert!(
            relay.approvals.confirmations().is_empty(),
            "{damage} published a fresh card"
        );
        let f = rx.recv().await.unwrap();
        let mut bytes = Vec::new();
        f.manual
            .unwrap()
            .write(&mut bytes, &relay.approvals, &f.line)
            .await
            .unwrap();
        assert!(bytes.is_empty(), "{damage} delivered the previous selection");
        assert!(receipt.await.is_err());
    }
}
