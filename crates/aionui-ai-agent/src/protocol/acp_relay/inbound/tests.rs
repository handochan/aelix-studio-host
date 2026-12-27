use super::*;
use std::sync::Arc;

use agent_client_protocol::schema::v1::SessionId;
use tokio_util::bytes::BytesMut;
use tokio_util::codec::Decoder;

const MARKER: &str = "private-peer-canary";

fn sdk_lines(frames: Vec<IncomingFrame>) -> Vec<String> {
    frames
        .into_iter()
        .map(|frame| match frame {
            IncomingFrame::Sdk(line) => line,
            IncomingFrame::Reverse(_) | IncomingFrame::Dialect(_) => panic!("unexpected non-SDK frame"),
        })
        .collect()
}

fn values(lines: &[String]) -> Vec<Value> {
    lines.iter().map(|line| serde_json::from_str(line).unwrap()).collect()
}

/// An identified Aelix connection with one written request.
fn pending_request(candidate: bool, method: &str) -> (RelayConnection, RequestId) {
    let relay = RelayConnection::new(candidate, candidate);
    let id = RequestId::Str("load".into());
    relay.observe_test_request(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":{}}).to_string());
    (relay, id)
}

fn pending_load(candidate: bool) -> (RelayConnection, RequestId) {
    pending_request(candidate, "session/load")
}

fn pending_initialize(candidate: bool) -> RelayConnection {
    let relay = RelayConnection::new(candidate, candidate);
    let id = RequestId::Number(1);
    relay.register_test_request(id.clone(), "initialize");
    assert!(relay.prepare_standard_write(&id, "initialize", None, true));
    relay
}

#[test]
fn bootstrap_keeps_unattributed_bytes_out_of_the_aelix_sdk_and_preserves_other_peers() {
    for name in ["aelix-acp", "fixture-other"] {
        let relay = pending_initialize(false);
        let capture = TranscriptCapture::default();
        let prelude = "fixture text before initialize";
        assert!(relay.admit_incoming(prelude.into(), &capture).is_empty());
        let init = json!({"jsonrpc":"2.0","id":1,"result":{
            "protocolVersion":1,"agentInfo":{"name":name,"version":"1"},"agentCapabilities":{}
        }})
        .to_string();
        let output = relay.admit_incoming(init.clone(), &capture);
        if name == "aelix-acp" {
            assert!(matches!(&output[..], [IncomingFrame::Sdk(s)] if !s.contains(prelude)));
            assert!(relay.standard_pending.lock().unwrap().is_empty());
        } else {
            assert!(matches!(&output[..], [IncomingFrame::Sdk(a),IncomingFrame::Sdk(b)] if a==prelude && b==&init));
            let other =
                r#"{"jsonrpc":"2.0","id":"foreign","error":{"code":-32603,"message":"fixture remote message"}}"#;
            assert!(matches!(&relay.admit_incoming(other.into(), &capture)[..], [IncomingFrame::Sdk(s)] if s==other));
        }
    }
}

/// One line for each parse outcome that must neither reach the SDK nor
/// settle the pending request, followed by its one valid reply.
#[test]
fn every_rejected_parse_outcome_leaves_the_request_for_its_one_reply() {
    let error = json!({"code":-32004,"message":MARKER});
    let rejected = [
        // Malformed JSON.
        format!("{{{MARKER}"),
        // Wrong or missing JSON-RPC version, including an unrelated code.
        json!({"jsonrpc":"1.0","id":"load","error":{"code":-32603,"message":MARKER}}).to_string(),
        json!({"id":"load","error":{"code":-32603,"message":MARKER}}).to_string(),
        // Duplicate member names in the envelope or the error.
        format!(r#"{{"jsonrpc":"2.0","id":"load","id":"load","error":{error}}}"#),
        format!(r#"{{"jsonrpc":"2.0","id":"load","error":{{"code":-32004,"message":"x","message":"{MARKER}"}}}}"#),
        // Wrong member types in the error object.
        json!({"jsonrpc":"2.0","id":"load","error":{"code":-32004,"message":[MARKER]}}).to_string(),
        json!({"jsonrpc":"2.0","id":"load","error":{"code":"-32004","message":MARKER}}).to_string(),
        json!({"jsonrpc":"2.0","id":"load","error":[-32004,MARKER]}).to_string(),
        // Both method and error, both result and error, or response params.
        json!({"jsonrpc":"2.0","id":"load","method":null,"error":error}).to_string(),
        json!({"jsonrpc":2,"id":"load","method":"session/update","error":error,
            "params":{"sessionId":MARKER,"update":{"sessionUpdate":"session_end"}}})
        .to_string(),
        json!({"jsonrpc":"2.0","id":"load","result":{},"error":error}).to_string(),
        json!({"jsonrpc":"2.0","id":"load","result":{},"params":{"text":MARKER}}).to_string(),
        // Unknown, null or private-token identities.
        json!({"jsonrpc":"2.0","id":"unknown","error":error}).to_string(),
        json!({"jsonrpc":"2.0","id":null,"error":error}).to_string(),
        json!({"$serde_json::private::RawValue": json!({"jsonrpc":"2.0","id":"load","error":error}).to_string()})
            .to_string(),
        // Oversized.
        format!("{}{MARKER}", "x".repeat(STDIO_LINE_LIMIT)),
    ];
    for candidate in [true, false] {
        let (relay, id) = pending_load(candidate);
        let capture = TranscriptCapture::default();
        for line in &rejected {
            let shown = &line[..line.len().min(160)];
            assert!(
                relay.admit_incoming(line.clone(), &capture).is_empty(),
                "{candidate} {shown}"
            );
            assert_eq!(
                relay.pending_method(&id).as_deref(),
                Some("session/load"),
                "{candidate} {shown}"
            );
        }
        // One code-only warning candidate per rejection.
        assert_eq!(relay.rejections.total(), rejected.len() as u64, "{candidate}");
        let valid = json!({"jsonrpc":"2.0","id":"load","diagnostic":MARKER,"error":{"code":-32004,"message":MARKER,
            "detail":MARKER,"data":{"kind":"profile_unavailable","profile":"quiet"}}});
        let settled = sdk_lines(relay.admit_incoming(valid.to_string(), &capture));
        assert_eq!(
            values(&settled),
            [
                json!({"jsonrpc":"2.0","id":"load","error":{"code":-32004,"message":"ACP request failed",
                "data":{"kind":"profile_unavailable","profile":"quiet"}}})
            ]
        );
        assert!(relay.standard_pending.lock().unwrap().is_empty());
        for late in [
            valid.to_string(),
            json!({"jsonrpc":"2.0","id":"load","result":{}}).to_string(),
        ] {
            assert!(relay.admit_incoming(late, &capture).is_empty(), "{candidate}");
        }
    }
}

/// serde_json's private value token can make a normalized value disagree
/// with the wire. Data that uses it at any depth is never positively
/// validated: the peer message never passes, the data falls back to the
/// generic projection, and the request settles once. A token in the header
/// leaves the request pending.
#[test]
fn token_wrapped_or_nested_error_members_are_never_validated() {
    let token = |inner: &str| json!({"$serde_json::private::RawValue": inner});
    let turn_failure = json!({"code":-33002,"message":"ACP request failed",
        "data":{"kind":"turn_failed_after_dispatch","retryable":false}});
    let refusal = json!({"code":-32004,"message":"ACP request failed"});
    let settled = [
        (
            "session/prompt",
            json!({"code":-33002,"message":MARKER,"data":{"kind":token(r#""other_failure""#),"detail":MARKER}}),
            &turn_failure,
        ),
        (
            "session/prompt",
            json!({"code":-33002,"message":MARKER,"data":token(r#"{"kind":"other_failure","detail":"x"}"#)}),
            &turn_failure,
        ),
        (
            "session/prompt",
            json!({"code":-33002,"message":MARKER,"data":{"kind":"turn_failed_after_dispatch","retryable":false,
                "cause":{"kind":token(r#""provider_auth""#),"retryable":false}}}),
            &turn_failure,
        ),
        (
            "session/prompt",
            json!({"code":-32004,"message":MARKER,"data":{"kind":"model_selection_required","configId":"model",
                "availableModels":token("2"),"retryable":false}}),
            &refusal,
        ),
        (
            "session/load",
            json!({"code":-32004,"message":MARKER,"data":{"kind":token(r#""profile_unavailable""#),"profile":"quiet"}}),
            &refusal,
        ),
        (
            "session/load",
            json!({"code":-32004,"message":MARKER,"data":{"kind":"profile_unavailable","profile":token(r#""quiet""#)}}),
            &refusal,
        ),
    ];
    for candidate in [true, false] {
        for (method, error, expected) in &settled {
            let (relay, id) = pending_request(candidate, method);
            let capture = TranscriptCapture::default();
            let reply = json!({"jsonrpc":"2.0","id":"load","error":error}).to_string();
            let output = sdk_lines(relay.admit_incoming(reply.clone(), &capture));
            assert_eq!(
                values(&output),
                [json!({"jsonrpc":"2.0","id":"load","error":expected})],
                "{candidate} {error}"
            );
            assert!(relay.pending_method(&id).is_none());
            assert!(relay.admit_incoming(reply, &capture).is_empty());
        }
        for header in [
            json!({"code":-33002,"message":token(&json!(MARKER).to_string())}),
            json!({"code":token("-33002"),"message":MARKER}),
        ] {
            let (relay, id) = pending_request(candidate, "session/prompt");
            let reply = json!({"jsonrpc":"2.0","id":"load","error":header});
            assert!(
                relay
                    .admit_incoming(reply.to_string(), &TranscriptCapture::default())
                    .is_empty()
            );
            assert_eq!(relay.pending_method(&id).as_deref(), Some("session/prompt"));
        }
    }
}

#[test]
fn a_legacy_batch_admits_each_member_once_and_a_protected_batch_is_dropped() {
    let valid = json!({"jsonrpc":"2.0","id":"load","error":{"code":-32004,"message":MARKER}});
    let batch = json!([
        {"jsonrpc":"2.0","id":"load","result":{},"error":{"code":-32004,"message":MARKER}},
        valid,
        valid,
        {"jsonrpc":"2.0","id":"unknown","error":{"code":-32004,"message":MARKER}},
    ])
    .to_string();
    let (relay, id) = pending_load(false);
    let capture = TranscriptCapture::default();
    let output = sdk_lines(relay.admit_incoming(batch.clone(), &capture));
    assert_eq!(
        values(&output),
        [json!([{"jsonrpc":"2.0","id":"load","error":{"code":-32004,"message":"ACP request failed"}}])]
    );
    assert!(relay.pending_method(&id).is_none());

    let (relay, id) = pending_load(true);
    assert!(relay.admit_incoming(batch, &capture).is_empty());
    assert_eq!(relay.pending_method(&id).as_deref(), Some("session/load"));
}

#[test]
fn rejected_peer_requests_are_answered_by_a_host_stub() {
    let stub = |id: &str| json!({"jsonrpc":"2.0","id":id,"method":"_aelix/session/unsupported","params":{}});
    // A Host method whose params were refused gets invalid-params instead.
    let invalid = |id: &str| json!({"jsonrpc":"2.0","id":id,"method":INVALID_PARAMS_STUB,"params":{}});
    let permission = json!({"jsonrpc":"2.0","id":"peer-valid","method":"session/request_permission",
        "params":{"sessionId":"session","toolCall":{"toolCallId":"tool"},"options":[]}});
    for candidate in [true, false] {
        let (relay, _) = pending_load(candidate);
        let capture = TranscriptCapture::default();
        let admitted = values(&sdk_lines(relay.admit_incoming(permission.to_string(), &capture)));
        assert!(matches!(&admitted[..], [request] if request["id"] == "peer-valid"
            && request["method"] == "session/request_permission" && request["params"]["sessionId"] == "session"));
        for (line, expected) in [
            (
                json!({"jsonrpc":"2.0","id":"peer-1","method":"session/request_permission","params":{"sessionId":MARKER}}),
                Some(invalid("peer-1")),
            ),
            (
                json!({"jsonrpc":"2.0","id":"peer-2","method":"fs/read_text_file","params":{"path":MARKER}}),
                Some(stub("peer-2")),
            ),
            (
                json!({"jsonrpc":"2.0","id":"peer-3","method":"session/update","params":{"sessionId":MARKER,"update":{}}}),
                Some(stub("peer-3")),
            ),
            (
                json!({"jsonrpc":"2.0","id":"peer-4","method":"terminal/create","params":{},"detail":MARKER}),
                Some(invalid("peer-4")),
            ),
            (
                json!({"jsonrpc":"2.0","id":"peer-5","method":"_aelix/session/probe","params":{"private":MARKER}}),
                Some(stub("peer-5")),
            ),
            // Without an unambiguous request envelope and a bounded ID there
            // is nothing the Host can answer safely.
            (
                json!({"jsonrpc":"2.0","id":"x".repeat(2048),"method":"fs/read_text_file","params":{}}),
                None,
            ),
            (
                json!({"jsonrpc":"2.0","id":"peer-6","method":"fs/read_text_file","result":{},"params":{}}),
                None,
            ),
            (
                json!({"jsonrpc":"1.0","id":"peer-7","method":"fs/read_text_file","params":{}}),
                None,
            ),
            (
                json!({"jsonrpc":"2.0","id":{"private":MARKER},"method":"fs/read_text_file","params":{}}),
                None,
            ),
            (
                json!({"jsonrpc":"2.0","method":"_aelix/notification","params":{"text":MARKER}}),
                None,
            ),
            (
                json!({"jsonrpc":"2.0","method":"_aelix/session/probe","params":{"private":MARKER}}),
                None,
            ),
        ] {
            let output = sdk_lines(relay.admit_incoming(line.to_string(), &capture));
            assert_eq!(
                values(&output),
                expected.into_iter().collect::<Vec<_>>(),
                "{candidate} {line}"
            );
        }
    }
}

#[test]
fn rejected_updates_receipts_and_protected_batches_invalidate_a_staged_replay() {
    let marker = serde_json::Map::from_iter([(
        crate::protocol::acp_transcript::META.to_owned(),
        json!({"version":1,"nativeSessionId":"native","leafId":"leaf","totalMessages":0,"recovered":false}),
    )]);
    let update = json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"session",
        "update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":MARKER}}}});
    let with = |key: &str, value: Value| {
        let mut frame = update.clone();
        frame[key] = value;
        frame.to_string()
    };
    let duplicate_params = update.to_string().replace(
        r#""sessionId":"session","#,
        r#""sessionId":"session","sessionId":"other","#,
    );
    for (candidate, rejected, invalidates) in [
        (false, None, false),
        (true, None, false),
        (false, Some(with("jsonrpc", json!("1.0"))), true),
        (true, Some(with("detail", json!(MARKER))), true),
        (false, Some(duplicate_params.clone()), true),
        (true, Some(duplicate_params), true),
        (
            false,
            Some(with("params", json!({"sessionId":false,"update":MARKER}))),
            true,
        ),
        (
            true,
            Some(json!({"jsonrpc":"2.0","method":TRANSCRIPT_SETTLED,"params":{"sessionId":false}}).to_string()),
            true,
        ),
        (true, Some(json!([update]).to_string()), true),
        // A well-formed notification that the Host does not route, or an
        // unrelated reply, says nothing about the replay.
        (
            false,
            Some(json!({"jsonrpc":"2.0","method":"_aelix/notification","params":{"text":MARKER}}).to_string()),
            false,
        ),
        (
            true,
            Some(json!({"jsonrpc":"2.0","id":"unknown","error":{"code":-32004,"message":MARKER}}).to_string()),
            false,
        ),
    ] {
        let (relay, id) = pending_load(candidate);
        let capture = TranscriptCapture::default();
        let guard = capture.begin_load(SessionId::new("session")).unwrap();
        guard.register(|| (id.clone(), ()));
        if let Some(line) = rejected.clone() {
            assert!(relay.admit_incoming(line, &capture).is_empty());
        }
        let result = json!({"jsonrpc":"2.0","id":"load","result":{}}).to_string();
        assert_eq!(relay.admit_incoming(result, &capture).len(), 1);
        let finished = guard.take().unwrap().finish(Some(&marker));
        assert_eq!(finished.is_err(), invalidates, "{candidate} {rejected:?}");
    }
}

#[test]
fn initialize_outcomes_select_the_peer_policy_before_any_held_line_is_released() {
    let prelude = "fixture text before initialize";
    // A result for another agent is decoded by the SDK as before, even when
    // it is invalid, so that peer fails at once instead of at the deadline.
    let other = json!({"jsonrpc":"2.0","id":1,"result":{
        "protocolVersion":"one","agentInfo":{"name":"fixture-other","version":"1"}}})
    .to_string();
    let relay = pending_initialize(false);
    let capture = TranscriptCapture::default();
    assert!(relay.admit_incoming(prelude.into(), &capture).is_empty());
    assert_eq!(
        sdk_lines(relay.admit_incoming(other.clone(), &capture)),
        [prelude, other.as_str()]
    );
    assert!(relay.peer_identified() && !relay.aelix_admission());

    // An initialize error names no peer. Both transports keep only its code
    // and never release the held lines.
    let failure = json!({"jsonrpc":"2.0","id":1,"diagnostic":MARKER,"error":{"code":-32603,
        "message":MARKER,"data":{"detail":MARKER}}})
    .to_string();
    for candidate in [false, true] {
        let relay = pending_initialize(candidate);
        let capture = TranscriptCapture::default();
        assert!(relay.admit_incoming(prelude.into(), &capture).is_empty());
        let output = sdk_lines(relay.admit_incoming(failure.clone(), &capture));
        assert_eq!(
            values(&output),
            [json!({"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"ACP request failed"}})],
            "{candidate}"
        );
        assert!(relay.standard_pending.lock().unwrap().is_empty());
    }

    // An aelix-acp claim, typed or not, and a result that cannot be read both
    // settle at once under Aelix admission and discard the held lines.
    let claim = json!({"jsonrpc":"2.0","id":1,"diagnostic":MARKER,"result":{
        "protocolVersion":1,"agentInfo":{"name":"aelix-acp","version":"1"},"agentCapabilities":{}}});
    let untyped_claim = json!({"jsonrpc":"2.0","id":1,"result":{
        "protocolVersion":"one","agentInfo":{"name":"aelix-acp","version":"1"},"detail":MARKER}});
    let unreadable =
        format!(r#"{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":1,"protocolVersion":"{MARKER}"}}}}"#);
    let parse_error = json!({"jsonrpc":"2.0","id":1,"error":{"code":-32700,"message":"ACP request failed"}});
    for (line, settled) in [
        (claim.to_string(), None),
        (untyped_claim.to_string(), Some(parse_error.clone())),
        (unreadable, Some(parse_error)),
    ] {
        let relay = pending_initialize(false);
        let capture = TranscriptCapture::default();
        assert!(relay.admit_incoming(prelude.into(), &capture).is_empty());
        let output = values(&sdk_lines(relay.admit_incoming(line.clone(), &capture)));
        let shown = serde_json::to_string(&output).unwrap();
        assert!(!shown.contains(prelude) && !shown.contains(MARKER), "{line}");
        match settled {
            None => assert!(
                matches!(&output[..], [reply] if reply["id"] == 1 && reply["result"]["agentInfo"]["name"] == "aelix-acp")
            ),
            Some(error) => assert_eq!(output, [error], "{line}"),
        }
        assert!(relay.is_aelix_peer() && relay.standard_pending.lock().unwrap().is_empty());
    }
}

/// A pending request's reply settles from its schema type with the SDK's
/// own decoding, never by waiting for the Host deadline.
fn settle(candidate: bool, method: &str, result: Value) -> Value {
    let (relay, _) = pending_request(candidate, method);
    let capture = TranscriptCapture::default();
    let line = json!({"jsonrpc":"2.0","id":"load","result":result}).to_string();
    let output = values(&sdk_lines(relay.admit_incoming(line, &capture)));
    assert!(
        relay.standard_pending.lock().unwrap().is_empty(),
        "{candidate} {method}"
    );
    let [reply] = &output[..] else {
        panic!("{candidate} {method}: {output:?}");
    };
    assert!(!reply.to_string().contains(MARKER), "{candidate} {method}");
    reply.clone()
}

#[test]
fn unknown_members_are_dropped_and_the_reply_settles() {
    for candidate in [true, false] {
        let reply = settle(
            candidate,
            "session/prompt",
            json!({"stopReason":"end_turn","futureMember":MARKER}),
        );
        assert_eq!(reply["result"], json!({"stopReason":"end_turn"}));
        let reply = settle(
            candidate,
            "session/new",
            json!({"sessionId":"session","futureMember":{"text":MARKER}}),
        );
        assert_eq!(reply["result"], json!({"sessionId":"session"}));
    }
}

#[test]
fn integral_numbers_fill_float_fields() {
    let update = json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"session","update":{
        "sessionUpdate":"usage_update","used":1,"size":2,"cost":{"amount":0,"currency":"USD"}}}});
    let chunk = json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"session","update":{
        "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi","annotations":{"priority":1}}}}});
    for candidate in [true, false] {
        let (relay, _) = pending_load(candidate);
        let capture = TranscriptCapture::default();
        let output = values(&sdk_lines(relay.admit_incoming(update.to_string(), &capture)));
        assert!(matches!(&output[..], [frame] if frame["params"]["update"]["cost"]["amount"] == 0.0));
        let output = values(&sdk_lines(relay.admit_incoming(chunk.to_string(), &capture)));
        assert!(
            matches!(&output[..], [frame] if frame["params"]["update"]["content"]["annotations"]["priority"] == 1.0)
        );
    }
}

#[test]
fn unknown_tool_kinds_decode_as_other() {
    let call = json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"session","update":{
        "sessionUpdate":"tool_call","toolCallId":"tool","title":"Read","kind":"future_kind"}}});
    for candidate in [true, false] {
        let (relay, _) = pending_load(candidate);
        let capture = TranscriptCapture::default();
        let output = sdk_lines(relay.admit_incoming(call.to_string(), &capture));
        let [frame] = &values(&output)[..] else {
            panic!("{candidate}: {output:?}");
        };
        assert_eq!(frame["params"]["update"]["toolCallId"], "tool");
        assert!(!output[0].contains("future_kind"));
    }
}

#[test]
fn config_options_of_a_new_kind_are_skipped() {
    for candidate in [true, false] {
        let reply = settle(
            candidate,
            "session/new",
            json!({"sessionId":"session","configOptions":[{"id":"next","name":MARKER,"type":"future_kind"}]}),
        );
        assert_eq!(reply["result"]["sessionId"], "session");
        assert!(reply["result"]["configOptions"].as_array().is_none_or(Vec::is_empty));
    }
}

#[test]
fn capabilities_this_build_compiles_out_are_ignored() {
    for candidate in [true, false] {
        let relay = pending_initialize(candidate);
        let capture = TranscriptCapture::default();
        let init = json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,
            "agentInfo":{"name":"aelix-acp","version":"1"},
            "agentCapabilities":{"providers":{},"mcpCapabilities":{"http":true,"acp":true}}}});
        let output = values(&sdk_lines(relay.admit_incoming(init.to_string(), &capture)));
        let [reply] = &output[..] else {
            panic!("{candidate}: {output:?}");
        };
        let capabilities = &reply["result"]["agentCapabilities"];
        assert_eq!(capabilities["mcpCapabilities"]["http"], true);
        assert!(capabilities.get("providers").is_none() && capabilities["mcpCapabilities"].get("acp").is_none());
        assert!(relay.is_aelix_peer() || candidate);
    }
}

#[test]
fn members_that_default_on_error_settle_without_their_value() {
    for candidate in [true, false] {
        for modes in [json!(false), json!(MARKER)] {
            let reply = settle(candidate, "session/load", json!({"modes":modes}));
            assert_eq!(reply["result"], json!({}), "{candidate}");
        }
    }
}

#[test]
fn untypeable_results_settle_at_once_with_a_host_parse_error() {
    let parse_error = json!({"jsonrpc":"2.0","id":"load","error":{"code":-32700,"message":"ACP request failed"}});
    for candidate in [true, false] {
        for (method, result) in [
            ("session/prompt", json!({"stopReason":"later","detail":MARKER})),
            ("session/prompt", json!({"detail":MARKER})),
            ("session/prompt", json!({"stopReason":[MARKER]})),
            ("session/prompt", json!([MARKER])),
            ("session/new", json!({"sessionId":false,"detail":MARKER})),
            ("session/load", json!(MARKER)),
            ("session/set_model", json!(MARKER)),
        ] {
            assert_eq!(settle(candidate, method, result), parse_error, "{candidate} {method}");
        }
        // Duplicate or private member names inside the result.
        for result in [
            format!(r#"{{"stopReason":"end_turn","stopReason":"{MARKER}"}}"#),
            json!({"stopReason":"end_turn","extra":{"$serde_json::private::RawValue":MARKER}}).to_string(),
        ] {
            let (relay, _) = pending_request(candidate, "session/prompt");
            let capture = TranscriptCapture::default();
            let line = format!(r#"{{"jsonrpc":"2.0","id":"load","result":{result}}}"#);
            assert_eq!(
                values(&sdk_lines(relay.admit_incoming(line, &capture))),
                std::slice::from_ref(&parse_error)
            );
            assert!(relay.standard_pending.lock().unwrap().is_empty());
        }
    }
}

#[test]
fn unreadable_extension_results_settle_with_an_unknown_outcome() {
    for (result, readable) in [
        (r#"{"value":1}"#.to_owned(), true),
        (format!(r#"{{"value":1,"value":"{MARKER}"}}"#), false),
    ] {
        let relay = RelayConnection::new(true, true);
        relay.identify_peer(true);
        let id = RequestId::Str("ext".into());
        let (reply, mut outcome) = tokio::sync::oneshot::channel();
        relay.wire.lock().unwrap().insert(
            id.clone(),
            super::super::WireRequest {
                deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(60),
                manual_generation: None,
                revoked: Default::default(),
                frame: None,
                started: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                reply,
                stored: None,
                wake: false,
            },
        );
        let capture = TranscriptCapture::default();
        let line = format!(r#"{{"jsonrpc":"2.0","id":"ext","result":{result}}}"#);
        assert_eq!(sdk_lines(relay.admit_incoming(line, &capture)), [sdk_ack(&id)]);
        match outcome.try_recv().unwrap() {
            Ok(value) => assert!(readable && value == json!({"value":1})),
            Err(error) => assert!(!readable && matches!(error, RelayError::TransportUnknown)),
        }
        assert!(relay.wire.lock().unwrap().is_empty());
    }
}

#[test]
fn a_wrong_version_error_for_a_live_extension_is_an_invalid_envelope() {
    let relay = RelayConnection::new(true, true);
    relay.identify_peer(true);
    let id = RequestId::Str("ext".into());
    let (reply, mut outcome) = tokio::sync::oneshot::channel();
    relay.wire.lock().unwrap().insert(
        id.clone(),
        super::super::WireRequest {
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(60),
            manual_generation: None,
            revoked: Default::default(),
            frame: None,
            started: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            reply,
            stored: None,
            wake: false,
        },
    );
    let capture = TranscriptCapture::default();
    let wrong = r#"{"jsonrpc":"1.0","id":"ext","error":{"code":-32603,"message":"refused"}}"#;
    assert!(relay.admit_incoming(wrong.to_owned(), &capture).is_empty());
    assert_eq!(relay.rejections.count(Rejection::Envelope), 1);
    assert_eq!(relay.rejections.count(Rejection::Uncorrelated), 0);
    assert!(outcome.try_recv().is_err(), "the request stays live");
    let line = r#"{"jsonrpc":"2.0","id":"ext","error":{"code":-32603,"message":"refused"}}"#;
    assert_eq!(
        sdk_lines(relay.admit_incoming(line.to_owned(), &capture)),
        [sdk_ack(&id)]
    );
    assert!(matches!(outcome.try_recv(), Ok(Err(RelayError::Agent(-32603)))));
}

#[test]
fn peer_lines_drain_oversized_and_undecodable_lines_for_aelix_and_unidentified_peers() {
    let mut input = vec![b'x'; STDIO_LINE_LIMIT + 2];
    input.extend_from_slice(b"\n\xff\xfe\n{\"jsonrpc\":\"2.0\"}\n");
    for (candidate, identity) in [(true, Some(true)), (false, Some(true)), (false, None)] {
        let relay = Arc::new(RelayConnection::new(candidate, false));
        if let Some(aelix) = identity {
            relay.identify_peer(aelix);
        }
        let mut lines = PeerLines::new(relay);
        let mut buf = BytesMut::from(&input[..]);
        for expected in ["", "", r#"{"jsonrpc":"2.0"}"#] {
            assert_eq!(lines.decode(&mut buf).unwrap().as_deref(), Some(expected));
        }
    }
    // Other agents keep the unbounded legacy decoder.
    let relay = Arc::new(RelayConnection::new(false, false));
    relay.identify_peer(false);
    let mut buf = BytesMut::from(&input[..]);
    let line = PeerLines::new(relay).decode(&mut buf).unwrap().unwrap();
    assert_eq!(line.len(), STDIO_LINE_LIMIT + 2);
}
