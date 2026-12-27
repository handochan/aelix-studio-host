//! Who may see and answer a question, and what ends it.
use super::*;
use reqwest::Method;

/// A question about tool call `call`, asked by a background child or by the
/// parent itself.
pub(super) fn question(id: &str, call: &str, child: bool) -> Value {
    let mut tool = json!({"toolCallId":call,"title":"bash","kind":"execute","status":"pending",
        "rawInput":{"command":"true"}});
    if child {
        tool["_meta"] = json!({"aelix/child":{"id":"sub-a","background":true}});
    }
    json!({"jsonrpc":"2.0","id":id,"method":"session/request_permission","params":{"sessionId":"s-42","toolCall":tool,
        "options":[{"optionId":"allow-once","name":"Allow once","kind":"allow_once"},
            {"optionId":"reject-once","name":"Reject","kind":"reject_once"}]}})
}

pub(super) fn outcome(reply: &Value) -> (&str, &str) {
    let outcome = &reply["result"]["outcome"];
    (
        reply["id"].as_str().unwrap(),
        outcome["optionId"].as_str().or(outcome["outcome"].as_str()).unwrap(),
    )
}

pub(super) fn confirm(conversation: &Conversation, call: &str) -> String {
    format!("{}/confirmations/{call}/confirm", conversation.root)
}

pub(super) fn answer(question: &Value, option: &str) -> Value {
    json!({"msg_id":question["id"],"data":option})
}

async fn expired(response: reqwest::Response) {
    let body = read(response, StatusCode::BAD_REQUEST).await;
    assert_eq!(
        body,
        json!({"success":false,"error":"Pending permission expired","code":"BAD_REQUEST"})
    );
}

/// `missing-confirm-csrf` and its counterpart.
#[tokio::test(flavor = "multi_thread")]
async fn a_browser_needs_its_csrf_token_to_answer() {
    let trace = trace::trace("missing-confirm-csrf");
    let rig = Rig::start().await;
    let conversation = rig.conversation("csrf").await;
    let (mut agent, _) = rig.open_full(&conversation).await;
    let browser = Browser::login(&rig, &conversation).await;
    agent.send(&question("rpc", "sub-b:t9", true)).await;
    agent.settled().await;
    let pending = rig.pending(&conversation).await;
    let mut body = trace["frames"][0]["wire"]["body"].clone();
    body["msg_id"] = pending[0]["id"].clone();
    let url = confirm(&conversation, "sub-b%3At9");
    let ask = |token: Option<&str>| {
        let mut request = rig.host.client.post(&url).json(&body);
        request = request
            .header(header::COOKIE, &browser.cookies)
            .header(header::ORIGIN, &rig.host.url);
        match token {
            Some(token) => request.header("x-csrf-token", token),
            None => request,
        }
    };
    for token in [None, Some(""), Some("another-token")] {
        let refused = read(ask(token).send().await.unwrap(), StatusCode::FORBIDDEN).await;
        assert_eq!(refused, trace["frames"][1]["wire"]["body"]);
    }
    // Nothing reached ACP, and the question still waits.
    agent.settled().await;
    assert_eq!(rig.pending(&conversation).await, pending);
    read(ask(Some(&browser.csrf)).send().await.unwrap(), StatusCode::OK).await;
    assert_eq!(outcome(&agent.next().await), ("rpc", "allow-once"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_belongs_to_the_owner_on_the_protected_listener() {
    let mut rig = Rig::start().await;
    let conversation = rig.conversation("owned").await;
    let (mut agent, binding) = rig.open_full(&conversation).await;
    let (mut subscribed, mut unsubscribed) = (rig.socket().await, rig.socket().await);
    subscribed.acknowledged(&conversation.id, &binding).await;
    agent.send(&question("rpc", "call", true)).await;
    agent.settled().await;
    assert_eq!(subscribed.sent().await.len(), 1);
    assert!(unsubscribed.sent().await.is_empty());
    let pending = rig.pending(&conversation).await;
    let url = confirm(&conversation, "call");

    // The helper of an agent has no part in approvals.
    for request in [
        rig.host.client.get(format!("{}/confirmations", conversation.root)),
        rig.host.client.post(&url).json(&answer(&pending[0], "allow-once")),
    ] {
        let helper = request
            .header("x-aionui-runtime-token", &rig.host.helper_token)
            .header("x-aionui-user-id", "system_default_user")
            .header("x-aionui-conversation-id", "fixture-conversation");
        assert_eq!(helper.send().await.unwrap().status(), StatusCode::FORBIDDEN);
    }
    let post = |body: Value| rig.desktop(Method::POST, &url).json(&body).send();
    // Another call, an option that was not offered, an unknown instance.
    let other = rig.desktop(Method::POST, &confirm(&conversation, "other"));
    let other = other.json(&answer(&pending[0], "allow-once")).send();
    expired(other.await.unwrap()).await;
    expired(post(answer(&pending[0], "allow-always")).await.unwrap()).await;
    let unknown = json!({"id":"studio-question-00000000-0000-4000-8000-000000000000"});
    expired(post(answer(&unknown, "allow-once")).await.unwrap()).await;

    rig.give_away(&conversation).await;
    let foreign = post(answer(&pending[0], "allow-once")).await.unwrap();
    code(foreign, StatusCode::NOT_FOUND, "CONVERSATION_NOT_FOUND").await;
    agent.settled().await;
}

/// The answer to a question of a retired binding can arrive while another
/// question about the same call waits in the ordinary router.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_answer_never_reaches_a_new_question_about_the_same_call() {
    let rig = Rig::start().await;
    let conversation = rig.conversation("late").await;
    let (mut agent, _) = rig.open_full(&conversation).await;
    agent.send(&question("old", "call", false)).await;
    agent.settled().await;
    let old = rig.pending(&conversation).await.remove(0);
    let url = confirm(&conversation, "call");
    let post = |question: &Value| {
        rig.desktop(Method::POST, &url)
            .json(&answer(question, "allow-once"))
            .send()
    };
    rig.host.tasks.kill_and_wait(&conversation.id, None).await;
    expired(post(&old).await.unwrap()).await;

    // The successor has no children, so nobody can subscribe to it.
    let (mut agent, _) = rig.open(&conversation, "s-42", &json!([]), &json!([])).await;
    let (_, prompt) = rig.prompt(&conversation, &mut agent).await;
    agent.send(&question("new", "call", false)).await;
    // The SDK handles nothing else while the ordinary router waits.
    let new = tokio::time::timeout(WAIT, async {
        loop {
            if let Some(new) = rig.pending(&conversation).await.pop() {
                return new;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the ordinary router lists the question");
    expired(post(&old).await.unwrap()).await;
    assert_eq!(rig.pending(&conversation).await, [new.clone()]);
    read(post(&new).await.unwrap(), StatusCode::OK).await;
    assert_eq!(outcome(&agent.next().await), ("new", "allow-once"));
    agent.reply(&prompt, json!({"stopReason":"end_turn"})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_cancels_every_question_of_the_session() {
    let mut rig = Rig::start().await;
    let conversation = rig.conversation("stop").await;
    let (mut agent, binding) = rig.open_full(&conversation).await;
    let mut tab = rig.socket().await;
    tab.acknowledged(&conversation.id, &binding).await;
    let (turn, prompt) = rig.prompt(&conversation, &mut agent).await;
    agent.send(&question("parent", "parent-call", false)).await;
    agent.send(&question("child", "child-call", true)).await;
    agent.settled().await;
    let turns: Vec<_> = tab
        .sent()
        .await
        .iter()
        .map(|frame| frame["data"]["turn_id"].clone())
        .collect();
    assert_eq!(turns, [json!(turn), json!("")]);
    let pending = rig.pending(&conversation).await;

    let stop = rig.desktop(Method::POST, &format!("{}/cancel", conversation.root));
    let stop = stop.json(&json!({"turn_id":turn})).send().await.unwrap();
    read(stop, StatusCode::OK).await;
    let mut replies = Vec::new();
    let mut cancels = 0;
    while replies.len() < 2 || cancels < 1 {
        let frame = agent.next().await;
        if frame["method"] == "session/cancel" {
            cancels += 1;
        } else {
            let (id, outcome) = outcome(&frame);
            assert_eq!(outcome, "cancelled");
            replies.push(id.to_owned());
        }
    }
    replies.sort();
    assert_eq!(replies, ["child", "parent"]);
    let removed: Vec<_> = tab
        .sent()
        .await
        .iter()
        .map(|frame| frame["data"]["id"].clone())
        .collect();
    assert_eq!(removed, [pending[0]["id"].clone(), pending[1]["id"].clone()]);
    assert!(rig.pending(&conversation).await.is_empty());
    let late = rig.desktop(Method::POST, &confirm(&conversation, "child-call"));
    let late = late.json(&answer(&pending[1], "allow-once")).send().await.unwrap();
    expired(late).await;
    agent.reply(&prompt, json!({"stopReason":"cancelled"})).await;
}

/// A child asks while its parent is idle. The operator can still send.
#[tokio::test(flavor = "multi_thread")]
async fn a_background_question_does_not_block_the_conversation() {
    use aionui_api_types::ConversationRuntimeStateKind::{Idle, WaitingConfirmation};
    let rig = Rig::start().await;
    let conversation = rig.conversation("idle").await;
    let (mut agent, _) = rig.open_full(&conversation).await;
    agent.send(&question("child", "child-call", true)).await;
    agent.settled().await;
    let summary = rig.host.conversations.runtime_summary_for(&conversation.id).await;
    assert_eq!(summary.pending_confirmations, 1);
    assert_eq!(summary.state, Idle);
    assert!(summary.can_send_message);

    let (_, prompt) = rig.prompt(&conversation, &mut agent).await;
    agent.send(&question("parent", "parent-call", false)).await;
    agent.settled().await;
    let summary = rig.host.conversations.runtime_summary_for(&conversation.id).await;
    assert_eq!(summary.pending_confirmations, 2);
    assert_eq!(summary.state, WaitingConfirmation);
    assert!(!summary.can_send_message);

    // ACP can give up on the parent's question without a word. Once the turn
    // is over, nobody waits for its answer.
    agent.reply(&prompt, json!({"stopReason":"end_turn"})).await;
    assert_eq!(outcome(&agent.next().await), ("parent", "cancelled"));
    let state = rig.host.conversations.runtime_state();
    wait_until(|| state.active_turn_id_for(&conversation.id).is_none()).await;
    let summary = rig.host.conversations.runtime_summary_for(&conversation.id).await;
    assert_eq!(summary.pending_confirmations, 1);
    assert_eq!(summary.state, Idle);
    assert!(summary.can_send_message);
}

/// The live frame of a large question does not fit into the socket's queue.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_too_large_for_the_socket_is_recovered_by_reading() {
    let mut rig = Rig::start().await;
    let conversation = rig.conversation("large").await;
    let (mut agent, binding) = rig.open_full(&conversation).await;
    let mut tab = rig.socket().await;
    tab.acknowledged(&conversation.id, &binding).await;
    let content = "x".repeat(600 * 1024);
    let mut large = question("rpc", "call", true);
    large["params"]["toolCall"]["rawInput"] = json!({"content":content});
    agent.send(&large).await;
    agent.settled().await;
    let frames = tab.sent().await;
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["data"]["code"], "EXT_RESYNC_REQUIRED");
    tab.acknowledged(&conversation.id, &binding).await;
    let pending = rig.pending(&conversation).await;
    assert_eq!(pending[0]["tool_call"]["raw_input"]["content"], content);
    let reject = rig.desktop(Method::POST, &confirm(&conversation, "call"));
    let reject = reject.json(&answer(&pending[0], "reject-once")).send().await.unwrap();
    read(reject, StatusCode::OK).await;
    assert_eq!(outcome(&agent.next().await), ("rpc", "reject-once"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_exhausted_call_budget_still_admits_answers() {
    let rig = Rig::start().await;
    let conversation = rig.conversation("budget").await;
    let (mut agent, _) = rig.open_full(&conversation).await;
    agent.send(&question("rpc", "call", true)).await;
    agent.settled().await;
    let pending = rig.pending(&conversation).await;
    let discovery = format!("{}/acp-extensions", conversation.root);
    let mut limited = false;
    for _ in 0..200 {
        let response = rig.desktop(Method::GET, &discovery).send().await.unwrap();
        limited = response.status() == StatusCode::TOO_MANY_REQUESTS;
        if limited {
            break;
        }
    }
    assert!(limited);
    let allow = rig.desktop(Method::POST, &confirm(&conversation, "call"));
    let allow = allow.json(&answer(&pending[0], "allow-once")).send().await.unwrap();
    read(allow, StatusCode::OK).await;
    assert_eq!(outcome(&agent.next().await), ("rpc", "allow-once"));
}
