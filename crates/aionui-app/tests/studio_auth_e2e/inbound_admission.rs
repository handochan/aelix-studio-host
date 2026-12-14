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
    // Every sequence here has rejected frames, which leave a code-only warning.
    assert!(
        log.lines()
            .any(|line| line.contains("WARN") && line.contains("Rejected Aelix inbound frame")),
        "a rejection must be visible at warn"
    );
    assert_eq!(
        log.lines()
            .filter(|line| line.contains("ACP request settled")
                && line.contains("session/load")
                && line.contains("pending_standard=0")
                && line.contains("pending_extensions=0"))
            .count(),
        2,
        "one complete retirement per HTTP and message-send load"
    );
    // No peer text reached the trace above, whether or not a legacy
    // connection traces SDK frames. The protected one never does.
    if agent == "builtin-aelix" {
        assert!(!log.contains("Received JSON-RPC message"));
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

/// Every parse outcome of the inbound boundary, in one reply sequence for a
/// live child, before and after the one valid reply.
fn every_outcome(agent: &str, good: Value) -> String {
    let error = json!({"code":-32004,"message":MARKER});
    let duplicate = json!({"jsonrpc":"2.0","id":ID,"error":error});
    let mut lines = vec![
        // Malformed JSON.
        format!("{{{MARKER}"),
        // Wrong JSON-RPC versions: an unrelated code and a dialect-shaped hybrid.
        json!({"jsonrpc":"1.0","id":ID,"error":{"code":-32603,"message":MARKER}}).to_string(),
        json!({"jsonrpc":2,"id":ID,"method":"session/update","error":{"code":-33002,"message":MARKER},
            "params":{"sessionId":MARKER,"update":{"sessionUpdate":"session_end"}}})
        .to_string(),
        // Duplicate member names in the envelope and in the error.
        format!(r#"{{"jsonrpc":"2.0","id":"{ID}","id":"{ID}","error":{error}}}"#),
        format!(r#"{{"jsonrpc":"2.0","id":"{ID}","error":{{"code":-32004,"message":"x","message":"{MARKER}"}}}}"#),
        // Wrong types in an error object and a notification.
        json!({"jsonrpc":"2.0","id":ID,"error":{"code":-32004,"message":[MARKER]}}).to_string(),
        json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":false,"update":MARKER}}).to_string(),
        // Both method and error; both result and error with undecodable data.
        json!({"jsonrpc":"2.0","id":ID,"method":null,"error":error}).to_string(),
        format!(
            r#"{{"jsonrpc":"2.0","id":"{ID}","result":null,"error":{{"code":-33002,"message":"{MARKER}","data":{{"count":1e400}}}}}}"#
        ),
        // Unknown ID.
        json!({"jsonrpc":"2.0","id":"unknown-id","error":error}).to_string(),
    ];
    // The valid reply, then duplicates for its settled ID: a legacy batch
    // sibling and a separate frame.
    lines.push(if agent == "custom-aelix" {
        json!([good, duplicate]).to_string()
    } else {
        good.to_string()
    });
    lines.push(duplicate.to_string());
    lines.join("\n")
}

/// Also oversized: the child first writes a line above the 32 MiB limit.
#[tokio::test]
async fn every_parse_outcome_stays_private_and_the_open_settles_once() {
    for agent in ["custom-aelix", "builtin-aelix"] {
        exercise(
            agent,
            |good| every_outcome(agent, good),
            true,
            json!({"kind":"profile_unavailable","profile":"quiet"}),
        )
        .await;
    }
}

/// The child answers its open only after the Host answers both requests, so
/// a dropped request would stall the open instead of passing.
#[tokio::test]
async fn rejected_peer_requests_get_one_host_reply_without_peer_text() {
    for agent in ["custom-aelix", "builtin-aelix"] {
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
        for suffix in ["host-bytes-enabled", "peer-requests"] {
            std::fs::write(dir.join(format!("relay-calls.{suffix}")), "").unwrap();
        }
        let host = start_relay_host(dir, fixture(dir).await).await;
        let id = create(&host, dir, agent).await;
        let ensure = host
            .client
            .post(format!("{}/api/conversations/{id}/runtime/ensure", host.url))
            .header(PRIVATE_HEADER, FIXTURE_TOKEN)
            .send();
        let response = tokio::time::timeout(Duration::from_secs(10), ensure)
            .await
            .expect("the open must not wait on an unanswered peer request")
            .unwrap();
        read(response, StatusCode::OK).await;
        host.tasks.kill_and_wait(&id, None).await;

        let replies = std::fs::read_to_string(dir.join("relay-calls.peer-replies")).unwrap();
        let replies: Vec<Value> = replies
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let mut ids: Vec<_> = replies.iter().map(|reply| reply["id"].as_str().unwrap()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["peer-request-permission", "peer-request-unknown"], "{agent}");
        for reply in &replies {
            // Invalid params for a Host method; method-not-found otherwise.
            let invalid = reply["id"] == "peer-request-permission";
            assert_eq!(
                reply["error"]["code"],
                if invalid { -32602 } else { -32601 },
                "{agent} {reply}"
            );
            assert!(!invalid || reply["error"].get("data").is_none(), "{agent} {reply}");
            assert!(reply.get("result").is_none());
            assert!(!reply.to_string().contains("private-h1-standard"), "{agent} {reply}");
        }
        let log = String::from_utf8(trace.0.lock().unwrap().clone()).unwrap();
        assert!(!log.contains("private-h1-standard"), "{agent}: peer text reached a log");
    }
}

/// An initialize error names no peer, so neither a generic launch (here of
/// another agent) nor the builtin launch lets its text reach a diagnostic.
/// Startup reports the same failed handshake either way.
#[tokio::test]
async fn initialize_failures_settle_at_once_without_peer_text() {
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
    let db = fixture(dir).await;
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/acp_relay.py");
    sqlx::query(
        "INSERT INTO agent_metadata
         (id, agent_id, user_id, name, backend, agent_type, agent_source, command, args, created_at, updated_at)
         VALUES ('custom-other', 'custom-other', 'system_default_user', 'custom-other', 'aelix', 'acp', 'custom',
                 'python3', ?, 1, 1)",
    )
    .bind(json!([script, dir.join("relay-calls"), "fixture-other"]).to_string())
    .execute(db.pool())
    .await
    .unwrap();
    let host = start_relay_host(dir, db).await;
    std::fs::write(dir.join("relay-calls.initialize-error"), "").unwrap();
    for agent in ["custom-other", "custom-aelix", "builtin-aelix"] {
        let id = create(&host, dir, agent).await;
        let root = format!("{}/api/conversations/{id}", host.url);
        let mut upgrade = host.upgrade();
        upgrade
            .headers_mut()
            .insert(PRIVATE_HEADER, FIXTURE_TOKEN.parse().unwrap());
        let (mut websocket, _) = tokio_tungstenite::connect_async(upgrade).await.unwrap();
        let accepted = read(
            host.client
                .post(format!("{root}/messages"))
                .header(PRIVATE_HEADER, FIXTURE_TOKEN)
                .json(&json!({"content": "Fixture prompt"}))
                .send()
                .await
                .unwrap(),
            StatusCode::ACCEPTED,
        )
        .await;
        let turn_id = accepted["data"]["turn_id"].as_str().unwrap().to_owned();
        // Well inside the initialize budget: the error itself settles it.
        let live = tokio::time::timeout(Duration::from_secs(10), async {
            let mut errors = Vec::new();
            loop {
                let frame = websocket.next().await.unwrap().unwrap();
                let Ok(text) = frame.to_text() else { continue };
                let event: Value = serde_json::from_str(text).unwrap();
                if event["data"]["conversation_id"] != id || event["data"]["turn_id"] != turn_id {
                    continue;
                }
                match event["name"].as_str() {
                    Some("message.stream") if matches!(event["data"]["type"].as_str(), Some("error" | "tips")) => {
                        errors.push(event["data"]["data"].clone());
                    }
                    Some("turn.completed") => break errors,
                    _ => {}
                }
            }
        })
        .await
        .expect("an initialize error settles the handshake");
        assert!(
            matches!(&live[..], [error] if error["error"]["code"] == "USER_AGENT_STARTUP_FAILED"),
            "{agent} {live:?}"
        );
        let history = read(
            host.client
                .get(format!("{root}/messages"))
                .header(PRIVATE_HEADER, FIXTURE_TOKEN)
                .send()
                .await
                .unwrap(),
            StatusCode::OK,
        )
        .await;
        for surface in [json!(live), history] {
            assert!(
                !surface.to_string().contains("private-h1-standard"),
                "{agent} {surface}"
            );
        }
        host.tasks.kill_and_wait(&id, None).await;
    }
    let log = String::from_utf8(trace.0.lock().unwrap().clone()).unwrap();
    assert!(
        !log.contains("private-h1-standard"),
        "initialize text reached a diagnostic"
    );
    // The startup log keeps the Host classification of the code-only error.
    let failures: Vec<_> = log
        .lines()
        .filter(|line| line.contains("Failed to establish ACP protocol connection"))
        .collect();
    assert!(
        failures.len() >= 3
            && failures
                .iter()
                .all(|line| line.contains("agent_internal") && line.contains("code=-32603")),
        "{failures:?}"
    );
}

/// A correlated open result settles at once: typed with the schema's own
/// decoding, or with a Host parse error when it cannot be typed.
#[tokio::test]
async fn open_results_settle_at_once_typed_or_with_a_host_parse_error() {
    let tolerated = json!({"modes":MARKER,"futureMember":MARKER,
        "configOptions":[{"id":"next","name":MARKER,"type":"future_kind"}]});
    for agent in ["custom-aelix", "builtin-aelix"] {
        for (result, status) in [
            (tolerated.clone(), StatusCode::OK),
            (json!([MARKER]), StatusCode::BAD_GATEWAY),
        ] {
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
            let reply = json!({"jsonrpc":"2.0","id":ID,"result":result});
            std::fs::write(dir.join("relay-calls.load-refusal"), reply.to_string()).unwrap();
            // Well inside the 120-second open deadline.
            let response = tokio::time::timeout(Duration::from_secs(10), async {
                read(ensure().send().await.unwrap(), status).await
            })
            .await
            .expect("the open settles from its one reply");
            assert!(!response.to_string().contains(MARKER), "{agent} {response}");
            host.tasks.kill_and_wait(&id, None).await;
            let log = String::from_utf8(trace.0.lock().unwrap().clone()).unwrap();
            assert!(!log.contains(MARKER), "{agent}: peer text reached a log");
            assert_eq!(log.contains("untypeable_body"), status != StatusCode::OK, "{agent}");
        }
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
