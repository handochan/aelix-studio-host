//! Idle Stop on a live protected binding: unconfirmed outcomes and held prompts.
use super::*;

const SELECT: &str = "_aelix/session/selections/set";
const PROFILE: &str = "_aelix/session/profiles/use";
const TOOLS: &str = "_aelix/session/tools/set-active";
const BARRIER: &str = "_aelix/session/probe/barrier";
const UNCONFIRMED: &str = "Previous protected session cancellation is unconfirmed";

/// Lines the fixture peer recorded under `name`.
fn count(dir: &Path, name: &str) -> usize {
    std::fs::read_to_string(dir.join(name)).map_or(0, |text| text.lines().count())
}

fn post(host: &StudioHost, url: String, body: Value) -> reqwest::RequestBuilder {
    host.client.post(url).header(PRIVATE_HEADER, FIXTURE_TOKEN).json(&body)
}

fn h1(host: &StudioHost, root: &str, binding: &Value, method: &str, payload: Value) -> reqwest::RequestBuilder {
    post(
        host,
        format!("{root}/acp-extensions"),
        json!({"bindingId":binding, "method":method, "payload":payload}),
    )
}

async fn discover(host: &StudioHost, root: &str) -> Value {
    let discovery = host
        .client
        .get(format!("{root}/acp-extensions"))
        .header(PRIVATE_HEADER, FIXTURE_TOKEN)
        .send()
        .await
        .unwrap();
    read(discovery, StatusCode::OK).await["data"]["bindingId"].clone()
}

async fn runtime(host: &StudioHost, root: &str) -> Value {
    let detail = host
        .client
        .get(root)
        .header(PRIVATE_HEADER, FIXTURE_TOKEN)
        .send()
        .await
        .unwrap();
    read(detail, StatusCode::OK).await["data"]["runtime"].clone()
}

/// Restart the runtime. The saved session asks for its load card again.
async fn restart(host: &StudioHost, root: &str) {
    let req = post(host, format!("{root}/runtime/restart"), json!({}));
    let restarting = tokio::spawn(async move { req.send().await.unwrap() });
    let card = pending(host, root, "profile-reselection").await;
    let confirm = post(
        host,
        format!("{root}/confirmations/{card}/confirm"),
        json!({"msg_id":card, "data":"allow-once"}),
    );
    read(confirm.send().await.unwrap(), StatusCode::OK).await;
    read(restarting.await.unwrap(), StatusCode::OK).await;
}

/// Send a message and return its turn ID.
async fn prompt(host: &StudioHost, root: &str, text: &str) -> String {
    let sent = post(host, format!("{root}/messages"), json!({"content":text}))
        .send()
        .await
        .unwrap();
    read(sent, StatusCode::ACCEPTED).await["data"]["turn_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// Wait until the turn has released the conversation.
async fn settled(host: &StudioHost, root: &str, turn: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let runtime = runtime(host, root).await;
            if runtime["turn_id"] != turn && runtime["is_processing"] == false {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the turn settled");
}

/// The runtime summary in the `turn.completed` event of `turn`.
async fn completed_runtime<S>(events: &mut S, turn: &str) -> Value
where
    S: futures_util::Stream<Item = Result<tokio_tungstenite::tungstenite::Message, WebSocketError>> + Unpin,
{
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let frame = events.next().await.unwrap().unwrap();
            let Ok(text) = frame.to_text() else { continue };
            let event: Value = serde_json::from_str(text).unwrap_or_default();
            if event["name"] == "turn.completed" && event["data"]["turn_id"] == turn {
                return event["data"]["runtime"].clone();
            }
        }
    })
    .await
    .expect("the turn completed")
}

/// The structured errors of the conversation's persisted error tips.
async fn error_tips(host: &StudioHost, root: &str) -> Vec<Value> {
    let history = host
        .client
        .get(format!("{root}/messages"))
        .header(PRIVATE_HEADER, FIXTURE_TOKEN)
        .send()
        .await
        .unwrap();
    read(history, StatusCode::OK).await["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["type"] == "tips")
        .map(|row| match &row["content"] {
            Value::String(text) => serde_json::from_str::<Value>(text).unwrap(),
            content => content.clone(),
        })
        .filter_map(|content| content.get("error").cloned())
        .collect()
}

/// A live binding with one stopped manual write. Returns its HTTP result.
async fn stopped_write(host: &StudioHost, root: &str, binding: &Value) -> tokio::task::JoinHandle<Value> {
    let req = h1(host, root, binding, SELECT, json!({}));
    let call =
        tokio::spawn(async move { read(req.send().await.unwrap(), StatusCode::OK).await["data"]["result"].clone() });
    pending(host, root, "project-file-create").await;
    call
}

#[tokio::test]
async fn unconfirmed_idle_stop_refuses_writes_and_prompts_until_restart() {
    for reply in [
        json!({"error":{"code":-32603,"message":"Native cancel failed"}}),
        json!({"result":{"cancelled":true}}),
    ] {
        let (dir, host, id) = saved_conversation().await;
        let root = format!("{}/api/conversations/{id}", host.url);
        independent_load(&host, &root).await;
        let binding = discover(&host, &root).await;
        let stopped = stopped_write(&host, &root, &binding).await;
        std::fs::write(dir.path().join("cancel-reply"), reply.to_string()).unwrap();
        let stop = post(&host, format!("{root}/cancel"), json!({"turn_id":""}));
        let refused = read(stop.send().await.unwrap(), StatusCode::CONFLICT).await;
        assert_eq!(refused["code"], "CONFLICT", "{reply}");
        assert_eq!(refused["error"], UNCONFIRMED, "{reply}");
        assert_eq!(stopped.await.unwrap(), json!({"withdrawn":true}));

        // Fail closed: no write reaches the peer, and Send is not advertised.
        let frames = count(dir.path(), "h1-frames");
        for method in [TOOLS, SELECT, PROFILE] {
            let write = h1(&host, &root, &binding, method, json!({}));
            code(write.send().await.unwrap(), StatusCode::CONFLICT, "EXT_UNAVAILABLE").await;
        }
        assert_eq!(
            count(dir.path(), "h1-frames"),
            frames,
            "a refused write reached the peer"
        );
        let blocked = runtime(&host, &root).await;
        assert_eq!(blocked["can_send_message"], false, "{reply}");
        assert_eq!(blocked["state"], "idle", "{reply}");
        assert_eq!(blocked["send_blocked_reason"], "stop_unconfirmed", "{reply}");

        // Restart replaces the binding. A fresh write and prompt are admitted.
        restart(&host, &root).await;
        let restarted = runtime(&host, &root).await;
        assert_eq!(restarted["can_send_message"], true);
        assert!(restarted.get("send_blocked_reason").is_none(), "{restarted}");
        let binding = discover(&host, &root).await;
        let write = h1(&host, &root, &binding, TOOLS, json!({}));
        assert_eq!(
            read(write.send().await.unwrap(), StatusCode::OK).await["data"]["result"],
            json!({"accepted":true})
        );
        let turn = prompt(&host, &root, "after restart").await;
        settled(&host, &root, &turn).await;
        assert_eq!(count(dir.path(), "prompts"), 1, "{reply}");
    }
}

#[tokio::test]
async fn unconfirmed_idle_stop_refuses_a_prompt_as_a_host_refusal() {
    let (dir, host, id) = saved_conversation().await;
    let root = format!("{}/api/conversations/{id}", host.url);
    independent_load(&host, &root).await;
    let binding = discover(&host, &root).await;
    let stopped = stopped_write(&host, &root, &binding).await;
    let reply = json!({"error":{"code":-32603,"message":"Native cancel failed"}});
    std::fs::write(dir.path().join("cancel-reply"), reply.to_string()).unwrap();
    let stop = post(&host, format!("{root}/cancel"), json!({"turn_id":""}));
    read(stop.send().await.unwrap(), StatusCode::CONFLICT).await;
    stopped.await.unwrap();

    let turn = prompt(&host, &root, "refused prompt").await;
    settled(&host, &root, &turn).await;
    assert_eq!(count(dir.path(), "prompts"), 0, "the refused prompt reached the peer");
    // Like any terminal turn error, the refusal evicts the unconfirmed runtime.
    assert_eq!(runtime(&host, &root).await["has_task"], false);
    let errors = error_tips(&host, &root).await;
    let [error] = errors.as_slice() else {
        panic!("expected one error tip: {errors:?}");
    };
    assert_eq!(error["code"], "AIONUI_STATE_INCONSISTENT", "{error}");
    assert_eq!(error["ownership"], "aionui");
    assert_eq!(error["resolution"]["kind"], "reconnect_agent");
    assert_eq!(error["retryable"], false, "a host refusal is reported, not replayed");
}

#[tokio::test]
async fn idle_stop_holds_a_prompt_until_it_settles() {
    // (the held prompt's turn is stopped, how the peer ends the held cancel)
    for (stop_turn, ending) in [(false, "cancel"), (true, "cancel"), (true, "cancel-error")] {
        let (dir, host, id) = saved_conversation().await;
        std::fs::write(dir.path().join("hold-stop-settlement"), []).unwrap();
        let root = format!("{}/api/conversations/{id}", host.url);
        independent_load(&host, &root).await;
        let binding = discover(&host, &root).await;
        let stopped = stopped_write(&host, &root, &binding).await;
        let stop = post(&host, format!("{root}/cancel"), json!({"turn_id":""}));
        let answer = if ending == "cancel" {
            StatusCode::OK
        } else {
            StatusCode::CONFLICT
        };
        let stop = tokio::spawn(async move { read(stop.send().await.unwrap(), answer).await });
        wait_marker(&dir.path().join("cancel-entered")).await;
        let mut upgrade = host.upgrade();
        upgrade
            .headers_mut()
            .insert(PRIVATE_HEADER, FIXTURE_TOKEN.parse().unwrap());
        let (mut events, _) = tokio_tungstenite::connect_async(upgrade).await.unwrap();

        let turn = prompt(&host, &root, "held prompt").await;
        // Unheld, the prompt would reach the peer well within this interval.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(count(dir.path(), "prompts"), 0, "a prompt crossed a pending Stop");
        if stop_turn {
            let cancel = post(&host, format!("{root}/cancel"), json!({"turn_id":turn}));
            read(cancel.send().await.unwrap(), StatusCode::OK).await;
        }
        for release in ["write", ending] {
            let barrier = h1(&host, &root, &binding, BARRIER, json!({"release":release}));
            read(barrier.send().await.unwrap(), StatusCode::OK).await;
        }
        stop.await.unwrap();
        assert_eq!(stopped.await.unwrap(), json!({"withdrawn":true}));
        settled(&host, &root, &turn).await;
        assert_eq!(
            count(dir.path(), "prompts"),
            usize::from(!stop_turn),
            "stopped turn: {stop_turn}, {ending}"
        );
        if stop_turn {
            assert_eq!(count(dir.path(), "notified-cancels"), 1, "{ending}");
            // The stopped turn ends quietly, even when the idle Stop fails.
            let errors = error_tips(&host, &root).await;
            assert!(errors.is_empty(), "{ending}: {errors:?}");
        }
        // The event that ends the turn says why Send stays blocked.
        let completed = completed_runtime(&mut events, &turn).await;
        let reason = completed.get("send_blocked_reason");
        assert_eq!(completed["state"], "idle", "{completed}");
        if ending == "cancel" {
            assert_eq!(completed["can_send_message"], true, "{completed}");
            assert_eq!(reason, None);
        } else {
            assert_eq!(completed["can_send_message"], false, "{completed}");
            assert_eq!(reason, Some(&json!("stop_unconfirmed")));
        }
    }
}
