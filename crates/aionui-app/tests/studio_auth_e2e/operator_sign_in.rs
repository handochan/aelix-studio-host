//! Signing in as the operator.
use super::*;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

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
        let mut upgrade = self.upgrade();
        upgrade.headers_mut().insert(credential, value.parse().unwrap());
        let (mut socket, _) = tokio_tungstenite::connect_async(upgrade).await.unwrap();
        socket.send(Message::Ping(vec![1].into())).await.unwrap();
        let served = frames_until(&mut socket, |frame| matches!(frame, Message::Pong(_)).then_some(())).await;
        assert_eq!(served, Some(()), "{credential}");
        socket
    }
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
