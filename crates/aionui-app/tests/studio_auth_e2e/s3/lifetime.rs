//! A session lasts as long as its work, whether or not a window shows it.
use super::*;
use reqwest::Method;

const WINDOW: &str = "11111111-1111-4111-8111-111111111111";
const NEXT_WINDOW: &str = "22222222-2222-4222-8222-222222222222";
const LIST: &str = "_aelix/session/children/list";

impl Rig {
    /// A window opens the conversation.
    async fn enter(&self, conversation: &Conversation, window: &str) {
        let url = format!("{}/runtime/ensure?view_id={window}", conversation.root);
        read(self.desktop(Method::POST, &url).send().await.unwrap(), StatusCode::OK).await;
    }

    /// The window goes to another conversation. Resolves to the outcome of
    /// the release.
    fn leave(&self, conversation: &Conversation, window: &str) -> JoinHandle<Value> {
        let url = format!("{}/runtime/release", conversation.root);
        let request = self.desktop(Method::POST, &url).json(&json!({"view_id":window}));
        tokio::spawn(async move { read(request.send().await.unwrap(), StatusCode::OK).await["data"]["outcome"].take() })
    }

    async fn discovery(&self, conversation: &Conversation) -> reqwest::Response {
        let url = format!("{}/acp-extensions", conversation.root);
        self.desktop(Method::GET, &url).send().await.unwrap()
    }
}

/// What ACP says about a child on the card of its parent.
fn card(end: Option<&str>) -> Value {
    let mut child = json!({"id":"sub-a","epoch":"e","seq":1,"event":"state"});
    if let Some(end) = end {
        child["end"] = json!(end);
    }
    json!({"sessionUpdate":"tool_call_update","toolCallId":"call-1","_meta":{"aelix/child":child}})
}

#[tokio::test(flavor = "multi_thread")]
async fn a_running_child_keeps_the_session_open() {
    let rig = Rig::start().await;
    let conversation = rig.conversation("child").await;
    let (mut agent, binding) = rig.open_full(&conversation).await;
    rig.enter(&conversation, WINDOW).await;
    agent.update("s-42", card(None)).await;
    agent.settled().await;
    assert_eq!(rig.leave(&conversation, WINDOW).await.unwrap(), "deferred");
    // The Host looks four times a second.
    tokio::time::sleep(Duration::from_millis(700)).await;
    agent.settled().await;
    let discovery = read(rig.discovery(&conversation).await, StatusCode::OK).await;
    assert_eq!(discovery["data"]["bindingId"], binding.as_str());

    agent.update("s-42", card(Some("completed"))).await;
    let close = agent.call("session/close").await;
    agent.reply(&close, json!({})).await;
    tokio::time::timeout(WAIT, async {
        while rig.discovery(&conversation).await.status() == StatusCode::OK {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the session is released once the child has ended");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_open_question_waits_for_the_next_window() {
    let rig = Rig::start().await;
    let conversation = rig.conversation("question").await;
    let (mut agent, _) = rig.open_full(&conversation).await;
    rig.enter(&conversation, WINDOW).await;
    agent.send(&approvals::question("q", "child-call", true)).await;
    agent.settled().await;
    assert_eq!(rig.leave(&conversation, WINDOW).await.unwrap(), "deferred");
    tokio::time::sleep(Duration::from_millis(700)).await;
    agent.settled().await;
    rig.enter(&conversation, NEXT_WINDOW).await;
    let question = rig.pending(&conversation).await.remove(0);
    let url = approvals::confirm(&conversation, "child-call");
    let answer = rig
        .desktop(Method::POST, &url)
        .json(&approvals::answer(&question, "allow-once"));
    read(answer.send().await.unwrap(), StatusCode::OK).await;
    assert_eq!(approvals::outcome(&agent.next().await), ("q", "allow-once"));
}

/// An error reply, for example of a model provider, ends the parent's turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_turn_does_not_end_a_running_child() {
    let rig = Rig::start().await;
    let conversation = rig.conversation("failed-turn").await;
    let (mut agent, binding) = rig.open_full(&conversation).await;
    let state = rig.host.conversations.runtime_state();
    for end in [None, Some("completed")] {
        let (_, prompt) = rig.prompt(&conversation, &mut agent).await;
        agent.update("s-42", card(end)).await;
        agent.settled().await;
        let failed = json!({"jsonrpc":"2.0","id":prompt["id"],"error":{"code":-32603,"message":"fixture failure"}});
        agent.send(&failed).await;
        if end.is_none() {
            wait_until(|| state.active_turn_id_for(&conversation.id).is_none()).await;
            let discovery = read(rig.discovery(&conversation).await, StatusCode::OK).await;
            assert_eq!(discovery["data"]["bindingId"], binding.as_str());
        }
    }
    // Without a running child a failed turn still ends the agent.
    while let Some(line) = agent.line().await {
        assert!(line.contains("session/cancel"), "{line}");
    }
}

/// ACP refuses to close a session while a turn holds it.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_close_leaves_the_binding_as_it_was() {
    let rig = Rig::start().await;
    let conversation = rig.conversation("refused").await;
    let (mut agent, binding) = rig.open_full(&conversation).await;
    rig.enter(&conversation, WINDOW).await;
    let busy =
        |close: &Value| json!({"jsonrpc":"2.0","id":close["id"],"error":{"code":-32000,"message":"Session is busy"}});
    let leaving = rig.leave(&conversation, WINDOW);
    let close = agent.call("session/close").await;
    agent.send(&busy(&close)).await;
    assert_eq!(leaving.await.unwrap(), "deferred");
    // The Host may have tried again before the next window came.
    rig.enter(&conversation, NEXT_WINDOW).await;
    agent.send(&approvals::question("q", "call", false)).await;
    let settled = json!({"jsonrpc":"2.0","id":"settled","method":"fixture/unknown","params":{}});
    agent.send(&settled).await;
    loop {
        let frame = agent.next().await;
        if frame["id"] == "settled" {
            break;
        }
        assert_eq!(frame["method"], "session/close", "{frame}");
        agent.send(&busy(&frame)).await;
    }
    let discovery = read(rig.discovery(&conversation).await, StatusCode::OK).await;
    assert_eq!(discovery["data"]["bindingId"], binding.as_str());
    assert_eq!(rig.pending(&conversation).await.len(), 1);
}

/// One thread, so that the test can turn the clock.
#[tokio::test]
async fn a_lost_end_does_not_hold_the_session_for_good() {
    let rig = Rig::start().await;
    let conversation = rig.conversation("lost-end").await;
    let (mut agent, _) = rig.open_full(&conversation).await;
    rig.enter(&conversation, WINDOW).await;
    agent.update("s-42", card(None)).await;
    agent.settled().await;
    assert_eq!(rig.leave(&conversation, WINDOW).await.unwrap(), "deferred");
    for end in [Value::Null, json!("stopped")] {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(30)).await;
        tokio::time::resume();
        let list = agent.call(LIST).await;
        assert_eq!(list["params"]["payload"], json!({}));
        let first = json!({"epoch":"e","children":[],"nextPage":"p2"});
        agent.reply(&list, first).await;
        let list = agent.call(LIST).await;
        assert_eq!(list["params"]["payload"], json!({"epoch":"e","page":"p2"}));
        let row = json!({"id":"sub-a","state":"running","end":end,"seq":1,"lowSeq":1});
        agent
            .reply(&list, json!({"epoch":"e","children":[row],"nextPage":null}))
            .await;
        if end.is_null() {
            // It really runs.
            agent.settled().await;
        }
    }
    let close = agent.call("session/close").await;
    agent.reply(&close, json!({})).await;
}
