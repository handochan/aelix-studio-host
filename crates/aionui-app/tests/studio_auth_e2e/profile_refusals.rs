use super::*;

fn refusal_body(data: Value) -> Value {
    let mut body = json!({
        "message": "The Agent cannot perform this operation",
        "protocol_code": -32004,
        "code": "USER_AGENT_OPERATION_REFUSED",
        "ownership": "user_agent",
        "detail": "ACP request failed",
        "retryable": false,
        "feedback_recommended": false
    });
    if !data.is_null() {
        body["data"] = data;
    }
    body
}

#[tokio::test]
async fn protected_session_load_refusals_reach_studio() {
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    std::fs::write(dir.join("relay-calls.host-bytes-enabled"), "").unwrap();
    let host = start_relay_host(dir, fixture(dir).await).await;
    let reselection = json!({
        "kind": "profile_reselection_required", "reason": "unanswered",
        "recovery": {"action":"restore-original-and-reopen", "original":{
            "name":"quiet", "scope":"user",
            "revision":"sha256:1db1f5963ef9139b31457b3d0d9ca7cf56ccda47688c029724745b86195f0c2a"
        }}
    });
    let valid = [
        json!({
            "kind": "profile_reselection_required", "reason": "invalid-record",
            "recovery": {"action":"restore-original-and-reopen","original":{
                "name":"Quiet","scope":"user",
                "revision":"sha256:1db1f5963ef9139b31457b3d0d9ca7cf56ccda47688c029724745b86195f0c2a"
            }}
        }),
        reselection,
        json!({"kind":"profile_unavailable","profile":"quiet"}),
        json!({"kind":"profile_unavailable","profile":"Quiet"}),
        json!({"kind":"restrictions_unenforceable","methods":["agents/use","tools/set_active"]}),
        json!({"kind":"runtime_control_required","required":1}),
        json!({"kind":"managed_extension_conflict"}),
        json!({"kind":"managed_extension_not_applied","reason":"unexpectedly_loaded"}),
    ];
    let mut cases: Vec<_> = valid
        .into_iter()
        .map(|public| {
            let mut wire = public.clone();
            if wire["kind"] == "managed_extension_not_applied" {
                wire["extensionId"] = json!("operator:private-extension");
            }
            (wire.to_string(), public)
        })
        .collect();
    cases.push((
        r#"{"kind":"profile_reselection_required","reason":"invalid-record","recovery":{"action":"restore-original-and-reopen","original":"/private/profile.md","original":null}}"#.into(),
        Value::Null,
    ));
    cases.push((
        r#"{"kind":"runtime_control_required","required":1e400}"#.into(),
        Value::Null,
    ));
    cases.push((
        r#"{"kind":"profile_unavailable","profile":"sk-proj-abcdefgh"}"#.into(),
        Value::Null,
    ));
    // A kind behind serde_json's private value token is not validated.
    cases.push((
        r#"{"kind":{"$serde_json::private::RawValue":"\"profile_unavailable\""},"profile":"quiet"}"#.into(),
        Value::Null,
    ));
    for (wire, public) in cases {
        let id = create(&host, dir, "builtin-aelix").await;
        let root = format!("{}/api/conversations/{id}", host.url);
        ensure_and_discover(&host, &root).await;
        host.tasks.kill_and_wait(&id, None).await;
        let frame = format!(
            r#"{{"jsonrpc":"2.0","id":"fixture-rpc-id","error":{{"code":-32004,"message":"private-h1-standard-refusal","data":{wire}}}}}"#
        );
        std::fs::write(dir.join("relay-calls.load-refusal"), frame).unwrap();
        let expected = refusal_body(public);
        let response = read(
            host.client
                .post(format!("{root}/runtime/ensure"))
                .header(PRIVATE_HEADER, FIXTURE_TOKEN)
                .send()
                .await
                .unwrap(),
            StatusCode::BAD_GATEWAY,
        )
        .await;
        assert_eq!(response["details"], expected, "{wire}");
        let expected_tip = json!({
            "type":"error", "content":expected["message"], "source":"send_failed",
            "code":expected["code"], "details":expected["detail"], "error":expected
        });
        if expected.get("data").is_some() {
            byte_grants::assert_studio_error(&host, &id, expected, expected_tip).await;
        } else {
            byte_grants::assert_studio_error_frame(&host, &id, "tips", expected_tip.clone(), expected_tip).await;
        }
        host.tasks.kill_and_wait(&id, None).await;
    }
}

#[tokio::test]
async fn legacy_session_load_refusal_reaches_http_details() {
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    let host = start_relay_host(dir, fixture(dir).await).await;
    let id = create(&host, dir, "custom-aelix").await;
    let ensure = || {
        host.client
            .post(format!("{}/api/conversations/{id}/runtime/ensure", host.url))
            .header(PRIVATE_HEADER, FIXTURE_TOKEN)
    };
    read(ensure().send().await.unwrap(), StatusCode::OK).await;
    host.tasks.kill_and_wait(&id, None).await;
    let data = json!({"kind":"profile_unavailable","profile":"quiet"});
    let frame = json!({"jsonrpc":"2.0","id":"fixture-rpc-id","diagnostic":"/private/envelope",
        "error":{"code":-32004,"message":"/private/message","data":data}});
    std::fs::write(dir.join("relay-calls.load-refusal"), frame.to_string()).unwrap();
    let rejected = read(ensure().send().await.unwrap(), StatusCode::BAD_GATEWAY).await;
    assert_eq!(rejected["details"], refusal_body(data));
}

#[tokio::test]
async fn legacy_unknown_load_refusal_redacts_the_reply_and_keeps_the_generic_tip() {
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    let host = start_relay_host(dir, fixture(dir).await).await;
    let id = create(&host, dir, "custom-aelix").await;
    let response = host
        .client
        .post(format!("{}/api/conversations/{id}/runtime/ensure", host.url))
        .header(PRIVATE_HEADER, FIXTURE_TOKEN)
        .send()
        .await
        .unwrap();
    read(response, StatusCode::OK).await;
    host.tasks.kill_and_wait(&id, None).await;

    let frame = json!({"jsonrpc":"2.0","id":"fixture-rpc-id",
        "error":{"code":-32004,"message":"private-h1-standard-message",
            "data":{"kind":"unknown","path":"private-h1-standard-path"}}});
    std::fs::write(dir.join("relay-calls.load-refusal"), frame.to_string()).unwrap();
    let error = refusal_body(Value::Null);
    let tip = json!({"type":"error","content":error["message"],"source":"send_failed",
        "code":error["code"],"details":error["detail"],"error":error});
    byte_grants::assert_studio_error_frame(&host, &id, "tips", tip.clone(), tip).await;
}

#[tokio::test]
async fn unrelated_slash_action_refusals_keep_existing_prompt_details() {
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    std::fs::write(dir.join("relay-calls.host-bytes-enabled"), "").unwrap();
    let host = start_relay_host(dir, fixture(dir).await).await;
    for (agent, wire, public, detail) in [
        (
            "custom-aelix",
            json!({"kind":"client_action_required","action":"new_session"}),
            json!({"kind":"client_action_required","action":"new_session"}),
            "/new_session requires Aelix Studio's client-action integration",
        ),
        (
            "builtin-aelix",
            json!({"kind":"extension_owned_by_launch","source":"/operator/private-extension.py"}),
            json!({"kind":"extension_owned_by_launch","source":"launch-managed extension"}),
            "ACP request failed",
        ),
    ] {
        let frame = json!({"jsonrpc":"2.0","id":"fixture-rpc-id",
            "error":{"code":-32004,"message":"/new_session requires Aelix Studio's client-action integration","data":wire}});
        std::fs::write(dir.join("relay-calls.provider-raw-prompt-reply"), frame.to_string()).unwrap();
        let id = create(&host, dir, agent).await;
        let mut expected = refusal_body(public);
        expected["detail"] = json!(detail);
        let tip = json!({"type":"error","content":expected["message"],"error":expected});
        byte_grants::assert_studio_error(&host, &id, expected, tip).await;
        host.tasks.kill_and_wait(&id, None).await;
    }
}

#[tokio::test]
async fn invalid_version_load_refusal_settles_without_peer_text_in_sdk_tracing() {
    for (agent, initialize) in [("builtin-aelix", "relay"), ("custom-aelix", "standard")] {
        let trace = byte_grants::ByteTrace::default();
        let capture = trace.clone();
        let _subscriber = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_ansi(false)
                .with_max_level(tracing::Level::TRACE)
                .with_writer(move || capture.clone())
                .finish(),
        );
        let directory = tempfile::tempdir().unwrap();
        let dir = directory.path();
        std::fs::write(dir.join("relay-calls.host-bytes-enabled"), "").unwrap();
        let host = start_relay_host(dir, fixture(dir).await).await;
        let id = create(&host, dir, agent).await;
        let ensure = || {
            host.client
                .post(format!("{}/api/conversations/{id}/runtime/ensure", host.url))
                .header(PRIVATE_HEADER, FIXTURE_TOKEN)
        };
        read(ensure().send().await.unwrap(), StatusCode::OK).await;
        assert_eq!(
            std::fs::read_to_string(dir.join("relay-calls.initialize")).unwrap(),
            initialize
        );
        host.tasks.kill_and_wait(&id, None).await;

        // The stdio child sends this as its only reply and keeps reading stdin.
        std::fs::write(
            dir.join("relay-calls.load-refusal"),
            r#"{"jsonrpc":2,"id":"fixture-rpc-id","error":{"code":-32004,"message":"/private/bad-version-message","data":{"kind":"profile_unavailable","profile":"/private/bad-version-profile"}}}"#,
        )
        .unwrap();
        let response = tokio::time::timeout(Duration::from_secs(10), async {
            read(ensure().send().await.unwrap(), StatusCode::BAD_GATEWAY).await
        })
        .await
        .expect("the malformed refusal should settle without another reply");
        assert_eq!(response["details"], refusal_body(Value::Null));

        let log = String::from_utf8(trace.0.lock().unwrap().clone()).unwrap();
        // The invariant is that no peer text reaches the trace, whether or not
        // a legacy connection traces SDK frames. The HTTP details above show
        // that the SDK received the Host-built refusal.
        if initialize == "relay" {
            // The protected connection disables the SDK's frame diagnostics.
            assert!(!log.contains("Received JSON-RPC message"));
        }
        assert!(!log.contains("/private/bad-version-"));
    }
}

#[tokio::test]
async fn protected_session_new_preserves_the_runtime_control_version() {
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    std::fs::write(dir.join("relay-calls.host-bytes-enabled"), "").unwrap();
    let data = json!({"kind":"runtime_control_required","required":1});
    std::fs::write(dir.join("relay-calls.recovery-fixture"), data.to_string()).unwrap();
    let host = start_relay_host(dir, fixture(dir).await).await;
    let id = create(&host, dir, "builtin-aelix").await;
    let root = format!("{}/api/conversations/{id}", host.url);
    let response = read(
        host.client
            .post(format!("{root}/runtime/ensure"))
            .header(PRIVATE_HEADER, FIXTURE_TOKEN)
            .send()
            .await
            .unwrap(),
        StatusCode::BAD_GATEWAY,
    )
    .await;
    assert_eq!(response["details"], refusal_body(data));
}

#[tokio::test]
async fn protected_resource_relay_keeps_result_conflicts_and_code_only_errors() {
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    std::fs::write(dir.join("relay-calls.host-bytes-enabled"), "").unwrap();
    std::fs::write(dir.join("relay-calls.resource-refusals"), "").unwrap();
    let host = start_relay_host(dir, fixture(dir).await).await;
    let id = create(&host, dir, "builtin-aelix").await;
    let root = format!("{}/api/conversations/{id}", host.url);
    let binding = ensure_and_discover(&host, &root).await;
    let post = |method: &str, payload: Value| {
        host.client
            .post(format!("{root}/acp-extensions"))
            .header(PRIVATE_HEADER, FIXTURE_TOKEN)
            .json(&json!({"method":format!("_aelix/session/{method}"),"bindingId":binding,"payload":payload}))
    };
    let profile = json!({"name":"quiet","scope":"user","revision":format!("sha256:{}", "a".repeat(64))});
    let request_id = "019aa123-0001-7000-8000-000000000001";
    let conflict = read(
        post("profiles/use", json!({"profile":profile,"requestId":request_id}))
            .send()
            .await
            .unwrap(),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        conflict["data"]["result"],
        json!({
            "accepted":false,"reason":"profile-changed","recorded":profile,"candidate":null,"differences":[],
            "recovery":{"action":"restore-original-and-reopen","original":profile}
        })
    );
    let denied = read(
        post(
            "selections/set",
            json!({"scope":"global","kind":"skill","changes":[{"key":"review","on":false}],
            "requestId":request_id}),
        )
        .send()
        .await
        .unwrap(),
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;
    assert_eq!(
        denied,
        json!({"success":false,"code":"EXT_AGENT_ERROR",
        "error":"ACP agent rejected the extension request","details":{"rpcCode":-33102}})
    );
    let unknown = read(
        post("tools/set-active", json!({"names":[],"requestId":request_id}))
            .send()
            .await
            .unwrap(),
        StatusCode::BAD_GATEWAY,
    )
    .await;
    assert_eq!(
        unknown,
        json!({"success":false,"code":"EXT_OUTCOME_UNKNOWN",
        "error":"ACP extension outcome is unknown","details":{"retryable":false}})
    );
    host.tasks.kill_and_wait(&id, None).await;
}

#[path = "inbound_admission.rs"]
mod inbound_admission;
