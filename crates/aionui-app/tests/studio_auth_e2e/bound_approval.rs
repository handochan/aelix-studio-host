use super::*;

async fn pending(host: &StudioHost, root: &str, purpose: &str) -> String {
    pending_as(host, root, purpose, FIXTURE_TOKEN).await
}

async fn pending_as(host: &StudioHost, root: &str, purpose: &str, credential: &str) -> String {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let list = read(
                host.client
                    .get(format!("{root}/confirmations"))
                    .header(PRIVATE_HEADER, credential)
                    .send()
                    .await
                    .unwrap(),
                StatusCode::OK,
            )
            .await;
            if let Some(c) = list["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["description"] == purpose)
            {
                return c["call_id"].as_str().unwrap().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("D16 permission must be visible before the waiting RPC completes")
}

#[tokio::test]
async fn protected_manual_approval_during_load_and_live_selection() {
    let dir = tempfile::tempdir().unwrap();
    let db = fixture(dir.path()).await;
    let pool = db.pool().clone();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bound_approval.py"),
        dir.path().join("launch.py"),
    )
    .unwrap();
    let host = start_relay_host(dir.path(), db.clone()).await;
    let id = create(&host, dir.path(), "builtin-aelix").await;
    let other = create(&host, dir.path(), "builtin-aelix").await;
    sqlx::query("INSERT INTO acp_session(conversation_id, agent_source, agent_id, session_id, session_status, session_config, last_active_at)
                 VALUES(?, 'builtin', 'builtin-aelix', 'saved', 'idle', '{}', 1)
                 ON CONFLICT(conversation_id) DO UPDATE SET session_id = 'saved'")
        .bind(&id).execute(&pool).await.unwrap();
    let root = format!("{}/api/conversations/{id}", host.url);
    let mut upgrade = host.upgrade();
    upgrade
        .headers_mut()
        .insert(PRIVATE_HEADER, FIXTURE_TOKEN.parse().unwrap());
    let (mut websocket, _) = tokio_tungstenite::connect_async(upgrade).await.unwrap();
    let opening = host
        .client
        .post(format!("{root}/runtime/ensure"))
        .header(PRIVATE_HEADER, FIXTURE_TOKEN);
    let open = tokio::spawn(async move { opening.send().await.unwrap() });
    let load = pending(&host, &root, "profile-reselection").await;
    // Wait for the async catalog writer and verify a sibling capability was
    // actually persisted, so an empty row cannot satisfy the privacy assertion.
    let caps: Value = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let raw: Option<String> =
                sqlx::query_scalar("SELECT agent_capabilities FROM agent_metadata WHERE agent_id='builtin-aelix'")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            if let Some(caps) = raw.and_then(|s| serde_json::from_str::<Value>(&s).ok())
                && caps["_meta"]["aelix/sessionRelay"]["version"] == 1
            {
                break caps;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(caps["_meta"].get("aelix/manualApproval").is_none(), "{caps}");
    let catalog = read(
        host.client
            .patch(format!("{}/api/agents/builtin-aelix/enabled", host.url))
            .header(PRIVATE_HEADER, FIXTURE_TOKEN)
            .json(&json!({"enabled":true}))
            .send()
            .await
            .unwrap(),
        StatusCode::OK,
    )
    .await;
    assert!(catalog["data"].to_string().contains("aelix/sessionRelay"), "{catalog}");
    assert!(
        !catalog["data"].to_string().contains("aelix/manualApproval"),
        "{catalog}"
    );
    assert!(!open.is_finished());
    let live: Value = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame = websocket.next().await.unwrap().unwrap();
            if let Ok(text) = frame.to_text()
                && text.contains(&load)
            {
                break serde_json::from_str(text).unwrap();
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(live["name"], "message.stream");
    assert_eq!(live["data"]["type"], "permission");
    assert_eq!(live["data"]["conversation_id"], id);
    assert_eq!(live["data"]["data"]["call_id"], load);
    assert_eq!(live["data"]["data"]["description"], "profile-reselection");
    let answer = |root: &str, id: &str, value: &str, always: bool| {
        host.client
            .post(format!("{root}/confirmations/{id}/confirm"))
            .json(&json!({"msg_id":id,"data":{"value":value},"always_allow":always}))
    };
    let desktop =
        |id: &str, value: &str, always: bool| answer(&root, id, value, always).header(PRIVATE_HEADER, FIXTURE_TOKEN);
    code(
        answer(&root, &load, "allow-once", false)
            .header(header::ORIGIN, &host.url)
            .send()
            .await
            .unwrap(),
        StatusCode::UNAUTHORIZED,
        "AUTH_REQUIRED",
    )
    .await;
    let cookie = host.login().await;
    code(
        answer(&root, &load, "allow-once", false)
            .header(header::ORIGIN, &host.url)
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .unwrap(),
        StatusCode::FORBIDDEN,
        "CSRF_INVALID",
    )
    .await;
    code(
        desktop(&load, "allow-once", true).send().await.unwrap(),
        StatusCode::FORBIDDEN,
        "EXT_METHOD_DENIED",
    )
    .await;
    code(
        desktop(&load, "allow-always", false).send().await.unwrap(),
        StatusCode::FORBIDDEN,
        "EXT_METHOD_DENIED",
    )
    .await;
    let wrong = answer(
        &format!("{}/api/conversations/{other}", host.url),
        &load,
        "allow-once",
        false,
    )
    .header(PRIVATE_HEADER, FIXTURE_TOKEN)
    .send()
    .await
    .unwrap();
    code(wrong, StatusCode::CONFLICT, "EXT_STALE_BINDING").await;
    code(
        desktop(&load, "allow-once", false)
            .header("x-aionui-runtime-token", &host.helper_token)
            .send()
            .await
            .unwrap(),
        StatusCode::FORBIDDEN,
        "SOURCE_FORBIDDEN",
    )
    .await;
    sqlx::query("INSERT INTO users(id,user_type,created_at,updated_at) VALUES('foreign','aionpro',1,1)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE conversations SET user_id='foreign' WHERE id=?")
        .bind(&other)
        .execute(&pool)
        .await
        .unwrap();
    code(
        answer(
            &format!("{}/api/conversations/{other}", host.url),
            &load,
            "allow-once",
            false,
        )
        .header(PRIVATE_HEADER, FIXTURE_TOKEN)
        .send()
        .await
        .unwrap(),
        StatusCode::NOT_FOUND,
        "CONVERSATION_NOT_FOUND",
    )
    .await;
    assert!(!dir.path().join("peer-replies").exists());
    read(
        desktop(&load, "allow-once", false).send().await.unwrap(),
        StatusCode::OK,
    )
    .await;
    read(open.await.unwrap(), StatusCode::OK).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame = websocket.next().await.unwrap().unwrap();
            if let Ok(text) = frame.to_text()
                && text.contains("confirmation.remove")
            {
                let msg: Value = serde_json::from_str(text).unwrap();
                assert_eq!(msg["data"]["id"], load);
                assert_eq!(msg["data"]["conversation_id"], id);
                break;
            }
        }
    })
    .await
    .unwrap();
    let discovery = host
        .client
        .get(format!("{root}/acp-extensions"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    let csrf_cookie = discovery
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok()?.split(';').next())
        .find(|s| s.starts_with("aionui-csrf-token="))
        .unwrap()
        .to_owned();
    let binding = read(discovery, StatusCode::OK).await["data"]["bindingId"].clone();
    let call = |method: &str, payload: Value| {
        host.client
            .post(format!("{root}/acp-extensions"))
            .header(PRIVATE_HEADER, FIXTURE_TOKEN)
            .json(&json!({"bindingId":binding,"method":method,"payload":payload}))
    };
    let start = || {
        let request = call("_aelix/session/selections/set", json!({}));
        tokio::spawn(async move { request.send().await.unwrap() })
    };
    let replies = || std::fs::read_to_string(dir.path().join("peer-replies")).unwrap();
    for stop in [true, false] {
        let task = start();
        let current = pending(&host, &root, "project-file-create").await;
        assert_ne!(current, load);
        if stop {
            read(
                host.client
                    .post(format!("{root}/cancel"))
                    .header(PRIVATE_HEADER, FIXTURE_TOKEN)
                    .json(&json!({"turn_id":""}))
                    .send()
                    .await
                    .unwrap(),
                StatusCode::OK,
            )
            .await;
            code(
                desktop(&current, "allow-once", false).send().await.unwrap(),
                StatusCode::CONFLICT,
                "EXT_STALE_BINDING",
            )
            .await;
        }
        read(
            call("_aelix/session/probe/barrier", json!({"withdraw":true}))
                .send()
                .await
                .unwrap(),
            StatusCode::OK,
        )
        .await;
        read(task.await.unwrap(), StatusCode::OK).await;
        code(
            desktop(&current, "allow-once", false).send().await.unwrap(),
            StatusCode::CONFLICT,
            "EXT_STALE_BINDING",
        )
        .await;
        assert_eq!(replies().lines().count(), 1);
    }
    let last = start();
    let current = pending(&host, &root, "project-file-create").await;
    read(
        desktop(&current, "reject-once", false).send().await.unwrap(),
        StatusCode::OK,
    )
    .await;
    read(last.await.unwrap(), StatusCode::OK).await;
    let save = start();
    let first_file = pending(&host, &root, "project-file-create").await;
    let browser = answer(&root, &first_file, "allow-once", false)
        .header(header::COOKIE, format!("{cookie}; {csrf_cookie}"))
        .header(header::ORIGIN, &host.url)
        .header("x-csrf-token", csrf_cookie.split_once('=').unwrap().1);
    read(browser.send().await.unwrap(), StatusCode::OK).await;
    read(save.await.unwrap(), StatusCode::OK).await;
    // The restart fence closes the previous task, then permits only the new
    // slot's opening load while other relay traffic still observes restart.
    let restart = host
        .client
        .post(format!("{root}/runtime/restart"))
        .header(PRIVATE_HEADER, FIXTURE_TOKEN);
    let restart = tokio::spawn(async move { restart.send().await.unwrap() });
    let reopened = pending(&host, &root, "profile-reselection").await;
    code(
        desktop(&load, "allow-once", false).send().await.unwrap(),
        StatusCode::CONFLICT,
        "EXT_STALE_BINDING",
    )
    .await;
    read(
        desktop(&reopened, "allow-once", false).send().await.unwrap(),
        StatusCode::OK,
    )
    .await;
    read(restart.await.unwrap(), StatusCode::OK).await;
    let wire: Vec<Value> = replies().lines().map(|s| serde_json::from_str(s).unwrap()).collect();
    assert_eq!(wire.len(), 4);
    assert_eq!(wire[2]["result"]["outcome"]["optionId"], "allow-once");
    assert_eq!(wire[0]["result"]["outcome"]["optionId"], "allow-once");
    assert_eq!(wire[1]["result"]["outcome"]["optionId"], "reject-once");
    // Restart the entire host on the saved database with a rotated Studio
    // credential. The legacy peer deliberately reuses the first host's UI ID.
    drop(websocket);
    host.tasks.clear().await;
    drop(host);
    std::fs::write(dir.path().join("legacy-id"), &load).unwrap();
    let credential = "b".repeat(64);
    let replacement = start_relay_host_with_credential(dir.path(), db, &credential).await;
    let root = format!("{}/api/conversations/{id}", replacement.url);
    read(
        replacement
            .client
            .post(format!("{root}/runtime/ensure"))
            .header(PRIVATE_HEADER, &credential)
            .send()
            .await
            .unwrap(),
        StatusCode::OK,
    )
    .await;
    let reply = |id: &str, option: &str| {
        replacement
            .client
            .post(format!("{root}/confirmations/{id}/confirm"))
            .header(PRIVATE_HEADER, &credential)
            .json(&json!({"msg_id":id,"data":{"value":option}}))
    };
    let ordinary = "ordinary-legacy-tool";
    assert_eq!(pending_as(&replacement, &root, ordinary, &credential).await, ordinary);
    read(reply(ordinary, "normal").send().await.unwrap(), StatusCode::OK).await;
    let received = dir.path().join("legacy-replies");
    wait_until(|| std::fs::read_to_string(&received).is_ok_and(|s| s.lines().count() == 2)).await;
    code(
        reply(&load, "allow-once").send().await.unwrap(),
        StatusCode::CONFLICT,
        "EXT_STALE_BINDING",
    )
    .await;
    let frames: Vec<Value> = std::fs::read_to_string(received)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["id"], ordinary);
    assert_eq!(frames[0]["result"]["outcome"]["optionId"], "normal");
    assert_eq!(frames[1]["id"], load);
    assert_eq!(frames[1]["result"]["outcome"]["outcome"], "cancelled");
}

#[path = "opening_stop.rs"]
mod opening_stop;
