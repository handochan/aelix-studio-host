//! Sessions that the builtin Aelix agent stores and Studio did not create,
//! such as those of its terminal client.
//!
//! Wire contract: aelix-acp docs/studio-integration.md, "Sessions created
//! outside ACP". No conversation owns the request, so it runs on a connection
//! of its own that ends with it.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agent_client_protocol::schema::v1::ListSessionsRequest;
use serde_json::{Map, Value};
use tokio::sync::{broadcast, mpsc};
use tracing::{info, warn};

use crate::capability::cli_process::CliAgentProcess;
use crate::error::AgentError;
use crate::protocol::acp::AcpProtocol;
use crate::protocol::acp_init_budget::{INIT_TIMEOUT_SECS, InitBudget};
use crate::registry::AgentRegistry;
use crate::studio_aelix;

const NATIVE_SESSIONS: &str = "aelix/nativeSessions";
/// Newest sessions first. Older ones stay reachable in the terminal client.
const MAX_SESSIONS: usize = 500;
/// The adapter allows its own scan 60 seconds.
const LIST_TIMEOUT: Duration = Duration::from_secs(90);
/// Several windows can ask at once. One scan answers all of them.
const REUSE_FOR: Duration = Duration::from_secs(5);
const CLOSE_GRACE: Duration = Duration::from_millis(500);

/// A session that `session/load` can open with this ID and workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeSession {
    pub id: String,
    pub title: String,
    pub workspace: String,
    /// ISO 8601 time of the last activity.
    pub updated_at: String,
}

#[async_trait::async_trait]
pub trait NativeSessionCatalog: Send + Sync {
    /// The agent that opens the listed sessions.
    fn agent_id(&self) -> &str;

    /// The newest sessions, or `None` when this user has no agent that lists them.
    async fn list(&self, user_id: &str) -> Result<Option<Arc<[NativeSession]>>, AgentError>;

    /// One session of this user's listing.
    async fn find(&self, user_id: &str, session_id: &str) -> Result<Option<NativeSession>, AgentError> {
        Ok(self
            .list(user_id)
            .await?
            .and_then(|sessions| pick(&sessions, session_id)))
    }
}

fn pick(sessions: &[NativeSession], session_id: &str) -> Option<NativeSession> {
    sessions.iter().find(|session| session.id == session_id).cloned()
}

struct Listing {
    user_id: String,
    read_at: Instant,
    sessions: Option<Arc<[NativeSession]>>,
}

/// Asks the builtin Aelix adapter for the sessions in the user's native store.
pub struct AelixSessionCatalog {
    registry: Arc<AgentRegistry>,
    last: Mutex<Option<Listing>>,
    /// One scan at a time. `last` stays readable while it runs.
    reading: tokio::sync::Mutex<()>,
}

impl AelixSessionCatalog {
    pub fn new(registry: Arc<AgentRegistry>) -> Self {
        Self {
            registry,
            last: Mutex::default(),
            reading: tokio::sync::Mutex::default(),
        }
    }

    fn from_last<T>(&self, user_id: &str, take: impl FnOnce(&Listing) -> Option<T>) -> Option<T> {
        let last = self.last.lock().unwrap();
        last.as_ref()
            .filter(|listing| listing.user_id == user_id)
            .and_then(take)
    }

    async fn read(&self, user_id: &str) -> Result<Option<Arc<[NativeSession]>>, AgentError> {
        let Some(launch) = self.registry.studio_aelix_launch(user_id) else {
            return Ok(None);
        };
        let meta = self.registry.get_for_user(user_id, studio_aelix::AGENT_ID).await?;
        let Some(meta) =
            meta.filter(|meta| meta.enabled && !meta.has_command_override && studio_aelix::is_catalog_entry(meta))
        else {
            return Ok(None);
        };
        let Some(spec) = launch.command_spec(&meta, std::env::temp_dir().to_string_lossy().into_owned()) else {
            return Ok(None);
        };
        let started = Instant::now();
        let process = CliAgentProcess::spawn_sdk(spec, false, true).await?;
        let result = tokio::time::timeout(LIST_TIMEOUT, read_sessions(&process)).await;
        if let Err(error) = process.kill(CLOSE_GRACE).await {
            warn!(error = %error, "Native session listing could not end its agent process");
        }
        let sessions = result.map_err(|_| AgentError::timeout("Aelix did not list its sessions in time"))??;
        info!(
            supported = sessions.is_some(),
            sessions = sessions.as_ref().map_or(0, |sessions| sessions.len()),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "Listed native Aelix sessions"
        );
        Ok(sessions)
    }
}

#[async_trait::async_trait]
impl NativeSessionCatalog for AelixSessionCatalog {
    fn agent_id(&self) -> &str {
        studio_aelix::AGENT_ID
    }

    async fn list(&self, user_id: &str) -> Result<Option<Arc<[NativeSession]>>, AgentError> {
        let _reading = self.reading.lock().await;
        let recent = |listing: &Listing| {
            let recent = listing.read_at.elapsed() < REUSE_FOR;
            recent.then(|| listing.sessions.clone())
        };
        if let Some(sessions) = self.from_last(user_id, recent) {
            return Ok(sessions);
        }
        let sessions = self.read(user_id).await?;
        *self.last.lock().unwrap() = Some(Listing {
            user_id: user_id.to_owned(),
            read_at: Instant::now(),
            sessions: sessions.clone(),
        });
        Ok(sessions)
    }

    /// The listing the user picked from is enough, however old it is: the
    /// agent checks the session again when it loads it.
    async fn find(&self, user_id: &str, session_id: &str) -> Result<Option<NativeSession>, AgentError> {
        let known = self.from_last(user_id, |listing| pick(listing.sessions.as_deref()?, session_id));
        if known.is_some() {
            return Ok(known);
        }
        let sessions = self.list(user_id).await?;
        Ok(sessions.and_then(|sessions| pick(&sessions, session_id)))
    }
}

async fn read_sessions(process: &CliAgentProcess) -> Result<Option<Arc<[NativeSession]>>, AgentError> {
    let (stdin, stdout) = process
        .take_stdio()
        .await
        .ok_or_else(|| AgentError::internal("Aelix started without stdio"))?;
    // No session opens here, so nothing is sent on these channels.
    let (event_tx, _events) = broadcast::channel(16);
    let (permission_tx, _permissions) = mpsc::channel(4);
    let (notification_tx, _notifications) = mpsc::channel(4);
    let connect = AcpProtocol::connect(
        stdin,
        stdout,
        event_tx,
        permission_tx,
        notification_tx,
        "native-sessions",
        None,
        InitBudget {
            timeout: Duration::from_secs(INIT_TIMEOUT_SECS),
            cold_start: false,
        },
        false,
        None,
        false,
        true,
    );
    let protocol = tokio::select! {
        biased;
        connected = connect => connected?,
        _ = process.wait_for_exit() => {
            return Err(AgentError::bad_gateway("Aelix exited before it could list its sessions"));
        }
    };
    let supported = protocol
        .agent_capabilities()
        .and_then(|capabilities| capabilities.session_capabilities.list)
        .and_then(|list| list.meta)
        .is_some_and(|meta| meta.get(NATIVE_SESSIONS).and_then(Value::as_u64) == Some(1));
    if !supported {
        return Ok(None);
    }

    let mut sessions = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let meta = Map::from_iter([(NATIVE_SESSIONS.to_owned(), Value::from(1))]);
        let page = protocol
            .list_sessions(ListSessionsRequest::new().cursor(cursor.take()).meta(meta))
            .await?;
        let read = page.sessions.len();
        sessions.extend(page.sessions.into_iter().filter_map(|session| {
            Some(NativeSession {
                id: session.session_id.to_string(),
                title: session.title.unwrap_or_default(),
                // A path this process cannot name cannot become a workspace.
                workspace: session.cwd.to_str()?.to_owned(),
                updated_at: session.updated_at.unwrap_or_default(),
            })
        }));
        sessions.truncate(MAX_SESSIONS);
        cursor = page.next_cursor;
        if cursor.is_none() || read == 0 || sessions.len() == MAX_SESSIONS {
            return Ok(Some(sessions.into()));
        }
    }
}
