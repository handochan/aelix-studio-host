use super::*;

#[test]
fn byte_grant_capability_requires_a_built_in_standalone_offer() {
    let response: InitializeResponse = serde_json::from_value(json!({
        "protocolVersion": 1,
        "agentInfo": {"name": "aelix-acp", "version": "fixture"},
        "agentCapabilities": {"_meta": {
            "aelix/sessionRelay": {"version": 1, "requests": ["_aelix/session/probe"], "notifications": []},
            "aelix/hostBytes": {"version": 1}
        }}
    }))
    .unwrap();
    for standalone in [true, false] {
        let relay = RelayConnection::new(true, standalone);
        relay.negotiate(&response);
        let mut meta = None;
        let attempt = relay.prepare_open(&mut meta, None);
        relay.opened(SessionId::new("s"), attempt, meta.as_ref());
        let discovery = relay.discovery().unwrap();
        assert_eq!(discovery.requests, ["_aelix/session/probe"]);
        assert_eq!(discovery.host_bytes, standalone);
        assert_eq!(relay.byte_grants(&discovery.binding_id).is_ok(), standalone);
    }
}

use futures_util::StreamExt;
use tokio_util::codec::FramedRead;

#[tokio::test]
async fn acp_relay_standard_stdio_line_limit_counts_bytes_without_delimiter() {
    let start = r#"{"jsonrpc":"2.0","id":9,"result":{"large":"한"#;
    let end = r#""}}"#;
    for (bytes, delimiter, accepted) in [
        (16 * 1024 * 1024 + 58, "\n", true),
        (STDIO_LINE_LIMIT - 1, "\n", true),
        (STDIO_LINE_LIMIT, "\r\n", true),
        (STDIO_LINE_LIMIT + 1, "\n", false),
        (STDIO_LINE_LIMIT + 1, "\r\n", false),
    ] {
        let mut frame = Vec::with_capacity(bytes + delimiter.len());
        frame.extend_from_slice(start.as_bytes());
        frame.resize(bytes - end.len(), b'x');
        frame.extend_from_slice(end.as_bytes());
        frame.extend_from_slice(delimiter.as_bytes());
        let mut reader = FramedRead::new(frame.as_slice(), stdio_codec(true));
        let received = reader
            .next()
            .await
            .expect("frame or size error")
            .and_then(check_stdio_line);
        assert_eq!(received.is_ok(), accepted);
        if let Ok(received) = received {
            assert_eq!(received.len(), bytes);
        }
    }
}

#[test]
fn acp_relay_json_bounds_ignore_escaped_strings_and_reject_unsafe_integers() {
    assert!(valid_json_bounds(
        br#"{"text":"\\\"]}]","integer":9007199254740991,"real":1.2e47}"#
    ));
    for number in ["9007199254740992", "-9007199254740992", "99999999999999999999999"] {
        assert!(!valid_json_bounds(number.as_bytes()));
    }
    let nested = |depth| format!("{}null{}", "[".repeat(depth), "]".repeat(depth));
    assert!(valid_json_bounds(nested(32).as_bytes()));
    assert!(!valid_json_bounds(nested(33).as_bytes()));
}
