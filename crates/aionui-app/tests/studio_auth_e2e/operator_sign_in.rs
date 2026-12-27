//! Signing in as the operator, and what a new operator password ends.
use super::*;
use futures_util::future::join_all;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

const FIRST_PASSWORD: &str = "Synthetic-operator-password-1";
const PASSWORD_ROUTES: [&str; 2] = ["change-password", "reset-password"];
const WAIT: Duration = Duration::from_secs(10);

type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

impl StudioHost {
    /// A request from the desktop app: it carries the launch credential, not a session.
    async fn desktop_post(&self, path: &str, body: Value) -> reqwest::Response {
        self.client
            .post(format!("{}{path}", self.url))
            .header(PRIVATE_HEADER, FIXTURE_TOKEN)
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    /// Replace the operator password the way Studio's settings do, and return the new one.
    async fn replace_password(&self, route: &str) -> String {
        let chosen = "Synthetic-new-password-2";
        let response = self
            .desktop_post(&format!("/api/webui/{route}"), json!({"new_password": chosen}))
            .await;
        assert_eq!(response.status(), StatusCode::OK, "{route}");
        let reply: Value = response.json().await.unwrap();
        // A reset generates the password itself.
        reply["data"]["new_password"].as_str().unwrap_or(chosen).to_owned()
    }

    async fn new_qr_code(&self) -> String {
        let reply: Value = self
            .desktop_post("/api/webui/generate-qr-token", json!({}))
            .await
            .json()
            .await
            .unwrap();
        reply["data"]["token"].as_str().unwrap().to_owned()
    }

    async fn browser_post(&self, path: &str, body: Value) -> reqwest::Response {
        self.client
            .post(format!("{}{path}", self.url))
            .header(header::ORIGIN, &self.url)
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    async fn api_status(&self, access: &str) -> StatusCode {
        self.client
            .get(format!("{}/api/system/info", self.url))
            .header(header::COOKIE, access)
            .send()
            .await
            .unwrap()
            .status()
    }

    async fn refresh_status(&self, refresh: &str) -> StatusCode {
        self.client
            .post(format!("{}/api/auth/refresh", self.url))
            .header(header::ORIGIN, &self.url)
            .header(header::COOKIE, refresh)
            .send()
            .await
            .unwrap()
            .status()
    }

    /// Open `/ws` with one credential header and wait until the host serves it.
    async fn socket(&self, credential: &'static str, value: &str) -> Socket {
        self.socket_at("/ws", credential, value).await
    }

    async fn socket_at(&self, path: &str, credential: &'static str, value: &str) -> Socket {
        let mut upgrade = self.upgrade_path(path);
        upgrade.headers_mut().insert(credential, value.parse().unwrap());
        let (mut socket, _) = tokio_tungstenite::connect_async(upgrade).await.unwrap();
        assert!(answers(&mut socket).await, "{path} with {credential}");
        socket
    }
}

/// Whether the host still serves the socket.
async fn answers(socket: &mut Socket) -> bool {
    let sent = socket.send(Message::Ping(vec![1].into())).await.is_ok();
    sent && frames_until(socket, |frame| frame.is_pong().then_some(()))
        .await
        .is_some()
}

/// The first frame `pick` accepts, or `None` if the socket ends or stays silent.
async fn frames_until<T>(socket: &mut Socket, mut pick: impl FnMut(Message) -> Option<T>) -> Option<T> {
    let search = async {
        while let Some(Ok(frame)) = socket.next().await {
            if let Some(found) = pick(frame) {
                return Some(found);
            }
        }
        None
    };
    tokio::time::timeout(WAIT, search).await.ok().flatten()
}

/// The code the host closes the socket with, or `None` if it stays open for four
/// seconds. The host checks the session behind an open socket every second.
async fn close_code(socket: &mut Socket) -> Option<CloseCode> {
    let closed = frames_until(socket, |frame| match frame {
        Message::Close(Some(close)) => Some(close.code),
        _ => None,
    });
    tokio::time::timeout(Duration::from_secs(4), closed)
        .await
        .ok()
        .flatten()
}

#[tokio::test]
async fn the_served_qr_page_signs_a_phone_in() {
    let host = StudioHost::start().await;
    let code = host.new_qr_code().await;
    let page = host
        .client
        .get(format!("{}/qr-login?token={code}", host.url))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();

    // The page's script runs `fetch('<route>', …JSON.stringify({ <field>: token }))`.
    let between = |start: &str, end: &str| {
        let (_, rest) = page.split_once(start).unwrap();
        rest.split_once(end).unwrap().0.trim()
    };
    let (route, field) = (between("fetch('", "'"), between("JSON.stringify({", ":"));
    let signed_in = host.browser_post(route, json!({(field): code})).await;
    assert_eq!(signed_in.status(), StatusCode::OK, "{field}");
    let (access, refresh) = issued_cookies(&signed_in);
    assert_eq!(host.api_status(&access).await, StatusCode::OK);
    assert_eq!(host.refresh_status(&refresh).await, StatusCode::OK);
    host.socket("cookie", &access).await;

    assert_eq!(between("<title>", "</title>"), "QR Login - Aelix Studio");
    assert!(!page.contains("AionUI"));
}

#[tokio::test]
async fn changing_the_operator_password_ends_other_sessions() {
    other_sessions_end("change-password").await;
}

#[tokio::test]
async fn resetting_the_operator_password_ends_other_sessions() {
    other_sessions_end("reset-password").await;
}

async fn other_sessions_end(route: &str) {
    let host = StudioHost::start().await;
    let (access, refresh) = host.login_cookies(FIRST_PASSWORD).await;
    let mut browser = host.socket("cookie", &access).await;
    let mut desktop = host.socket(PRIVATE_HEADER, FIXTURE_TOKEN).await;

    let password = host.replace_password(route).await;
    let ended = (
        host.api_status(&access).await,
        host.refresh_status(&refresh).await,
        close_code(&mut browser).await,
    );
    assert_eq!(
        ended,
        (
            StatusCode::UNAUTHORIZED,
            StatusCode::UNAUTHORIZED,
            Some(CloseCode::Policy)
        ),
        "API, refresh and open socket"
    );

    // The desktop app made the change. Its requests and its open socket keep working.
    let created = host
        .desktop_post(
            "/api/conversations",
            json!({"type": "aionrs", "name": "After", "extra": {}}),
        )
        .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let event = frames_until(&mut desktop, |frame| match frame {
        Message::Text(text) => text.contains("conversation.listChanged").then_some(()),
        _ => None,
    })
    .await;
    assert_eq!(event, Some(()), "the open desktop socket still receives events");
    host.socket(PRIVATE_HEADER, FIXTURE_TOKEN).await;

    // Other devices sign in again with the new password.
    let (access, refresh) = host.login_cookies(&password).await;
    assert_eq!(host.api_status(&access).await, StatusCode::OK);
    assert_eq!(host.refresh_status(&refresh).await, StatusCode::OK);
    host.socket("cookie", &access).await;
}

#[tokio::test]
async fn a_new_operator_password_ends_the_speech_socket_of_other_sessions() {
    let host = StudioHost::start().await;
    let (access, _) = host.login_cookies(FIRST_PASSWORD).await;
    // Without a start frame the speech session only waits, so nothing else ends it.
    let mut browser = host.socket_at("/api/stt/stream", "cookie", &access).await;
    let mut desktop = host.socket_at("/api/stt/stream", PRIVATE_HEADER, FIXTURE_TOKEN).await;

    host.replace_password("change-password").await;
    let ended = frames_until(&mut browser, |frame| frame.is_close().then_some(()));
    assert_eq!(tokio::time::timeout(Duration::from_secs(4), ended).await, Ok(Some(())));
    assert!(answers(&mut desktop).await);
}

/// The desktop app's socket and the agents it runs belong to no session.
#[cfg(unix)]
#[tokio::test]
async fn a_running_turn_reaches_the_desktop_across_a_new_operator_password() {
    use super::acp_relay::{create, ensure_and_discover, fixture, start_relay_host, wait_until};

    let dir = tempfile::tempdir().unwrap();
    let host = start_relay_host(dir.path(), fixture(dir.path()).await).await;
    let (access, _) = host.login_cookies(FIRST_PASSWORD).await;
    let mut browser = host.socket("cookie", &access).await;
    let mut desktop = host.socket(PRIVATE_HEADER, FIXTURE_TOKEN).await;
    let id = create(&host, dir.path(), "builtin-aelix").await;
    let conversation = format!("/api/conversations/{id}");
    let binding = ensure_and_discover(&host, &format!("{}{conversation}", host.url)).await;
    let sent = host
        .desktop_post(&format!("{conversation}/messages"), json!({"content": "keep going"}))
        .await;
    assert_eq!(sent.status(), StatusCode::ACCEPTED);
    wait_until(|| dir.path().join("relay-calls.prompt-started").exists()).await;

    host.replace_password("change-password").await;
    assert_eq!(close_code(&mut browser).await, Some(CloseCode::Policy));

    // The agent process that holds the turn finishes it on the same binding.
    let finish = host
        .desktop_post(
            &format!("{conversation}/acp-extensions"),
            json!({"bindingId": binding, "method": "_aelix/session/probe/finish", "payload": {}}),
        )
        .await;
    assert_eq!(finish.status(), StatusCode::OK);
    let mut last_words = false;
    let completed = frames_until(&mut desktop, |frame| {
        let event: Value = serde_json::from_str(frame.to_text().ok()?).ok()?;
        last_words |= event["name"] == "message.stream" && event["data"]["data"]["content"] == "after input";
        (event["name"] == "turn.completed").then_some(())
    })
    .await;
    assert_eq!((last_words, completed), (true, Some(())));
}

#[tokio::test]
async fn sessions_ended_by_a_new_operator_password_stay_ended_after_a_restart() {
    let after_restart = |route| async move {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("aionui-backend.db");
        let mut first = StudioHost::start_with_db(dir.path(), init_database(&db_path).await.unwrap(), true).await;
        let (access, refresh) = first.login_cookies(FIRST_PASSWORD).await;
        let password = first.replace_password(route).await;
        first.task.abort();
        let _ = (&mut first.task).await;
        drop(first);

        let second = StudioHost::start_with_db(dir.path(), init_database(&db_path).await.unwrap(), false).await;
        second.login_cookies(&password).await;
        (second.api_status(&access).await, second.refresh_status(&refresh).await)
    };
    let refused = (StatusCode::UNAUTHORIZED, StatusCode::UNAUTHORIZED);
    assert_eq!(join_all(PASSWORD_ROUTES.map(after_restart)).await, [refused; 2]);
}

#[tokio::test]
async fn a_new_operator_password_withdraws_unused_qr_codes() {
    let shown_before_and_after = |route| async move {
        let host = StudioHost::start().await;
        let sign_in = async |code: String| {
            host.browser_post("/api/auth/qr-login", json!({"qr_token": code}))
                .await
                .status()
        };
        let shown_before = host.new_qr_code().await;
        host.replace_password(route).await;
        (sign_in(shown_before).await, sign_in(host.new_qr_code().await).await)
    };
    let only_the_new_code = (StatusCode::UNAUTHORIZED, StatusCode::OK);
    assert_eq!(
        join_all(PASSWORD_ROUTES.map(shown_before_and_after)).await,
        [only_the_new_code; 2]
    );
}

#[tokio::test]
async fn the_setup_status_is_about_the_operator_account() {
    let dir = tempfile::tempdir().unwrap();
    let host = StudioHost::start_with_db(dir.path(), init_database_memory().await.unwrap(), false).await;
    let needs_setup = async || {
        let status = host.client.get(format!("{}/api/auth/status", host.url));
        let reply = status.header(PRIVATE_HEADER, FIXTURE_TOKEN).send().await.unwrap();
        reply.json::<Value>().await.unwrap()["needs_setup"].as_bool().unwrap()
    };
    assert!(needs_setup().await);

    // `user create` and older databases can add an account that does not sign in to Studio.
    let password = aionui_auth::hash_password("Synthetic-other-password-3").unwrap();
    host.users.create_user("other", &password).await.unwrap();
    assert!(needs_setup().await);

    host.replace_password("reset-password").await;
    assert!(!needs_setup().await);
}

#[tokio::test]
async fn a_refused_operator_password_change_keeps_every_session() {
    let host = StudioHost::start().await;
    let (access, refresh) = host.login_cookies(FIRST_PASSWORD).await;

    let weak = host
        .desktop_post("/api/webui/change-password", json!({"new_password": "short"}))
        .await;
    assert_eq!(weak.status(), StatusCode::BAD_REQUEST);
    let reply: Value = weak.json().await.unwrap();
    assert_eq!(reply["code"], "BAD_REQUEST");
    assert_eq!(reply["error"], "Password must be at least 8 characters");

    // Only the desktop app can replace the password, so no session ever makes the change.
    for route in PASSWORD_ROUTES {
        let browser = host
            .client
            .post(format!("{}/api/webui/{route}", host.url))
            .header(header::ORIGIN, &host.url)
            .header(header::COOKIE, &access)
            .json(&json!({"new_password": "Synthetic-new-password-2"}))
            .send()
            .await
            .unwrap();
        assert_eq!(browser.status(), StatusCode::FORBIDDEN, "{route}");
        let reply: Value = browser.json().await.unwrap();
        assert_eq!(reply["code"], "SOURCE_FORBIDDEN", "{route}");
    }

    assert_eq!(host.api_status(&access).await, StatusCode::OK);
    assert_eq!(host.refresh_status(&refresh).await, StatusCode::OK);
    host.login_cookies(FIRST_PASSWORD).await;
}
