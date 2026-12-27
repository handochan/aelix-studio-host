use std::task::Poll;

use aionui_api_types::AcpExtensionRequest;
use aionui_realtime::EventBroadcaster;
use tokio::time::Instant;

use super::*;
use crate::protocol::acp_relay::test_peer::{CALL, NOTIFY, Peer};
use crate::protocol::acp_relay::{DEADLINE, RelayCall, RelayError, RelayWriteAdmission};

impl Peer {
    /// Dispatch one extension request, as far as its first byte on the pipe.
    fn dispatches(&self, id: &str) -> RelayCall {
        self.dispatches_method(id, CALL)
    }

    fn dispatches_method(&self, id: &str, method: &str) -> RelayCall {
        let id = RequestId::Str(id.into());
        let request = AcpExtensionRequest {
            binding_id: self.relay.binding_id().unwrap(),
            method: method.into(),
            payload: Default::default(),
        };
        let admission = RelayWriteAdmission::new(None, Instant::now() + DEADLINE, |write| write());
        let call = self.relay.dispatch(request, admission, |_| id.clone()).unwrap();
        let generation = self.relay.session.lock().unwrap().open_generation;
        let written = self.relay.first_write(&id, generation, || Poll::Ready(Ok(1)));
        assert!(written.is_some());
        call
    }

    fn answers(&self, id: &str) {
        self.says(json!({"jsonrpc":"2.0","id":id,"result":{}}));
    }

    /// `true` when the update reached the ordinary stream.
    fn updates(&self, update: Value, origin: Option<&str>) -> bool {
        let mut frame = json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":update}});
        if let Some(origin) = origin {
            frame["params"]["_meta"] = json!({"aelix/noticeTurn":{"requestId":origin}});
        }
        !self.says(frame).is_empty()
    }
}

fn text(text: &str) -> Value {
    json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}})
}

fn nested_call(parent: &str) -> Value {
    json!({"sessionUpdate":"tool_call","toolCallId":"sub-b:t9","title":"write","kind":"edit","status":"in_progress",
        "_meta":{"parentToolCallId":parent,"aelix/child":{"id":"sub-b","seq":5}}})
}

/// What is in the stream now: texts, call IDs and the end.
fn stream(turn: &mut NoticeTurn) -> Vec<String> {
    std::iter::from_fn(|| turn.events.try_recv().ok())
        .map(|event| match event {
            AgentStreamEvent::Text(text) => text.content,
            AgentStreamEvent::AcpToolCall(call) => call.update.tool_call_id,
            AgentStreamEvent::Finish(_) => "finish".into(),
            event => panic!("unexpected {event:?}"),
        })
        .collect()
}

#[tokio::test]
async fn marked_output_becomes_one_turn_of_its_own() {
    let peer = Peer::subscribed();
    let mut turns = peer.relay.take_notice_turns().unwrap();
    assert!(peer.relay.take_notice_turns().is_none());
    let (mut first, mut second) = (peer.dispatches("first"), peer.dispatches("second"));
    assert!(!peer.updates(text("a"), Some("first")));
    // A user turn speaks in between. Its stream gets its own words only.
    assert!(peer.updates(text("user turn"), None));
    let tool = json!({"sessionUpdate":"tool_call","toolCallId":"tool","title":"read","status":"in_progress"});
    assert!(!peer.updates(tool, Some("first")));
    assert!(!peer.updates(text("b"), Some("first")));
    let mut turn = turns.try_recv().unwrap();
    assert!(!turn.turn_id.is_empty());
    assert_eq!(stream(&mut turn), ["a", "tool", "b"]);
    // Nobody but the writer shows or ends this turn.
    assert!(peer.shown().is_empty());

    peer.answers("first");
    assert_eq!(stream(&mut turn), ["finish"]);
    assert_eq!(first.reply.try_recv().unwrap(), Ok(json!({})));
    assert!(first.output.try_recv() == Err(mpsc::error::TryRecvError::Empty));
    drop(turn);
    assert_eq!(first.output.recv().await, None);
    // The caller that joined the same round has no output to wait for.
    peer.answers("second");
    assert_eq!(second.reply.try_recv().unwrap(), Ok(json!({})));
    assert_eq!(second.output.recv().await, None);
    assert!(turns.try_recv().is_err());
}

#[tokio::test]
async fn output_of_no_live_request_goes_nowhere() {
    let peer = Peer::subscribed();
    let mut turns = peer.relay.take_notice_turns().unwrap();
    assert!(!peer.updates(text("unknown"), Some("never sent")));
    let _answered = peer.dispatches("answered");
    peer.answers("answered");
    assert!(!peer.updates(text("late"), Some("answered")));
    let _retired = peer.dispatches("retired");
    peer.open(&[NOTIFY]);
    assert!(!peer.updates(text("retired"), Some("retired")));
    // The successor relays no notifications, so it has no scope at all.
    peer.open(&[]);
    let _unscoped = peer.dispatches("unscoped");
    assert!(!peer.updates(text("unscoped"), Some("unscoped")));
    assert!(turns.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn a_request_stays_reserved_after_its_http_deadline() {
    let peer = Peer::subscribed();
    let mut turns = peer.relay.take_notice_turns().unwrap();
    let mut call = peer.dispatches("slow");
    // The reader gives the HTTP request up after two minutes.
    peer.relay.next_timeout().await;
    assert_eq!(call.reply.try_recv().unwrap(), Err(RelayError::DeadlineUnknown));
    let refused = peer.relay.rejections.total();
    assert!(!peer.updates(text("late"), Some("slow")));
    let mut turn = turns.try_recv().unwrap();
    assert_eq!(stream(&mut turn), ["late"]);
    peer.answers("slow");
    assert_eq!(stream(&mut turn), ["finish"]);
    assert_eq!(peer.relay.rejections.total(), refused);
    // The reply was the end. A second one names nothing.
    peer.answers("slow");
    assert_eq!(peer.relay.rejections.total(), refused + 1);
}

#[tokio::test]
async fn a_retired_binding_ends_its_turn_without_a_finish() {
    let ends: [fn(&Peer); 3] = [
        |peer| drop(peer.open(&[NOTIFY])),
        |peer| peer.relay.invalidate(),
        |peer| peer.relay.disconnected(),
    ];
    for end in ends {
        let peer = Peer::subscribed();
        let mut turns = peer.relay.take_notice_turns().unwrap();
        let _call = peer.dispatches("wake");
        assert!(!peer.updates(text("a"), Some("wake")));
        let mut turn = turns.try_recv().unwrap();
        end(&peer);
        assert_eq!(stream(&mut turn), ["a"]);
        assert!(turn.events.recv().await.is_none());
        // Its frames reach nobody any more.
        turn.subscribers
            .broadcast(aionui_api_types::WebSocketMessage::new("message.stream", json!({})));
        assert!(peer.shown().is_empty());
    }
}

#[tokio::test]
async fn a_childs_own_call_is_shown_to_subscribers_only() {
    let peer = Peer::subscribed();
    assert!(!peer.updates(nested_call("call-1"), None));
    let shown = peer.shown();
    let binding = peer.relay.binding_id().unwrap();
    assert_eq!(
        shown,
        [
            json!({"name":"message.stream","data":{"user_id":"owner","conversation_id":"conversation",
            "bindingId":binding,"msg_id":"sub-b:t9","turn_id":"","type":"acp_tool_call","hidden":false,"data":{
                "session_id":"s","update":{"session_update":"tool_call","tool_call_id":"sub-b:t9","title":"write",
                    "kind":"edit","status":"in_progress"},
                "_meta":{"parentToolCallId":"call-1","aelix/child":{"id":"sub-b","seq":5}}}}})
        ]
    );
    // A child that a notice turn launched belongs to that turn.
    let mut turns = peer.relay.take_notice_turns().unwrap();
    let _call = peer.dispatches("wake");
    assert!(!peer.updates(nested_call("call-2"), Some("wake")));
    let mut turn = turns.try_recv().unwrap();
    assert_eq!(peer.shown()[0]["data"]["turn_id"], turn.turn_id.as_str());
    assert!(stream(&mut turn).is_empty());

    // Without subscribers there is no place for it. The parent's own card and
    // its metadata stay in the ordinary stream.
    let unscoped = Peer::connected(&[]);
    unscoped.open(&[]);
    assert!(!unscoped.updates(nested_call("call-1"), None));
    let notice = json!({"jsonrpc":"2.0","method":"_aelix/notice","params":{"sessionId":"s","event":"queued"}});
    assert!(unscoped.says(notice).is_empty());
    assert_eq!(unscoped.relay.rejections.total(), 0);
    let mut card = nested_call("call-1");
    card["_meta"] = json!({"aelix/child":{"id":"sub-b"}});
    assert!(unscoped.updates(card.clone(), None));
    assert!(peer.updates(card, None));
}

#[tokio::test]
async fn a_question_in_a_notice_turn_names_that_turn() {
    let mut peer = Peer::subscribed();
    let mut turns = peer.relay.take_notice_turns().unwrap();
    let _call = peer.dispatches("wake");
    let ask = |id: &str, origin: &str| {
        json!({"jsonrpc":"2.0","id":id,"method":"session/request_permission","params":{"sessionId":"s",
            "_meta":{"aelix/noticeTurn":{"requestId":origin}},"toolCall":{"toolCallId":"call","title":"bash"},
            "options":[{"optionId":"allow-once","name":"Allow once","kind":"allow_once"}]}})
    };
    assert!(peer.says(ask("known", "wake")).is_empty());
    let shown = peer.shown();
    assert_eq!(shown[0]["data"]["turn_id"], turns.try_recv().unwrap().turn_id);
    assert!(shown[0]["data"]["data"].get("_meta").is_none());
    // The user can write meanwhile.
    assert!(matches!(&peer.relay.questions()[..], [(_, false)]));
    assert!(peer.says(ask("unknown", "never sent")).is_empty());
    assert!(peer.shown().is_empty());
    assert_eq!(peer.replies()[0]["id"], "unknown");
}

#[tokio::test]
async fn stop_finds_the_session_of_an_unanswered_request() {
    let peer = Peer::subscribed();
    let mut turns = peer.relay.take_notice_turns().unwrap();
    assert!(peer.relay.notice_session("").is_none());
    let _call = peer.dispatches("wake");
    // The turn has no name before its first output.
    assert!(peer.relay.notice_session("").is_some());
    assert!(!peer.updates(text("a"), Some("wake")));
    let turn = turns.try_recv().unwrap();
    assert!(peer.relay.notice_session(&turn.turn_id).is_some());
    assert!(peer.relay.notice_session("another turn").is_none());
    peer.answers("wake");
    assert!(peer.relay.notice_session("").is_none());
    assert!(peer.relay.notice_session(&turn.turn_id).is_none());
}

#[tokio::test(start_paused = true)]
async fn a_prompt_waits_until_no_notice_turn_holds_the_session() {
    let peer = Peer::subscribed();
    let sid = SessionId::new("s");
    let limit = || Instant::now() + DEADLINE;
    // An ordinary request does not hold the session, unless a turn comes of it.
    let _list = peer.dispatches("list");
    assert_eq!(peer.relay.background_work(), 0);
    let over = peer.relay.notice_turns_over(&sid, limit(), || false).await;
    assert!(matches!(over, Hold::Over(0)));

    let _wake = peer.dispatches_method("wake", WAKE);
    assert_eq!(peer.relay.background_work(), 1);
    assert!(peer.relay.woken_since(&sid, 0));
    let too_long = peer.relay.notice_turns_over(&sid, limit(), || false).await;
    assert!(matches!(too_long, Hold::TooLong));
    let stopped = peer.relay.notice_turns_over(&sid, limit(), || true).await;
    assert!(matches!(stopped, Hold::Stopped));
    let (over, ()) = tokio::join!(peer.relay.notice_turns_over(&sid, limit(), || false), async {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        peer.answers("wake");
    });
    assert!(matches!(over, Hold::Over(1)));
    // It has ended, and still explains a refusal that came meanwhile.
    assert!(peer.relay.woken_since(&sid, 0));
    assert!(!peer.relay.woken_since(&sid, 1));
    assert!(!peer.updates(text("a"), Some("list")));
    assert_eq!(peer.relay.background_work(), 1);
    peer.relay.invalidate();
    assert_eq!(peer.relay.background_work(), 0);
}

/// ACP marks the updates of a notice turn, but not its questions.
#[tokio::test]
async fn the_parents_questions_end_with_the_notice_turn() {
    let mut peer = Peer::subscribed();
    let _wake = peer.dispatches_method("wake", WAKE);
    let ask = |id: &str, child: bool| {
        let mut tool = json!({"toolCallId":"call","title":"bash"});
        if child {
            tool["_meta"] = json!({"aelix/child":{"id":"sub-a","background":true}});
        }
        json!({"jsonrpc":"2.0","id":id,"method":"session/request_permission","params":{"sessionId":"s",
            "toolCall":tool,"options":[{"optionId":"allow-once","name":"Allow once","kind":"allow_once"}]}})
    };
    peer.says(ask("parent", false));
    peer.says(ask("child", true));
    assert!(matches!(&peer.relay.questions()[..], [(_, false), (_, false)]));
    peer.answers("wake");
    assert_eq!(peer.replies()[0]["id"], "parent");
    assert_eq!(peer.relay.questions().len(), 1);
}

#[tokio::test]
async fn reserved_requests_are_bounded() {
    let peer = Peer::subscribed();
    for n in 0..=MAX_ORIGINS {
        peer.dispatches(&n.to_string());
    }
    let mut turns = peer.relay.take_notice_turns().unwrap();
    assert!(!peer.updates(text("one too many"), Some(&MAX_ORIGINS.to_string())));
    assert!(turns.try_recv().is_err());
    assert!(!peer.updates(text("reserved"), Some("0")));
    assert!(turns.try_recv().is_ok());
}
