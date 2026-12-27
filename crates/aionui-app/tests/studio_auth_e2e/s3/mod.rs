//! The frozen S3 contract against the protected router, real sockets and real
//! stdio. The test plays Studio on one side and the agent on the other.
use super::*;
use std::collections::HashMap;
use std::sync::Arc;

use aionui_realtime::{ConnectionId, SCOPED_QUEUE_FRAMES, ScopedFeed, ScopedQueue};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpStream, UnixListener};
use tokio::task::JoinHandle;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};

mod approvals;
mod delivery;
mod lifetime;
mod output;
mod replay;
mod trace;

const RELAY: &str = "aelix/sessionRelay";
const WAIT: Duration = Duration::from_secs(20);

/// A protected host whose built-in agent is this test.
struct Rig {
    dir: tempfile::TempDir,
    host: StudioHost,
    pool: sqlx::SqlitePool,
    agents: UnixListener,
    sockets: u64,
}

struct Conversation {
    id: String,
    root: String,
}

impl Rig {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = fixture(dir.path()).await;
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/acp_pipe.py"),
            dir.path().join("launch.py"),
        )
        .unwrap();
        let agents = UnixListener::bind(dir.path().join("agent.sock")).unwrap();
        let pool = db.pool().clone();
        let host = start_relay_host(dir.path(), db).await;
        Self {
            dir,
            host,
            pool,
            agents,
            sockets: 0,
        }
    }

    async fn conversation(&self, workspace: &str) -> Conversation {
        let workspace = self.dir.path().join(workspace);
        std::fs::create_dir(&workspace).unwrap();
        let id = create(&self.host, &workspace, "builtin-aelix").await;
        let root = format!("{}/api/conversations/{id}", self.host.url);
        Conversation { id, root }
    }

    /// Send a user message and return its host turn with the agent's prompt.
    async fn prompt(&self, conversation: &Conversation, agent: &mut Agent) -> (String, Value) {
        self.prompt_with(conversation, agent, "Fixture prompt").await
    }

    async fn prompt_with(&self, conversation: &Conversation, agent: &mut Agent, text: &str) -> (String, Value) {
        let turn = self.write(conversation, text).await;
        (turn, agent.call("session/prompt").await)
    }

    /// Send a user message and return its host turn.
    async fn write(&self, conversation: &Conversation, text: &str) -> String {
        self.write_body(conversation, json!({"content":text})).await
    }

    async fn write_body(&self, conversation: &Conversation, body: Value) -> String {
        let url = format!("{}/messages", conversation.root);
        let request = self.desktop(reqwest::Method::POST, &url).json(&body);
        let response = request.send().await.unwrap();
        let status = response.status();
        let body: Value = response.json().await.unwrap();
        assert!(status.is_success(), "{status}: {body}");
        body["data"]["turn_id"].as_str().unwrap().to_owned()
    }

    /// Returns once no user turn holds the conversation.
    async fn idle(&self, conversation: &Conversation) {
        let state = self.host.conversations.runtime_state();
        wait_until(|| state.active_turn_id_for(&conversation.id).is_none()).await;
    }

    async fn stop(&self, conversation: &Conversation, turn: &str) {
        let url = format!("{}/cancel", conversation.root);
        let request = self.desktop(reqwest::Method::POST, &url);
        let response = request.json(&json!({"turn_id":turn})).send().await.unwrap();
        read(response, StatusCode::OK).await;
    }

    /// The stored messages, oldest first.
    async fn messages(&self, conversation: &Conversation) -> Vec<Value> {
        let url = format!("{}/messages", conversation.root);
        let response = self.desktop(reqwest::Method::GET, &url).send().await.unwrap();
        let mut body = read(response, StatusCode::OK).await;
        serde_json::from_value(body["data"]["items"].take()).unwrap()
    }

    /// The agent process the Host starts next.
    async fn agent(&self) -> Agent {
        let (stream, _) = tokio::time::timeout(WAIT, self.agents.accept())
            .await
            .expect("the Host started no agent")
            .unwrap();
        let (read, write) = stream.into_split();
        let mut agent = Agent {
            lines: BufReader::new(read).lines(),
            write,
        };
        agent.line().await.expect("the pipe names its workspace");
        agent
    }

    fn desktop(&self, method: reqwest::Method, url: &str) -> reqwest::RequestBuilder {
        self.host
            .client
            .request(method, url)
            .header(PRIVATE_HEADER, FIXTURE_TOKEN)
    }

    fn ensure(&self, conversation: &Conversation) -> JoinHandle<reqwest::Response> {
        let request = self.desktop(reqwest::Method::POST, &format!("{}/runtime/ensure", conversation.root));
        tokio::spawn(async move { request.send().await.unwrap() })
    }

    /// Open a conversation whose binding relays everything of the contract.
    async fn open_full(&self, conversation: &Conversation) -> (Agent, String) {
        let (requests, notifications) = replay::full_lists();
        self.open(conversation, "s-42", &requests, &notifications).await
    }

    /// Open a conversation whose binding relays `requests` and `notifications`.
    /// One that has been open before loads its saved session.
    async fn open(
        &self,
        conversation: &Conversation,
        session: &str,
        requests: &Value,
        notifications: &Value,
    ) -> (Agent, String) {
        let ensure = self.ensure(conversation);
        let mut agent = self.agent().await;
        agent.initialize(requests, notifications).await;
        let open = agent.next().await;
        let nonce = open["params"]["_meta"][RELAY]["bindingId"].as_str().unwrap().to_owned();
        let mut echo = json!({"_meta":{RELAY:{
            "bindingId":nonce, "requests":requests, "notifications":notifications}}});
        match open["method"].as_str() {
            Some("session/new") => echo["sessionId"] = json!(session),
            Some("session/load") => assert_eq!(open["params"]["sessionId"], session),
            _ => panic!("unexpected {open}"),
        }
        agent.reply(&open, echo).await;
        read(ensure.await.unwrap(), StatusCode::OK).await;
        (agent, nonce)
    }

    /// The database assigns the conversation to somebody else. Its agent, if
    /// any, keeps running.
    async fn give_away(&self, conversation: &Conversation) {
        sqlx::query(
            "INSERT OR IGNORE INTO users (id, user_type, created_at, updated_at) VALUES ('other-owner', 'aionpro', 1, 1)",
        )
        .execute(&self.pool)
        .await
        .unwrap();
        sqlx::query("UPDATE conversations SET user_id = 'other-owner' WHERE id = ?")
            .bind(&conversation.id)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    /// What the fork API stores for a conversation that has not opened yet.
    async fn fork(&self, conversation: &Conversation, session: &str, head: &str) {
        let fork = json!({"parent_conversation_id":"parent","parent_message_id":"message",
            "parent_session_id":session,"expected_native_head":head});
        sqlx::query("UPDATE conversations SET extra = json_set(extra, '$.fork', json(?)) WHERE id = ?")
            .bind(fork.to_string())
            .bind(&conversation.id)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    /// The conversation opened this session in an earlier run of the Host.
    async fn save_session(&self, conversation: &Conversation, session: &str) {
        sqlx::query(
            "INSERT INTO acp_session (conversation_id, agent_source, agent_id, session_id, session_status,
                 session_config, last_active_at)
             VALUES (?, 'builtin', 'builtin-aelix', ?, 'idle', '{}', 1)
             ON CONFLICT (conversation_id) DO UPDATE SET session_id = excluded.session_id",
        )
        .bind(&conversation.id)
        .bind(session)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    /// The pending confirmations as the desktop app reads them.
    async fn pending(&self, conversation: &Conversation) -> Vec<Value> {
        let url = format!("{}/confirmations", conversation.root);
        let response = self.desktop(reqwest::Method::GET, &url).send().await.unwrap();
        let mut body = read(response, StatusCode::OK).await;
        serde_json::from_value(body["data"].take()).unwrap()
    }

    async fn discover(&self, conversation: &Conversation) -> Value {
        let url = format!("{}/acp-extensions", conversation.root);
        let response = self.desktop(reqwest::Method::GET, &url).send().await.unwrap();
        read(response, StatusCode::OK).await
    }

    async fn socket(&mut self) -> Socket {
        let mut upgrade = self.host.upgrade();
        upgrade
            .headers_mut()
            .insert(PRIVATE_HEADER, FIXTURE_TOKEN.parse().unwrap());
        self.connect(upgrade).await
    }

    async fn connect(&mut self, upgrade: axum::http::Request<()>) -> Socket {
        let (stream, _) = tokio_tungstenite::connect_async(upgrade).await.unwrap();
        self.sockets += 1;
        let conn = ConnectionId(self.sockets);
        let connections = self.host.connections.clone();
        wait_until(|| connections.scoped_queue(conn).is_some()).await;
        Socket {
            stream,
            conn,
            queue: connections.scoped_queue(conn).unwrap(),
            barriers: 0,
        }
    }
}

/// The agent's end of one Host connection.
struct Agent {
    lines: Lines<BufReader<OwnedReadHalf>>,
    write: OwnedWriteHalf,
}

impl Agent {
    /// The next raw line, or `None` once the Host closed the connection.
    async fn line(&mut self) -> Option<String> {
        tokio::time::timeout(WAIT, self.lines.next_line())
            .await
            .expect("the Host sent nothing to the agent")
            .unwrap_or(None)
    }

    async fn next(&mut self) -> Value {
        serde_json::from_str(&self.line().await.expect("the Host closed the agent")).unwrap()
    }

    async fn call(&mut self, method: &str) -> Value {
        let frame = self.next().await;
        assert_eq!(frame["method"], method, "{frame}");
        frame
    }

    async fn send_line(&mut self, line: &str) {
        self.write.write_all(line.as_bytes()).await.unwrap();
        self.write.write_all(b"\n").await.unwrap();
    }

    async fn send(&mut self, frame: &Value) {
        self.send_line(&acp_line(frame)).await;
    }

    async fn reply(&mut self, call: &Value, result: Value) {
        self.send(&json!({"jsonrpc":"2.0","id":call["id"],"result":result}))
            .await;
    }

    async fn initialize(&mut self, requests: &Value, notifications: &Value) {
        let call = self.call("initialize").await;
        let relay = json!({"version":1,"requests":requests,"notifications":notifications});
        self.reply(
            &call,
            json!({"protocolVersion":1,"agentInfo":{"name":"aelix-acp","version":"0.2.0a1"},"authMethods":[],
                "agentCapabilities":{"loadSession":true,"_meta":{RELAY:relay},
                    "sessionCapabilities":{"close":{},"fork":{"_meta":{"aelix/expectedHead":1}}}}}),
        )
        .await;
    }

    async fn update(&mut self, session: &str, update: Value) {
        self.send(&json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":session,"update":update}}))
            .await;
    }

    async fn notify(&mut self, binding: &str, method: &str, payload: Value) {
        self.send(&json!({"jsonrpc":"2.0","method":method,
            "params":{"sessionId":"s-42","bindingId":binding,"payload":payload}}))
            .await;
    }

    /// Returns once the Host has read everything sent before.
    async fn settled(&mut self) {
        self.send(&json!({"jsonrpc":"2.0","id":"settled","method":"fixture/unknown","params":{}}))
            .await;
        let answer = self.next().await;
        assert_eq!(
            (&answer["id"], &answer["error"]["code"]),
            (&json!("settled"), &json!(-32601))
        );
    }
}

/// One line as ACP's `json.dumps(frame, ensure_ascii=False)` writes it.
fn acp_line(frame: &Value) -> String {
    struct Spaced;
    impl serde_json::ser::Formatter for Spaced {
        fn begin_array_value<W: ?Sized + Write>(&mut self, out: &mut W, first: bool) -> std::io::Result<()> {
            if first { Ok(()) } else { out.write_all(b", ") }
        }
        fn begin_object_key<W: ?Sized + Write>(&mut self, out: &mut W, first: bool) -> std::io::Result<()> {
            if first { Ok(()) } else { out.write_all(b", ") }
        }
        fn begin_object_value<W: ?Sized + Write>(&mut self, out: &mut W) -> std::io::Result<()> {
            out.write_all(b": ")
        }
    }
    let mut line = Vec::new();
    serde::Serialize::serialize(frame, &mut serde_json::Serializer::with_formatter(&mut line, Spaced)).unwrap();
    String::from_utf8(line).unwrap()
}

/// One of Studio's WebSocket connections.
struct Socket {
    stream: WebSocketStream<MaybeTlsStream<TcpStream>>,
    conn: ConnectionId,
    /// The Host's queue of subscription frames for this socket.
    queue: Arc<ScopedQueue>,
    barriers: u64,
}

impl Socket {
    async fn send(&mut self, name: &str, data: Value) {
        let frame = json!({"name":name,"data":data}).to_string();
        self.stream.send(Message::Text(frame.into())).await.unwrap();
    }

    async fn subscribe(&mut self, conversation: &str, binding: &str) {
        self.send(
            "conversation.subscribeAcpExtensions",
            json!({"conversationId":conversation,"bindingId":binding}),
        )
        .await;
    }

    /// Subscribe and return the acknowledged sequence number.
    async fn acknowledged(&mut self, conversation: &str, binding: &str) -> u64 {
        self.subscribe(conversation, binding).await;
        let ack = self.next().await;
        assert_eq!(ack["name"], "conversation.acpExtensionsSubscribed", "{ack}");
        ack["data"]["relaySeq"].as_u64().unwrap()
    }

    /// Fill the network buffers until the Host cannot send to this socket. The
    /// returned feed holds one more frame, which waits in the socket's queue.
    async fn stall(&self) -> Arc<ScopedFeed> {
        let feed = ScopedFeed::new("fixture", json!({"name":"fixture.resync"}).to_string());
        feed.subscribe(self.conn, &self.queue, |_| "{}".into()).unwrap();
        let filler = json!({"name":"fixture.filler","data":"x".repeat(64 * 1024)}).to_string();
        // Twenty turns of the runtime without progress mean a blocked socket.
        let mut blocked = 0;
        while blocked < 20 {
            if feed.backlog() == 0 {
                feed.publish(filler.clone());
                blocked = 0;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
            blocked += u32::from(feed.backlog() > 0);
        }
        feed
    }

    /// Fill the queue of a stalled socket. Without a control slot, a resync
    /// notice waits there as well.
    async fn saturate(&self, control_slot: bool) {
        let stalled = self.stall().await;
        let mut limit = SCOPED_QUEUE_FRAMES;
        if !control_slot {
            let feed = ScopedFeed::new("fixture", json!({"name":"fixture.resync"}).to_string());
            feed.subscribe(self.conn, &self.queue, |_| "{}".into()).unwrap();
            feed.resync("fixture");
            limit += 1;
        }
        while stalled.backlog() < limit {
            stalled.publish("{}".into());
        }
    }

    /// The next frame, or `None` at the end of the connection.
    async fn any(&mut self) -> Option<Value> {
        loop {
            match tokio::time::timeout(WAIT, self.stream.next())
                .await
                .expect("no frame reached the socket")
            {
                Some(Ok(Message::Text(text))) => return Some(serde_json::from_str(&text).unwrap()),
                Some(Ok(Message::Close(_)) | Err(_)) | None => return None,
                Some(Ok(_)) => {}
            }
        }
    }

    /// The next frame of the extension surface.
    async fn next(&mut self) -> Value {
        loop {
            let frame = self.any().await.expect("the socket closed");
            if scoped(&frame) {
                return frame;
            }
        }
    }

    /// The next `message.stream` frame of one type.
    async fn stream(&mut self, kind: &str) -> Value {
        loop {
            let mut frame = self.any().await.expect("the socket closed");
            if frame["name"] == "message.stream" && frame["data"]["type"] == kind {
                // The fork anchor of an ordinary turn is not in the contract.
                frame["data"].as_object_mut().unwrap().remove("backend_turn_id");
                return frame;
            }
        }
    }

    /// Everything up to the end of a turn, with its `finish`.
    async fn until_finish(&mut self) -> Vec<Value> {
        let mut frames = Vec::new();
        loop {
            let frame = self.any().await.expect("the socket closed");
            let finish = frame["name"] == "message.stream" && frame["data"]["type"] == "finish";
            frames.push(frame);
            if finish {
                return frames;
            }
        }
    }

    /// Every extension frame the Host sent up to now.
    async fn sent(&mut self) -> Vec<Value> {
        let mut frames = self.all().await;
        frames.retain(scoped);
        frames
    }

    /// Every frame the Host sent up to now.
    async fn all(&mut self) -> Vec<Value> {
        self.barriers += 1;
        let barrier = format!("barrier-{}", self.barriers);
        let mut frames = Vec::new();
        // The ordinary queue and the subscription queue take turns, so each
        // gets a mark of its own.
        self.send("subscribe-show-open", json!({"id":barrier,"data":{}})).await;
        self.read_to(&mut frames, |frame| {
            frame["name"] == "show-open-request" && frame["data"]["id"] == barrier.as_str()
        })
        .await;
        let mark = ScopedFeed::new("fixture", "{}".into());
        mark.subscribe(self.conn, &self.queue, |_| json!({"name":barrier}).to_string())
            .unwrap();
        self.read_to(&mut frames, |frame| frame["name"] == barrier.as_str())
            .await;
        mark.close();
        frames
    }

    /// Collect the frames before the one that `mark` recognizes.
    async fn read_to(&mut self, frames: &mut Vec<Value>, mark: impl Fn(&Value) -> bool) {
        loop {
            let frame = self.any().await.expect("the socket closed");
            if mark(&frame) {
                return;
            }
            frames.push(frame);
        }
    }
}

/// Frames that belong to the subscriptions of this contract, or could be
/// mistaken for one of them.
fn scoped(frame: &Value) -> bool {
    match frame["name"].as_str().unwrap_or_default() {
        "message.stream" => frame["data"]["type"] == "acp_permission",
        "confirmation.remove" | "realtime.error" => true,
        name => name.starts_with("conversation.acpExtension"),
    }
}

/// The browser cookies of one login and its double-submit token.
struct Browser {
    cookies: String,
    csrf: String,
}

impl Browser {
    async fn login(rig: &Rig, conversation: &Conversation) -> Self {
        let session = rig.host.login().await;
        let discovery = rig
            .host
            .client
            .get(format!("{}/acp-extensions", conversation.root))
            .header(header::COOKIE, &session)
            .send()
            .await
            .unwrap();
        let csrf = discovery
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| {
                value
                    .to_str()
                    .ok()?
                    .split(';')
                    .next()?
                    .strip_prefix("aionui-csrf-token=")
            })
            .next()
            .unwrap()
            .to_owned();
        Self {
            cookies: format!("{session}; aionui-csrf-token={csrf}"),
            csrf,
        }
    }

    fn upgrade(&self, rig: &Rig) -> axum::http::Request<()> {
        let mut upgrade = rig.host.upgrade();
        upgrade
            .headers_mut()
            .insert(header::COOKIE, self.cookies.parse().unwrap());
        upgrade
    }

    fn request(&self, rig: &Rig, method: reqwest::Method, url: &str) -> reqwest::RequestBuilder {
        rig.host
            .client
            .request(method, url)
            .header(header::COOKIE, &self.cookies)
            .header(header::ORIGIN, &rig.host.url)
            .header("x-csrf-token", &self.csrf)
    }
}
