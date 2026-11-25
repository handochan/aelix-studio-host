use super::*;
use crate::protocol::acp_relay::{IncomingFrame, META_KEY, RelayConnection};
use aionui_realtime::BroadcastEventBus;
use ed25519_dalek::{Signature, VerifyingKey};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn admission() -> RelayWriteAdmission {
    RelayWriteAdmission::new(None, Instant::now() + TTL, |write| write())
}

fn connected() -> RelayConnection {
    let mut relay = RelayConnection::new(true, true);
    relay.approvals = Arc::new(BoundApprovals::new(Some(ApprovalContext::new(
        Arc::new(SigningKey::from_bytes(&[7; 32])),
        "owner",
        "conversation",
        Arc::new(BroadcastEventBus::new(16)),
    ))));
    relay.negotiate(&serde_json::from_value(json!({"protocolVersion":1,"agentInfo":{"name":"aelix-acp","version":"1"},
        "agentCapabilities":{"_meta":{(META_KEY):{"version":1,"requests":[],"notifications":[]},(META):{"version":1,"challenge":"aa".repeat(32)}}}})).unwrap());
    relay
}

fn card(binding: &str) -> Value {
    json!({"jsonrpc":"2.0","id":"wire-card","method":"session/request_permission","params":{
        "sessionId":"saved","_meta":{(META):{"bindingId":binding,"operation":"load","purpose":"profile-reselection","nonce":"bb".repeat(32)}},
        "toolCall":{"toolCallId":"reused-tool","title":"mcp__aionui-team__change","rawInput":{"description":"Changed profile"}},
        "options":[{"kind":"allow_once","optionId":"allow-once","name":"Allow once"},{"kind":"reject_once","optionId":"reject-once","name":"Decline"}]}})
}

fn register(relay: &RelayConnection, frame: &Value) {
    let Some(IncomingFrame::Permission(id, request)) = relay.classify_incoming(frame.to_string()) else {
        panic!("expected tagged card")
    };
    relay.approvals.register(id, *request);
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

fn verify(pin: &VerifyingKey, fields: &[&str], proof: &Value) -> bool {
    let sig = Signature::from_slice(&hex::decode(proof.as_str().unwrap()).unwrap()).unwrap();
    let mut msg = b"aelix/manualApproval/1\0".to_vec();
    for f in fields {
        msg.extend_from_slice(&(f.len() as u32).to_be_bytes());
        msg.extend_from_slice(f.as_bytes());
    }
    pin.verify_strict(&msg, &sig).is_ok()
}

#[tokio::test]
async fn manual_proofs_bind_peer_conversation_operation_and_exact_selection() {
    let relay = connected();
    let (tx, mut rx) = mpsc::channel(1);
    relay.approvals.attach_writer(tx.downgrade());
    let mut meta = None;
    let _attempt = relay.prepare_open(&mut meta, Some(&SessionId::new("saved")));
    let meta = meta.unwrap();
    let binding = meta[META_KEY]["bindingId"].as_str().unwrap();
    let ctx_key = SigningKey::from_bytes(&[7; 32]).verifying_key();
    let challenge = "aa".repeat(32);
    let fields = ["open", &challenge, "conversation", binding, "saved"];
    let proof = &meta[META]["proof"];
    assert!(verify(&ctx_key, &fields, proof));
    assert!(!verify(
        &SigningKey::from_bytes(&[8; 32]).verifying_key(),
        &fields,
        proof
    ));
    for index in 1..fields.len() {
        let mut changed = fields;
        changed[index] = "another";
        assert!(!verify(&ctx_key, &changed, proof));
    }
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
    let nonce = "bb".repeat(32);
    let fields = [
        "answer",
        &challenge,
        "conversation",
        binding,
        "saved",
        "load",
        "profile-reselection",
        &nonce,
        "allow-once",
    ];
    let proof = &answer["result"]["_meta"][META]["proof"];
    assert!(verify(&ctx_key, &fields, proof));
    for index in 1..fields.len() {
        let mut changed = fields;
        changed[index] = "another";
        assert!(!verify(&ctx_key, &changed, proof));
    }
}

#[test]
fn independent_supervisor_wire_vector_and_card_namespace() {
    let seed: [u8; 32] = hex::decode("0b99a971f250cab1acef32ba3f62d6593649db1426c65f1e4d94e55bc9e460a7")
        .unwrap()
        .try_into()
        .unwrap();
    let key = SigningKey::from_bytes(&seed);
    let expected = "1be8a6e0289684a794afa149f835b91b5c79d804eedb48c8f4c6d570c21cf9f6";
    assert_eq!(hex::encode(key.verifying_key().as_bytes()), expected);
    let ctx = ApprovalContext::new(Arc::new(key), "owner", "c-17", Arc::new(BroadcastEventBus::new(1)));
    assert_eq!(
        ctx.sign(&["open", &"aa".repeat(32), "c-17", "b-21", "s-42"]),
        "56cd9749fa6e104f962d9526cb42e474f6908ef77f58af965fe36948eefa39542753b320ed4104a38d9107ebba33586c138db940cf124f58d5d004bd0cac7f0f"
    );
    assert_eq!(
        ctx.sign(&[
            "answer",
            &"aa".repeat(32),
            "c-17",
            "b-21",
            "s-42",
            "load",
            "profile-reselection",
            &"bb".repeat(32),
            "allow-once"
        ]),
        "97f237a0c1b83684108eb63d598821fe4224784879400720a0ce9c2b88c32796ad2b66bc3d5e75651b78215cc0291db4bed7ba6a038b20e6461f106f7c798c0f"
    );
    let u = uuid::Uuid::new_v4();
    let issued = card_id(&ctx.key, u);
    assert!(issued_by(&ctx.key, &issued));
    assert!(!issued_by(&ctx.key, &format!("{PREFIX}{u}")));
    assert!(!issued_by(&ctx.key, &format!("{PREFIX}{u}.{}", "00".repeat(16))));
    assert!(!issued_by(&SigningKey::from_bytes(&[9; 32]), &issued));
}
