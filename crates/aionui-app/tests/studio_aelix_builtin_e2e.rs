//! Product launch and admission regressions against the real host executable and an isolated ACP peer.
#![cfg(any(unix, windows))]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt as _;

use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use tokio::process::{Child, Command};

const OPERATOR: &str = "system_default_user";
const DESKTOP_SECRET: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const JWT_SECRET: &str = "host67-fixture-jwt-key-used-only-by-isolated-test";
const ENTRY: &str = "builtin-aelix";
const HEALTH: &str = "/api/agents/builtin-aelix/health-check";
const SENTINEL: &str = "/PRIVATE/HOST67_SENTINEL/runtime/worker.py";

const PEER: &str = r#"
import json, os, pathlib, sys, time

here = pathlib.Path(__file__).parent
private_keys = {'AIONUI_STUDIO_AELIX_LAUNCH', 'JWT_SECRET', 'AIONUI_ENCRYPTION_SECRET', 'AIONCORE_BOOTSTRAP_SECRET'}
(here / 'spawned').write_text('inherited' if private_keys & os.environ.keys() else 'private')
fail = (here / 'fail-check').is_file()
holder_fixture = here / 'session-lock-holder-check'
for raw in sys.stdin:
    request = json.loads(raw)
    method = request.get('method')
    params = request.get('params', {})
    reply = {'jsonrpc': '2.0', 'id': request.get('id')}
    if method == 'initialize':
        offered = params.get('clientCapabilities', {}).get('_meta', {}).get('aelix/sessionRelay')
        (here / 'relay-offer').write_text('offered' if offered else 'closed')
        reply['result'] = {
            'protocolVersion': 1,
            'agentInfo': {'name': 'aelix-acp', 'version': '0.0.1'},
            'agentCapabilities': {'_meta': {'aelix/sessionRelay': {
                'version': 1, 'requests': ['_aelix/session/state'], 'notifications': []}}}
        }
        client_meta = params.get('clientCapabilities', {}).get('_meta', {})
        if holder_fixture.is_file():
            assert type(client_meta.get('aelix/sessionLockHolder')) is int
            assert client_meta['aelix/sessionLockHolder'] == 1
        uses_host_bytes = (here / 'socket-path-check').is_file() or holder_fixture.is_file()
        if uses_host_bytes and client_meta.get('aelix/hostBytes') == {'version': 1}:
            reply['result']['agentCapabilities']['_meta']['aelix/hostBytes'] = {'version': 1}
    elif method == 'session/new':
        if (here / 'terminal-check').is_file():
            marker = here / 'terminal-descriptor-visibility'
            command = 'import os,pathlib,sys; pathlib.Path(sys.argv[1]).write_text("inherited" if ' + repr(private_keys) + ' & os.environ.keys() else "private")'
            print(json.dumps({'jsonrpc': '2.0', 'id': 991, 'method': 'terminal/create',
                 'params': {'sessionId': 'fixture-session', 'command': sys.executable,
                 'args': ['-c', command, str(marker)]}}), flush=True)
            terminal = json.loads(sys.stdin.readline())
            assert terminal.get('result', {}).get('terminalId'), terminal
            deadline = time.monotonic() + 5
            while not marker.exists() and time.monotonic() < deadline:
                time.sleep(0.02)
        if (here / 'socket-path-check').is_file():
            reply['error'] = {'code': -33004, 'message': '/PRIVATE/HOST72_SENTINEL/peer-message',
                              'data': {'kind': 'socket_path_too_long', 'limitBytes': 104,
                                       'path': '/PRIVATE/HOST72_SENTINEL/socket', 'token': 'fixture-secret',
                                       'stderr': '/PRIVATE/HOST72_SENTINEL/stderr'}}
        elif holder_fixture.is_file():
            locked_by, holder = json.loads(holder_fixture.read_text(encoding='utf-8'))
            reply['error'] = {'code': -33001, 'message': '/PRIVATE/HOST67_SENTINEL/worker',
                              'data': {'kind': 'session_locked', 'sessionId': 'private-session-id',
                                       'lockedBy': locked_by, 'holder': holder, 'retryable': False}}
        elif (here / 'session-lock-check').is_file():
            reply['error'] = {'code': -33001, 'message': 'Session lock held by native peer',
                              'data': {'kind': 'session_locked', 'sessionId': 'fixture-locked-session',
                                       'lockedBy': 'native', 'holder': None, 'retryable': False}}
        elif fail:
            reply['error'] = {'code': -32603, 'message': '/PRIVATE/HOST67_SENTINEL/runtime/worker.py',
                              'data': {'code': 'FIXTURE_FAILURE', 'detail': '/PRIVATE/HOST67_SENTINEL/runtime/worker.py'}}
        else:
            reply['result'] = {'sessionId': 'fixture-session'}
            binding = params.get('_meta', {}).get('aelix/sessionRelay')
            if binding is not None:
                reply['result']['_meta'] = {'aelix/sessionRelay': binding}
    else:
        continue
    print(json.dumps(reply), flush=True)
"#;

fn python() -> PathBuf {
    aionui_runtime::resolve_command_path(if cfg!(windows) { "python" } else { "python3" })
        .expect("Python for the fixture")
}

fn runtime(root: &Path, name: &str, failing: bool) -> (PathBuf, String) {
    let runtime = root.join(name);
    std::fs::create_dir_all(&runtime).unwrap();
    let launcher = runtime.join("launch.py");
    std::fs::write(&launcher, PEER).unwrap();
    if failing {
        std::fs::write(runtime.join("fail-check"), "").unwrap();
    }
    let descriptor = json!({
        "command": python(),
        "args": ["-I","-S","-B","-X","utf8",launcher,"acp","--profile","coding"],
        "env": {
            "AELIX_CODING_AGENT_DIR": root.join("agent state"),
            "AELIX_ACP_STUDIO_MANAGED": "1"
        }
    });
    (runtime, descriptor.to_string())
}

struct Host {
    child: Child,
    base: String,
    log: PathBuf,
    client: Client,
    protected: bool,
}

impl Host {
    async fn start(root: &Path, descriptor: &str, protected: bool) -> Self {
        Self::start_with_signing_key(root, descriptor, protected, JWT_SECRET).await
    }

    async fn start_with_signing_key(root: &Path, descriptor: &str, protected: bool, signing_key: &str) -> Self {
        let binary = std::env::var_os("HOST67_REVIEW_BASELINE")
            .map(PathBuf::from)
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_aelix-studio-host").into());
        Self::start_binary(root, descriptor, protected, signing_key, &binary, "debug").await
    }

    async fn start_binary(
        root: &Path,
        descriptor: &str,
        protected: bool,
        signing_key: &str,
        binary: &Path,
        log_filter: &str,
    ) -> Self {
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let log = root.join("host-capture.log");
        let log_file = std::fs::File::create(&log).unwrap();
        let mut command = Command::new(binary);
        command
            .args([
                "--host",
                "127.0.0.1",
                "--port",
                "0",
                "--log-level",
                log_filter,
                "--data-dir",
            ])
            .arg(root)
            .arg("--log-dir")
            .arg(root.join("logs"))
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("CFFIXED_USER_HOME", &home)
            .env(if cfg!(windows) { "jwt_secret" } else { "JWT_SECRET" }, signing_key)
            .env("AIONUI_ENCRYPTION_SECRET", "host78-fixture-encryption-root")
            .env("AIONCORE_BOOTSTRAP_SECRET", "host78-fixture-bootstrap-secret")
            .env(aionui_runtime::STUDIO_AELIX_LAUNCH_ENV, descriptor)
            .env("AIONUI_EXTENSIONS_PATH", root.join("extensions"))
            .stdin(Stdio::piped())
            .stdout(log_file.try_clone().unwrap())
            .stderr(log_file)
            .kill_on_drop(true);
        if protected {
            command.args(["--local", "--studio-auth"]);
        }
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        if protected {
            let mut stdin = stdin;
            stdin.write_all(DESKTOP_SECRET.as_bytes()).await.unwrap();
        }
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(35))
            .build()
            .unwrap();
        let port = tokio::time::timeout(Duration::from_secs(40), async {
            loop {
                let lines = std::fs::read_to_string(&log).unwrap();
                if let Some(port) = lines.lines().find_map(|line| {
                    let json = line.strip_prefix("AIONCORE_LISTENING ")?;
                    serde_json::from_str::<Value>(json).ok()?["port"].as_u64()
                }) {
                    let mut request = client
                        .get(format!("http://127.0.0.1:{port}/health"))
                        .timeout(Duration::from_secs(1));
                    if protected {
                        request = request.header("x-aionui-studio-auth", DESKTOP_SECRET);
                    }
                    if request
                        .send()
                        .await
                        .is_ok_and(|response| response.status().is_success())
                    {
                        break port;
                    }
                }
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "host exited before listening: {lines}"
                );
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .expect("host did not listen");
        Self {
            child,
            base: format!("http://127.0.0.1:{port}"),
            log,
            client,
            protected,
        }
    }

    async fn call(&self, method: Method, path: &str, body: Value, token: Option<&str>) -> (StatusCode, Value) {
        let mut request = self.client.request(method, format!("{}{path}", self.base));
        if self.protected {
            request = request.header("x-aionui-studio-auth", DESKTOP_SECRET);
        }
        if let Some(token) = token {
            request = request
                .bearer_auth(token)
                .header("x-csrf-token", "host67-test-csrf")
                .header("cookie", "aionui-csrf-token=host67-test-csrf");
        }
        if !body.is_null() {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        (response.status(), response.json().await.unwrap())
    }

    async fn ok(&self, method: Method, path: &str, body: Value) -> Value {
        let (status, body) = self.call(method, path, body, None).await;
        assert!(status.is_success(), "{path} {status}: {body}");
        body["data"].clone()
    }

    async fn conversation(&self, id: &str, root: &Path) -> String {
        self.ok(
            Method::POST,
            "/api/conversations",
            json!({
                "type":"acp", "name":"Aelix fixture", "extra": {
                    "agent_id":id, "backend":"aelix", "workspace":root, "custom_workspace":true
                }
            }),
        )
        .await["id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn stop(mut self) {
        self.child.kill().await.unwrap();
    }
}

/// Answers like aelix-acp docs/studio-integration.md, "Sessions created
/// outside ACP", and records what the Host asked for.
const NATIVE_SESSIONS_PEER: &str = r#"
import json, pathlib, sys

here = pathlib.Path(__file__).parent
workspace = str(here / 'terminal project')
meta = {'aelix/nativeSessions': 1}

def record(entry):
    with (here / 'requests').open('a', encoding='utf-8') as stream:
        stream.write(json.dumps(entry) + '\n')

def session(identifier, title, updated):
    return {'sessionId': identifier, 'cwd': workspace, 'title': title, 'updatedAt': updated}

for raw in sys.stdin:
    request = json.loads(raw)
    method, params = request.get('method'), request.get('params', {})
    reply = {'jsonrpc': '2.0', 'id': request.get('id')}
    if method == 'initialize':
        listing = {} if (here / 'old-adapter').is_file() else {'_meta': meta}
        reply['result'] = {'protocolVersion': 1, 'agentInfo': {'name': 'aelix-acp', 'version': '0.0.1'},
                           'agentCapabilities': {'loadSession': True, 'sessionCapabilities': {'list': listing}}}
    elif method == 'session/list':
        record([method, params.get('_meta'), params.get('cursor')])
        if (here / 'broken-store').is_file():
            reply['error'] = {'code': -32603, 'message': '/PRIVATE/HOST67_SENTINEL/runtime/worker.py',
                              'data': {'kind': 'native_sessions_unavailable'}}
        elif params.get('cursor'):
            reply['result'] = {'sessions': [session('native-old', 'Older question', '2026-12-01T00:00:00+00:00')]}
        else:
            reply['result'] = {'sessions': [session('native-new', '새 질문', '2026-12-20T00:00:00+00:00')],
                               'nextCursor': 'next'}
        if 'result' in reply:
            reply['result']['_meta'] = {'aelix/nativeSessions': {'complete': not (here / 'slow-store').is_file()}}
    elif method == 'session/load':
        record([method, params['sessionId'], params['cwd'] == workspace])
        reply['result'] = {}
    elif method == 'session/new':
        reply['result'] = {'sessionId': 'fixture-session'}
    else:
        continue
    print(json.dumps(reply), flush=True)
"#;

#[tokio::test]
async fn native_sessions_are_listed_and_open_as_bound_conversations() {
    let root = tempfile::tempdir().unwrap();
    let (runtime, descriptor) = runtime(root.path(), "runtime with spaces", false);
    std::fs::write(runtime.join("launch.py"), NATIVE_SESSIONS_PEER).unwrap();
    std::fs::create_dir(runtime.join("terminal project")).unwrap();
    let host = Host::start(root.path(), &descriptor, true).await;
    let sessions = "/api/native-sessions";

    let listed = host.ok(Method::GET, sessions, Value::Null).await;
    assert_eq!(
        (&listed["supported"], &listed["partial"]),
        (&json!(true), &json!(false))
    );
    let rows: Vec<_> = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| (row["session_id"].as_str().unwrap(), row["title"].as_str().unwrap()))
        .collect();
    assert_eq!(rows, [("native-new", "새 질문"), ("native-old", "Older question")]);
    assert_eq!(listed["sessions"][0]["updated_at"], 1_797_724_800_000_i64);

    let open = format!("{sessions}/open");
    let (status, body) = host
        .call(Method::POST, &open, json!({"session_id": "unknown"}), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let conversation = host.ok(Method::POST, &open, json!({"session_id": "native-old"})).await;
    assert_eq!(conversation["name"], "Older question");
    assert_eq!(
        conversation["extra"]["workspace"].as_str().map(Path::new),
        Some(runtime.join("terminal project").as_path())
    );
    let again = host.ok(Method::POST, &open, json!({"session_id": "native-old"})).await;
    assert_eq!(again["id"], conversation["id"]);
    let listed = host.ok(Method::GET, sessions, Value::Null).await;
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(listed["sessions"][0]["session_id"], "native-new");

    // Opening the conversation loads that session. It never starts a new one.
    let ensure = format!(
        "/api/conversations/{}/runtime/ensure?view_id=native-sessions",
        conversation["id"].as_str().unwrap()
    );
    host.ok(Method::POST, &ensure, Value::Null).await;
    let requests: Vec<Value> = std::fs::read_to_string(runtime.join("requests"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let meta = json!({"aelix/nativeSessions": 1});
    assert_eq!(
        requests[..2],
        [
            json!(["session/list", meta, null]),
            json!(["session/list", meta, "next"])
        ]
    );
    assert_eq!(requests.last().unwrap(), &json!(["session/load", "native-old", true]));

    // The deleted conversation's session is an ordinary terminal session again.
    let route = format!("/api/conversations/{}", conversation["id"].as_str().unwrap());
    host.ok(Method::DELETE, &route, Value::Null).await;
    let listed = host.ok(Method::GET, sessions, Value::Null).await;
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 2);
    let log = std::fs::read_to_string(&host.log).unwrap();
    assert!(log.contains("Listed native Aelix sessions"));
    for private in ["새 질문", "Older question", "terminal project"] {
        assert!(!log.contains(private), "the log names {private}");
    }
    host.stop().await;

    for (marker, supported) in [
        ("broken-store", None),
        ("slow-store", Some(true)),
        ("old-adapter", Some(false)),
    ] {
        std::fs::write(runtime.join(marker), "").unwrap();
        let host = Host::start(root.path(), &descriptor, true).await;
        let (status, body) = host.call(Method::GET, sessions, Value::Null, None).await;
        match supported {
            Some(supported) => {
                assert_eq!(
                    (&body["data"]["supported"], &body["data"]["partial"]),
                    (&json!(supported), &json!(supported))
                );
                assert_eq!(body["data"]["sessions"].as_array().unwrap().is_empty(), !supported);
            }
            None => {
                assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
                assert!(!body.to_string().contains(SENTINEL), "{body}");
            }
        }
        host.stop().await;
        std::fs::remove_file(runtime.join(marker)).unwrap();
    }
}

/// Answers like aelix-acp docs/studio-integration.md, "Long sessions": the
/// load replays the newest two of four messages.
const LONG_SESSION_PEER: &str = r#"
import json, pathlib, sys

here = pathlib.Path(__file__).parent
transcript = {'aelix/transcript': {'version': 1, 'pages': 1}}
messages = [('user', 'First question'), ('assistant', 'First answer'),
            ('user', 'Second question'), ('assistant', 'Second answer')]

def replayed(first, last):
    updates = []
    for sequence in range(first, last + 1):
        role, text = messages[sequence - 1]
        time = {'timestamp': sequence * 1000} if role == 'assistant' else {}
        updates.append({
            'sessionUpdate': 'user_message_chunk' if role == 'user' else 'agent_message_chunk',
            'content': {'type': 'text', 'text': text},
            '_meta': {'aelix/transcript': {
                'source': 'replay', 'nativeSessionId': 'native', 'entryId': f'e{sequence}', 'parentEntryId': None,
                'sequence': sequence, 'role': role, 'part': 0, **time}}})
    return updates

for raw in sys.stdin:
    request = json.loads(raw)
    method, params = request.get('method'), request.get('params', {})
    reply = {'jsonrpc': '2.0', 'id': request.get('id')}
    if method == 'initialize':
        assert params['clientCapabilities']['_meta']['aelix/transcript'] == {'version': 1, 'pages': 1}
        reply['result'] = {
            'protocolVersion': 1, 'agentInfo': {'name': 'aelix-acp', 'version': '0.0.1'},
            'agentCapabilities': {'loadSession': True, '_meta': transcript,
                                  'sessionCapabilities': {'list': {'_meta': {'aelix/nativeSessions': 1}}}}}
    elif method == 'session/list':
        reply['result'] = {'sessions': [{'sessionId': 'native-long', 'cwd': str(here), 'title': 'Long session',
                                         'updatedAt': '2026-12-01T00:00:00+00:00'}],
                           '_meta': {'aelix/nativeSessions': {'complete': True}}}
    elif method == 'session/load':
        for update in replayed(3, 4):
            print(json.dumps({'jsonrpc': '2.0', 'method': 'session/update',
                              'params': {'sessionId': params['sessionId'], 'update': update}}), flush=True)
        reply['result'] = {'_meta': {'aelix/transcriptCapability': {'version': 1}, 'aelix/transcript': {
            'version': 1, 'nativeSessionId': 'native', 'leafId': 'e4', 'firstSequence': 3, 'totalMessages': 4,
            'totalFrames': 2, 'recovered': False}}}
    elif method == '_aelix/transcript/page':
        with (here / 'pages').open('a', encoding='utf-8') as stream:
            stream.write(json.dumps(params) + '\n')
        reply['result'] = {'version': 1, 'nativeSessionId': 'native', 'firstSequence': 1, 'recovered': False,
                           'updates': replayed(1, 2)}
    else:
        continue
    print(json.dumps(reply), flush=True)
"#;

#[tokio::test]
async fn older_messages_of_a_long_session_come_from_the_running_agent_on_request() {
    let root = tempfile::tempdir().unwrap();
    let (runtime, descriptor) = runtime(root.path(), "runtime", false);
    std::fs::write(runtime.join("launch.py"), LONG_SESSION_PEER).unwrap();
    let host = Host::start(root.path(), &descriptor, true).await;
    let open = json!({"session_id": "native-long"});
    let chat = host.ok(Method::POST, "/api/native-sessions/open", open).await;
    let route = format!("/api/conversations/{}", chat["id"].as_str().unwrap());
    let ensure = format!("{route}/runtime/ensure?view_id=long-session");
    let messages = format!("{route}/messages?limit=50");
    let texts = |page: &Value| -> Vec<String> {
        let rows = page["items"].as_array().unwrap().iter();
        rows.map(|row| row["content"]["content"].as_str().unwrap().to_owned())
            .collect()
    };
    host.ok(Method::POST, &ensure, Value::Null).await;
    let newest = host.ok(Method::GET, &messages, Value::Null).await;
    assert_eq!(texts(&newest), ["Second question", "Second answer"]);
    assert_eq!(newest["has_more_before"], true);
    assert_eq!(newest["items"][1]["created_at"], 4000);
    let before = format!("{messages}&before={}", newest["oldest_cursor"].as_str().unwrap());

    // Reading what is stored does not ask the agent.
    let stored = host.ok(Method::GET, &before, Value::Null).await;
    assert_eq!((texts(&stored).len(), &stored["has_more_before"]), (0, &json!(false)));
    assert!(!runtime.join("pages").exists());
    host.stop().await;

    // Only the Host has a teammate's message. This one lies in the older part.
    let db = aionui_db::init_database(&root.path().join("aionui-backend.db"))
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO messages (id, conversation_id, type, content, position, status, created_at)
         VALUES ('teammate', ?, 'text', '{\"content\":\"From a teammate\",\"teammate_message\":true}', 'left', 'finish', 2500)",
    )
    .bind(chat["id"].as_str().unwrap())
    .execute(db.pool())
    .await
    .unwrap();
    db.close().await;

    // Without its agent, a chat still shows that there is more.
    let host = Host::start(root.path(), &descriptor, true).await;
    let newest = host.ok(Method::GET, &messages, Value::Null).await;
    assert_eq!(texts(&newest), ["Second question", "Second answer"]);
    assert_eq!(newest["has_more_before"], true);
    let found = host
        .ok(Method::GET, "/api/messages/search?keyword=teammate", Value::Null)
        .await;
    assert_eq!(found["items"][0]["message_id"], "teammate");
    let load = format!("{before}&load_older=true");
    let open = format!("{messages}&anchor_message_id=teammate");
    for request in [&load, &open] {
        let (status, body) = host.call(Method::GET, request, Value::Null, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }
    host.ok(Method::POST, &ensure, Value::Null).await;
    // Two windows ask at once: one opens the message that the search found.
    let (opened, loaded) = tokio::join!(
        host.ok(Method::GET, &open, Value::Null),
        host.ok(Method::GET, &load, Value::Null)
    );
    let older = ["First question", "First answer", "From a teammate"];
    assert_eq!(texts(&opened)[..3], older);
    assert_eq!(texts(&opened)[3..], ["Second question", "Second answer"]);
    for page in [opened, loaded, host.ok(Method::GET, &load, Value::Null).await] {
        assert_eq!(texts(&page)[..3], older);
        assert_eq!(page["has_more_before"], false);
    }
    let asked = std::fs::read_to_string(runtime.join("pages")).unwrap();
    let asked: Vec<Value> = asked.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert!((1..=2).contains(&asked.len()), "{asked:?}");
    for request in asked {
        assert_eq!(request, json!({"sessionId": "native-long", "beforeEntryId": "e3"}));
    }
    let log = std::fs::read_to_string(&host.log).unwrap() + &read_host_log_files(&root.path().join("logs"));
    assert!(log.contains("Loaded older ACP messages"));
    for private in [
        "First question",
        "First answer",
        "From a teammate",
        "Second question",
        "Second answer",
    ] {
        assert!(!log.contains(private), "the log names {private}");
    }
    host.stop().await;
}

#[tokio::test]
async fn native_sessions_need_an_authenticated_operator() {
    let root = tempfile::tempdir().unwrap();
    let (_, descriptor) = runtime(root.path(), "runtime", false);
    let host = Host::start(root.path(), &descriptor, false).await;
    for (method, path, body) in [
        (Method::GET, "/api/native-sessions", Value::Null),
        (
            Method::POST,
            "/api/native-sessions/open",
            json!({"session_id": "native-new"}),
        ),
    ] {
        let (status, body) = host.call(method, path, body, None).await;
        assert!(
            matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
            "{path} {status}: {body}"
        );
    }
    host.stop().await;
}

const LEGACY_TRACE_PEER: &str = r#"
import json, pathlib, sys

mode = sys.argv[1]
marker = 'ACP_STANDALONE_PEER_PRIVACY_CANARY'
witness = pathlib.Path(__file__).with_name('legacy-trace-' + mode + '.written')
replies = pathlib.Path(__file__).with_name('legacy-trace-' + mode + '.replies')
# Any other agent name selects the Host's existing decoder instead of Aelix admission.
agent = 'fixture-agent' if mode.startswith('other-') else 'aelix-acp'

def write(frame):
    sys.stdout.buffer.write(frame + b'\n')
    sys.stdout.buffer.flush()

for line in sys.stdin:
    request = json.loads(line)
    method = request.get('method')
    request_id = request.get('id')
    if method is None and 'error' in request:
        # Record what the Host's SDK answers to an undecodable line.
        with replies.open('a') as recorded:
            recorded.write(line)
    elif method == 'initialize':
        # Let registration's disposable probe succeed. Fail the subsequent
        # conversation runtime handshake so it exercises the real transport.
        if mode == 'invalid-utf8' and witness.exists():
            witness.write_text('invalid-utf8-live')
            write(('{"probe":"' + marker).encode() + bytes([255]) + b'"}')
            break
        if mode == 'init-error' and witness.exists():
            witness.write_text('init-error-live')
            write(json.dumps({'jsonrpc': '2.0', 'id': request_id,
                              'error': {'code': -32603, 'message': marker}}).encode())
            continue
        reply = {'jsonrpc': '2.0', 'id': request_id, 'result': {
            'protocolVersion': 1, 'agentInfo': {'name': agent, 'version': 'fixture'},
            '_meta': {'probe': marker},
        }}
        write(json.dumps(reply).encode())
    elif method == 'session/new':
        if mode in ('malformed', 'other-malformed'):
            write(json.dumps({'jsonrpc': '2.0', 'id': request_id, 'result': None,
                              'error': {'code': -33002, 'message': marker}})[:-1].encode())
        elif mode == 'duplicate':
            write(('{"jsonrpc":"2.0","method":"fixture/status","params":'
                   '{"probe":"' + marker + '","probe":"second"}}').encode())
        elif mode == 'large-number':
            write(('{"jsonrpc":"2.0","method":"fixture/status","params":'
                   '{"probe":"' + marker + '","value":1e400}}').encode())
        witness.write_text(mode)
        result = {'sessionId': 'fixture-session'}
        if mode == 'other-skipped-entry':
            # The schema crate skips this entry and warns with serde's error,
            # which quotes it. The Host decodes the reply outside the SDK future.
            result['configOptions'] = [marker]
        write(json.dumps({'jsonrpc': '2.0', 'id': request_id, 'result': result}).encode())
"#;

/// Lines of a Host log whose `[ACP]` summary records the agent's reply to
/// `initialize`. The SDK connection future emits it.
fn initialize_summaries(log: &str) -> usize {
    log.lines()
        .filter(|line| line.contains("[ACP] <-") && line.contains("agent_response") && line.contains("initialize"))
        .count()
}

#[tokio::test]
async fn standalone_legacy_acp_diagnostics_exclude_peer_frames() {
    let root = tempfile::tempdir().unwrap();
    // Run this same fixture against another Host with HOST67_REVIEW_BASELINE.
    let binary = std::env::var_os("HOST67_REVIEW_BASELINE")
        .map(PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_aelix-studio-host").into());
    let host = Host::start_binary(
        root.path(),
        "",
        true,
        JWT_SECRET,
        &binary,
        "trace,agent_client_protocol::jsonrpc=trace,agent_client_protocol_schema=trace",
    )
    .await;
    let peer = root.path().join("legacy-trace-peer.py");
    let marker = "ACP_STANDALONE_PEER_PRIVACY_CANARY";
    std::fs::write(&peer, LEGACY_TRACE_PEER).unwrap();

    for mode in [
        "valid",
        "malformed",
        "other-malformed",
        "other-skipped-entry",
        "duplicate",
        "large-number",
        "invalid-utf8",
        "init-error",
    ] {
        let name = format!("Legacy diagnostic fixture {mode}");
        host.ok(
            Method::POST,
            "/api/agents/custom",
            json!({"name": name, "command": python(), "args": ["-I", "-B", peer, mode], "env": []}),
        )
        .await;
        let assistants = host.ok(Method::GET, "/api/assistants", Value::Null).await;
        let assistant = assistants
            .as_array()
            .unwrap()
            .iter()
            .find(|assistant| assistant["name"] == name)
            .unwrap();
        let conversation = host
            .ok(
                Method::POST,
                "/api/conversations",
                json!({
                    "name": name,
                    "assistant": {"id": assistant["id"]},
                    "extra": {"workspace": root.path(), "custom_workspace": true}
                }),
            )
            .await;
        let route = format!("/api/conversations/{}", conversation["id"].as_str().unwrap());
        let (status, body) = host
            .call(
                Method::POST,
                &format!("{route}/runtime/ensure?view_id=legacy-trace"),
                Value::Null,
                None,
            )
            .await;
        let witness = root.path().join(format!("legacy-trace-{mode}.written"));
        if matches!(mode, "invalid-utf8" | "init-error") {
            assert_eq!(std::fs::read_to_string(&witness).unwrap(), format!("{mode}-live"));
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{mode}: {body}");
            assert_eq!(body["code"], "BAD_GATEWAY", "{mode}: {body}");
            assert_eq!(body["error"], "Upstream service unavailable.", "{mode}: {body}");
        } else {
            assert_eq!(std::fs::read_to_string(&witness).unwrap(), mode);
            assert_eq!(status, StatusCode::OK, "{mode}: {body}");
            if mode == "valid" {
                // The SDK stays silent, but the Host's own events inside the
                // SDK connection future still arrive.
                let console = std::fs::read_to_string(&host.log).unwrap();
                assert!(
                    initialize_summaries(&console) > 0,
                    "the Host's initialize summary is missing"
                );
            }
            if mode == "other-malformed" {
                // The SDK answers the undecodable line before the peer exits.
                let replies = root.path().join("legacy-trace-other-malformed.replies");
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !std::fs::read_to_string(&replies).is_ok_and(|replies| replies.lines().count() >= 2) {
                        tokio::time::sleep(Duration::from_millis(30)).await;
                    }
                })
                .await
                .expect("the probe and the runtime connection must answer the undecodable line");
            }
            host.ok(
                Method::POST,
                &format!("{route}/runtime/release"),
                json!({"view_id": "legacy-trace"}),
            )
            .await;
        }
    }
    // Another agent keeps its established handling: the SDK received the
    // undecodable line unchanged and echoed it in its parse error to the
    // peer. The SDK's diagnostics of that line stay out of the logs below.
    let replies = std::fs::read_to_string(root.path().join("legacy-trace-other-malformed.replies")).unwrap();
    for reply in replies.lines() {
        let reply: Value = serde_json::from_str(reply).unwrap();
        assert_eq!(reply["error"]["code"], -32700, "{reply}");
        assert!(
            reply["error"]["data"]["line"]
                .as_str()
                .is_some_and(|line| line.contains(marker)),
            "{reply}"
        );
    }

    let console = std::fs::read_to_string(&host.log).unwrap();
    assert!(console.contains("feedback.runtime.acp_initialize_success"));
    let file_logs = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let logs = read_host_log_files(&root.path().join("logs"));
            if logs
                .lines()
                .any(|line| line.contains("Failed to establish ACP protocol connection") && line.contains("-32603"))
            {
                break logs;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("startup failure must reach the Host log file");
    assert!(file_logs.contains("feedback.runtime.acp_initialize_success"));
    for log in [&console, &file_logs] {
        let leaked = log.lines().filter(|line| line.contains(marker)).collect::<Vec<_>>();
        assert!(
            leaked.is_empty(),
            "the peer frame reached Host diagnostics: {leaked:#?}"
        );
        assert!(
            !log.contains("Received JSON-RPC message"),
            "SDK ingress tracing was enabled"
        );
        // The Host's events inside the SDK connection future: an initialize
        // summary per handshake and the inbound admission warnings.
        assert!(initialize_summaries(log) >= 8, "initialize summaries are missing");
        assert!(
            log.lines()
                .any(|line| line.contains("WARN") && line.contains("Rejected Aelix inbound frame")),
            "admission warnings are missing"
        );
        // The startup failure keeps the Host classification of the error.
        for line in log
            .lines()
            .filter(|line| line.contains("Failed to establish ACP protocol connection"))
        {
            assert!(line.contains("error_kind") && line.contains("code"), "{line}");
        }
    }
    host.stop().await;
}

fn read_host_log_files(root: &Path) -> String {
    std::fs::read_dir(root)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            if path.is_dir() {
                read_host_log_files(&path)
            } else {
                std::fs::read_to_string(&path).unwrap_or_default()
            }
        })
        .collect()
}

async fn initialized_catalog(root: &Path) -> sqlx::SqlitePool {
    // Let the executable under test apply its own migration checksums. This
    // also lets these assertions run against the executable from before a fix.
    Host::start(root, "", true).await.stop().await;
    sqlx::sqlite::SqlitePoolOptions::new()
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(root.join("aionui-backend.db")))
        .await
        .unwrap()
}

fn catalog_aelix(rows: &Value) -> &Value {
    rows.as_array().unwrap().iter().find(|row| row["id"] == ENTRY).unwrap()
}

#[tokio::test]
async fn aelix_failed_check_does_not_follow_a_runtime_move() {
    let dir = tempfile::tempdir().unwrap();
    let (broken, first) = runtime(dir.path(), "failing runtime", true);
    let host = Host::start(dir.path(), &first, true).await;
    let check = host.ok(Method::POST, HEALTH, Value::Null).await;
    assert!(broken.join("spawned").is_file());
    assert_eq!(check["status"], "offline");
    host.stop().await;
    let (_, second) = runtime(dir.path(), "working runtime elsewhere", false);
    let host = Host::start(dir.path(), &second, true).await;
    let management = host.ok(Method::GET, "/api/agents/management", Value::Null).await;
    assert_eq!(catalog_aelix(&management)["status"], "online");
    let assistants = host.ok(Method::GET, "/api/assistants", Value::Null).await;
    assert!(
        assistants
            .as_array()
            .unwrap()
            .iter()
            .any(|assistant| assistant["agent_id"] == ENTRY)
    );
    assert_eq!(host.ok(Method::POST, HEALTH, Value::Null).await["status"], "online");
    host.stop().await;
}

#[tokio::test]
async fn aelix_private_probe_omits_peer_path_from_http_database_and_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let (peer, descriptor) = runtime(dir.path(), "failing runtime", true);
    let host = Host::start(dir.path(), &descriptor, true).await;
    let check = host.ok(Method::POST, HEALTH, Value::Null).await;
    assert!(peer.join("spawned").is_file());
    assert_eq!(check["status"], "offline");
    assert_eq!(check["last_check_error_code"], "acp_init_failed");
    assert!(!check.to_string().contains(SENTINEL), "peer path in health response");
    assert_eq!(
        check["last_check_error_message"],
        "Builtin Aelix did not complete the ACP connection check"
    );
    let list = host.ok(Method::GET, "/api/agents/management", Value::Null).await;
    assert!(!list.to_string().contains(SENTINEL));
    assert!(!std::fs::read_to_string(&host.log).unwrap().contains(SENTINEL));
    host.stop().await;
    let db = aionui_db::init_database(&dir.path().join("aionui-backend.db"))
        .await
        .unwrap();
    let saved: Option<String> =
        sqlx::query_scalar("SELECT last_check_error_message FROM agent_metadata WHERE agent_id = ?")
            .bind(ENTRY)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert!(saved.is_none(), "a runtime health verdict was persisted");
}

#[tokio::test]
async fn acp_socket_path_error_exposes_structured_details_and_human_readable_hint() {
    let hint = "ACP could not start: the temporary directory path is too long. Set a shorter TMPDIR.";
    let dir = tempfile::tempdir().unwrap();
    let (peer, descriptor) = runtime(dir.path(), "socket path failure", false);
    std::fs::write(peer.join("socket-path-check"), "").unwrap();
    let host = Host::start(dir.path(), &descriptor, true).await;
    let conversation = host.conversation(ENTRY, dir.path()).await;
    let (runtime_status, runtime_body) = host
        .call(
            Method::POST,
            &format!("/api/conversations/{conversation}/runtime/ensure"),
            Value::Null,
            None,
        )
        .await;
    let (registration_status, registration_body) = host
        .call(
            Method::POST,
            "/api/agents/custom",
            json!({
                "name":"Socket path fixture", "command":python(),
                "args":[peer.join("launch.py")]
            }),
            None,
        )
        .await;

    assert_eq!(runtime_status, StatusCode::BAD_GATEWAY, "{runtime_body}");
    assert_eq!(
        runtime_body,
        json!({
            "success":false, "code":"BAD_GATEWAY", "error":hint,
            "details":{"kind":"socket_path_too_long","limitBytes":104}
        })
    );
    assert_eq!(registration_status, StatusCode::BAD_REQUEST, "{registration_body}");
    assert_eq!(
        registration_body,
        json!({
            "success":false, "code":"BAD_REQUEST", "error":format!("acp_init_failed: {hint}"),
            "details":{"kind":"socket_path_too_long","limitBytes":104}
        })
    );
    let (manual_status, manual_body) = host
        .call(
            Method::POST,
            "/api/agents/custom/try-connect",
            json!({"command":python(),"acp_args":[peer.join("launch.py")]}),
            None,
        )
        .await;
    assert_eq!(manual_status, StatusCode::OK, "{manual_body}");
    assert_eq!(
        manual_body,
        json!({"success":true,"data":{"step":"fail_acp","error":hint}})
    );
    host.stop().await;
}

#[tokio::test]
async fn runtime_ensure_session_locked_matches_base_response_without_host_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let (peer, descriptor) = runtime(dir.path(), "locked session", false);
    // This fixture replies to initialize without advertising hostBytes.
    std::fs::write(peer.join("session-lock-check"), "").unwrap();
    let host = Host::start(dir.path(), &descriptor, true).await;
    let conversation = host.conversation(ENTRY, dir.path()).await;
    let (status, body) = host
        .call(
            Method::POST,
            &format!("/api/conversations/{conversation}/runtime/ensure"),
            Value::Null,
            None,
        )
        .await;

    let message = "The Agent session is open in another process";
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    // Run this same fixture against the base Host with HOST67_REVIEW_BASELINE.
    assert_eq!(
        body,
        json!({
            "success": false, "code": "USER_AGENT_SESSION_LOCKED", "error": message,
            "details": {
                "code": "USER_AGENT_SESSION_LOCKED",
                "message": message,
                "detail": "Session lock held by native peer",
                "protocol_code": -33001,
                "ownership": "user_agent",
                "retryable": false,
                "feedback_recommended": false,
                "data": {
                    "kind": "session_locked", "sessionId": "fixture-locked-session",
                    "lockedBy": "native", "holder": null, "retryable": false
                }
            }
        })
    );
    host.stop().await;
}

#[tokio::test]
async fn runtime_ensure_reports_only_known_native_lock_holders_in_protected_response() {
    for (locked_by, holder, expected) in [
        ("native", "cli", Some("cli")),
        ("native", "studio", Some("studio")),
        ("acp", "cli", None),
        ("acp", "studio", None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (peer, descriptor) = runtime(dir.path(), "attributed session lock", false);
        std::fs::write(
            peer.join("session-lock-holder-check"),
            json!([locked_by, holder]).to_string(),
        )
        .unwrap();
        let host = Host::start(dir.path(), &descriptor, true).await;
        let conversation = host.conversation(ENTRY, dir.path()).await;
        let (status, body) = host
            .call(
                Method::POST,
                &format!("/api/conversations/{conversation}/runtime/ensure"),
                Value::Null,
                None,
            )
            .await;

        assert_eq!(status, StatusCode::BAD_GATEWAY, "{locked_by}/{holder}: {body}");
        assert_eq!(body["code"], "USER_AGENT_SESSION_LOCKED", "{locked_by}/{holder}");
        assert_eq!(
            body["details"]["data"],
            json!({"kind":"session_locked", "lockedBy":locked_by, "holder":expected, "retryable":false}),
            "{locked_by}/{holder}"
        );
        assert!(!body.to_string().contains("/PRIVATE/"), "{locked_by}/{holder}: {body}");
        host.stop().await;
    }
}

#[tokio::test]
async fn aelix_disabled_row_cannot_spawn_for_existing_conversation_or_health_check() {
    let dir = tempfile::tempdir().unwrap();
    let (peer, descriptor) = runtime(dir.path(), "available runtime", false);
    let host = Host::start(dir.path(), &descriptor, true).await;
    let conversation = host.conversation(ENTRY, dir.path()).await;
    host.ok(
        Method::PATCH,
        "/api/agents/builtin-aelix/enabled",
        json!({"enabled":false}),
    )
    .await;
    let (health_status, health) = host.call(Method::POST, HEALTH, Value::Null, None).await;
    let route = format!("/api/conversations/{conversation}/runtime/ensure");
    let (open_status, open) = host.call(Method::POST, &route, Value::Null, None).await;
    assert_eq!(
        (health_status, open_status),
        (StatusCode::BAD_REQUEST, StatusCode::BAD_REQUEST),
        "disabled health and conversation launch | {health} | {open}"
    );
    assert!(!peer.join("spawned").exists(), "disabled row spawned a peer");
    host.stop().await;
}

#[tokio::test]
async fn aelix_other_builtin_never_receives_relay_offer() {
    let dir = tempfile::tempdir().unwrap();
    let (peer, descriptor) = runtime(dir.path(), "other builtin", false);
    let db = initialized_catalog(dir.path()).await;
    sqlx::query(
        "INSERT INTO agent_metadata
        (id,agent_id,name,backend,agent_type,agent_source,command,args,created_at,updated_at)
        VALUES ('old-fixture','old-fixture','Legacy builtin','aelix','acp','builtin',?1,?2,1,1)",
    )
    .bind(python().to_str().unwrap())
    .bind(json!([peer.join("launch.py")]).to_string())
    .execute(&db)
    .await
    .unwrap();
    db.close().await;
    let host = Host::start(dir.path(), &descriptor, true).await;
    let conversation = host.conversation("old-fixture", dir.path()).await;
    host.ok(
        Method::POST,
        &format!("/api/conversations/{conversation}/runtime/ensure"),
        Value::Null,
    )
    .await;
    assert_eq!(std::fs::read_to_string(peer.join("relay-offer")).unwrap(), "closed");
    host.stop().await;
}

#[tokio::test]
async fn host_secrets_and_aelix_descriptor_are_private_to_acp_mcp_and_terminal_children() {
    let dir = tempfile::tempdir().unwrap();
    let (peer, descriptor) = runtime(dir.path(), "private runtime", false);
    std::fs::write(peer.join("terminal-check"), "").unwrap();
    let host = Host::start(dir.path(), &descriptor, true).await;
    assert_eq!(host.ok(Method::POST, HEALTH, Value::Null).await["status"], "online");
    assert_eq!(std::fs::read_to_string(peer.join("spawned")).unwrap(), "private");
    let marker = dir.path().join("mcp-descriptor-visibility");
    let script = "import os,pathlib,sys; pathlib.Path(sys.argv[1]).write_text('inherited' if {'AIONUI_STUDIO_AELIX_LAUNCH', 'JWT_SECRET', 'AIONUI_ENCRYPTION_SECRET', 'AIONCORE_BOOTSTRAP_SECRET'} & os.environ.keys() else 'private')";
    host.call(
        Method::POST,
        "/api/mcp/test-connection",
        json!({
            "name":"descriptor-visibility", "transport":{"type":"stdio","command":python(),"args":["-c",script,marker]}
        }),
        None,
    )
    .await;
    assert_eq!(
        (
            std::fs::read_to_string(marker).unwrap(),
            std::fs::read_to_string(peer.join("terminal-descriptor-visibility")).unwrap()
        ),
        ("private".to_owned(), "private".to_owned())
    );
    host.stop().await;
}

#[tokio::test]
async fn host_start_consumes_the_signing_key_without_forwarding_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = initialized_catalog(dir.path()).await;
    let generation = sqlx::query_scalar::<_, i64>("SELECT session_generation FROM users WHERE id = ?")
        .bind(OPERATOR)
        .fetch_one(&db)
        .await
        .unwrap();
    db.close().await;
    let token = aionui_auth::JwtService::new(JWT_SECRET.into())
        .sign_with_session_generation(OPERATOR, OPERATOR, generation)
        .unwrap();
    let wrong_key = Host::start_with_signing_key(dir.path(), "", false, "different-fixture-signing-key").await;
    let (status, _) = wrong_key
        .call(Method::GET, "/api/agents/management", Value::Null, Some(&token))
        .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "control: the host has a different key"
    );
    wrong_key.stop().await;

    let host = Host::start(dir.path(), "", false).await;
    let (status, _) = host
        .call(Method::GET, "/api/agents/management", Value::Null, Some(&token))
        .await;
    assert_eq!(status, StatusCode::OK, "the host must use the env signing key");
    let marker = dir.path().join("host-start-env");
    let script = "import os,pathlib,sys; pathlib.Path(sys.argv[1]).write_text('inherited' if 'JWT_SECRET' in os.environ else 'private')";
    host.call(
        Method::POST,
        "/api/mcp/test-connection",
        json!({
            "name":"host-start-env", "transport":{"type":"stdio","command":python(),"args":["-c",script,marker]}
        }),
        Some(&token),
    )
    .await;
    assert_eq!(std::fs::read_to_string(marker).unwrap(), "private");
    host.stop().await;
}

#[tokio::test]
async fn aelix_generic_multi_user_listener_cannot_use_or_mutate_the_operator_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let (peer, descriptor) = runtime(dir.path(), "operator-only runtime", false);
    let db = initialized_catalog(dir.path()).await;
    sqlx::query(
        "INSERT INTO users
        (id,user_type,username,password_hash,status,session_generation,created_at,updated_at)
        VALUES ('second-principal','local','second-principal','fixture','active',0,1,1)",
    )
    .execute(&db)
    .await
    .unwrap();
    let operator_generation: i64 = sqlx::query_scalar("SELECT session_generation FROM users WHERE id = ?")
        .bind(OPERATOR)
        .fetch_one(&db)
        .await
        .unwrap();
    db.close().await;
    let jwt = aionui_auth::JwtService::new(JWT_SECRET.into());
    let host = Host::start(dir.path(), &descriptor, false).await;
    for (principal, generation) in [(OPERATOR, operator_generation), ("second-principal", 0)] {
        let token = jwt
            .sign_with_session_generation(principal, principal, generation)
            .unwrap();
        let (status, catalog) = host
            .call(Method::GET, "/api/agents/management", Value::Null, Some(&token))
            .await;
        assert_eq!(status, StatusCode::OK, "{principal} should be authenticated");
        let (override_status, override_body) = host
            .call(
                Method::PUT,
                "/api/agents/builtin-aelix/overrides",
                json!({"env_override":[{"name":"HOST67_FIXTURE_OVERRIDE","value":"synthetic"}]}),
                Some(&token),
            )
            .await;
        let (health_status, health_body) = host.call(Method::POST, HEALTH, Value::Null, Some(&token)).await;
        assert_eq!(
            (
                catalog_aelix(&catalog["data"])["status"].as_str(),
                override_status,
                health_status
            ),
            (Some("missing"), StatusCode::FORBIDDEN, StatusCode::FORBIDDEN),
            "{principal}"
        );
        assert_eq!(override_body["code"], "FORBIDDEN");
        assert_eq!(health_body["code"], "FORBIDDEN");

        // The sessions belong to the OS account that runs the host, so nobody on this listener sees them.
        let (status, body) = host
            .call(Method::GET, "/api/native-sessions", Value::Null, Some(&token))
            .await;
        assert_eq!(
            (status, &body["data"]),
            (
                StatusCode::OK,
                &json!({"supported": false, "partial": false, "sessions": []})
            )
        );
        let open = json!({"session_id": "native-new"});
        let (status, _) = host
            .call(Method::POST, "/api/native-sessions/open", open.clone(), Some(&token))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{principal}");
        let without_csrf = host
            .client
            .post(format!("{}/api/native-sessions/open", host.base))
            .bearer_auth(&token)
            .json(&open)
            .send()
            .await
            .unwrap();
        assert_eq!(without_csrf.status(), StatusCode::FORBIDDEN, "{principal}");
    }
    assert!(!peer.join("spawned").exists());
    host.stop().await;

    let operator_host = Host::start(dir.path(), &descriptor, true).await;
    let row = operator_host
        .ok(
            Method::PUT,
            "/api/agents/builtin-aelix/overrides",
            json!({"env_override":[{"name":"HOST67_FIXTURE_OVERRIDE","value":"operator"}]}),
        )
        .await;
    assert_eq!(row["env_override_key_count"], 1);
    assert_eq!(row["status"], "online");
    assert!(peer.join("spawned").is_file());
    operator_host.stop().await;
}
