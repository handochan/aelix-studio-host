//! Output outside the ordinary stream: children's own calls, updates between
//! turns, and turns that a wake started.
use super::*;
use reqwest::Method;

const WAKE: &str = "_aelix/session/children/notices";

fn text(text: &str) -> Value {
    json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}})
}

fn card(call: &str, status: &str) -> Value {
    json!({"sessionUpdate":"tool_call","toolCallId":call,"title":"agent","kind":"other","status":status})
}

fn nested(call: &str) -> Value {
    json!({"sessionUpdate":"tool_call","toolCallId":call,"title":"write","kind":"edit","status":"in_progress",
        "_meta":{"parentToolCallId":"call-1","aelix/child":{"id":"sub-b","seq":5,"event":"tool_start"}}})
}

/// The update of a child's card.
fn child(mut update: Value) -> Value {
    update["_meta"] = json!({"aelix/child":{"id":"sub-b","seq":7,"event":"state"}});
    update
}

impl Agent {
    /// The start of `count` calls of one child, in one write.
    async fn calls_at_once(&mut self, count: usize) -> Vec<String> {
        let calls: Vec<_> = (0..count).map(|n| format!("sub-b:t{n}")).collect();
        let lines: Vec<_> = calls
            .iter()
            .map(|call| {
                acp_line(&json!({"jsonrpc":"2.0","method":"session/update",
                    "params":{"sessionId":"s-42","update":nested(call)}}))
            })
            .collect();
        self.send_line(&lines.join("\n")).await;
        calls
    }

    /// One update of the turn that `wake` started.
    async fn wake_update(&mut self, wake: &Value, update: Value) {
        let mark = json!({"aelix/noticeTurn":{"requestId":wake["id"]}});
        self.send(&json!({"jsonrpc":"2.0","method":"session/update",
            "params":{"sessionId":"s-42","update":update,"_meta":mark}}))
            .await;
    }
}

impl Rig {
    fn wake(&self, conversation: &Conversation, binding: &str) -> JoinHandle<reqwest::Response> {
        let url = format!("{}/acp-extensions", conversation.root);
        let request = self
            .desktop(Method::POST, &url)
            .json(&json!({"bindingId":binding,"method":WAKE,
            "payload":{"requestId":"019aa111-0000-7000-8000-000000000040"}}));
        tokio::spawn(async move { request.send().await.unwrap() })
    }
}

/// The conversation's output as (type, turn, message, text or call).
fn seen(frames: &[Value]) -> Vec<(String, String, String, String)> {
    let string = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    frames
        .iter()
        .filter(|frame| frame["name"] == "message.stream")
        .map(|frame| {
            let data = &frame["data"];
            let what = match data["type"].as_str().unwrap() {
                "content" => &data["data"]["content"],
                "acp_tool_call" => &data["data"]["update"]["tool_call_id"],
                _ => &Value::Null,
            };
            (
                string(&data["type"]),
                string(&data["turn_id"]),
                string(&data["msg_id"]),
                string(what),
            )
        })
        .filter(|(kind, ..)| ["content", "acp_tool_call", "finish"].contains(&kind.as_str()))
        .collect()
}

/// Stored rows as (text or call, status), in this order. Rows of the same
/// millisecond have none of their own.
fn stored(messages: &[Value]) -> Vec<(&str, &str)> {
    let mut rows: Vec<_> = messages
        .iter()
        .map(|row| {
            let content = &row["content"];
            let what = content["content"]
                .as_str()
                .or(content["update"]["tool_call_id"].as_str());
            (what.unwrap(), row["status"].as_str().unwrap_or_default())
        })
        .collect();
    rows.sort_unstable();
    rows
}

#[tokio::test(flavor = "multi_thread")]
async fn a_childs_own_calls_are_live_records_for_subscribers() {
    let mut rig = Rig::start().await;
    let conversation = rig.conversation("nested").await;
    let (mut agent, binding) = rig.open_full(&conversation).await;
    let (mut subscribed, mut other) = (rig.socket().await, rig.socket().await);
    subscribed.acknowledged(&conversation.id, &binding).await;
    let (turn, prompt) = rig.prompt(&conversation, &mut agent).await;
    for update in [card("call-1", "in_progress"), text("a"), nested("sub-b:t9"), text("b")] {
        agent.update("s-42", update).await;
    }
    agent.reply(&prompt, json!({"stopReason":"end_turn"})).await;
    let shown = seen(&subscribed.until_finish().await);
    let call = |kind: &str, what: &str| (kind.to_owned(), turn.clone(), what.to_owned(), what.to_owned());
    assert!(shown.contains(&call("acp_tool_call", "sub-b:t9")), "{shown:?}");
    // Nobody else sees the call, and the parent's text goes on in one message.
    let shown = seen(&other.until_finish().await);
    assert!(shown.iter().all(|(.., what)| what != "sub-b:t9"), "{shown:?}");
    let texts: Vec<_> = shown.iter().filter(|(kind, ..)| kind == "content").collect();
    assert_eq!(texts.len(), 2);
    assert_eq!(texts[0].2, texts[1].2);
    rig.idle(&conversation).await;
    let messages = rig.messages(&conversation).await;
    assert_eq!(stored(&messages)[1..], [("ab", "finish"), ("call-1", "work")]);
}

#[tokio::test(flavor = "multi_thread")]
async fn updates_between_turns_reach_subscribers_only() {
    let mut rig = Rig::start().await;
    let conversation = rig.conversation("between").await;
    let (mut agent, binding) = rig.open_full(&conversation).await;
    let (mut subscribed, mut other) = (rig.socket().await, rig.socket().await);
    subscribed.acknowledged(&conversation.id, &binding).await;
    let (_, prompt) = rig.prompt(&conversation, &mut agent).await;
    agent.update("s-42", card("call-1", "completed")).await;
    agent.reply(&prompt, json!({"stopReason":"end_turn"})).await;
    subscribed.until_finish().await;
    other.until_finish().await;
    rig.idle(&conversation).await;

    // The child of call-1 ends late. Another child starts and ends without a
    // launching call. The last update names a card that nobody has seen.
    let late = json!({"sessionUpdate":"tool_call_update","toolCallId":"call-1"});
    let ended = json!({"sessionUpdate":"tool_call_update","toolCallId":"aelix-child:sub-b","status":"completed"});
    let unknown = json!({"sessionUpdate":"tool_call_update","toolCallId":"aelix-child:sub-c","status":"completed"});
    for update in [late, card("aelix-child:sub-b", "in_progress"), ended, unknown] {
        agent.update("s-42", child(update)).await;
    }
    for call in ["call-1", "aelix-child:sub-b", "aelix-child:sub-b"] {
        let frame = subscribed.stream("acp_tool_call").await;
        assert_eq!(frame["data"]["data"]["update"]["tool_call_id"], call);
        assert_eq!(frame["data"]["bindingId"], binding.as_str());
        assert_eq!(frame["data"]["turn_id"], "");
    }
    assert!(seen(&other.all().await).is_empty());
    let messages = rig.messages(&conversation).await;
    assert_eq!(
        stored(&messages)[1..],
        [("aelix-child:sub-b", "finish"), ("call-1", "finish")]
    );
    assert_eq!(messages[1]["content"]["_meta"]["aelix/child"]["seq"], 7);
}

/// The user writes while a wake still runs. ACP would refuse the prompt, so it
/// waits at the Host.
#[tokio::test(flavor = "multi_thread")]
async fn a_notice_turn_and_a_user_turn_do_not_mix() {
    let mut rig = Rig::start().await;
    let conversation = rig.conversation("mixed").await;
    let (mut agent, binding) = rig.open_full(&conversation).await;
    let (mut subscribed, mut other) = (rig.socket().await, rig.socket().await);
    subscribed.acknowledged(&conversation.id, &binding).await;
    let waking = rig.wake(&conversation, &binding);
    let wake = agent.call(WAKE).await;
    agent.wake_update(&wake, text("notice")).await;
    let first = subscribed.stream("content").await;
    let notice = first["data"]["turn_id"].as_str().unwrap().to_owned();
    let user = rig.write(&conversation, "Fixture prompt").await;
    assert_ne!(notice, user);
    // Every window sees a running turn, and nobody can send another message.
    let summary = rig.host.conversations.runtime_summary_for(&conversation.id).await;
    assert_eq!(
        (summary.turn_id.as_deref(), summary.can_send_message),
        (Some(&*user), false)
    );
    agent.wake_update(&wake, card("notice-tool", "completed")).await;
    agent.wake_update(&wake, text("turn")).await;
    // Stop for the notice turn would also end the prompt behind it.
    rig.stop(&conversation, &notice).await;
    agent.settled().await;
    agent.reply(&wake, json!({"started":true})).await;
    read(waking.await.unwrap(), StatusCode::OK).await;
    let prompt = agent.call("session/prompt").await;
    agent.update("s-42", text("answer")).await;
    agent.reply(&prompt, json!({"stopReason":"end_turn"})).await;

    let frames = seen(&subscribed.until_finish().await);
    let of = |turn: &str| -> Vec<_> {
        let frames = frames.iter().filter(|(_, id, ..)| id == turn);
        frames
            .map(|(kind, _, _, what)| (kind.as_str(), what.as_str()))
            .collect()
    };
    // The notice turn ends quietly, because a user turn is running.
    assert_eq!(of(&notice), [("acp_tool_call", "notice-tool"), ("content", "turn")]);
    assert_eq!(of(&user), [("content", "answer"), ("finish", "")]);
    // The other tab sees the user's turn alone.
    let frames = seen(&other.until_finish().await);
    assert!(frames.iter().all(|(_, turn, ..)| *turn == user), "{frames:?}");
    rig.idle(&conversation).await;
    let messages = rig.messages(&conversation).await;
    let rows = stored(&messages);
    assert_eq!(
        rows,
        [
            ("Fixture prompt", "finish"),
            ("answer", "finish"),
            ("notice", "finish"),
            ("notice-tool", "finish"),
            ("turn", "finish")
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_ends_a_notice_turn_and_its_questions() {
    let mut rig = Rig::start().await;
    let conversation = rig.conversation("stop-notice").await;
    let (mut agent, binding) = rig.open_full(&conversation).await;
    let mut tab = rig.socket().await;
    tab.acknowledged(&conversation.id, &binding).await;
    let cancel = json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s-42"}});
    // Nothing runs, so there is nothing to cancel.
    rig.stop(&conversation, "").await;
    agent.settled().await;

    // Before the first output the turn has no name.
    let waking = rig.wake(&conversation, &binding);
    let wake = agent.call(WAKE).await;
    rig.stop(&conversation, "").await;
    assert_eq!(agent.next().await, cancel);
    agent.reply(&wake, json!({"stopReason":"cancelled"})).await;
    let result = read(waking.await.unwrap(), StatusCode::OK).await;
    assert_eq!(result["data"]["result"]["stopReason"], "cancelled");

    let waking = rig.wake(&conversation, &binding);
    let wake = agent.call(WAKE).await;
    agent.wake_update(&wake, text("notice")).await;
    let shown = tab.stream("content").await;
    let turn = shown["data"]["turn_id"].as_str().unwrap();
    agent
        .send(
            &json!({"jsonrpc":"2.0","id":"question","method":"session/request_permission","params":{
            "sessionId":"s-42","_meta":{"aelix/noticeTurn":{"requestId":wake["id"]}},
            "toolCall":{"toolCallId":"call","title":"bash"},
            "options":[{"optionId":"allow-once","name":"Allow once","kind":"allow_once"}]}}),
        )
        .await;
    assert_eq!(tab.stream("acp_permission").await["data"]["turn_id"], turn);
    rig.stop(&conversation, "another turn").await;
    agent.settled().await;
    rig.stop(&conversation, turn).await;
    let frames = [agent.next().await, agent.next().await];
    let withdrawn = json!({"jsonrpc":"2.0","id":"question","result":{"outcome":{"outcome":"cancelled"}}});
    assert!(frames.contains(&cancel) && frames.contains(&withdrawn), "{frames:?}");
    agent.reply(&wake, json!({"stopReason":"cancelled"})).await;
    read(waking.await.unwrap(), StatusCode::OK).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_withdraws_a_message_that_waits() {
    let rig = Rig::start().await;
    let conversation = rig.conversation("withdrawn").await;
    let (mut agent, binding) = rig.open_full(&conversation).await;
    let waking = rig.wake(&conversation, &binding);
    let wake = agent.call(WAKE).await;
    let user = rig.write(&conversation, "Fixture prompt").await;
    rig.stop(&conversation, &user).await;
    agent.call("session/cancel").await;
    rig.idle(&conversation).await;
    agent.reply(&wake, json!({"stopReason":"cancelled"})).await;
    read(waking.await.unwrap(), StatusCode::OK).await;
    agent.settled().await;
    let messages = rig.messages(&conversation).await;
    assert_eq!(messages[0]["content"]["content"], "Fixture prompt");
}

/// The selections that a session offers.
fn selections(model: &str, mode: &str) -> Value {
    let option = |id: &str, current: &str, values: [&str; 2]| {
        let values = values.map(|value| json!({"value":value,"name":value}));
        json!({"id":id,"name":id,"category":id,"type":"select","currentValue":current,"options":values})
    };
    json!([
        option("model", model, ["default", "picked"]),
        option("mode", mode, ["default", "yolo"])
    ])
}

impl Rig {
    /// Open a conversation whose session runs on the model `default`.
    async fn open_with_selections(&self, conversation: &Conversation) -> (Agent, String) {
        let (mut agent, binding) = self.open_full(conversation).await;
        let options = json!({"sessionUpdate":"config_option_update","configOptions":selections("default", "default")});
        agent.update("s-42", options).await;
        tokio::time::timeout(WAIT, async {
            loop {
                let known = read(self.ensure(conversation).await.unwrap(), StatusCode::OK).await;
                if known.to_string().contains("picked") {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the Host knows the selections");
        (agent, binding)
    }

    async fn errors(&self, conversation: &Conversation) -> Vec<Value> {
        let mut messages = self.messages(conversation).await;
        messages.retain(|row| row["type"] == "tips" && row["content"]["type"] == "error");
        messages
    }
}

/// ACP refuses to select a model while a notice turn holds the session, as it
/// refuses the prompt. A message that expects another model waits with both.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_selects_its_model_after_the_notice_turn() {
    let rig = Rig::start().await;
    let conversation = rig.conversation("expected-model").await;
    let (mut agent, binding) = rig.open_with_selections(&conversation).await;
    let expecting = |model: &str| json!({"content":"Fixture prompt","expected_model":model});

    let waking = rig.wake(&conversation, &binding);
    let wake = agent.call(WAKE).await;
    rig.write_body(&conversation, expecting("picked")).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    agent.settled().await;
    agent.reply(&wake, json!({"started":true})).await;
    read(waking.await.unwrap(), StatusCode::OK).await;
    let select = agent.call("session/set_config_option").await;
    assert_eq!(select["params"]["value"], "picked");
    agent
        .reply(&select, json!({"configOptions":selections("picked", "default")}))
        .await;
    let prompt = agent.call("session/prompt").await;
    agent.reply(&prompt, json!({"stopReason":"end_turn"})).await;
    rig.idle(&conversation).await;

    // The wake of another window is faster than the selection.
    rig.write_body(&conversation, expecting("default")).await;
    let refused = agent.call("session/set_config_option").await;
    let waking = rig.wake(&conversation, &binding);
    let wake = agent.call(WAKE).await;
    agent
        .send(&json!({"jsonrpc":"2.0","id":refused["id"],"error":{"code":-32000,"message":"Session is busy"}}))
        .await;
    agent.settled().await;
    agent.reply(&wake, json!({"started":true})).await;
    read(waking.await.unwrap(), StatusCode::OK).await;
    let select = agent.call("session/set_config_option").await;
    assert_eq!(select["params"], refused["params"]);
    agent
        .reply(&select, json!({"configOptions":selections("default", "default")}))
        .await;
    let prompt = agent.call("session/prompt").await;
    agent.reply(&prompt, json!({"stopReason":"end_turn"})).await;
    rig.idle(&conversation).await;

    // Stop ends the notice turn and the message that waits for its model.
    let waking = rig.wake(&conversation, &binding);
    let wake = agent.call(WAKE).await;
    let user = rig.write_body(&conversation, expecting("picked")).await;
    rig.stop(&conversation, &user).await;
    agent.call("session/cancel").await;
    rig.idle(&conversation).await;
    agent.reply(&wake, json!({"stopReason":"cancelled"})).await;
    read(waking.await.unwrap(), StatusCode::OK).await;
    agent.settled().await;
    let errors = rig.errors(&conversation).await;
    assert!(errors.is_empty(), "{errors:?}");

    // Something else holds the session, such as a change of its profile. The
    // model is on offer, so the user has nothing to select.
    rig.write_body(&conversation, expecting("picked")).await;
    let select = agent.call("session/set_config_option").await;
    let busy = json!({"jsonrpc":"2.0","id":select["id"],"error":{"code":-32000,"message":"Session is busy"}});
    agent.send(&busy).await;
    rig.idle(&conversation).await;
    agent.settled().await;
    let errors = rig.errors(&conversation).await;
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0]["content"]["error"]["code"], "USER_AGENT_BUSY");
}

/// A schedule sets its permission mode before every run.
#[tokio::test(flavor = "multi_thread")]
async fn a_scheduled_turn_sets_its_mode_after_the_notice_turn() {
    use aionui_conversation::{ConversationAgentTurnRequest, ConversationAgentTurnStatus};

    let rig = Rig::start().await;
    let conversation = rig.conversation("scheduled").await;
    let (mut agent, binding) = rig.open_with_selections(&conversation).await;
    let waking = rig.wake(&conversation, &binding);
    let wake = agent.call(WAKE).await;
    let (service, id) = (rig.host.conversations.clone(), conversation.id.clone());
    let run = tokio::spawn(async move {
        service
            .run_agent_turn(ConversationAgentTurnRequest {
                user_id: "system_default_user".into(),
                conversation_id: id,
                content: "Scheduled prompt".into(),
                files: Vec::new(),
                inject_skills: Vec::new(),
                required_runtime_mode: Some("yolo".into()),
                persist_user_message: true,
                user_message_hidden: false,
                on_started: None,
            })
            .await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    agent.settled().await;
    agent.reply(&wake, json!({"started":true})).await;
    read(waking.await.unwrap(), StatusCode::OK).await;
    let mode = agent.call("session/set_config_option").await;
    assert_eq!(
        (&mode["params"]["configId"], &mode["params"]["value"]),
        (&json!("mode"), &json!("yolo"))
    );
    agent
        .reply(&mode, json!({"configOptions":selections("default", "yolo")}))
        .await;
    let prompt = agent.call("session/prompt").await;
    agent.update("s-42", text("done")).await;
    agent.reply(&prompt, json!({"stopReason":"end_turn"})).await;
    let outcome = run.await.unwrap().unwrap();
    assert_eq!(outcome.status, ConversationAgentTurnStatus::Completed, "{outcome:?}");
}

/// ACP forks a session only while no turn holds it. The Host says so before it
/// creates a conversation.
#[tokio::test(flavor = "multi_thread")]
async fn a_notice_turn_keeps_its_conversation_from_being_forked() {
    let rig = Rig::start().await;
    let conversation = rig.conversation("fork").await;
    let (mut agent, binding) = rig.open_full(&conversation).await;
    let (_, prompt) = rig.prompt(&conversation, &mut agent).await;
    agent.reply(&prompt, json!({"stopReason":"end_turn"})).await;
    rig.idle(&conversation).await;
    let message = rig.messages(&conversation).await[0]["id"].clone();
    let fork = async || {
        let url = format!("{}/fork", conversation.root);
        let request = rig.desktop(Method::POST, &url).json(&json!({"message_id":message}));
        let response = request.send().await.unwrap();
        (response.status(), response.text().await.unwrap())
    };
    let waking = rig.wake(&conversation, &binding);
    let wake = agent.call(WAKE).await;
    let (status, body) = fork().await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.contains("FORK_TURN_IN_FLIGHT"), "{body}");
    agent.reply(&wake, json!({"started":true})).await;
    read(waking.await.unwrap(), StatusCode::OK).await;
    let (_, body) = fork().await;
    assert!(!body.contains("FORK_TURN_IN_FLIGHT"), "{body}");
}

/// Two windows: one sends a message, and the wake of the other is faster.
#[tokio::test(flavor = "multi_thread")]
async fn a_prompt_that_a_wake_overtook_goes_again() {
    let mut rig = Rig::start().await;
    let conversation = rig.conversation("overtaken").await;
    let (mut agent, binding) = rig.open_full(&conversation).await;
    let mut tab = rig.socket().await;
    tab.acknowledged(&conversation.id, &binding).await;
    let (user, refused) = rig.prompt(&conversation, &mut agent).await;
    let waking = rig.wake(&conversation, &binding);
    let wake = agent.call(WAKE).await;
    let busy = |id: &Value| json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":"Session is busy"}});
    agent.send(&busy(&refused["id"])).await;
    agent.wake_update(&wake, text("notice")).await;
    agent.settled().await;
    agent.reply(&wake, json!({"started":true})).await;
    read(waking.await.unwrap(), StatusCode::OK).await;
    let prompt = agent.call("session/prompt").await;
    assert_eq!(prompt["params"]["prompt"], refused["params"]["prompt"]);
    agent.update("s-42", text("answer")).await;
    agent.reply(&prompt, json!({"stopReason":"end_turn"})).await;
    let shown = seen(&tab.until_finish().await);
    assert_eq!(
        shown.last().map(|(kind, turn, ..)| (kind.as_str(), turn)),
        Some(("finish", &user))
    );

    // Without a wake the refusal has another reason. The user sees it, and
    // the agent goes on.
    rig.idle(&conversation).await;
    let (_, refused) = rig.prompt(&conversation, &mut agent).await;
    agent.send(&busy(&refused["id"])).await;
    rig.idle(&conversation).await;
    let shown = tab.all().await;
    assert!(
        shown.iter().any(|frame| frame.to_string().contains("USER_AGENT_BUSY")),
        "{shown:?}"
    );
    agent.settled().await;
    let url = format!("{}/acp-extensions", conversation.root);
    let discovery = read(rig.desktop(Method::GET, &url).send().await.unwrap(), StatusCode::OK).await;
    assert_eq!(discovery["data"]["bindingId"], binding.as_str());
}

/// Children start and end calls faster than one worker thread can show them.
#[tokio::test(flavor = "multi_thread")]
async fn a_burst_of_childrens_calls_keeps_the_subscription() {
    let mut rig = Rig::start().await;
    let conversation = rig.conversation("nested-burst").await;
    let (mut agent, binding) = rig.open_full(&conversation).await;
    let mut tab = rig.socket().await;
    tab.acknowledged(&conversation.id, &binding).await;
    let calls = agent.calls_at_once(200).await;
    agent.settled().await;
    let frames = tab.all().await;
    let shown: Vec<_> = seen(&frames).into_iter().map(|(.., call)| call).collect();
    assert_eq!(shown, calls);
}

/// One window has a slow link. The others get the parent's words, and Stop
/// ends the turn, as if it were not there.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_window_does_not_hold_up_the_agent() {
    let mut rig = Rig::start().await;
    let conversation = rig.conversation("slow-window").await;
    let (mut agent, binding) = rig.open_full(&conversation).await;
    let (mut tab, slow) = (rig.socket().await, {
        let mut slow = rig.socket().await;
        slow.acknowledged(&conversation.id, &binding).await;
        // The network takes nothing from the socket itself. The link below
        // takes one frame at a time from its queue instead.
        slow.stall().await;
        slow
    });
    let queue = slow.queue.clone();
    let link = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(60)).await;
            queue.take(|_| ());
        }
    });
    let (turn, prompt) = rig.prompt(&conversation, &mut agent).await;
    agent.calls_at_once(200).await;
    agent.update("s-42", text("the parent goes on")).await;
    // At the pace of the link this would take eleven seconds.
    let soon = Duration::from_secs(5);
    tokio::time::timeout(soon, tab.stream("content"))
        .await
        .expect("the other window waits for the slow one");
    agent.calls_at_once(200).await;
    rig.stop(&conversation, &turn).await;
    agent.call("session/cancel").await;
    agent.reply(&prompt, json!({"stopReason":"cancelled"})).await;
    tokio::time::timeout(soon, rig.idle(&conversation))
        .await
        .expect("Stop waits for the slow window");
    let url = format!("{}/acp-extensions", conversation.root);
    let discovery = read(rig.desktop(Method::GET, &url).send().await.unwrap(), StatusCode::OK).await;
    assert_eq!(discovery["data"]["bindingId"], binding.as_str());
    link.abort();
}

/// Text arrives faster than the Host sends one frame after the other.
#[tokio::test(flavor = "multi_thread")]
async fn a_burst_does_not_cost_a_reading_client_its_subscription() {
    let mut rig = Rig::start().await;
    let conversation = rig.conversation("burst").await;
    let (mut agent, binding) = rig.open_full(&conversation).await;
    let mut tab = rig.socket().await;
    tab.acknowledged(&conversation.id, &binding).await;
    let waking = rig.wake(&conversation, &binding);
    let wake = agent.call(WAKE).await;
    let words: Vec<_> = (0..400).map(|n| format!("{n};")).collect();
    for word in &words {
        agent.wake_update(&wake, text(word)).await;
    }
    agent.reply(&wake, json!({"started":true})).await;
    let frames = tab.until_finish().await;
    assert!(
        frames
            .iter()
            .all(|frame| frame["name"] != "conversation.acpExtensionError")
    );
    let shown: String = seen(&frames).into_iter().map(|(.., text)| text).collect();
    assert_eq!(shown, words.concat());
    read(waking.await.unwrap(), StatusCode::OK).await;
    let messages = rig.messages(&conversation).await;
    assert_eq!(stored(&messages), [(words.concat().as_str(), "finish")]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_agent_leaves_what_it_had_confirmed() {
    let mut rig = Rig::start().await;
    let conversation = rig.conversation("lost").await;
    let (mut agent, binding) = rig.open_full(&conversation).await;
    let mut tab = rig.socket().await;
    tab.acknowledged(&conversation.id, &binding).await;
    let waking = rig.wake(&conversation, &binding);
    let wake = agent.call(WAKE).await;
    agent.wake_update(&wake, text("partial")).await;
    agent.wake_update(&wake, card("notice-tool", "in_progress")).await;
    tab.stream("acp_tool_call").await;
    rig.host.tasks.kill_and_wait(&conversation.id, None).await;
    code(waking.await.unwrap(), StatusCode::CONFLICT, "EXT_OUTCOME_UNKNOWN").await;
    let expected = [("notice-tool", "work"), ("partial", "finish")];
    tokio::time::timeout(WAIT, async {
        while stored(&rig.messages(&conversation).await) != expected {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the confirmed rows are stored");
    assert!(seen(&tab.all().await).iter().all(|(kind, ..)| kind != "finish"));
}

/// `notice-outlives-http`. One thread, so that the test can turn the clock.
#[tokio::test]
async fn a_notice_turn_outlives_its_http_request() {
    let trace = trace::trace("notice-outlives-http");
    let frame = |index: usize| trace["frames"][index]["wire"].clone();
    let mut rig = Rig::start().await;
    let conversation = rig.conversation("outlives").await;
    let (mut agent, binding) = rig.open_full(&conversation).await;
    let mut tab = rig.socket().await;
    tab.acknowledged(&conversation.id, &binding).await;
    let waking = rig.wake(&conversation, &binding);
    let wake = agent.call(WAKE).await;
    assert_eq!(wake["params"]["payload"], frame(1)["params"]["payload"]);
    tokio::time::pause();
    tokio::time::advance(aionui_ai_agent::protocol::acp_relay::DEADLINE).await;
    tokio::time::resume();
    let timed_out = read(waking.await.unwrap(), StatusCode::GATEWAY_TIMEOUT).await;
    assert_eq!(timed_out, frame(3)["body"]);

    // The user writes before the late output comes. ACP is still busy.
    let user = rig.write(&conversation, "Fixture prompt").await;
    agent.wake_update(&wake, frame(4)["params"]["update"].clone()).await;
    let late = tab.stream("content").await;
    assert_eq!(late["data"]["data"], frame(5)["data"]["data"]);
    assert_ne!(late["data"]["turn_id"], user);
    agent.reply(&wake, frame(7)["result"].clone()).await;
    let prompt = agent.call("session/prompt").await;
    agent.reply(&prompt, json!({"stopReason":"end_turn"})).await;
    let shown = seen(&tab.until_finish().await);
    assert_eq!(shown, [("finish".into(), user, shown[0].2.clone(), String::new())]);
    rig.idle(&conversation).await;
    let messages = rig.messages(&conversation).await;
    let expected = &frame(13)["body"]["data"]["items"][0];
    let row = messages.iter().find(|row| row["id"] == late["data"]["msg_id"]).unwrap();
    for field in ["type", "content", "position", "status", "hidden"] {
        assert_eq!(row[field], expected[field], "{field}");
    }
    // The late reply ended the turn. Nothing can follow it.
    agent.wake_update(&wake, text("too late")).await;
    agent.settled().await;
    assert!(seen(&tab.all().await).is_empty());
}
