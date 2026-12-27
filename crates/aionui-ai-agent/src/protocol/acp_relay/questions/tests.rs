use std::time::Duration;

use agent_client_protocol::schema::v1::SessionId;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;

use super::*;
use crate::protocol::acp_relay::test_peer::{NOTIFY, Peer};

impl Peer {
    /// `true` when the relay kept the request from the ordinary router.
    fn asks(&self, frame: &Value) -> bool {
        self.says(frame.clone()).is_empty()
    }

    fn withdraws(&self, id: &str) {
        self.says(json!({"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":id}}));
    }

    fn ids(&self) -> Vec<String> {
        let questions = self.relay.questions().into_iter();
        questions.map(|(row, _)| row.confirmation.id).collect()
    }

    fn answer(&self, id: &str, option: &str) -> Result<oneshot::Receiver<Result<(), RelayError>>, RelayError> {
        self.relay.answer_question(id, "call", option, admission())
    }

    /// Let the writer put the queued answer on the pipe.
    async fn write(&mut self) -> String {
        let frame = self.stdin.recv().await.unwrap();
        let mut pipe = Vec::new();
        let answer = frame.answer.unwrap();
        answer.write(&mut pipe, &self.relay, &frame.line).await.unwrap();
        String::from_utf8(pipe).unwrap()
    }
}

fn admission() -> RelayWriteAdmission {
    RelayWriteAdmission::new(None, Instant::now() + Duration::from_secs(45), |write| write())
}

fn question(id: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"session/request_permission","params":{"sessionId":"s",
        "toolCall":{"toolCallId":"call","title":"bash","kind":"execute","rawInput":{"command":"true"}},
        "options":[{"optionId":"allow-once","name":"Allow once","kind":"allow_once"},
            {"optionId":"reject-once","name":"Reject","kind":"reject_once"}]}})
}

fn child_question(id: &str) -> Value {
    let mut frame = question(id);
    frame["params"]["toolCall"]["_meta"] = json!({"aelix/child":{"id":"sub-a","background":true}});
    frame
}

fn cancelled(id: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":{"outcome":{"outcome":"cancelled"}}})
}

#[tokio::test]
async fn an_answer_settles_its_question_once_for_every_tab() {
    let mut peer = Peer::subscribed();
    assert!(peer.asks(&question("rpc")));
    let shown = peer.shown();
    let id = shown[0]["data"]["msg_id"].as_str().unwrap().to_owned();
    assert_eq!(peer.ids(), [id.clone()]);
    for (instance, call, option) in [
        ("studio-question-other", "call", "allow-once"),
        (&id, "another call", "allow-once"),
        (&id, "call", "allow-always"),
    ] {
        let refused = peer.relay.answer_question(instance, call, option, admission());
        assert_eq!(
            refused.err(),
            Some(RelayError::StaleBinding),
            "{instance} {call} {option}"
        );
    }
    let receipt = peer.answer(&id, "allow-once").unwrap();
    // The second tab is late although nothing is on the pipe yet.
    assert!(peer.ids().is_empty());
    assert_eq!(peer.answer(&id, "reject-once").err(), Some(RelayError::StaleBinding));
    let line = peer.write().await;
    assert!(line.ends_with('\n'));
    assert_eq!(
        line.parse::<Value>().unwrap(),
        json!({"jsonrpc":"2.0","id":"rpc","result":{"outcome":{"outcome":"selected","optionId":"allow-once"}}})
    );
    assert_eq!(receipt.await.unwrap(), Ok(()));
    assert_eq!(
        peer.shown(),
        [json!({"name":"confirmation.remove","data":{
            "conversation_id":"conversation","bindingId":shown[0]["data"]["bindingId"],"id":id}})]
    );
    assert_eq!(peer.answer(&id, "allow-once").err(), Some(RelayError::StaleBinding));
    // The settled request gets no second reply, whatever happens later.
    peer.withdraws("rpc");
    peer.relay.cancel_questions();
    peer.relay.invalidate();
    assert!(peer.replies().is_empty());
}

#[tokio::test]
async fn every_way_to_retire_a_question_cancels_it_once() {
    let ends: [(&str, fn(&Peer)); 5] = [
        ("withdrawn", |peer| peer.withdraws("rpc")),
        ("stopped", |peer| peer.relay.cancel_questions()),
        ("replaced", |peer| drop(peer.open(&[NOTIFY]))),
        ("closed", |peer| peer.relay.invalidate()),
        // Two live requests with one ID can only share one reply.
        ("repeated ID", |peer| assert!(peer.asks(&question("rpc")))),
    ];
    for (reason, end) in ends {
        for in_flight in [false, true] {
            let mut peer = Peer::subscribed();
            assert!(peer.asks(&question("rpc")));
            let id = peer.ids().remove(0);
            peer.shown();
            let receipt = in_flight.then(|| peer.answer(&id, "allow-once").unwrap());
            end(&peer);
            assert!(peer.ids().is_empty(), "{reason}");
            assert_eq!(peer.answer(&id, "allow-once").err(), Some(RelayError::StaleBinding));
            if let Some(receipt) = receipt {
                // The answer was queued first and finds its question gone.
                assert_eq!(peer.write().await, "", "{reason}");
                assert!(receipt.await.is_err(), "{reason}");
            }
            assert_eq!(peer.replies(), [cancelled("rpc")], "{reason}");
            let removals = peer.shown().len();
            assert_eq!(
                removals,
                usize::from(!["replaced", "closed"].contains(&reason)),
                "{reason}"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_cannot_be_written_leaves_the_question_waiting() {
    let mut peer = Peer::subscribed();
    assert!(peer.asks(&question("rpc")));
    let id = peer.ids().remove(0);
    peer.shown();
    let deadline = Instant::now() + Duration::from_secs(45);
    // The operator logged out between the click and the pipe.
    let session = aionui_common::WsSessionGuard::new(|| false, || async { false });
    let revoked = RelayWriteAdmission::new(Some(session), deadline, |_| {});
    // Another agent took the place of this one.
    let replaced = RelayWriteAdmission::new(None, deadline, |_| {});
    for (admission, reason) in [
        (revoked, RelayError::AuthorizationRevoked),
        (replaced, RelayError::StaleBinding),
    ] {
        let receipt = peer
            .relay
            .answer_question(&id, "call", "allow-once", admission)
            .unwrap();
        assert_eq!(peer.write().await, "");
        assert_eq!(receipt.await.unwrap(), Err(reason));
        assert_eq!(peer.ids(), [id.clone()]);
    }
    // The browser went away before the answer reached the pipe.
    drop(peer.answer(&id, "allow-once").unwrap());
    assert_eq!(peer.write().await, "");
    assert_eq!(peer.ids(), [id.clone()]);

    // A blocked pipe keeps the answer only until its deadline.
    let receipt = peer.answer(&id, "allow-once").unwrap();
    let frame = peer.stdin.recv().await.unwrap();
    let (mut pipe, mut acp) = tokio::io::duplex(1);
    pipe.write_all(b"x").await.unwrap();
    let answer = frame.answer.unwrap();
    answer.write(&mut pipe, &peer.relay, &frame.line).await.unwrap();
    assert_eq!(receipt.await.unwrap(), Err(RelayError::Unavailable));
    assert_eq!(peer.ids(), [id.clone()]);
    assert_eq!(acp.read_u8().await.unwrap(), b'x');
    assert!(peer.shown().is_empty());

    let receipt = peer.answer(&id, "reject-once").unwrap();
    assert!(peer.write().await.contains("reject-once"));
    assert_eq!(receipt.await.unwrap(), Ok(()));
}

#[tokio::test]
async fn a_partial_answer_ends_the_transport_and_is_unknown() {
    let mut peer = Peer::subscribed();
    assert!(peer.asks(&question("rpc")));
    let id = peer.ids().remove(0);
    let receipt = peer.answer(&id, "allow-once").unwrap();
    let frame = peer.stdin.recv().await.unwrap();
    let (mut pipe, mut acp) = tokio::io::duplex(8);
    let answer = frame.answer.unwrap();
    let write = answer.write(&mut pipe, &peer.relay, &frame.line);
    tokio::pin!(write);
    assert!(futures_util::poll!(&mut write).is_pending());
    let mut part = [0; 8];
    acp.read_exact(&mut part).await.unwrap();
    // Stop comes while the rest still waits. No other frame may follow.
    peer.relay.cancel_questions();
    assert!(write.await.is_err());
    assert!(receipt.await.is_err());
}

#[tokio::test]
async fn a_question_without_a_scope_is_cancelled_or_left_to_the_ordinary_router() {
    // Before the open reply nothing is held, whoever asks.
    let mut early = Peer::connected(&[NOTIFY]);
    let _attempt = early.relay.prepare_open(&mut None, Some(&SessionId::new("s")));
    for ask in [question("parent"), child_question("child")] {
        assert!(early.asks(&ask));
    }
    assert_eq!(early.replies(), [cancelled("parent"), cancelled("child")]);
    assert!(early.ids().is_empty());

    // A parent without children, a refused echo and a request-only peer have
    // no subscribers. Their own questions keep the ordinary route.
    let narrowed = Peer::connected(&[NOTIFY]);
    narrowed.open(&[]);
    let refused = Peer::connected(&[NOTIFY]);
    let attempt = refused.relay.prepare_open(&mut None, None);
    refused.relay.opened(SessionId::new("s"), attempt, None);
    let request_only = Peer::connected(&[]);
    for mut peer in [narrowed, refused, request_only] {
        assert!(!peer.asks(&question("parent")));
        assert!(peer.asks(&child_question("child")));
        assert_eq!(peer.replies(), [cancelled("child")]);
        assert!(peer.ids().is_empty());
    }
}

#[tokio::test]
async fn a_question_that_cannot_be_answered_is_cancelled_at_once() {
    let mut peer = Peer::subscribed();
    let mut foreign = question("foreign session");
    foreign["params"]["sessionId"] = json!("another");
    let mut empty = question("no options");
    empty["params"]["options"] = json!([]);
    let mut repeated = question("one option twice");
    repeated["params"]["options"][1]["optionId"] = json!("allow-once");
    for ask in [foreign, empty, repeated] {
        assert!(peer.asks(&ask));
        assert_eq!(peer.replies(), [cancelled(ask["id"].as_str().unwrap())]);
    }
    for n in 0..MAX_WAITING {
        assert!(peer.asks(&question(&format!("rpc-{n}"))));
        peer.shown();
    }
    assert!(peer.replies().is_empty());
    assert!(peer.asks(&question("one too many")));
    assert_eq!(peer.replies(), [cancelled("one too many")]);
    assert_eq!(peer.ids().len(), MAX_WAITING);
}

#[tokio::test]
async fn cancellations_survive_a_full_queue() {
    let mut peer = Peer::subscribed();
    for n in 0..20 {
        assert!(peer.asks(&question(&format!("rpc-{n}"))));
    }
    // The writer takes nothing while its queue holds eight frames.
    peer.relay.cancel_questions();
    let mut ids = Vec::new();
    while ids.len() < 20 {
        let frame = peer.stdin.recv().await.unwrap();
        let reply: Value = serde_json::from_str(&frame.line).unwrap();
        assert_eq!(reply["result"]["outcome"]["outcome"], "cancelled");
        ids.push(reply["id"].as_str().unwrap().to_owned());
    }
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 20);
}

#[tokio::test]
async fn a_question_names_the_turn_that_waits_for_it() {
    let peer = Peer::subscribed();
    let session = SessionId::new("s");
    let prompt = RequestId::Str("prompt".into());
    let turns = || -> Vec<_> {
        let turn = |frame: &Value| frame["data"]["turn_id"].as_str().unwrap().to_owned();
        peer.shown().iter().map(turn).collect()
    };
    assert!(peer.asks(&question("idle")));
    peer.relay.begin_prompt(&session, "turn-1", || (prompt.clone(), ()));
    // ACP cannot ask for a prompt that it has not received.
    assert!(peer.asks(&question("before the prompt")));
    peer.relay.register_test_request(prompt.clone(), "session/prompt");
    let written = peer
        .relay
        .write_standard_delimiter(&prompt, || std::task::Poll::Ready(Ok(1)));
    assert!(written.is_ready());
    assert!(peer.asks(&question("parent")));
    let mut foreground = child_question("foreground child");
    foreground["params"]["toolCall"]["_meta"]["aelix/child"]["background"] = json!(false);
    assert!(peer.asks(&foreground));
    assert!(peer.asks(&child_question("background child")));
    assert_eq!(turns(), ["", "", "turn-1", "turn-1", ""]);
    let waits: Vec<_> = peer.relay.questions().into_iter().map(|(_, waits)| waits).collect();
    assert_eq!(waits, [false, false, true, true, false]);
}
