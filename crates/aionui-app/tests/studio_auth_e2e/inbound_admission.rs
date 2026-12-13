use super::*;

const MARKER: &str = "private-h1-standard-canary";
const ID: &str = "fixture-rpc-id";

/// The child stays alive. Only the known-good refusal has the expected public
/// data. This distinguishes dropping a frame from accidentally settling it.
async fn exercise(agent: &str, sequence: impl FnOnce(Value) -> String, oversized: bool, public: Value) {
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
    host.tasks.kill_and_wait(&id, None).await;
    trace.0.lock().unwrap().clear();

    let good = json!({"jsonrpc":"2.0","id":ID,"error":{"code":-32004,"message":"fixture refusal","data":public}});
    std::fs::write(dir.join("relay-calls.load-refusal"), sequence(good)).unwrap();
    if oversized {
        std::fs::write(dir.join("relay-calls.oversized-line"), "").unwrap();
    }
    let response = tokio::time::timeout(Duration::from_secs(10), async {
        read(ensure().send().await.unwrap(), StatusCode::BAD_GATEWAY).await
    })
    .await
    .expect("the subsequent valid response must settle the open");
    let expected = refusal_body(public);
    assert_eq!(response["details"], expected);
    assert!(!response.to_string().contains("private-h1-standard"));
    let tip = json!({"type":"error","content":expected["message"],"source":"send_failed",
        "code":expected["code"],"details":expected["detail"],"error":expected});
    if expected.get("data").is_some() {
        byte_grants::assert_studio_error(&host, &id, expected, tip).await;
    } else {
        byte_grants::assert_studio_error_frame(&host, &id, "tips", tip.clone(), tip).await;
    }
    host.tasks.kill_and_wait(&id, None).await;
    let log = String::from_utf8(trace.0.lock().unwrap().clone()).unwrap();
    assert!(
        !log.contains("private-h1-standard"),
        "canary crossed the diagnostic boundary"
    );
    assert_eq!(
        log.lines()
            .filter(|line| line.contains("ACP request settled")
                && line.contains("session/load")
                && line.contains("pending_standard=0"))
            .count(),
        2,
        "one complete retirement per HTTP and message-send load"
    );
    let mut sdk = log.lines().filter(|line| line.contains("Received JSON-RPC message"));
    if agent == "builtin-aelix" {
        assert!(sdk.next().is_none());
    } else {
        assert!(sdk.any(|line| line.contains("ACP request failed")));
    }
}

#[tokio::test]
async fn malformed_input_is_private_before_dialect_transcript_and_sdk_dispatch() {
    for agent in ["custom-aelix", "builtin-aelix"] {
        exercise(
            agent,
            |good| {
                let mut lines = vec![
                    format!("{{{MARKER}"),
                    format!(r#"{{"jsonrpc":"2.0","id":"{ID}","result":null,"error":{{"code":-33002,"message":"{MARKER}","data":{{"count":1e400}}}}}}"#),
                    json!({"jsonrpc":2,"id":ID,"method":"session/update","error":{"code":-33002,"message":MARKER},
                    "params":{"sessionId":MARKER,"update":{"sessionUpdate":"session_end"}}})
                    .to_string(),
                    json!({"jsonrpc":"2.0","id":"unknown-id","error":{"code":-32004,"message":MARKER}}).to_string(),
                    json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":false,"update":MARKER}})
                        .to_string(),
                    json!({"jsonrpc":"1.0","id":ID,"error":{"code":-32603,"message":MARKER}}).to_string(),
                ];
                lines.push(good.to_string());
                lines.join("\n")
            },
            false,
            json!({"kind":"profile_unavailable","profile":"quiet"}),
        )
        .await;
    }
}

#[tokio::test]
async fn oversized_lines_are_drained_before_reading_the_valid_reply() {
    for agent in ["builtin-aelix", "custom-aelix"] {
        exercise(
            agent,
            |good| good.to_string(),
            true,
            json!({"kind":"profile_unavailable", "profile":"quiet"}),
        )
        .await;
    }
}

#[tokio::test]
async fn rejected_responses_leave_the_protected_request_available_for_its_reply() {
    exercise(
        "builtin-aelix",
        |good| {
            let error = json!({"code":-32004,"message":MARKER});
            [
                json!({"jsonrpc":"2.0","id":ID,"method":null,"error":error}).to_string(),
                json!({"jsonrpc":"2.0","id":ID,"result":{"modes":false}}).to_string(),
                json!({"jsonrpc":"2.0","id":ID,"result":{},"error":error}).to_string(),
                format!(r#"{{"jsonrpc":"2.0","id":"{ID}","id":"{ID}","error":{error}}}"#),
                json!({"jsonrpc":"2.0","id":ID,"error":{"code":-32004,"message":[MARKER]}}).to_string(),
                good.to_string(),
            ]
            .join("\n")
        },
        false,
        json!({"kind":"runtime_control_required","required":1}),
    )
    .await;
}

#[tokio::test]
async fn only_the_first_valid_reply_reaches_the_legacy_batch_or_protected_stream() {
    for agent in ["custom-aelix", "builtin-aelix"] {
        exercise(
            agent,
            |good| {
                let duplicate = json!({"jsonrpc":"2.0","id":ID,"error":{"code":-32004,"message":MARKER}});
                if agent == "custom-aelix" {
                    format!("{}\n{duplicate}", json!([good, duplicate]))
                } else {
                    format!("{good}\n{duplicate}")
                }
            },
            false,
            Value::Null,
        )
        .await;
    }
}

#[tokio::test]
async fn protected_config_timeout_retires_the_wait_and_rejects_the_late_child_reply() {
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
    for suffix in ["host-bytes-enabled", "config-timeout"] {
        std::fs::write(dir.join(format!("relay-calls.{suffix}")), "").unwrap();
    }
    let host = start_relay_host(dir, fixture(dir).await).await;
    let id = create(&host, dir, "builtin-aelix").await;
    let root = format!("{}/api/conversations/{id}", host.url);
    ensure_and_discover(&host, &root).await;
    let set = || {
        host.client
            .put(format!("{root}/config-options/fixture-choice"))
            .header(PRIVATE_HEADER, FIXTURE_TOKEN)
            .json(&json!({"value":"two"}))
    };
    let response = tokio::time::timeout(Duration::from_secs(20), set().send())
        .await
        .unwrap()
        .unwrap();
    let body = read(response, StatusCode::BAD_GATEWAY).await;
    assert_eq!(
        body,
        json!({"success":false,"code":"BAD_GATEWAY","error":"Upstream service unavailable."})
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while !dir.join("relay-calls.late-config-sent").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let next = read(set().send().await.unwrap(), StatusCode::OK).await;
    assert_eq!(next["data"]["config_options"][0]["current_value"], "two");
    let log = String::from_utf8(trace.0.lock().unwrap().clone()).unwrap();
    assert_eq!(
        log.lines()
            .filter(|line| line.contains("ACP request settled")
                && line.contains("session/set_config_option")
                && line.contains("pending_standard=0"))
            .count(),
        2
    );
    assert!(!log.contains("private-h1-standard-late-config"));
}

#[tokio::test]
async fn protected_extension_reply_retires_after_the_valid_result() {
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
    for suffix in ["host-bytes-enabled", "extension-followup"] {
        std::fs::write(dir.join(format!("relay-calls.{suffix}")), "").unwrap();
    }
    let host = start_relay_host(dir, fixture(dir).await).await;
    let id = create(&host, dir, "builtin-aelix").await;
    let root = format!("{}/api/conversations/{id}", host.url);
    let binding = ensure_and_discover(&host, &root).await;
    trace.0.lock().unwrap().clear();
    let response = tokio::time::timeout(Duration::from_secs(10), async {
        let request = host
            .client
            .post(format!("{root}/acp-extensions"))
            .header(PRIVATE_HEADER, FIXTURE_TOKEN)
            .json(&json!({"method":"_aelix/session/probe/echo","bindingId":binding,"payload":{"value":"accepted"}}));
        read(request.send().await.unwrap(), StatusCode::OK).await
    })
    .await
    .unwrap();
    assert_eq!(response["data"]["result"], "accepted");
    let log = String::from_utf8(trace.0.lock().unwrap().clone()).unwrap();
    assert_eq!(
        log.lines()
            .filter(|line| line.contains("ACP request settled")
                && line.contains(r#"method="extension""#)
                && line.contains("pending_extensions=0"))
            .count(),
        1
    );
    assert!(!log.contains("private-h1-standard"));
}
