//! Who receives extension frames, and when waiting ones are withdrawn.
use super::*;
use aionui_realtime::SCOPED_SUBSCRIPTIONS;

const ACTIVITY: &str = "_aelix/session/children/activity";

fn refused(conversation: &str, binding: &str, code: &str) -> Value {
    json!({"name":"conversation.acpExtensionError",
        "data":{"conversationId":conversation,"bindingId":binding,"code":code}})
}

fn activity(conversation: &Conversation, binding: &str, sequence: u64, payload: Value) -> Value {
    json!({"name":"conversation.acpExtension","data":{"conversationId":conversation.id,"bindingId":binding,
        "relaySeq":sequence,"method":ACTIVITY,"payload":payload}})
}

/// Two parents may use the same session and child IDs.
#[tokio::test(flavor = "multi_thread")]
async fn a_subscription_reaches_one_conversation_of_its_owner() {
    let mut rig = Rig::start().await;
    let (first, second, foreign) = (
        rig.conversation("first").await,
        rig.conversation("second").await,
        rig.conversation("foreign").await,
    );
    let (mut first_agent, first_binding) = rig.open_full(&first).await;
    let (mut second_agent, second_binding) = rig.open_full(&second).await;
    let (mut foreign_agent, foreign_binding) = rig.open_full(&foreign).await;
    // The agent of the previous owner still runs, and its binding is known.
    rig.give_away(&foreign).await;

    let (mut one, mut two, mut none) = (rig.socket().await, rig.socket().await, rig.socket().await);
    assert_eq!(one.acknowledged(&first.id, &first_binding).await, 0);
    assert_eq!(two.acknowledged(&second.id, &second_binding).await, 0);
    for (conversation, binding, code) in [
        (first.id.as_str(), second_binding.as_str(), "EXT_STALE_BINDING"),
        // A foreign conversation answers exactly as a missing one.
        (&foreign.id, &foreign_binding, "CONVERSATION_NOT_FOUND"),
        ("missing", &foreign_binding, "CONVERSATION_NOT_FOUND"),
    ] {
        none.subscribe(conversation, binding).await;
        assert_eq!(none.next().await, refused(conversation, binding, code));
    }
    for malformed in [
        Value::Null,
        json!({"conversationId":first.id}),
        json!({"conversationId":first.id,"bindingId":""}),
        json!({"conversationId":first.id,"bindingId":"b".repeat(97)}),
        json!({"conversationId":"","bindingId":first_binding}),
        json!({"conversationId":"c".repeat(97),"bindingId":first_binding}),
        json!({"conversationId":first.id,"bindingId":first_binding,"userId":"other-owner"}),
    ] {
        none.send("conversation.subscribeAcpExtensions", malformed).await;
        let answer = none.next().await;
        assert_eq!(answer["name"], "realtime.error");
        assert_eq!(answer["data"]["code"], "REALTIME_INVALID_MESSAGE");
    }

    // A frame that names the other parent's binding goes nowhere.
    first_agent
        .notify(&second_binding, ACTIVITY, json!({"child":"sub-a"}))
        .await;
    for (agent, binding) in [
        (&mut first_agent, &first_binding),
        (&mut second_agent, &second_binding),
        (&mut foreign_agent, &foreign_binding),
    ] {
        agent.notify(binding, ACTIVITY, json!({"child":"sub-a"})).await;
        agent.settled().await;
    }
    let payload = json!({"child":"sub-a"});
    assert_eq!(one.sent().await, [activity(&first, &first_binding, 1, payload.clone())]);
    assert_eq!(two.sent().await, [activity(&second, &second_binding, 1, payload)]);
    assert!(none.sent().await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subscription_needs_a_live_binding_that_relays_notifications() {
    let mut rig = Rig::start().await;
    let mut tab = rig.socket().await;
    let idle = rig.conversation("idle").await;
    tab.subscribe(&idle.id, "b").await;
    assert_eq!(tab.next().await, refused(&idle.id, "b", "EXT_NO_LIVE_TASK"));
    assert!(
        rig.host.tasks.get_task(&idle.id).is_none(),
        "a subscription started a task"
    );

    // The request-only peer of the first relay release echoes its nonce alone.
    let request_only = rig.conversation("request-only").await;
    let ensure = rig.ensure(&request_only);
    let mut agent = rig.agent().await;
    let requests = json!(["_aelix/session/probe/echo"]);
    agent.initialize(&requests, &json!([])).await;
    let new = agent.call("session/new").await;
    let echo = json!({"sessionId":"s-42","_meta":{RELAY:new["params"]["_meta"][RELAY]}});
    agent.reply(&new, echo).await;
    read(ensure.await.unwrap(), StatusCode::OK).await;
    let binding = new["params"]["_meta"][RELAY]["bindingId"].as_str().unwrap();
    let discovery = rig.discover(&request_only).await;
    assert_eq!(discovery["data"]["requests"], requests);
    assert_eq!(discovery["data"]["notifications"], json!([]));
    tab.subscribe(&request_only.id, binding).await;
    assert_eq!(tab.next().await, refused(&request_only.id, binding, "EXT_UNAVAILABLE"));
    agent.notify(binding, ACTIVITY, json!({})).await;
    agent.settled().await;
    assert!(tab.sent().await.is_empty());
}

/// The ordinary stream names the binding, so that Studio can discover it. A
/// question of the ordinary router does not: a binding on a question means
/// that its answer goes through the subscription scope.
#[tokio::test(flavor = "multi_thread")]
async fn the_ordinary_stream_names_its_binding_except_on_questions() {
    let mut rig = Rig::start().await;
    let conversation = rig.conversation("stream").await;
    let requests = json!(["_aelix/session/probe/echo"]);
    let (mut agent, binding) = rig.open(&conversation, "s-42", &requests, &json!([])).await;
    // This tab never subscribes.
    let mut tab = rig.socket().await;
    let (turn, prompt) = rig.prompt(&conversation, &mut agent).await;
    agent
        .update(
            "s-42",
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Fixture"}}),
        )
        .await;
    let text = tab.stream("content").await;
    assert_eq!(
        (&text["data"]["turn_id"], &text["data"]["bindingId"]),
        (&json!(turn), &json!(binding))
    );
    let question = json!({"jsonrpc":"2.0","id":"question","method":"session/request_permission","params":{
        "sessionId":"s-42","toolCall":{"toolCallId":"parent-t4","title":"write","kind":"edit","status":"pending"},
        "options":[{"optionId":"allow-once","name":"Allow once","kind":"allow_once"}]}});
    agent.send(&question).await;
    let shown = tab.stream("acp_permission").await;
    assert_eq!(shown["data"]["turn_id"], turn);
    assert!(shown["data"].get("bindingId").is_none(), "{shown}");
    let url = format!("{}/confirmations", conversation.root);
    let pending = rig.desktop(reqwest::Method::GET, &url).send().await.unwrap();
    let pending = read(pending, StatusCode::OK).await["data"][0].take();
    assert_eq!(pending["call_id"], "parent-t4");
    assert!(pending.get("bindingId").is_none(), "{pending}");
    let answer = rig.desktop(reqwest::Method::POST, &format!("{url}/parent-t4/confirm"));
    let answer = answer.json(&json!({"msg_id":pending["id"],"data":"allow-once"}));
    read(answer.send().await.unwrap(), StatusCode::OK).await;
    assert_eq!(agent.next().await["result"]["outcome"]["optionId"], "allow-once");
    agent.reply(&prompt, json!({"stopReason":"end_turn"})).await;
    let finish = tab.stream("finish").await;
    assert_eq!(finish["data"]["bindingId"], binding.as_str());
}

#[tokio::test(flavor = "multi_thread")]
async fn subscription_changes_are_limited_but_a_release_is_never_refused() {
    let mut rig = Rig::start().await;
    let conversation = rig.conversation("limits").await;
    let (mut agent, binding) = rig.open_full(&conversation).await;
    let mut tab = rig.socket().await;
    tab.acknowledged(&conversation.id, &binding).await;

    // The whole budget of the principal is 20 and refills by ten per second.
    for _ in 0..40 {
        tab.subscribe(&conversation.id, &binding).await;
    }
    tab.send(
        "conversation.unsubscribeAcpExtensions",
        json!({"conversationId":conversation.id,"bindingId":binding}),
    )
    .await;
    // A refusal is immediate. An ACK can go with the release instead.
    let limited = refused(&conversation.id, &binding, "EXT_RATE_LIMITED");
    let answers = tab.sent().await;
    assert!(answers.contains(&limited));
    assert!(
        answers
            .iter()
            .all(|answer| *answer == limited || answer["name"] == "conversation.acpExtensionsSubscribed")
    );
    // One socket's changes apply in order, so this answer follows the release.
    loop {
        tokio::time::sleep(Duration::from_millis(200)).await;
        tab.subscribe("missing", &binding).await;
        let mut answer = tab.next().await;
        while answer["data"]["conversationId"] != "missing" {
            answer = tab.next().await;
        }
        if answer == refused("missing", &binding, "CONVERSATION_NOT_FOUND") {
            break;
        }
    }
    agent.notify(&binding, ACTIVITY, json!({})).await;
    agent.settled().await;
    assert_eq!(tab.sent().await, [Value::Null; 0]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_socket_that_floods_releases_is_closed() {
    let mut rig = Rig::start().await;
    let conversation = rig.conversation("flood").await;
    let mut tab = rig.socket().await;
    // The first change waits for the only database connection.
    let database = rig.pool.acquire().await.unwrap();
    tab.subscribe(&conversation.id, "b").await;
    let release = json!({"name":"conversation.unsubscribeAcpExtensions",
        "data":{"conversationId":conversation.id,"bindingId":"b"}});
    for _ in 0..200 {
        if tab
            .stream
            .send(Message::Text(release.to_string().into()))
            .await
            .is_err()
        {
            break;
        }
    }
    while let Some(frame) = tab.any().await {
        assert!(!scoped(&frame), "{frame}");
    }
    assert!(rig.host.connections.scoped_queue(tab.conn).is_none());
    drop(database);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_socket_holds_at_most_eight_subscriptions() {
    let mut rig = Rig::start().await;
    let conversation = rig.conversation("ninth").await;
    let (_agent, binding) = rig.open_full(&conversation).await;
    let mut tab = rig.socket().await;
    let others: Vec<_> = (0..SCOPED_SUBSCRIPTIONS)
        .map(|_| {
            let feed = ScopedFeed::new("fixture", "{}".into());
            feed.subscribe(tab.conn, &tab.queue, |_| "{}".into()).unwrap();
            feed
        })
        .collect();
    tab.subscribe(&conversation.id, &binding).await;
    assert_eq!(
        tab.next().await,
        refused(&conversation.id, &binding, "EXT_RATE_LIMITED")
    );
    others[0].close();
    assert_eq!(tab.acknowledged(&conversation.id, &binding).await, 0);
}

/// A frame already waits at a stalled browser when its authority ends.
#[tokio::test(flavor = "multi_thread")]
async fn a_revocation_withdraws_waiting_frames() {
    let [replaced, logout] = ["revoked-queued-frame", "logout-after-enqueue"].map(trace::trace);
    for revocation in [
        "replaced agent",
        "deleted conversation",
        "unsubscribed",
        "logout",
        "session generation",
    ] {
        let mut rig = Rig::start().await;
        let conversation = rig.conversation("revoked").await;
        let (mut agent, old) = rig.open_full(&conversation).await;
        let browser = Browser::login(&rig, &conversation).await;
        let upgrade = browser.upgrade(&rig);
        let mut tab = rig.connect(upgrade).await;
        tab.acknowledged(&conversation.id, &old).await;
        let stalled = tab.stall().await;
        let waiting = stalled.backlog();

        let trace = if revocation == "replaced agent" {
            &replaced
        } else {
            &logout
        };
        let mut frame = trace["frames"][0]["wire"].clone();
        frame["params"]["bindingId"] = json!(old);
        agent.send(&frame).await;
        agent.settled().await;
        assert_eq!(stalled.backlog(), waiting + 1, "{revocation}");

        match revocation {
            "replaced agent" => rig.host.tasks.kill_and_wait(&conversation.id, None).await,
            "deleted conversation" => {
                let delete = browser.request(&rig, reqwest::Method::DELETE, &conversation.root);
                read(delete.send().await.unwrap(), StatusCode::OK).await;
            }
            "unsubscribed" => {
                let target = json!({"conversationId":conversation.id,"bindingId":old});
                tab.send("conversation.unsubscribeAcpExtensions", target).await;
            }
            "logout" => {
                let logout = browser.request(&rig, reqwest::Method::POST, &format!("{}/logout", rig.host.url));
                read(logout.send().await.unwrap(), StatusCode::OK).await;
            }
            // Another process ends the session. The Host looks once a second.
            _ => {
                rig.host
                    .users
                    .increment_session_generation("system_default_user")
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(1_200)).await;
            }
        }
        match revocation {
            "replaced agent" | "deleted conversation" | "unsubscribed" => {
                wait_until(|| stalled.backlog() == waiting).await;
                assert!(tab.sent().await.is_empty(), "{revocation}");
            }
            // The connection ends with the session.
            _ => {
                while let Some(frame) = tab.any().await {
                    assert!(
                        !frame["name"].as_str().unwrap_or_default().starts_with("conversation."),
                        "{frame}"
                    );
                }
            }
        }

        if revocation == "replaced agent" {
            let (mut agent, new) = rig.open_full(&conversation).await;
            tab.subscribe(&conversation.id, &old).await;
            assert_eq!(tab.next().await, refused(&conversation.id, &old, "EXT_STALE_BINDING"));
            assert_eq!(tab.acknowledged(&conversation.id, &new).await, 0);
            // The successor cannot speak for the retired generation.
            agent.notify(&old, ACTIVITY, json!({})).await;
            agent.notify(&new, ACTIVITY, json!({})).await;
            agent.settled().await;
            assert_eq!(tab.sent().await, [activity(&conversation, &new, 1, json!({}))]);
        }
    }
}

/// The admission examples whose connection attempt never becomes a socket.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_upgrade_cannot_subscribe() {
    let rig = Rig::start().await;
    let conversation = rig.conversation("refused").await;
    let (mut agent, _) = rig.open_full(&conversation).await;
    let expired = Browser::login(&rig, &conversation).await;
    rig.host
        .users
        .increment_session_generation("system_default_user")
        .await
        .unwrap();
    let browser = Browser::login(&rig, &conversation).await;
    for (id, status) in [
        ("expired-browser", StatusCode::UNAUTHORIZED),
        ("wrong-websocket-host", StatusCode::FORBIDDEN),
        ("wrong-websocket-origin", StatusCode::FORBIDDEN),
        ("helper-on-listener", StatusCode::FORBIDDEN),
        ("forged-desktop-launch", StatusCode::UNAUTHORIZED),
        // Not an example of the contract: two identities at once.
        ("desktop-with-helper", StatusCode::FORBIDDEN),
    ] {
        if id != "desktop-with-helper" {
            assert_eq!(trace::trace(id)["given"]["hostAdmission"], id);
        }
        let mut upgrade = match id {
            "expired-browser" => expired.upgrade(&rig),
            "forged-desktop-launch" | "desktop-with-helper" => rig.host.upgrade(),
            _ => browser.upgrade(&rig),
        };
        let headers = upgrade.headers_mut();
        match id {
            "wrong-websocket-host" => drop(headers.insert(header::HOST, "studio.invalid".parse().unwrap())),
            "wrong-websocket-origin" => {
                drop(headers.insert(header::ORIGIN, "https://studio.invalid".parse().unwrap()));
            }
            "helper-on-listener" => {
                headers.remove(header::COOKIE);
                headers.insert("x-aionui-runtime-token", rig.host.helper_token.parse().unwrap());
            }
            "desktop-with-helper" => {
                headers.insert(PRIVATE_HEADER, FIXTURE_TOKEN.parse().unwrap());
                headers.insert("x-aionui-user-id", "system_default_user".parse().unwrap());
            }
            "forged-desktop-launch" => {
                drop(headers.insert(PRIVATE_HEADER, "b".repeat(FIXTURE_TOKEN.len()).parse().unwrap()));
            }
            _ => {}
        }
        let refused = tokio_tungstenite::connect_async(upgrade).await;
        assert!(
            matches!(&refused, Err(WebSocketError::Http(response)) if response.status() == status),
            "{id}: {:?}",
            refused.err()
        );
    }
    assert_eq!(rig.host.connections.client_count(), 0);
    agent.settled().await;
}

#[tokio::test]
async fn an_unprotected_listener_knows_no_subscription() {
    let dir = tempfile::tempdir().unwrap();
    let config = AppConfig {
        local: true,
        data_dir: dir.path().into(),
        work_dir: dir.path().into(),
        ..Default::default()
    };
    let services = AppServices::from_config(init_database_memory().await.unwrap(), &config)
        .await
        .unwrap();
    let router = aionui_app::create_router(&services).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/ws", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let (stream, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    let mut tab = Socket {
        stream,
        conn: ConnectionId(1),
        queue: Arc::default(),
        barriers: 0,
    };
    for name in [
        "conversation.subscribeAcpExtensions",
        "conversation.unsubscribeAcpExtensions",
    ] {
        tab.send(name, json!({"conversationId":"missing","bindingId":"b"}))
            .await;
        assert_eq!(tab.next().await["data"]["code"], "REALTIME_UNSUPPORTED_MESSAGE");
    }
}

/// Runs on one thread, so that the thread's subscriber sees every record.
#[tokio::test]
async fn relayed_content_stays_out_of_the_logs() {
    let secret_in_logs = SecretInLogs::default();
    let capture = secret_in_logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || capture.clone())
        .finish();
    let _capture = tracing::subscriber::set_default(subscriber);
    let mut rig = Rig::start().await;
    let conversation = rig.conversation("logs").await;
    let (mut agent, binding) = rig.open_full(&conversation).await;
    let mut tab = rig.socket().await;
    tab.acknowledged(&conversation.id, &binding).await;
    agent.notify(&binding, ACTIVITY, json!({"text":"relay-secret"})).await;
    assert_eq!(tab.next().await["data"]["payload"]["text"], "relay-secret");
    // Refused frames are no exception.
    agent.notify(&binding, "_aelix/session/relay-secret", json!({})).await;
    agent
        .notify("relay-secret", ACTIVITY, json!({"text":"relay-secret"}))
        .await;
    agent.send_line(r#"{"jsonrpc": "2.0", "relay-secret"#).await;
    assert_eq!(tab.next().await["data"]["code"], "EXT_RESYNC_REQUIRED");
    tab.subscribe("relay-secret", "relay-secret").await;
    tab.send("conversation.subscribeAcpExtensions", json!("relay-secret"))
        .await;
    tab.next().await;
    tab.next().await;
    // A question, its recovery, a refused answer and the answer.
    tab.acknowledged(&conversation.id, &binding).await;
    agent
        .send(&json!({"jsonrpc":"2.0","id":"relay-secret","method":"session/request_permission","params":{
            "sessionId":"s-42","toolCall":{"toolCallId":"call","title":"relay-secret","rawInput":{"text":"relay-secret"},
                "locations":[{"path":"/relay-secret"}],"_meta":{"aelix/child":{"id":"relay-secret"}}},
            "options":[{"optionId":"allow-once","name":"relay-secret","kind":"allow_once"}]}}))
        .await;
    assert_eq!(tab.next().await["data"]["type"], "acp_permission");
    let question = rig.pending(&conversation).await.remove(0);
    for (option, status) in [
        ("relay-secret", StatusCode::BAD_REQUEST),
        ("allow-once", StatusCode::OK),
    ] {
        let url = format!("{}/confirmations/call/confirm", conversation.root);
        let answer = rig.desktop(reqwest::Method::POST, &url);
        let answer = answer.json(&json!({"msg_id":question["id"],"data":option}));
        read(answer.send().await.unwrap(), status).await;
    }
    assert_eq!(agent.next().await["id"], "relay-secret");
    agent.settled().await;
    assert!(!secret_in_logs.0.load(std::sync::atomic::Ordering::Relaxed));
}
