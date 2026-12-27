//! Replays the contract's traces step by step. Studio's and the agent's frames
//! are sent, the Host's are compared.
use super::trace::{Names, contract};
use super::*;
use tokio::time::Instant;

/// The effective lists of an ordinary parent.
pub(super) fn full_lists() -> (Value, Value) {
    let relay = trace::trace("h2-full")["frames"][7]["wire"]["result"]["_meta"][RELAY].clone();
    (relay["requests"].clone(), relay["notifications"].clone())
}

/// One conversation of the trace and its live agent.
struct Parent {
    conversation: Conversation,
    agent: Option<Agent>,
}

/// The exchange of `new-worker-saved-history` that Studio discards.
const ANSWERED_EARLY: &str = "98";

/// These traces show a Host that offers less than this one.
const REDUCED_OFFER: &[&str] = &[
    "relay-absent",
    "h2-legacy-acp",
    "missing-effective-echo",
    "approval-opt-out",
];

/// These traces end with the answer and leave out that the question then
/// disappears from the remaining tab, which the others show.
const UNSHOWN_REMOVAL: [&str; 2] = ["recover-pending-after-disconnect", "composed-load-stop-and-reuse"];

/// Without transcript v1 the Host leaves the stored messages as they are
/// (`docs/acp-transcript.md`). This example expects the card that the load
/// replays instead.
const KEPT_CARD: &str = "new-worker-saved-history";

struct Player<'a> {
    rig: &'a mut Rig,
    pace: &'a mut Pace,
    trace: Value,
    names: Names,
    /// Trace request IDs and the ones the Host's SDK allocated.
    calls: HashMap<String, Value>,
    parents: HashMap<String, Parent>,
    sockets: HashMap<String, Socket>,
    exchanges: HashMap<String, JoinHandle<reqwest::Response>>,
    /// The runtime request that waits for the current open reply.
    opening: Option<JoinHandle<reqwest::Response>>,
    /// Studio runs in a browser instead of the desktop app.
    browser: Option<Browser>,
    /// The payload that gave a line its exact length.
    sized: Option<Value>,
    prompting: bool,
}

/// The traces of one rig share its operator's budget for discovery, calls and
/// subscription changes. This stays a little below ten per second, burst 20.
struct Pace(f64, Instant);

impl Pace {
    async fn charge(&mut self) {
        let now = Instant::now();
        self.0 = (self.0 + now.duration_since(self.1).as_secs_f64() * 9.0).min(18.0) - 1.0;
        self.1 = now;
        if self.0 < 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(-self.0 / 9.0)).await;
        }
    }
}

impl<'a> Player<'a> {
    async fn play(rig: &'a mut Rig, pace: &'a mut Pace, trace: Value) {
        let id = trace["id"].as_str().unwrap().to_owned();
        let mut names = Names::default();
        names.set("owner-1", "system_default_user");
        let mut player = Player {
            rig,
            pace,
            trace,
            names,
            calls: HashMap::new(),
            parents: HashMap::new(),
            sockets: HashMap::new(),
            exchanges: HashMap::new(),
            opening: None,
            browser: None,
            sized: None,
            prompting: false,
        };
        // Shown only when the test fails.
        println!("{id}");
        player.prepare().await;
        let frames = player.trace["frames"].as_array().unwrap().clone();
        for (index, frame) in frames.iter().enumerate() {
            println!("  frame {index}");
            if let Err(error) = player.step(frame).await {
                panic!("{id} frame {index}: {error}");
            }
        }
        player.finish(&id).await;
    }

    /// Reach the state in which the trace begins.
    async fn prepare(&mut self) {
        let given = self.trace["given"].clone();
        let mut scopes = vec![given["scope"].clone()];
        if let Some(parents) = given["liveParents"].as_array() {
            scopes = parents.clone();
        }
        let method = |frame: &Value| frame["wire"]["method"].as_str().unwrap_or_default().to_owned();
        let frames = self.trace["frames"].as_array().unwrap();
        let initializes = method(&frames[0]) == "initialize";
        let opens = opens_session(&frames[0]["wire"]);
        let first_open = frames.iter().find(|frame| opens_session(&frame["wire"])).map(method);
        let loads = (initializes || opens) && first_open.as_deref() == Some("session/load");
        let forks = first_open.as_deref() == Some("session/fork");
        for scope in &scopes {
            let name = scope["conversationId"].as_str().unwrap();
            let conversation = self
                .rig
                .conversation(&format!("{}-{name}", self.trace["id"].as_str().unwrap()))
                .await;
            self.names.set(name, &conversation.id);
            let mut agent = None;
            if initializes || opens {
                if forks {
                    self.rig.fork(&conversation, "s-42", "entry-7").await;
                }
                if loads {
                    self.rig.save_session(&conversation, "s-42").await;
                }
                self.opening = Some(self.rig.ensure(&conversation));
                let mut live = self.rig.agent().await;
                if opens {
                    let (requests, notifications) = full_lists();
                    live.initialize(&requests, &notifications).await;
                }
                agent = Some(live);
            } else if given["admission"].is_null() {
                let (requests, notifications) = self.effective_lists();
                let (live, binding) = self
                    .rig
                    .open(
                        &conversation,
                        scope["sessionId"].as_str().unwrap(),
                        &requests,
                        &notifications,
                    )
                    .await;
                let name = scope["bindingId"].as_str().unwrap();
                let current = given["currentBinding"].as_str().unwrap_or(name);
                if current != name {
                    self.names.set(name, "a-binding-of-an-earlier-generation");
                }
                self.names.set(current, &binding);
                agent = Some(live);
            } else if given["admission"] == "foreign-owner" {
                self.rig.give_away(&conversation).await;
            } else {
                self.names.set(name, "missing");
            }
            self.parents.insert(name.into(), Parent { conversation, agent });
        }
        if given["authenticated"] == "same-origin-authenticated-browser" || given["browserCsrf"] == "valid" {
            self.browser = Some(Browser::login(self.rig, &self.parents["c-17"].conversation).await);
        }
        self.advance_sequence().await;
        for list in ["connected", "ownerConnections", "tabs"] {
            for name in given[list].as_array().into_iter().flatten() {
                self.socket(name.as_str().unwrap()).await;
            }
        }
        for name in given["acknowledgedSockets"].as_array().into_iter().flatten() {
            let (conversation, binding) = (self.names.get("c-17").to_owned(), self.names.get("b-21").to_owned());
            let subscribes = given["legacyOwnerStream"] != true;
            self.pace.charge().await;
            let socket = self.socket(name.as_str().unwrap()).await;
            if subscribes {
                socket.acknowledged(&conversation, &binding).await;
            }
        }
        if given["lastRelaySeq"].is_u64() {
            self.lose_a_frame().await;
        }
        if given["oldPending"].is_array() {
            self.earlier_worker().await;
        }
        let cards = ["legacyOwnerStream", "parentToolCalls", "parentCard"];
        if given["activeTurn"].is_string() || cards.iter().any(|key| given.get(key).is_some()) {
            self.start_prompt().await;
        }
        for name in given["saturated"].as_array().into_iter().flatten() {
            let control_slot = given["controlSlotAvailable"] != false;
            self.sockets[name.as_str().unwrap()].saturate(control_slot).await;
        }
    }

    /// What the live binding of a trace relays when it begins.
    fn effective_lists(&self) -> (Value, Value) {
        let given = &self.trace["given"];
        let (mut requests, mut notifications) = full_lists();
        if given["negotiated"].is_array() {
            return (given["negotiated"].clone(), given["negotiated"].clone());
        }
        let discovered = self.trace["frames"].as_array().unwrap().iter().find_map(|frame| {
            let data = &frame["wire"]["body"]["data"];
            (frame["generation"] == given["scope"]["bindingId"] && data["requests"].is_array()).then_some(data)
        });
        if let Some(discovered) = discovered {
            requests = discovered["requests"].clone();
            notifications = discovered["notifications"].clone();
        }
        let list = |key: &str, default: Value| given.get(key).cloned().unwrap_or(default);
        if let Some(opened) = given["openedRequests"].as_array() {
            // The trace names the method in question, and dispatches others.
            requests = json!(opened);
            for frame in self.trace["frames"].as_array().unwrap() {
                let method = &frame["wire"]["method"];
                if frame["to"] == "acp" && valid_method(method) && !requests.as_array().unwrap().contains(method) {
                    requests.as_array_mut().unwrap().push(method.clone());
                }
            }
        }
        (
            requests,
            list("effectiveNotifications", list("notifications", notifications)),
        )
    }

    /// Relay frames nobody receives until the counter has the trace's value:
    /// the stated one, or the one its first ACK carries.
    async fn advance_sequence(&mut self) {
        let frames = self.trace["frames"].as_array().unwrap();
        let acknowledged = || {
            let ack = frames
                .iter()
                .position(|frame| frame["wire"]["name"] == "conversation.acpExtensionsSubscribed")?;
            let earlier = frames[..ack]
                .iter()
                .filter(|frame| frame["from"] == "acp" && is_notification(&frame["wire"]))
                .count() as u64;
            Some(frames[ack]["wire"]["data"]["relaySeq"].as_u64().unwrap() - earlier)
        };
        let given = &self.trace["given"];
        let start = given["relaySeq"]
            .as_u64()
            .or(given["lastRelaySeq"].as_u64())
            .or_else(acknowledged)
            .unwrap_or(0);
        if start == 0 {
            return;
        }
        let binding = self.names.get("b-21").to_owned();
        let agent = self.parents.get_mut("c-17").unwrap().agent.as_mut().unwrap();
        for _ in 0..start {
            agent
                .notify(&binding, "_aelix/session/children/activity", json!({}))
                .await;
        }
        agent.settled().await;
    }

    /// Run a prompt under the host turn that the trace's frames name.
    async fn start_prompt(&mut self) {
        let frames = self.trace["frames"].as_array().unwrap();
        let turn = frames
            .iter()
            .filter_map(|frame| frame["wire"]["data"]["turn_id"].as_str())
            .find(|turn| !turn.is_empty())
            .unwrap_or("turn-1");
        let given = &self.trace["given"];
        let parent = self.parents.get_mut("c-17").unwrap();
        let agent = parent.agent.as_mut().unwrap();
        let card = |call: &str, status: &str| json!({"sessionUpdate":"tool_call","toolCallId":call,"title":"agent","status":status});
        if let Some(call) = given["completedParentToolCallId"].as_str() {
            // This call ended in an earlier turn.
            let (_, prompt) = self.rig.prompt(&parent.conversation, agent).await;
            agent.update("s-42", card(call, "completed")).await;
            agent.reply(&prompt, json!({"stopReason":"end_turn"})).await;
            self.sockets.get_mut("tab-1").unwrap().until_finish().await;
            self.rig.idle(&parent.conversation).await;
        }
        let (id, _prompt) = self.rig.prompt(&parent.conversation, agent).await;
        self.names.set(turn, &id);
        self.prompting = true;
        let calls = given["parentToolCalls"].as_array().into_iter().flatten();
        for call in calls.chain([&given["parentToolCall"], &given["activeParentToolCallId"]]) {
            if let Some(call) = call.as_str() {
                agent.update("s-42", card(call, "in_progress")).await;
                let tab = self.sockets.get_mut("tab-1").unwrap();
                tab.stream("acp_tool_call").await;
            }
        }
    }

    /// The Host relays two frames, and the network drops the first one. The
    /// trace begins with the second.
    async fn lose_a_frame(&mut self) {
        let data = self.trace["frames"][0]["wire"]["data"].clone();
        let binding = self.names.get("b-21").to_owned();
        let method = data["method"].as_str().unwrap();
        let agent = self.parents.get_mut("c-17").unwrap().agent.as_mut().unwrap();
        agent.notify(&binding, method, json!({})).await;
        agent.notify(&binding, method, data["payload"].clone()).await;
        let lost = self.sockets.get_mut("tab-1").unwrap().next().await;
        assert_eq!(lost["data"]["relaySeq"], 8);
    }

    async fn socket(&mut self, name: &str) -> &mut Socket {
        if !self.sockets.contains_key(name) {
            let socket = match &self.browser {
                Some(browser) => {
                    let upgrade = browser.upgrade(self.rig);
                    self.rig.connect(upgrade).await
                }
                None => self.rig.socket().await,
            };
            self.sockets.insert(name.into(), socket);
        }
        self.sockets.get_mut(name).unwrap()
    }

    /// The agent that serves a frame's binding.
    fn agent(&mut self, frame: &Value) -> &mut Agent {
        let generation = frame["generation"].as_str().unwrap_or_default();
        let given = &self.trace["given"];
        let conversation = given["bindings"][generation]["conversationId"]
            .as_str()
            .unwrap_or("c-17");
        self.parents.get_mut(conversation).unwrap().agent.as_mut().unwrap()
    }

    async fn step(&mut self, frame: &Value) -> Result<(), String> {
        let wire = &frame["wire"];
        match (frame["from"].as_str().unwrap(), frame["to"].as_str().unwrap()) {
            ("native", _) | (_, "native") => Ok(()),
            ("studio", "host") if wire.get("http").is_some() => {
                self.pace.charge().await;
                self.request(frame);
                if frame["exchange"] == ANSWERED_EARLY {
                    self.answer_early().await;
                }
                Ok(())
            }
            ("studio", "host") if frame["transition"] == "socket-disconnect" => {
                drop(self.sockets.remove(frame["socket"].as_str().unwrap()));
                Ok(())
            }
            ("studio", "host") => {
                self.pace.charge().await;
                let data = self.names.fill(&wire["data"]);
                let name = wire["name"].as_str().unwrap();
                let releases = name == "conversation.unsubscribeAcpExtensions";
                if releases {
                    self.pace.charge().await;
                }
                let socket = self.socket(frame["socket"].as_str().unwrap()).await;
                socket.send(name, data).await;
                if releases {
                    // A release has no answer, and the agent's next frame
                    // takes another way. One socket's changes apply in order.
                    socket.subscribe("missing", "b").await;
                    assert_eq!(socket.next().await["data"]["code"], "CONVERSATION_NOT_FOUND");
                }
                Ok(())
            }
            ("host", "studio") if wire.get("status").is_some() => self.response(frame).await,
            ("host", "studio") => {
                let socket = self.socket(frame["socket"].as_str().unwrap()).await;
                let received = match wire["data"]["type"].as_str() {
                    Some(kind) => socket.stream(kind).await,
                    None => socket.next().await,
                };
                let mut wire = wire.clone();
                if let (Some(sent), Some(payload)) = (&self.sized, wire["data"].get_mut("payload")) {
                    *payload = sent.clone();
                }
                self.names.check(&wire, &received)
            }
            ("host", "acp") => self.agent_receives(frame).await,
            ("acp", "host") => {
                if self.trace["given"]["turn"] == "active"
                    && wire["params"].get("toolCall").is_some()
                    && wire["params"].get("_meta").is_none()
                    && !self.prompting
                {
                    self.start_prompt().await;
                }
                self.agent_sends(frame).await;
                Ok(())
            }
            hop => panic!("unknown hop {hop:?}"),
        }
    }

    /// Studio reads this answer only after the agent was replaced. The Host
    /// had sent it before.
    async fn answer_early(&mut self) {
        let mut frames = self.trace["frames"].as_array().unwrap().iter();
        let answer = frames
            .find(|frame| frame["exchange"] == ANSWERED_EARLY && frame["from"] == "host")
            .unwrap()
            .clone();
        let agent = self.agent(&answer);
        let call = agent.next().await;
        agent
            .reply(&call, answer["wire"]["body"]["data"]["result"].clone())
            .await;
        let pending = &self.exchanges[ANSWERED_EARLY];
        wait_until(|| pending.is_finished()).await;
    }

    fn request(&mut self, frame: &Value) {
        let wire = &frame["wire"];
        let path: Vec<_> = wire["path"]
            .as_str()
            .unwrap()
            .split('/')
            .map(|part| match self.names.fill(&json!(part)) {
                Value::String(part) => part,
                _ => unreachable!(),
            })
            .collect();
        let method = wire["http"].as_str().unwrap().parse().unwrap();
        let url = format!("{}{}", self.rig.host.url, path.join("/"));
        let mut request = match &self.browser {
            Some(browser) => browser.request(self.rig, method, &url),
            None => self.rig.desktop(method, &url),
        };
        if let Some(body) = wire.get("body") {
            request = request.json(&self.names.fill(body));
        }
        let response = tokio::spawn(async move { request.send().await.unwrap() });
        self.exchanges
            .insert(frame["exchange"].as_str().unwrap().into(), response);
    }

    async fn response(&mut self, frame: &Value) -> Result<(), String> {
        let wire = &frame["wire"];
        let exchange = frame["exchange"].as_str().unwrap();
        let frames = self.trace["frames"].as_array().unwrap();
        let relayed = frames
            .iter()
            .any(|hop| hop["exchange"] == exchange && hop["from"] == "acp");
        let request = frames.iter().find(|hop| hop["exchange"] == exchange).unwrap();
        let history = request["wire"]["path"].as_str().unwrap().ends_with("/messages");
        if let Some(result) = wire["body"]["data"].get("result")
            && !relayed
            && exchange != ANSWERED_EARLY
        {
            // The trace shows Studio's side alone.
            let agent = self.agent(frame);
            let call = agent.next().await;
            agent.reply(&call, result.clone()).await;
        }
        let pending = self.exchanges.remove(exchange).unwrap();
        let response = tokio::time::timeout(WAIT, pending)
            .await
            .map_err(|_| "no HTTP response".to_owned())?
            .unwrap();
        let status = response.status().as_u16();
        for (name, value) in wire["headers"].as_object().into_iter().flatten() {
            let actual = response.headers().get(name).map(|value| value.to_str().unwrap());
            if actual != value.as_str() {
                return Err(format!("{name}: expected {value}, actual {actual:?}"));
            }
        }
        let mut body: Value = response.json().await.unwrap();
        if self.trace["id"] == "h2-with-image-grants" {
            // The example leaves out the field that tells Studio about grants.
            let grants = body["data"].as_object_mut().unwrap().remove("hostBytes");
            assert_eq!(grants, Some(json!(true)));
        }
        let checked = if history {
            self.check_history(&wire["body"]["data"], &body["data"])
        } else {
            self.names.check(&wire["body"], &body)
        };
        checked.and_then(|()| {
            (wire["status"] == status)
                .then_some(())
                .ok_or(format!("status {status}"))
        })
    }

    /// The examples leave out the operator's own messages, the hint after a
    /// prompt without output, and the turn of the backend. They number the
    /// times, which are also inside the cursors.
    fn check_history(&mut self, expected: &Value, actual: &Value) -> Result<(), String> {
        let rows = |page: &Value| -> Vec<Value> {
            let mut rows: Vec<Value> = serde_json::from_value(page["items"].clone()).unwrap();
            rows.retain(|row| row["position"] != "right" && row["type"] != "tips");
            for row in &mut rows {
                let row = row.as_object_mut().unwrap();
                row.remove("created_at");
                row.remove("backend_turn_id");
            }
            rows
        };
        let (expected_rows, actual_rows) = (rows(expected), rows(actual));
        if expected_rows.len() != actual_rows.len() {
            return Err(format!("expected {expected_rows:?}\n  actual {actual_rows:?}"));
        }
        for (mut expected, mut actual) in expected_rows.into_iter().zip(actual_rows) {
            // The row also keeps what an earlier turn stored in it.
            let (mut part, whole) = (expected["content"].take(), actual["content"].take());
            if self.trace["id"] == KEPT_CARD {
                part = json!({"update":{"tool_call_id":part["update"]["tool_call_id"],"title":"agent"}});
                assert!(whole.get("_meta").is_none(), "{whole}");
            }
            if !contains(&whole, &part) {
                return Err(format!("expected {part}\n  actual {whole}"));
            }
            self.names.check(&expected, &actual)?;
        }
        Ok(())
    }

    async fn agent_receives(&mut self, frame: &Value) -> Result<(), String> {
        let wire = &frame["wire"];
        if opens_session(wire) && self.opening.is_none() {
            self.reopen().await;
        }
        match wire["method"].as_str() {
            Some("session/prompt") => return self.prompt_frame(wire).await,
            // Studio stops a turn that it cannot name yet.
            Some("session/cancel") => self.rig.stop(&self.parents["c-17"].conversation, "").await,
            _ => {}
        }
        let received = self.agent(frame).next().await;
        let Some(method) = wire["method"].as_str() else {
            return self.names.check(wire, &received);
        };
        if received["method"] != method {
            return Err(format!("expected {method}, actual {received}"));
        }
        if let Some(id) = wire.get("id") {
            self.calls.insert(id.to_string(), received["id"].clone());
        }
        let relay = |frame: &Value| frame["params"]["_meta"].get(RELAY).cloned().unwrap_or(Value::Null);
        match method {
            // Other capabilities and the workspace differ from the examples.
            "initialize" => {
                let offer = |frame: &Value| frame["params"]["clientCapabilities"]["_meta"].clone();
                self.check_offer(&offer(wire), &offer(&received))
            }
            "session/new" | "session/load" | "session/fork" => {
                let head = |frame: &Value| frame["params"]["_meta"]["aelix/expectedHead"].clone();
                self.names.check(&relay(wire), &relay(&received))?;
                self.names.check(&head(wire), &head(&received))
            }
            _ => self.names.check(&wire["params"], &received["params"]),
        }
    }

    /// Replace the agent of a live conversation by a fresh connection.
    async fn reopen(&mut self) {
        let (requests, notifications) = full_lists();
        let parent = self.parents.get_mut("c-17").unwrap();
        self.rig.host.tasks.kill_and_wait(&parent.conversation.id, None).await;
        self.opening = Some(self.rig.ensure(&parent.conversation));
        let mut agent = self.rig.agent().await;
        agent.initialize(&requests, &notifications).await;
        parent.agent = Some(agent);
    }

    /// The operator writes the message that becomes this prompt.
    async fn prompt_frame(&mut self, wire: &Value) -> Result<(), String> {
        let text = wire["params"]["prompt"][0]["text"].as_str().unwrap();
        let parent = self.parents.get_mut("c-17").unwrap();
        let agent = parent.agent.as_mut().unwrap();
        let (_, prompt) = self.rig.prompt_with(&parent.conversation, agent, text).await;
        self.calls.insert(wire["id"].to_string(), prompt["id"].clone());
        let mut blocks = prompt["params"]["prompt"].as_array().unwrap().iter();
        let said = blocks.any(|block| block["text"].as_str().is_some_and(|said| said.contains(text)));
        (said && prompt["params"]["sessionId"] == wire["params"]["sessionId"])
            .then_some(())
            .ok_or(format!("unexpected {prompt}"))
    }

    /// Every opt-in of the trace is offered, and nothing of S3 beyond it.
    fn check_offer(&self, expected: &Value, actual: &Value) -> Result<(), String> {
        let id = self.trace["id"].as_str().unwrap();
        for key in [
            RELAY,
            "aelix/manualApproval",
            "aelix/childApprovals",
            "aelix/nestedToolCalls",
            "aelix/notices",
        ] {
            let expected = expected.get(key);
            // The Host knows its peer only after the offer, so it always makes
            // the whole one. The manual cards are not part of these examples.
            let omitted = expected.is_none() && (REDUCED_OFFER.contains(&id) || key == "aelix/manualApproval");
            if !omitted && actual.get(key) != expected {
                return Err(format!("{key}: expected {expected:?}, actual {:?}", actual.get(key)));
            }
        }
        Ok(())
    }

    async fn agent_sends(&mut self, frame: &Value) {
        let mut wire = self.names.fill(&frame["wire"]);
        let mut opened = false;
        if wire.get("method").is_none() {
            let id = wire["id"].to_string();
            wire["id"] = self.calls[&id].clone();
            let mut frames = self.trace["frames"].as_array().unwrap().iter();
            opened = frames.any(|request| request["wire"]["id"].to_string() == id && opens_session(&request["wire"]));
        }
        if let Some(origin) = wire.pointer_mut("/params/_meta/aelix~1noticeTurn/requestId") {
            *origin = self.calls[&origin.to_string()].clone();
        }
        let mut line = acp_line(&wire);
        if let Some(bytes) = self.trace["expect"]["lineBytes"].as_u64() {
            // The Host's binding ID is longer than the example's. Keep the line.
            let bytes = usize::try_from(bytes).unwrap();
            let filler = "별".repeat((line.len() - bytes).div_ceil("별".len()));
            line = line.replacen(&filler, "", 1);
            line = line.replacen('별', &format!("{}별", "x".repeat(bytes - line.len())), 1);
            assert_eq!(line.len(), bytes);
            let sent: Value = serde_json::from_str(&line).unwrap();
            self.sized = Some(sent["params"]["payload"].clone());
        }
        self.agent(frame).send_line(&line).await;
        if self.prompted(&frame["wire"]["id"]) {
            self.rig.idle(&self.parents["c-17"].conversation).await;
        }
        if opened {
            let ready = self.opening.take().unwrap().await.unwrap();
            read(ready, StatusCode::OK).await;
        }
    }

    /// Whether the trace shows the prompt with this ID.
    fn prompted(&self, id: &Value) -> bool {
        let mut frames = self.trace["frames"].as_array().unwrap().iter();
        !id.is_null() && frames.any(|frame| frame["wire"]["method"] == "session/prompt" && frame["wire"]["id"] == *id)
    }

    /// The earlier life of a conversation whose agent is replaced: a stored
    /// card and a question that still waits.
    async fn earlier_worker(&mut self) {
        let parent = self.parents.get_mut("c-17").unwrap();
        let agent = parent.agent.as_mut().unwrap();
        let (_, prompt) = self.rig.prompt(&parent.conversation, agent).await;
        let card = json!({"sessionUpdate":"tool_call","toolCallId":"call-1","title":"agent","status":"completed"});
        agent.update("s-42", card).await;
        agent.reply(&prompt, json!({"stopReason":"end_turn"})).await;
        self.rig.idle(&parent.conversation).await;
        let question = trace::trace("withdraw-only-original")["frames"][3]["wire"].clone();
        agent.send(&question).await;
        agent.settled().await;
        let pending = self.rig.pending(&parent.conversation).await;
        self.names.set("p-4", pending[0]["id"].as_str().unwrap());
    }

    /// Nothing the trace does not show was delivered or dispatched.
    async fn finish(mut self, id: &str) {
        assert!(self.exchanges.is_empty(), "{id}: unanswered HTTP request");
        for parent in self.parents.values_mut() {
            if let Some(agent) = &mut parent.agent {
                agent.settled().await;
            }
        }
        for name in self.trace["expect"]["closedSockets"].as_array().into_iter().flatten() {
            let mut socket = self.sockets.remove(name.as_str().unwrap()).unwrap();
            while let Some(frame) = socket.any().await {
                assert!(!scoped(&frame), "{id}: {name} received {frame}");
            }
        }
        for (name, socket) in &mut self.sockets {
            let mut extra = socket.sent().await;
            if UNSHOWN_REMOVAL.contains(&id) {
                let removal = extra.pop().expect("the last answer removes its question");
                assert_eq!(removal["name"], "confirmation.remove", "{id}");
            }
            assert!(extra.is_empty(), "{id}: {name} also received {extra:?}");
        }
        let expected = &self.trace["expect"];
        if let Some(call) = expected["storedParentToolCallId"].as_str() {
            let messages = self.rig.messages(&self.parents["c-17"].conversation).await;
            let shown = |row: &&Value| row["content"]["update"]["tool_call_id"] == call;
            let row = messages.iter().find(shown);
            let row = row.unwrap_or_else(|| panic!("{call} is not stored: {messages:?}"));
            let update = &self.trace["frames"][1]["wire"]["params"]["update"];
            assert_eq!(row["content"]["_meta"], update["_meta"], "{id}");
            assert_eq!(row["status"], "finish", "{id}");
        }
        if expected["s3Requests"].is_array() {
            self.pace.charge().await;
            let url = format!("{}/acp-extensions", self.parents["c-17"].conversation.root);
            let response = self.rig.desktop(reqwest::Method::GET, &url).send().await.unwrap();
            // An unavailable relay lists nothing.
            let live = response.json::<Value>().await.unwrap()["data"].take();
            let children = |direction: &str| {
                let names = live[direction].as_array().into_iter().flatten();
                names
                    .filter(|name| name.as_str().unwrap().contains("/children/"))
                    .cloned()
                    .collect::<Value>()
            };
            assert_eq!(children("requests"), expected["s3Requests"], "{id}");
            assert_eq!(children("notifications"), expected["s3Notifications"], "{id}");
        }
        for parent in self.parents.values() {
            self.rig.host.tasks.kill_and_wait(&parent.conversation.id, None).await;
        }
    }
}

fn opens_session(wire: &Value) -> bool {
    matches!(
        wire["method"].as_str(),
        Some("session/new" | "session/load" | "session/fork")
    )
}

/// Whether `whole` has everything that `part` has, with the same values.
fn contains(whole: &Value, part: &Value) -> bool {
    match (whole, part) {
        (Value::Object(whole), Value::Object(part)) => part
            .iter()
            .all(|(key, part)| whole.get(key).is_some_and(|whole| contains(whole, part))),
        (Value::Array(whole), Value::Array(part)) => {
            whole.len() == part.len() && whole.iter().zip(part).all(|(whole, part)| contains(whole, part))
        }
        _ => whole == part,
    }
}

fn valid_method(method: &Value) -> bool {
    method
        .as_str()
        .is_some_and(aionui_ai_agent::protocol::acp_relay::valid_method)
}

/// An agent notification of the extension namespace.
fn is_notification(wire: &Value) -> bool {
    valid_method(&wire["method"]) && wire.get("id").is_none()
}

const NEGOTIATION: &[&str] = &[
    "h2-full",
    "h2-legacy-acp",
    "missing-effective-echo",
    "delegation-off-jobs-only",
    "old-native-no-children",
    "no-job-service",
    "approval-opt-out",
    "approval-bind-refused",
    "write-fence-unproven",
    "write-fence-stop-only",
    "mismatched-open-nonce",
    "malformed-initialize-list",
    "overlapping-directions",
    "h2-with-image-grants",
    "relay-absent",
    "fork-narrows-again",
    "expansion-requires-fresh-open",
];

const RECORD: &[&str] = &[
    "immutable-list-pages",
    "events-two-children",
    "additional-event-kinds",
    "ring-gap",
    "retention-moves-during-recovery",
    "typed-refusal-during-recovery",
    "no-progress-page",
    "same-epoch-replay",
    "negative-cursor",
    "future-cursor",
    "expired-page",
    "foreign-snapshot-token",
    "snapshot-cache-full",
    "confirmed-read-refusal",
    "unknown-child",
    "evicted-tombstone",
    "other-parent",
    "stale-epoch",
    "foreign-owner",
    "missing-conversation",
];

const CONTROL: &[&str] = &[
    "steer-selected-child",
    "wrap-up-wire-only",
    "stop-selected-child",
    "follow-up-mode",
    "native-not-sent",
    "native-wrap-refused",
    "native-failure-uncertain",
    "ended",
    "session-changing",
    "dedup-capacity",
    "duplicate-and-lookup",
    "request-id-conflict",
    "unknown-steer-lookup-only",
    "same-binding-epoch-receipts",
    "same-id-two-parents",
    "stale-binding",
    "method-outside-runtime",
    "method-withdrawn-at-dispatch",
    "reload-reuses-child-before-dispatch",
];

const WAKE: &[&str] = &[
    "native-wake-busy",
    "native-wake-classic-running",
    "native-wake-held",
    "native-wake-refused",
    "native-wake-disposed",
    "arbitrary-wake-key",
    "retired-wake-key",
    "unknown-after-dispatch",
    "legacy-notice",
];

const DELIVERY: &[&str] = &[
    "ack-coalesce-single-delivery",
    "release-and-resubscribe",
    "overload-slow-socket",
    "opaque-advertised-notification",
    "relay-sequence-gap",
    "terminal-batch-overflow",
    "socket-close-on-pressure",
    "post-ack-buffer-full",
    "frame-bytes-262143",
    "frame-bytes-262144",
    "frame-bytes-262145",
    "validated-desktop-launch",
    "same-origin-authenticated-browser",
    "wrong-method-direction",
    "parent-card-without-s3",
];

/// Traces that a dedicated test covers, or that the Host has no part in.
const ELSEWHERE: &[(&str, &str)] = &[
    ("revoked-queued-frame", "a_revocation_withdraws_waiting_frames"),
    ("logout-after-enqueue", "a_revocation_withdraws_waiting_frames"),
    ("expired-browser", "a_refused_upgrade_cannot_subscribe"),
    ("wrong-websocket-host", "a_refused_upgrade_cannot_subscribe"),
    ("wrong-websocket-origin", "a_refused_upgrade_cannot_subscribe"),
    ("helper-on-listener", "a_refused_upgrade_cannot_subscribe"),
    ("forged-desktop-launch", "a_refused_upgrade_cannot_subscribe"),
    (
        "h1-request-only",
        "only a team member still sends the request-only offer",
    ),
    (
        "foreign-binding-at-acp",
        "ACP refuses a call that this Host never sends",
    ),
    ("missing-confirm-csrf", "a_browser_needs_its_csrf_token_to_answer"),
    ("notice-outlives-http", "a_notice_turn_outlives_its_http_request"),
    ("late-http-page", "Studio discards an answer that comes too late"),
    ("unverifiable-native-question", "ACP answers it without the Host"),
];

const APPROVALS: &[&str] = &[
    "allow-once",
    "allow-always",
    "reject-once",
    "withdraw-only-original",
    "recover-pending-after-disconnect",
    "child-question-before-echo",
    "untagged-permission-before-echo",
    "composed-load-stop-and-reuse",
    "owner-private-file-and-error",
];

const OUTPUT: &[&str] = &[
    "register-two-children",
    "nested-tool-lifetime",
    "late-original-parent",
    "busy-then-idle-shared-wake",
    "cancel-after-dispatch",
    "new-worker-saved-history",
];

#[test]
fn every_trace_is_accounted_for_once() {
    let mut listed: Vec<&str> = [NEGOTIATION, RECORD, CONTROL, WAKE, DELIVERY, APPROVALS, OUTPUT].concat();
    listed.extend(ELSEWHERE.iter().map(|(id, _)| *id));
    listed.sort_unstable();
    let traces = contract();
    let mut ids: Vec<_> = traces.iter().map(|trace| trace["id"].as_str().unwrap()).collect();
    ids.sort_unstable();
    assert_eq!(ids.len(), 108);
    assert_eq!(listed, ids);
}

async fn replay(ids: &[&str]) {
    let mut rig = Rig::start().await;
    let mut pace = Pace(18.0, Instant::now());
    let traces = contract();
    for id in ids {
        let trace = traces.iter().find(|trace| trace["id"] == *id).unwrap().clone();
        Player::play(&mut rig, &mut pace, trace).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn negotiation_traces() {
    replay(NEGOTIATION).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn record_traces() {
    replay(RECORD).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn control_traces() {
    replay(CONTROL).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn wake_traces() {
    replay(WAKE).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn delivery_traces() {
    replay(DELIVERY).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn approval_traces() {
    replay(APPROVALS).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn output_traces() {
    // The examples share call IDs, and a card is stored under its call ID. So
    // each of them gets a Host of its own.
    for id in OUTPUT {
        replay(&[id]).await;
    }
}
