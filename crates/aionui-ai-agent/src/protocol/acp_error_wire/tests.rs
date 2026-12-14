use super::*;
use crate::protocol::acp_relay::{IncomingFrame, RelayConnection};
use crate::protocol::acp_transcript::TranscriptCapture;
use agent_client_protocol::schema::v1::RequestId;
use std::collections::HashSet;

fn admit(line: String, method: &str, pending: impl Fn(&RequestId) -> bool) -> (String, HashSet<RequestId>) {
    let relay = RelayConnection::new(false, false);
    let ids: Vec<_> = [1, 2, 3, 4]
        .map(RequestId::Number)
        .into_iter()
        .chain([RequestId::Str("prompt".into())])
        .filter(pending)
        .collect();
    for id in &ids {
        relay.observe_test_request(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":{}}).to_string());
    }
    let output = match relay.admit_aelix(&line, &TranscriptCapture::default()) {
        Some(IncomingFrame::Sdk(line)) => line,
        None => String::new(),
        Some(IncomingFrame::Reverse(_) | IncomingFrame::Dialect(_)) => panic!("unexpected reverse request"),
    };
    (
        output,
        ids.into_iter()
            .filter(|id| relay.pending_method(id).is_none())
            .collect(),
    )
}

fn sanitize_public_errors(
    line: String,
    normalized: Option<Value>,
    pending: Option<&dyn Fn(&RequestId) -> bool>,
) -> (String, HashSet<RequestId>) {
    match pending {
        Some(pending) => admit(line, "session/set_model", pending),
        None => (super::other_peer(line, normalized), HashSet::new()),
    }
}

fn project_session_open_reply(line: String) -> String {
    admit(line, "session/load", |_| true).0
}

fn session_refusal_line(data: &str) -> String {
    format!(r#"{{"jsonrpc":"2.0","id":1,"error":{{"code":-32004,"message":"/private/peer-message","data":{data}}}}}"#)
}

#[test]
fn profile_reselection_reasons_and_original_references_are_public() {
    let revision = format!("sha256:{}", "a".repeat(64));
    for reason in [
        "declined",
        "cancelled",
        "unanswered",
        "changed-again",
        "invalid-record",
        "guard-unavailable",
        "outcome-unknown",
    ] {
        let data = json!({"kind":"profile_reselection_required","reason":reason,
        "recovery":{"action":"restore-original-and-reopen","original":{
            "name":"quiet-review","scope":"project","revision":revision,
        }}});
        let line = session_refusal_line(&data.to_string());
        let output = project_aelix_reply(line.clone(), serde_json::from_str(&line).ok());
        let output: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(
            output["error"],
            json!({"code":-32004,"message":ACP_REQUEST_FAILED,"data":data})
        );
    }
    let data = json!({"kind":"profile_reselection_required","reason":"invalid-record",
        "recovery":{"action":"restore-original-and-reopen","original":null}});
    let line = session_refusal_line(&data.to_string());
    let output = project_aelix_reply(line.clone(), serde_json::from_str(&line).ok());
    assert_eq!(serde_json::from_str::<Value>(&output).unwrap()["error"]["data"], data);
}

#[test]
fn malformed_session_refusal_data_is_removed_before_sdk_dispatch() {
    let revision = format!(r#""sha256:{}""#, "a".repeat(64));
    let valid_ref = format!(r#"{{"name":"quiet","scope":"user","revision":{revision}}}"#);
    let profile_recovery = |reason: &str, recovery: &str| {
        format!(r#"{{"kind":"profile_reselection_required","reason":{reason},"recovery":{recovery}}}"#)
    };
    let recovery = |original: &str| format!(r#"{{"action":"restore-original-and-reopen","original":{original}}}"#);
    let invalid = [
        r#"{"kind":"profile_unavailable","profile":"/private/quiet"}"#.into(),
        r#"{"kind":"profile_unavailable","profile":"C:quiet"}"#.into(),
        r#"{"kind":"profile_unavailable","profile":"../quiet"}"#.into(),
        r#"{"kind":"profile_unavailable","profile":"sk-proj-abcdefgh"}"#.into(),
        r#"{"kind":"profile_unavailable","profile":false}"#.into(),
        r#"{"kind":"profile_unavailable","profile":"quiet","profile":"quiet"}"#.into(),
        format!(r#"{{"kind":"profile_unavailable","profile":"{}"}}"#, "a".repeat(257)),
        r#"{"kind":"restrictions_unenforceable","methods":["tools/set_active","tools/set_active"]}"#.into(),
        r#"{"kind":"restrictions_unenforceable","methods":["tools/set_active","/private/path"]}"#.into(),
        r#"{"kind":"restrictions_unenforceable","methods":"tools/set_active"}"#.into(),
        r#"{"kind":"runtime_control_required","required":1.0}"#.into(),
        r#"{"kind":"runtime_control_required","required":1e400}"#.into(),
        r#"{"kind":"runtime_control_required","required":true}"#.into(),
        r#"{"kind":"runtime_control_required","required":2}"#.into(),
        r#"{"kind":"managed_extension_conflict","private":"/private/path"}"#.into(),
        r#"{"kind":"managed_extension_not_applied","reason":"unexpectedly_loaded"}"#.into(),
        r#"{"kind":"managed_extension_not_applied","reason":"unexpectedly_loaded","extensionId":null}"#.into(),
        r#"{"kind":"managed_extension_not_applied","reason":"/private/path","extensionId":"some-extension"}"#.into(),
        profile_recovery(r#""invalid-record""#, r#"["restore-original-and-reopen",null]"#),
        profile_recovery(r#"{"invalid-record":null}"#, &recovery("null")),
        profile_recovery(r#""none""#, &recovery("null")),
        profile_recovery(r#""declined""#, &recovery("null")),
        profile_recovery(r#""invalid-record""#, r#"{"action":"restore-original-and-reopen"}"#),
        profile_recovery(
            r#""invalid-record""#,
            &recovery(&format!(r#"["quiet","user",{revision}]"#)),
        ),
        profile_recovery(
            r#""cancelled""#,
            &recovery(&valid_ref.replace(r#""user""#, r#""system""#)),
        ),
        profile_recovery(r#""cancelled""#, &recovery(&valid_ref.replace("sha256:", "sha512:"))),
        profile_recovery(
            r#""cancelled""#,
            &recovery(&valid_ref.replace("quiet", "/private/quiet.md")),
        ),
        profile_recovery(
            r#""cancelled""#,
            &recovery(&valid_ref.replace(r#""name":"quiet""#, r#""na\u006de":"first","name":"quiet""#)),
        ),
        profile_recovery(
            r#""cancelled""#,
            &recovery(&valid_ref).replace("restore-original-and-reopen", "reopen"),
        ),
    ];
    for data in invalid {
        let line = session_refusal_line(&data);
        let output = project_session_open_reply(line);
        let output: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(
            output["error"],
            json!({"code":-32004,"message":ACP_REQUEST_FAILED}),
            "{data}"
        );
    }
}

#[test]
fn profile_refusal_projection_requires_an_aelix_peer() {
    let line = session_refusal_line(r#"{"kind":"profile_unavailable","profile":"quiet"}"#);
    let (output, completed) = sanitize_public_errors(line.clone(), serde_json::from_str(&line).ok(), None);
    assert_eq!(output, line);
    assert!(completed.is_empty());
}

#[test]
fn malformed_reply_version_redacts_and_completes_only_pending_aelix_session_opens() {
    for version in [r#""jsonrpc":2,"#, "", r#""jsonrpc":{},"#] {
        let line = format!(
            r#"{{{version}"id":1,"error":{{"code":-32004,"message":"/private/message","data":{{"secret":1e400}}}}}}"#
        );
        let normalized = serde_json::from_str(&line).ok();
        let (rewritten, completed) = admit(line.clone(), "session/load", |id| *id == RequestId::Number(1));
        assert_eq!(completed, HashSet::from([RequestId::Number(1)]), "{version}");
        assert_eq!(
            serde_json::from_str::<Value>(&rewritten).unwrap(),
            json!({"jsonrpc":"2.0","id":1,"error":{"code":-32004,"message":ACP_REQUEST_FAILED}})
        );
        let (unrelated, completed) = sanitize_public_errors(line.clone(), normalized, Some(&|_| false));
        assert!(unrelated.is_empty());
        assert!(completed.is_empty());
    }
    let duplicate_version = r#"{"jsonrpc":2,"jsonrpc":"2.0","id":1,"error":{"code":-32004,"message":"fixture"}}"#;
    let (line, completed) = admit(duplicate_version.to_owned(), "session/load", |_| true);
    assert!(line.is_empty() && completed.is_empty());
    let line = session_refusal_line(r#"{"kind":"profile_unavailable","profile":"quiet"}"#)
        .replace(r#""jsonrpc":"2.0""#, r#""jsonrpc":2"#);
    let rewritten = project_session_open_reply(line.clone());
    assert_eq!(
        serde_json::from_str::<Value>(&rewritten).unwrap()["error"],
        json!({"code":-32004,"message":ACP_REQUEST_FAILED})
    );
    let (legacy_other_peer, _) = sanitize_public_errors(line.clone(), serde_json::from_str(&line).ok(), None);
    assert_eq!(legacy_other_peer, line);
}

#[test]
fn invalid_version_does_not_convert_other_errors_or_hybrids_to_refusals() {
    for (code, extra) in [
        (-32603, ""),
        (-33002, ""),
        (-32004, r#""method":"session/update","#),
        (-32004, r#""result":null,"#),
    ] {
        let line = format!(r#"{{"jsonrpc":2,"id":1,{extra}"error":{{"code":{code},"message":"peer text"}}}}"#);
        let (output, completed) = admit(line.clone(), "session/load", |_| true);
        assert!(output.is_empty());
        assert!(completed.is_empty(), "{line}");
    }

    let line = r#"{"jsonrpc":2,"id":1,"error":{"code":-32004,"message":"peer text"}}"#.to_owned();
    let normalized = serde_json::from_str(&line).ok();
    let (output, completed) = sanitize_public_errors(line.clone(), normalized, Some(&|_| true));
    assert!(output.is_empty());
    assert!(completed.is_empty());
}

#[test]
fn session_open_redacts_unknown_and_untagged_refusal_data() {
    for data in [
        r#"{"kind":"unrecognized","private":"secret"}"#,
        r#"{"private":"secret"}"#,
        r#"["secret"]"#,
        r#""secret""#,
        "null",
    ] {
        let line = session_refusal_line(data);
        let output: Value = serde_json::from_str(&project_session_open_reply(line)).unwrap();
        assert_eq!(output["error"], json!({"code":-32004,"message":ACP_REQUEST_FAILED}));
    }
    let line = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32004,"message":"peer text"}}"#.to_owned();
    let output: Value = serde_json::from_str(&project_session_open_reply(line)).unwrap();
    assert_eq!(output["error"], json!({"code":-32004,"message":ACP_REQUEST_FAILED}));
}

#[test]
fn unrelated_refusal_keeps_its_code_and_discards_unvalidated_peer_text() {
    let line = session_refusal_line(
        r#"{"kind":"managed_extension_change_failed","extensionId":"example:tool","reason":"load_failed","recovered":true}"#,
    );
    let (output, completed) = sanitize_public_errors(line.clone(), serde_json::from_str(&line).ok(), Some(&|_| true));
    assert_eq!(serde_json::from_str::<Value>(&output).unwrap()["error"]["code"], -32004);
    assert!(!output.contains("/private/peer-message"));
    assert_eq!(completed, HashSet::from([RequestId::Number(1)]));
}

fn project_aelix_reply(line: String, normalized: Option<Value>) -> String {
    sanitize_public_errors(line, normalized, Some(&|_| true)).0
}

#[test]
fn malformed_turn_failure_data_keeps_the_correlated_error_without_peer_text() {
    let cases = [
        r#"{"kind":false,"detail":"private peer data"}"#,
        r#"{"kind":"turn_failed_after_dispatch","kind":"unrelated","retryable":false,"cause":{"kind":"provider_auth","retryable":1e400}}"#,
        r#"{"kind":"unrelated","kind":"turn_failed_after_dispatch","cause":{"kind":"provider_auth","retryable":1e400}}"#,
        r#"["unrelated"]"#,
        "null",
    ];
    let errors: Vec<_> = cases
        .iter()
        .map(|data| {
            let line = format!(
                r#"{{"jsonrpc":"2.0","id":1,"error":{{"code":-33002,"message":"private peer text","data":{data}}}}}"#
            );
            let normalized = serde_json::from_str(&line).ok();
            serde_json::from_str::<Value>(&project_aelix_reply(line, normalized)).ok()
        })
        .collect();
    let expected = json!({"jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":ACP_REQUEST_FAILED,
        "data":{"kind":"turn_failed_after_dispatch","retryable":false}}});
    assert_eq!(errors, vec![Some(expected); cases.len()]);
}

#[test]
fn provider_rewrite_uses_pending_ids_and_preserves_other_tagged_errors() {
    let other = r#"{"jsonrpc":"2.0", "id":1, "error":{"code":-33002,"message":"other failure","data":{"kind":"other_failure"}}}"#;
    let success = r#"{"jsonrpc":"2.0", "id":2, "result":null}"#;
    let reply = |id| {
        format!(
            r#"{{"jsonrpc":"2.0", "id":{id}, "error":{{"code":-33002,"message":"peer text","data":{{"kind":false}}}}}}"#
        )
    };
    let late = reply(2);
    let correlated = reply(3);
    let line = format!("[{other},{success},{late},{correlated}]");
    let normalized = serde_json::from_str(&line).ok();
    let pending = HashSet::from([RequestId::Number(1), RequestId::Number(2), RequestId::Number(3)]);
    let (output, completed) = sanitize_public_errors(line, normalized, Some(&|id| pending.contains(id)));
    assert_eq!(completed, pending);
    assert!(!output.contains("other failure"));
    assert_eq!(
        serde_json::from_str::<Value>(&output)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        3
    );
    let rewritten: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(rewritten[2]["id"], 3);
    assert_eq!(
        rewritten[2]["error"],
        json!({"code":-33002,"message":ACP_REQUEST_FAILED,
        "data":{"kind":"turn_failed_after_dispatch","retryable":false}})
    );
}

#[test]
fn provider_rewrite_does_not_claim_invalid_reply_headers() {
    for reply in [
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-33002,"data":{"kind":false}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":null,"data":{"kind":false}}}"#,
    ] {
        let (rewritten, completed) =
            sanitize_public_errors(reply.into(), serde_json::from_str(reply).ok(), Some(&|_| true));
        assert!(rewritten.is_empty());
        assert!(completed.is_empty());
    }
}

fn assert_rejected_provider_reply(line: &str) {
    let pending = |id: &RequestId| id == &RequestId::Number(1);
    let (rewritten, completed) = sanitize_public_errors(line.into(), serde_json::from_str(line).ok(), Some(&pending));
    assert!(completed.is_empty(), "{line}");
    assert!(rewritten.is_empty(), "{line}");
}

#[test]
fn duplicate_provider_headers_never_authorize_settlement() {
    for line in [
        r#"{"jsonrpc":"2.0","id":2,"id":1,"error":{"code":-33002,"message":"peer text","data":{"kind":false}}}"#,
        r#"{"jsonrpc":"1.0","jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":"peer text","data":{}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":null,"error":{"code":-33002,"message":"peer text","data":{"kind":17}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-1,"code":-33002,"message":"peer text"}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":"first","message":"peer text","data":{"kind":""}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":"first","message":"peer text","data":{"kind":"turn_failed_after_dispatch","kind":"other_failure"}}}"#,
    ] {
        assert_rejected_provider_reply(line);
    }
    let wrapped = json!({"$serde_json::private::RawValue":
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":"peer text","data":{"kind":false}}}"#
    });
    assert_rejected_provider_reply(&wrapped.to_string());
}

#[test]
fn ambiguous_provider_headers_remain_rejected_when_data_cannot_normalize() {
    for line in [
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":"peer text","data":{},"data":{"number":1e400}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":"first","message":"peer text","data":{"kind":false,"private":1e400}}}"#,
        r#"{"jsonrpc":"2.0","id":2,"id":1,"error":{"code":-33002,"message":"peer text","data":{"private":1e400}}}"#,
        r#"{"jsonrpc":"2.0","id":2,"id":1,"error":{"code":-33002,"message":"peer text","data":{"private":1e400},"data":{"kind":"other_failure"}}}"#,
    ] {
        assert!(serde_json::from_str::<Value>(line).is_err());
        assert_rejected_provider_reply(line);
    }
}

#[test]
fn provider_rewrite_preserves_explicit_unrelated_kinds_and_uncorrelated_replies() {
    let pending = |id: &RequestId| id == &RequestId::Number(1);
    for line in [
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":"first","message":"other failure","data":{"kind":"other_failure"}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":"first","message":"other failure","data":{"kind":"other_failure","number":1e400}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"id":2,"error":{"code":-33002,"message":"peer text","data":{"kind":false}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"id":null,"error":{"code":-33002,"message":"peer text","data":{"kind":false}}}"#,
    ] {
        let (rewritten, _) = sanitize_public_errors(line.into(), serde_json::from_str(line).ok(), Some(&pending));
        assert!(rewritten.is_empty());
    }
}

#[test]
fn legacy_batch_commits_only_independently_valid_members() {
    let line = r#"[{"jsonrpc":"2.0","id":1,"result":null},{"private":1e400}]"#;
    let pending = |id: &RequestId| id == &RequestId::Number(1);
    let (rewritten, completed) = sanitize_public_errors(line.into(), None, Some(&pending));
    assert_eq!(
        serde_json::from_str::<Value>(&rewritten).unwrap(),
        json!([{"jsonrpc":"2.0","id":1,"result":null}])
    );
    assert_eq!(completed, HashSet::from([RequestId::Number(1)]));

    let reply = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":"peer text","data":{"kind":false}}}"#;
    let (rewritten, completed) = sanitize_public_errors(reply.into(), serde_json::from_str(reply).ok(), Some(&pending));
    assert_eq!(completed, HashSet::from([RequestId::Number(1)]));
    assert!(!rewritten.contains("peer text"));
}

#[test]
fn normalized_wrappers_cannot_supply_response_identity() {
    let reply = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":"peer text","data":{"kind":"turn_failed_after_dispatch","retryable":false,"cause":{"kind":"provider_auth","retryable":false}}}}"#;
    let duplicate_code = reply.replace("\"code\":-33002", "\"code\":-1,\"code\":-33002");
    let wrapped = json!({"$serde_json::private::RawValue": reply}).to_string();
    let wrapped_batch = json!({"$serde_json::private::RawValue": format!("[{reply}]")}).to_string();
    let pending = |id: &RequestId| id == &RequestId::Number(1);
    for line in [duplicate_code, wrapped, wrapped_batch] {
        let normalized = serde_json::from_str(&line).unwrap();
        let (rewritten, completed) = sanitize_public_errors(line, Some(normalized), Some(&pending));
        assert!(completed.is_empty());
        assert!(rewritten.is_empty());
    }
}

#[test]
fn provider_cause_requires_a_strict_raw_object() {
    for cause in [
        r#"{"kind":"provider_auth","retryable":true}"#,
        r#"{"kind":"provider_auth","retryable":"false"}"#,
        r#"{"kind":"provider_auth","retryable":null}"#,
        r#"{"kind":"provider_auth","retryable":0}"#,
        r#"{"kind":"provider_auth","retryable":false,"detail":"private peer data"}"#,
        r#"{"kind":"provider_auth","kind":"unknown","retryable":false}"#,
        r#"{"kind":"provider_auth","retryable":true,"retryable":false}"#,
        r#"{"kind":"provider_auth","retryable":{"$serde_json::private::RawValue":"false"}}"#,
        r#"{"kind":"provider_auth","retryable":{"$serde_json::private::RawValue":"private peer data"}}"#,
        r#"{"kind":"provider_auth","retryable":1e400}"#,
        r#"{"kind":"private peer data","retryable":false}"#,
        r#"{"kind":false,"retryable":false}"#,
        r#"{"kind":"provider_auth"}"#,
        r#"{"retryable":false}"#,
        r#"["provider_auth",false]"#,
        "null",
    ] {
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":1,"error":{{"code":-33002,"message":"private peer text","data":{{"kind":"turn_failed_after_dispatch","retryable":false,"cause":{cause}}}}}}}"#
        );
        let normalized = serde_json::from_str(&line).ok();
        let output = project_aelix_reply(line, normalized);
        let actual: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(
            actual["error"],
            serde_json::json!({"code":-33002,"message":"ACP request failed",
                "data":{"kind":"turn_failed_after_dispatch","retryable":false}}),
            "{cause}",
        );
    }
}

#[test]
fn legacy_batch_preserves_a_valid_provider_cause_and_drops_duplicates() {
    let base = r#""kind":"turn_failed_after_dispatch","retryable":false"#;
    let cause = r#""cause":{"kind":"provider_network","retryable":false}"#;
    let reply = |id, data| {
        format!(
            r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-33002,"message":"private peer text","data":{{{data}}}}}}}"#
        )
    };
    let sibling = r#"{"jsonrpc":"2.0", "id":4, "result":null}"#;
    let line = format!(
        "[{},{},{},{sibling}]",
        reply(1, format!("{base},{cause}")),
        reply(2, format!("{base},{cause},{cause}")),
        reply(3, format!("{base},\"retryable\":false,{cause}")),
    );
    let normalized = serde_json::from_str(&line).unwrap();
    let output = project_aelix_reply(line, Some(normalized));
    let actual: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(
        actual[0]["error"]["data"]["cause"],
        serde_json::json!({"kind":"provider_network","retryable":false})
    );
    for entry in &actual.as_array().unwrap()[1..3] {
        assert_eq!(
            entry["error"]["data"],
            serde_json::json!({"kind":"turn_failed_after_dispatch","retryable":false})
        );
    }
    assert!(!output.contains("private peer text"));
    assert_eq!(
        serde_json::from_str::<Value>(&output)
            .unwrap()
            .as_array()
            .unwrap()
            .last()
            .unwrap(),
        &serde_json::from_str::<Value>(sibling).unwrap()
    );
}

#[test]
fn provider_failure_drops_extra_envelope_fields_without_accepting_hybrids() {
    let data =
        r#"{"kind":"turn_failed_after_dispatch","retryable":false,"cause":{"kind":"provider_auth","retryable":false}}"#;
    for hybrid in ["", r#", "method": "private method""#, r#", "result": "private result""#] {
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":1,"error":{{"code":-33002,"message":"private peer text","data":{data}}},"detail":"private envelope"{hybrid}}}"#
        );
        let normalized = serde_json::from_str(&line).unwrap();
        let output = project_aelix_reply(line, Some(normalized));
        assert!(!output.contains("private"));
        if hybrid.is_empty() {
            let actual: Value = serde_json::from_str(&output).unwrap();
            assert_eq!(actual["error"]["data"], serde_json::from_str::<Value>(data).unwrap());
        } else {
            assert!(output.is_empty());
        }
    }
}

#[test]
fn model_refusal_drops_extra_error_members_before_sdk_trace() {
    let line = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32004,"message":"peer refusal","detail":"SECRET2",
        "data":{"kind":"model_selection_required","configId":"model","availableModels":2,"retryable":false}}}"#;
    let original: Value = serde_json::from_str(line).unwrap();
    let output = project_aelix_reply(line.into(), Some(original.clone()));
    let actual: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(
        actual["error"],
        serde_json::json!({"code":-32004,"message":ACP_REQUEST_FAILED,"data":original["error"]["data"]})
    );
    assert!(!output.contains("SECRET2"));
}

#[test]
fn legacy_batch_preserves_valid_data_and_strips_only_invalid_refusal_data() {
    let line = r#"[
        {"jsonrpc":"2.0","id":1,"error":{"code":-32004,"message":"refusal",
            "data":{"kind":"model_selection_required","configId":"model","availableModels":0,"retryable":false}}},
        {"jsonrpc":"2.0","id":2,"error":{"code":-32004,"message":"refusal",
            "data":{"kind":"model_selection_required","configId":"model","availableModels":0,"availableModels":2,"retryable":false}}},
        {"jsonrpc":"2.0","id":3,"error":{"code":-32004,"message":"other refusal",
            "data":{"kind":"profile_unavailable","profile":"sample"}}},
        {"jsonrpc":"2.0","id":4,"result":null}
    ]"#;
    let original: Value = serde_json::from_str(line).unwrap();
    let output = project_aelix_reply(line.into(), Some(original.clone()));
    let actual: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(actual[0]["id"], 1);
    assert_eq!(actual[0]["error"]["code"], -32004);
    assert_eq!(actual[0]["error"]["message"], ACP_REQUEST_FAILED);
    assert_eq!(actual[0]["error"]["data"], original[0]["error"]["data"]);
    assert_eq!(actual[1]["id"], 2);
    assert_eq!(actual[1]["error"]["code"], -32004);
    assert_eq!(actual[1]["error"]["message"], ACP_REQUEST_FAILED);
    assert!(actual[1]["error"].get("data").is_none());
    assert_eq!(
        actual[2]["error"],
        json!({"code":-32004,"message":ACP_REQUEST_FAILED,
        "data": original[2]["error"]["data"]})
    );
    assert_eq!(actual[3], original[3]);
}

#[test]
fn refusal_survives_a_data_value_that_the_sdk_cannot_normalize() {
    let line = r#"{"jsonrpc":"2.0","id":"prompt","error":{"code":-32004,"message":"refusal",
        "data":{"kind":"model_selection_required","configId":"model",
            "availableModels":{"$serde_json::private::RawValue":"invalid numeric content"},"retryable":false}}}"#;
    assert!(serde_json::from_str::<Value>(line).is_err());
    let output = project_aelix_reply(line.into(), None);
    let actual: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(actual["id"], "prompt");
    assert_eq!(actual["error"]["code"], -32004);
    assert_eq!(actual["error"]["message"], ACP_REQUEST_FAILED);
    assert!(actual["error"].get("data").is_none());

    let sibling = r#"{"jsonrpc":"2.0", "id":2, "result":null}"#;
    let batch = format!("[{line},{sibling}]");
    let output = project_aelix_reply(batch, None);
    let actual: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(actual[0]["error"]["code"], -32004);
    assert!(actual[0]["error"].get("data").is_none());
    assert_eq!(actual[1]["id"], 2);
    assert_eq!(
        serde_json::from_str::<Value>(&output)
            .unwrap()
            .as_array()
            .unwrap()
            .last()
            .unwrap(),
        &serde_json::from_str::<Value>(sibling).unwrap()
    );
}

#[test]
fn recovery_does_not_make_malformed_envelopes_into_error_responses() {
    let data = r#"{"kind":"model_selection_required","availableModels":{"$serde_json::private::RawValue":"invalid"}}"#;
    for hybrid in ["method", "result"] {
        let frame = format!(
            r#"{{"jsonrpc":"2.0","id":1,"{hybrid}":null,"error":{{"code":-32004,"message":"raw","data":{data}}}}}"#
        );
        assert!(serde_json::from_str::<Value>(&frame).is_err());
        assert!(project_aelix_reply(frame, None).is_empty());
    }
    let frame = format!(r#"{{"jsonrpc":"2.0","id":1,"error":[-32004,"raw",{data}]}}"#);
    assert!(project_aelix_reply(frame, None).is_empty());
}

#[test]
fn positional_aelix_refusal_is_redacted_without_admitting_it_as_an_error() {
    let line = r#"{"jsonrpc":"2.0","id":1,"error":[-32004,"/private/message",{"kind":"profile_unavailable","profile":"quiet"}]}"#;
    let normalized: Value = serde_json::from_str(line).unwrap();
    assert!(agent_client_protocol::Error::deserialize(&normalized["error"]).is_ok());
    let (output, completed) = sanitize_public_errors(line.into(), Some(normalized), Some(&|_| true));
    assert!(completed.is_empty());
    assert!(output.is_empty());
}

#[test]
fn aelix_refusal_with_invalid_message_is_redacted_and_still_invalid() {
    let data = r#"{"kind":"model_selection_required","configId":"model","availableModels":2,"retryable":false}"#;
    for message in ["", r#""message":{"private":"peer-text"},"#, r#""message":null,"#] {
        let frame = format!(r#"{{"jsonrpc":"2.0","id":1,"error":{{{message}"code":-32004,"data":{data}}}}}"#);
        let normalized: Value = serde_json::from_str(&frame).unwrap();
        let (output, completed) = sanitize_public_errors(frame, Some(normalized), Some(&|_| true));
        assert!(completed.is_empty());
        assert!(output.is_empty());
    }
}

#[test]
fn recorded_adapter_init_open_close_and_load_pass_the_same_boundary() {
    // Results captured from aelix-acp@31928497/server.py over stdio with the
    // first-party tests/test_profile_reselection.py guarded worker. The
    // capture retains native selectors, modes and private binding metadata.
    let captured = include_str!("../../../tests/fixtures/acp_session_open_31928497.jsonl");
    for line in captured.lines() {
        let row: Value = serde_json::from_str(line).unwrap();
        let method = row["method"].as_str().unwrap();
        let result = &row["result"];
        let frame = json!({"jsonrpc":"2.0","id":1,"result":result}).to_string();
        let (safe, completed) = admit(frame, method, |id| *id == RequestId::Number(1));
        assert_eq!(completed, HashSet::from([RequestId::Number(1)]), "{method}");
        let admitted: Value = serde_json::from_str(&safe).unwrap();
        for field in [
            "protocolVersion",
            "agentInfo",
            "configOptions",
            "modes",
            "sessionId",
            "_meta",
        ] {
            assert_eq!(admitted["result"].get(field), result.get(field), "{method} {field}");
        }
        assert_eq!(
            admitted["result"].pointer("/agentCapabilities/_meta"),
            result.pointer("/agentCapabilities/_meta")
        );
    }
}

#[test]
fn generic_codes_and_stale_resource_classification_survive_without_peer_prose() {
    for code in [-32000, -32602, -32603, -33004, -39999] {
        let frame = json!({"jsonrpc":"2.0","id":1,"error":{"code":code,"message":"private peer","data":{"unknown":"private peer"}}});
        let (line, _) = admit(frame.to_string(), "session/load", |_| true);
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["error"], json!({"code":code,"message":ACP_REQUEST_FAILED}));
    }
    for (data, expected) in [
        (json!({"uri":"/private/resource"}), json!({"uri":"resource"})),
        (
            json!({"error":"Session not found: private-id"}),
            json!({"error":"Session not found: saved session"}),
        ),
    ] {
        let frame = json!({"jsonrpc":"2.0","id":1,"error":{"code":-32002,"message":"private peer","data":data}});
        let (line, _) = admit(frame.to_string(), "session/load", |_| true);
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["error"]["data"], expected);
        assert!(!line.contains("private"));
    }
}

/// Under serde_json 1.0.157 a RawValue capture rejects the private token, so
/// only the header scanner can recover these refusals from another agent.
#[test]
fn other_peer_recovers_a_token_wrapped_refusal_and_keeps_batch_siblings_raw() {
    let refusal = r#"{"jsonrpc":"2.0","id":"prompt","error":{"code":-32004,"message":"private refusal",
        "data":{"kind":"model_selection_required","configId":"model",
            "availableModels":{"$serde_json::private::RawValue":"invalid numeric content"},"retryable":false}}}"#;
    assert!(serde_json::from_str::<Value>(refusal).is_err());
    assert!(serde_json::from_str::<Vec<&RawValue>>(&format!("[{refusal}]")).is_err());
    let expected = json!({"jsonrpc":"2.0","id":"prompt","error":{"code":-32004,"message":ACP_REQUEST_FAILED}});
    let output = other_peer(refusal.into(), None);
    assert_eq!(serde_json::from_str::<Value>(&output).unwrap(), expected);

    let sibling = r#"{"jsonrpc":"2.0", "id":2, "result":{"value":{"$serde_json::private::RawValue":"2"}}}"#;
    let output = other_peer(format!("[{refusal}, {sibling}]"), None);
    assert!(!output.contains("private refusal"), "{output}");
    assert!(output.ends_with(&format!(",{sibling}]")), "{output}");
    let first = output
        .strip_prefix('[')
        .unwrap()
        .strip_suffix(&format!(",{sibling}]"))
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(first).unwrap(), expected);

    // A repeated or private envelope name defeats recovery, and the line
    // reaches the SDK as before.
    for line in [
        refusal.replacen(r#""id":"prompt""#, r#""id":"prompt","id":"other""#, 1),
        json!({"$serde_json::private::RawValue": refusal}).to_string(),
    ] {
        assert_eq!(other_peer(line.clone(), serde_json::from_str(&line).ok()), line);
    }
}
