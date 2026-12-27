//! Host-side ACP session relay. Feature payloads stay opaque at this boundary.
mod feed;
mod inbound;
mod methods;
mod pending;
pub(super) use inbound::INVALID_PARAMS_STUB;
pub(crate) use inbound::PeerLines;
pub(super) use inbound::json as peer_json;
pub(super) use pending::LOCAL_TIMEOUT;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use agent_client_protocol::schema::v1::{
    ContentBlock, InitializeResponse, Meta, RequestId, SessionId, SessionNotification, SessionUpdate,
};
use aionui_api_types::{AcpExtensionDiscovery, AcpExtensionRequest, AgentMetadata};
use feed::ExtensionFeed;
use methods::Methods;
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use tokio::sync::{oneshot, watch};

use crate::protocol::events::AgentStreamEvent;

use super::byte_grants::{self, ByteGrantBinding, ReadRequest};

#[path = "acp_relay_idle_stop.rs"]
mod idle_stop;
pub use idle_stop::ManualStopWait;
use idle_stop::{IdleCancelFrame, IdleStop};

pub use super::bound_approval::is_manual_card_id;

pub const DEADLINE: Duration = Duration::from_secs(120);
pub(crate) const META_KEY: &str = "aelix/sessionRelay";
const METHOD_PREFIX: &str = "_aelix/session/";
const EXT_FRAME_LIMIT: usize = 256 * 1024;
// The pinned Preview load replay measured 16 MiB + 58 bytes. Round up
// to 32 MiB for standard framing headroom in both directions.
pub(crate) const STDIO_LINE_LIMIT: usize = 32 * 1024 * 1024;

pub(crate) fn stdio_codec(candidate: bool) -> tokio_util::codec::LinesCodec {
    if candidate {
        // LinesCodec includes the CR before removing the CRLF delimiter.
        tokio_util::codec::LinesCodec::new_with_max_length(STDIO_LINE_LIMIT + 1)
    } else {
        tokio_util::codec::LinesCodec::new()
    }
}

pub(crate) fn check_stdio_line(line: String) -> Result<String, tokio_util::codec::LinesCodecError> {
    if line.len() > STDIO_LINE_LIMIT {
        Err(tokio_util::codec::LinesCodecError::MaxLineLengthExceeded)
    } else {
        Ok(line)
    }
}

pub(crate) fn is_builtin_aelix(metadata: &AgentMetadata, studio_launch: bool) -> bool {
    studio_launch
        && crate::studio_aelix::is_catalog_entry(metadata)
        && metadata.enabled
        && !metadata.has_command_override
        && metadata.env_override_key_count == 0
}

pub fn valid_method(method: &str) -> bool {
    method.len() <= 96
        && method.strip_prefix(METHOD_PREFIX).is_some_and(|path| {
            path.split('/').all(|part| {
                let mut bytes = part.bytes();
                bytes.next().is_some_and(|c| c.is_ascii_lowercase())
                    && bytes.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            })
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayError {
    NoLiveTask,
    Unavailable,
    StaleBinding,
    MethodDenied,
    RateLimited,
    AuthorizationRevoked,
    TransportUnknown,
    BindingUnknown,
    DeadlineUnknown,
    Agent(i64),
}

pub(crate) struct RelayConnection {
    pub(crate) candidate: bool,
    pub(super) offer_host_bytes: bool,
    methods: OnceLock<Methods>,
    aelix_peer: OnceLock<bool>,
    bootstrap_prelude: Mutex<Vec<String>>,
    host_bytes: AtomicBool,
    pub(crate) approvals: Arc<super::bound_approval::BoundApprovals>,
    session: Mutex<RelaySession>,
    wire: Mutex<HashMap<RequestId, WireRequest>>,
    standard_pending: Mutex<HashMap<RequestId, pending::PendingStandard>>,
    pending_changed: tokio::sync::Notify,
    pub(super) local_incoming: OnceLock<tokio::sync::mpsc::UnboundedSender<std::io::Result<String>>>,
    input_history: Arc<AcpInputHistory>,
    rejections: inbound::Rejections,
}

struct RelaySession {
    idle_stop: Option<IdleStop>,
    open: bool,
    open_generation: u64,
    opening: Option<Opening>,
    binding: Option<LiveBinding>,
    binding_generation: watch::Sender<Option<RelayError>>,
    byte_grants: Option<Arc<ByteGrantBinding>>,
    prompt: Option<ActivePrompt>,
}

/// What the current open request carries, until its reply is admitted.
struct Opening {
    /// Gone once nobody waits for the reply any more.
    waiting: Weak<()>,
    /// Log context of the caller. The reader that admits the reply has none.
    span: tracing::Span,
    /// The nonce the reply must echo. `None` without a negotiated relay.
    binding_id: Option<String>,
    /// The session a load names; its reply does not repeat it.
    session: Option<SessionId>,
}

struct LiveBinding {
    session: SessionId,
    id: String,
    methods: Methods,
    /// Present when this binding relays agent notifications.
    feed: Option<ExtensionFeed>,
}

pub(crate) struct OpenAttempt {
    generation: u64,
    _waiting: Arc<()>,
    binding_id: Option<String>,
    approvals: Arc<super::bound_approval::BoundApprovals>,
}

impl Drop for OpenAttempt {
    fn drop(&mut self) {
        if let Some(id) = &self.binding_id {
            self.approvals.abandon_open(id);
        }
    }
}

impl RelaySession {
    fn close(&mut self, reason: RelayError) {
        if let Some(stop) = self.idle_stop.take() {
            stop.fail(reason);
        }
        if let Some(binding) = self.binding.take() {
            if let Some(feed) = binding.feed {
                feed.close();
            }
            self.binding_generation.send_replace(Some(reason));
            tracing::info!("ACP session extension binding closed");
        }
        if let Some(grants) = self.byte_grants.take() {
            grants.close();
        }
        self.open_generation += 1;
        self.open = false;
        self.opening = None;
        self.prompt = None;
    }
}

struct ActivePrompt {
    turn_id: String,
    seen: HashSet<String>,
    request_id: RequestId,
    written: bool,
    receiving_on_wire: bool,
}

/// Checks carried from authenticated admission to the first stdio write.
type DatabaseFence = dyn Fn() -> std::pin::Pin<Box<dyn Future<Output = Result<aionui_db::AcpRelayWriteFence, aionui_db::DbError>> + Send>>
    + Send
    + Sync;
type CommitFirstWrite = dyn Fn(&mut dyn FnMut()) + Send + Sync;
pub struct RelayWriteAdmission {
    pub browser: Option<aionui_common::WsSessionGuard>,
    pub deadline: tokio::time::Instant,
    commit: Box<CommitFirstWrite>,
    database_fence: Option<Box<DatabaseFence>>,
}

impl RelayWriteAdmission {
    pub fn new(
        browser: Option<aionui_common::WsSessionGuard>,
        deadline: tokio::time::Instant,
        commit: impl Fn(&mut dyn FnMut()) + Send + Sync + 'static,
    ) -> Self {
        Self {
            browser,
            deadline,
            commit: Box::new(commit),
            database_fence: None,
        }
    }

    pub fn with_database_fence<F, Fut>(mut self, acquire: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<aionui_db::AcpRelayWriteFence, aionui_db::DbError>> + Send + 'static,
    {
        self.database_fence = Some(Box::new(move || Box::pin(acquire())));
        self
    }

    pub(super) async fn acquire(&self) -> Result<Option<Box<dyn aionui_db::AcpRelayWriteLock>>, RelayError> {
        if let Some(browser) = &self.browser
            && !browser.valid()
        {
            return Err(RelayError::AuthorizationRevoked);
        }
        let Some(fence) = &self.database_fence else {
            return Ok(None);
        };
        match fence().await {
            Ok(aionui_db::AcpRelayWriteFence::Granted(lock)) => Ok(Some(lock)),
            Ok(aionui_db::AcpRelayWriteFence::StaleConversation) => Err(RelayError::StaleBinding),
            Ok(aionui_db::AcpRelayWriteFence::SessionRevoked) => Err(RelayError::AuthorizationRevoked),
            Err(_) => Err(RelayError::Unavailable),
        }
    }

    pub(super) fn commit(&self, write: &mut dyn FnMut()) {
        (self.commit)(write);
    }
}

#[derive(Default)]
pub struct AcpInputHistory {
    latest: Mutex<Option<(String, usize)>>,
}

impl AcpInputHistory {
    pub fn received(&self, turn_id: &str) -> usize {
        self.latest
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(turn, _)| turn == turn_id)
            .map_or(0, |(_, count)| *count)
    }
}

pub(super) enum IncomingFrame {
    Dialect(super::events::AcpDialectSignalKind),
    Sdk(String),
    Reverse(ReverseRequest),
}

pub(super) struct ReverseRequest {
    pub id: String,
    pub params: Option<ReadRequest>,
    pub known_method: bool,
}

pub(super) struct RelayFrame {
    pub revoked: tokio_util::sync::CancellationToken,
    pub id: RequestId,
    pub line: String,
    pub generation: u64,
    pub admission: RelayWriteAdmission,
}

pub(super) struct StandardFrame {
    pub(super) idle_cancel: Option<IdleCancelFrame>,
    pub line: String,
    pub request_id: Option<RequestId>,
    pub manual: Option<super::bound_approval::Delivery>,
}

impl StandardFrame {
    fn plain(line: String) -> Self {
        Self {
            line,
            request_id: None,
            manual: None,
            idle_cancel: None,
        }
    }
}

pub(super) enum OutgoingFrame {
    Standard(StandardFrame),
    Relay(RelayFrame),
    Drop,
}

struct WireRequest {
    deadline: tokio::time::Instant,
    manual_generation: Option<u64>,
    revoked: tokio_util::sync::CancellationToken,
    frame: Option<(Value, u64, RelayWriteAdmission)>,
    started: Arc<AtomicBool>,
    reply: oneshot::Sender<Result<Value, RelayError>>,
}

/// The raw actor line is intercepted outside the ACP SDK's payload tracing.
#[derive(Deserialize)]
struct FrameHeader<'a> {
    #[serde(default)]
    id: Option<RequestId>,
    #[serde(default, borrow)]
    method: Option<&'a RawValue>,
    #[serde(default, borrow)]
    params: Option<&'a RawValue>,
}

impl FrameHeader<'_> {
    fn method_name(&self) -> Option<String> {
        self.method.and_then(|raw| serde_json::from_str(raw.get()).ok())
    }
}

pub struct RelayCall {
    pub reply: oneshot::Receiver<Result<Value, RelayError>>,
    pub binding_generation: watch::Receiver<Option<RelayError>>,
    pub started: Arc<AtomicBool>,
}

impl RelayConnection {
    pub(crate) fn new(candidate: bool, standalone: bool) -> Self {
        Self {
            candidate,
            offer_host_bytes: candidate && standalone,
            methods: OnceLock::new(),
            aelix_peer: OnceLock::new(),
            bootstrap_prelude: Mutex::new(Vec::new()),
            host_bytes: AtomicBool::new(false),
            approvals: Arc::default(),
            session: Mutex::new(RelaySession {
                idle_stop: None,
                open: false,
                open_generation: 0,
                opening: None,
                binding: None,
                binding_generation: watch::channel(None).0,
                prompt: None,
                byte_grants: None,
            }),
            wire: Mutex::new(HashMap::new()),
            standard_pending: Mutex::new(HashMap::new()),
            pending_changed: Default::default(),
            local_incoming: OnceLock::new(),
            input_history: Arc::default(),
            rejections: Default::default(),
        }
    }

    /// Notifications need a conversation to deliver to. Only a protected
    /// standalone task has one.
    pub(super) fn offers_notifications(&self) -> bool {
        self.candidate && self.approvals.offered()
    }

    pub(crate) fn negotiate(&self, response: &InitializeResponse) {
        self.identify_peer(
            response
                .agent_info
                .as_ref()
                .is_some_and(|info| info.name == "aelix-acp"),
        );
        if !self.is_aelix_peer() && !self.candidate {
            self.standard_pending.lock().unwrap().clear();
        }
        if self.candidate
            && let Some(methods) = Methods::advertised(response, self.offers_notifications())
        {
            self.approvals.negotiate(
                response
                    .agent_capabilities
                    .meta
                    .as_ref()
                    .and_then(|meta| meta.get(super::bound_approval::META)),
            );
            let _ = self.methods.set(methods);
            self.host_bytes.store(
                self.offer_host_bytes
                    && response
                        .agent_capabilities
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.get(byte_grants::META_KEY))
                        .is_some_and(|offer| offer == &json!({"version": 1})),
                Ordering::Release,
            );
            tracing::info!("ACP session extensions negotiated");
        }
    }

    pub(super) fn is_aelix_peer(&self) -> bool {
        self.aelix_peer.get() == Some(&true)
    }

    fn identify_peer(&self, aelix: bool) {
        let _ = self.aelix_peer.set(aelix);
        self.pending_changed.notify_one();
    }

    fn peer_identified(&self) -> bool {
        self.aelix_peer.get().is_some()
    }

    pub(super) fn aelix_admission(&self) -> bool {
        self.candidate || self.is_aelix_peer()
    }

    pub(crate) fn prepare_open(&self, meta: &mut Option<Meta>, load: Option<&SessionId>) -> OpenAttempt {
        let mut session = self.session.lock().unwrap();
        self.approvals.retire();
        session.close(RelayError::BindingUnknown);
        let id = self.methods.get().map(|_| {
            let id = uuid::Uuid::new_v4().to_string();
            meta.get_or_insert_with(Meta::new)
                .insert(META_KEY.into(), json!({ "bindingId": id }));
            self.approvals.opening(&id, load);
            id
        });
        let waiting = Arc::new(());
        session.opening = Some(Opening {
            waiting: Arc::downgrade(&waiting),
            span: tracing::Span::current(),
            binding_id: id.clone(),
            session: load.cloned(),
        });
        OpenAttempt {
            generation: session.open_generation,
            _waiting: waiting,
            binding_id: id,
            approvals: self.approvals.clone(),
        }
    }

    pub(crate) fn opened(&self, session_id: SessionId, attempt: OpenAttempt, meta: Option<&Meta>) {
        self.bind(attempt.generation, Some(session_id), meta.and_then(|m| m.get(META_KEY)));
    }

    /// Apply an admitted open reply before the next line of stdout, which may
    /// already belong to the new binding.
    fn open_reply(&self, generation: u64, result: &Value) {
        let session = result["sessionId"].as_str().map(SessionId::new);
        self.bind(generation, session, result["_meta"].get(META_KEY));
    }

    /// Bind the session of one open attempt. Only its first call has effect.
    fn bind(&self, generation: u64, session_id: Option<SessionId>, echo: Option<&Value>) {
        let mut session = self.session.lock().unwrap();
        if session.open_generation != generation {
            return;
        }
        let Some(opening) = session
            .opening
            .take()
            .filter(|opening| opening.waiting.strong_count() > 0)
        else {
            return;
        };
        session.open = true;
        let _context = opening.span.enter();
        let Some(id) = opening.binding_id else { return };
        let methods = echo
            .filter(|echo| echo["bindingId"] == id.as_str())
            .and_then(|echo| self.methods.get()?.narrowed(echo));
        let (Some(session_id), Some(methods)) = (opening.session.or(session_id), methods) else {
            tracing::warn!("ACP session extension binding echo was refused");
            return;
        };
        session.binding_generation = watch::channel(None).0;
        self.approvals.opened(&id, &session_id);
        let feed = self
            .approvals
            .conversation()
            .filter(|_| !methods.notifications.is_empty())
            .map(|conversation| ExtensionFeed::new(conversation, &id));
        if self.host_bytes.load(Ordering::Acquire) {
            session.byte_grants = Some(Arc::default());
        }
        tracing::info!(notifications = feed.is_some(), "ACP session extension binding opened");
        session.binding = Some(LiveBinding {
            session: session_id,
            id,
            methods,
            feed,
        });
    }

    pub(crate) fn stop_approvals(&self) {
        let _session = self.session.lock().unwrap();
        self.approvals.stop();
    }

    pub(crate) fn invalidate(&self) {
        let mut session = self.session.lock().unwrap();
        self.approvals.retire();
        session.close(RelayError::BindingUnknown);
    }

    pub(crate) fn discovery(&self) -> Result<AcpExtensionDiscovery, RelayError> {
        let session = self.session.lock().unwrap();
        if !session.open {
            return Err(RelayError::NoLiveTask);
        }
        let live = session.binding.as_ref().ok_or(RelayError::Unavailable)?;
        Ok(AcpExtensionDiscovery {
            version: 1,
            binding_id: live.id.clone(),
            requests: live.methods.requests.clone(),
            notifications: live.methods.notifications.clone(),
            host_bytes: session.byte_grants.is_some(),
        })
    }

    pub(crate) fn binding_id(&self) -> Option<String> {
        let session = self.session.lock().unwrap();
        session.binding.as_ref().map(|live| live.id.clone())
    }

    pub(crate) fn byte_grants(&self, binding_id: &str) -> Result<Arc<ByteGrantBinding>, RelayError> {
        let session = self.session.lock().unwrap();
        let live = session.binding.as_ref().ok_or(RelayError::Unavailable)?;
        if binding_id != live.id {
            return Err(RelayError::StaleBinding);
        }
        session.byte_grants.clone().ok_or(RelayError::Unavailable)
    }

    fn reverse_request(line: &str, method: &str, id: RequestId) -> Option<ReverseRequest> {
        let id = serde_json::to_string(&id).ok()?;
        if id.len() > 64 * 1024 {
            return None;
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Envelope<'a> {
            jsonrpc: &'a str,
            #[serde(rename = "id")]
            _id: &'a RawValue,
            #[serde(rename = "method")]
            _method: &'a RawValue,
            #[serde(borrow)]
            params: &'a RawValue,
        }
        let known_method = method == byte_grants::METHOD;
        let params = if known_method && id.len() <= byte_grants::MAX_ID_BYTES && line.len() <= 64 * 1024 {
            serde_json::from_str::<Envelope>(line)
                .ok()
                .filter(|envelope| envelope.jsonrpc == "2.0")
                .and_then(|envelope| ReadRequest::parse(envelope.params))
        } else {
            None
        };
        Some(ReverseRequest {
            id,
            params,
            known_method,
        })
    }

    pub(super) fn negotiated_byte_source(&self) -> bool {
        self.host_bytes.load(Ordering::Acquire)
    }

    pub(super) fn reverse_binding(&self, request: &ReadRequest) -> Option<Arc<ByteGrantBinding>> {
        let session = self.session.lock().unwrap();
        let live = session.binding.as_ref()?;
        if live.session.0.as_ref() != request.session_id || live.id != request.binding_id {
            return None;
        }
        session.byte_grants.clone()
    }

    pub(crate) fn dispatch(
        &self,
        request: AcpExtensionRequest,
        admission: RelayWriteAdmission,
        send: impl FnOnce(&str) -> RequestId,
    ) -> Result<RelayCall, RelayError> {
        let session = self.session.lock().unwrap();
        let live = session.binding.as_ref().ok_or(RelayError::StaleBinding)?;
        if live.id != request.binding_id {
            return Err(RelayError::StaleBinding);
        }
        if !valid_method(&request.method) || !live.methods.requests.contains(&request.method) {
            return Err(RelayError::MethodDenied);
        }
        // The HTTP caller waits outside all locks and retries its authorized
        // admission. Direct callers must also fail closed at the SDK handoff.
        if session.write_wait(&request.method).is_some() {
            return Err(RelayError::Unavailable);
        }
        let mut params = json!({ "sessionId": live.session, "bindingId": live.id, "payload": request.payload });
        let (reply, receiver) = oneshot::channel();
        let started = Arc::new(AtomicBool::new(false));
        let mut wire = self.wire.lock().unwrap();
        // The transport sink takes the same lock before it writes the SDK frame.
        let id = send(&request.method);
        let manual = self
            .approvals
            .begin_operation(&id, &request.method, &mut params, admission.deadline);
        wire.insert(
            id,
            WireRequest {
                deadline: admission.deadline,
                manual_generation: manual.then_some(session.open_generation),
                revoked: Default::default(),
                frame: Some((params, session.open_generation, admission)),
                started: started.clone(),
                reply,
            },
        );
        self.pending_changed.notify_one();
        Ok(RelayCall {
            reply: receiver,
            binding_generation: session.binding_generation.subscribe(),
            started,
        })
    }

    pub(super) fn outgoing(&self, line: String) -> std::io::Result<OutgoingFrame> {
        if !self.candidate {
            return Ok(OutgoingFrame::Standard(StandardFrame::plain(line)));
        }
        let Ok(header) = serde_json::from_str::<FrameHeader>(&line) else {
            return Ok(OutgoingFrame::Standard(StandardFrame::plain(line)));
        };
        let Some(method) = header.method_name() else {
            return Ok(OutgoingFrame::Standard(StandardFrame::plain(line)));
        };
        let Some(id) = header.id.as_ref() else {
            self.observe_cancel(&method, header.params);
            return Ok(OutgoingFrame::Standard(StandardFrame::plain(line)));
        };
        if method.starts_with(METHOD_PREFIX) {
            let Some(((params, generation, admission), revoked)) = self
                .wire
                .lock()
                .unwrap()
                .get_mut(id)
                .and_then(|request| request.frame.take().map(|frame| (frame, request.revoked.clone())))
            else {
                return Ok(OutgoingFrame::Drop);
            };
            let line =
                serde_json::to_string(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
                    .map_err(std::io::Error::other)?;
            return Ok(OutgoingFrame::Relay(RelayFrame {
                revoked,
                id: id.clone(),
                line,
                generation,
                admission,
            }));
        }
        if !self.prepare_standard_write(id, &method, header.params, false) {
            return Ok(OutgoingFrame::Drop);
        }
        Ok(OutgoingFrame::Standard(StandardFrame {
            line,
            manual: None,
            idle_cancel: None,
            request_id: Some(id.clone()),
        }))
    }

    #[cfg(test)]
    pub(super) fn observe_test_request(&self, line: &str) {
        self.identify_peer(true);
        let header: FrameHeader = serde_json::from_str(line).unwrap();
        self.register_test_request(header.id.clone().unwrap(), &header.method_name().unwrap());
        assert!(self.observe_legacy_request(line));
    }

    pub(super) fn observe_legacy_request(&self, line: &str) -> bool {
        if let Ok(header) = serde_json::from_str::<FrameHeader>(line)
            && let Some(method) = header.method_name()
        {
            if let Some(id) = header.id {
                return self.prepare_standard_write(&id, &method, header.params, true);
            } else {
                self.observe_cancel(&method, header.params);
            }
        }
        true
    }

    pub(super) fn first_standard_write(
        &self,
        id: &RequestId,
        write: impl FnOnce() -> std::task::Poll<std::io::Result<usize>>,
    ) -> Option<std::task::Poll<std::io::Result<usize>>> {
        let pending = self.standard_pending.lock().unwrap();
        if self.aelix_admission()
            && pending
                .get(id)
                .is_none_or(|r| r.deadline <= tokio::time::Instant::now())
        {
            return None;
        }
        Some(write())
    }

    pub(super) fn write_standard_delimiter(
        &self,
        id: &RequestId,
        write: impl FnOnce() -> std::task::Poll<std::io::Result<usize>>,
    ) -> std::task::Poll<std::io::Result<usize>> {
        // The peer can parse the new prompt as soon as the newline reaches
        // the pipe. Order that physical write with our stdout admission,
        // including when the child responds on another thread immediately.
        let mut session = self.session.lock().unwrap();
        let mut pending = self.standard_pending.lock().unwrap();
        let result = write();
        if matches!(result, std::task::Poll::Ready(Ok(1))) {
            // Finish framing a partial write, even if cancellation won during
            // backpressure, without reopening a retired prompt's input window.
            let live = pending.get_mut(id).is_some_and(|entry| {
                entry.written = true;
                entry.deadline > tokio::time::Instant::now()
            });
            if (live || !self.aelix_admission())
                && let Some(prompt) = session.prompt.as_mut()
                && &prompt.request_id == id
            {
                prompt.written = true;
                prompt.receiving_on_wire = true;
            }
        }
        result
    }

    pub(super) fn first_write(
        &self,
        id: &RequestId,
        generation: u64,
        write: impl FnOnce() -> std::task::Poll<std::io::Result<usize>>,
    ) -> Option<std::task::Poll<std::io::Result<usize>>> {
        let session = self.session.lock().unwrap();
        if session.open_generation != generation || session.binding.is_none() {
            return None;
        }
        let mut wire = self.wire.lock().unwrap();
        let request = wire.get_mut(id)?;
        if request.revoked.is_cancelled() {
            return None;
        }
        let result = write();
        if matches!(result, std::task::Poll::Ready(Ok(bytes)) if bytes > 0) {
            request.started.store(true, Ordering::Release);
        }
        Some(result)
    }

    pub(super) fn reject_unsent(&self, id: &RequestId, error: RelayError) -> Option<String> {
        let request = self.wire.lock().unwrap().remove(id)?;
        self.approvals.end_operation(id);
        let _ = request.reply.send(Err(error));
        Some(sdk_ack(id))
    }

    pub(crate) fn input_history(&self) -> Arc<AcpInputHistory> {
        self.input_history.clone()
    }

    #[cfg(test)]
    pub(crate) fn incoming(&self, line: String) -> Option<String> {
        match self
            .admit_incoming(line, &super::acp_transcript::TranscriptCapture::default())
            .into_iter()
            .next()?
        {
            IncomingFrame::Sdk(line) => Some(line),
            IncomingFrame::Reverse(_) | IncomingFrame::Dialect(_) => None,
        }
    }

    pub(crate) fn discard_request(&self, id: &RequestId) {
        self.wire.lock().unwrap().remove(id);
        self.extension_retired(id, &Err(RelayError::TransportUnknown));
    }

    pub(crate) fn disconnected(&self) {
        {
            let mut session = self.session.lock().unwrap();
            self.approvals.retire();
            session.close(RelayError::TransportUnknown);
        }
        self.wire.lock().unwrap().clear();
        self.standard_pending.lock().unwrap().clear();
        self.bootstrap_prelude.lock().unwrap().clear();
    }

    pub(crate) fn begin_prompt<T>(&self, sid: &SessionId, turn_id: &str, send: impl FnOnce() -> (RequestId, T)) -> T {
        let mut session = self.session.lock().unwrap();
        let (request_id, result) = send();
        if session.binding.as_ref().is_some_and(|live| live.session == *sid) {
            *self.input_history.latest.lock().unwrap() = Some((turn_id.to_owned(), 0));
            session.prompt = Some(ActivePrompt {
                turn_id: turn_id.to_owned(),
                seen: HashSet::new(),
                request_id,
                written: false,
                receiving_on_wire: false,
            });
        }
        result
    }

    pub(crate) fn end_prompt(&self, turn_id: &str) {
        let mut session = self.session.lock().unwrap();
        if session.prompt.as_ref().is_some_and(|prompt| prompt.turn_id == turn_id) {
            session.prompt = None;
        }
    }

    pub(crate) fn consumed_input(&self, notification: &SessionNotification) -> Option<AgentStreamEvent> {
        let SessionUpdate::UserMessageChunk(chunk) = &notification.update else {
            return None;
        };
        let ContentBlock::Text(text) = &chunk.content else {
            return None;
        };
        let id = &chunk.message_id.as_ref()?.0;
        if id.is_empty() || text.text.is_empty() {
            return None;
        }
        let mut session = self.session.lock().unwrap();
        if session.binding.as_ref()?.session != notification.session_id {
            return None;
        }
        let prompt = session.prompt.as_mut().filter(|prompt| prompt.written)?;
        if !prompt.seen.insert(id.to_string()) {
            return None;
        }
        if let Some((_, count)) = self.input_history.latest.lock().unwrap().as_mut() {
            *count += 1;
        }
        Some(AgentStreamEvent::AcpConsumedUserInput {
            turn_id: prompt.turn_id.clone(),
            text: text.text.clone(),
        })
    }
}

fn sdk_ack(id: &RequestId) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "result": null }).to_string()
}

/// Bound nesting and check integer literals before serde converts very large
/// integers into floating-point values. Serde validates the JSON syntax.
pub fn valid_json_bounds(json: &[u8]) -> bool {
    let mut depth = 0;
    let mut quoted = false;
    let mut escaped = false;
    let mut cursor = 0;
    while let Some(&byte) = json.get(cursor) {
        cursor += 1;
        if quoted {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                quoted = false;
            }
            continue;
        }
        match byte {
            b'"' => quoted = true,
            b'[' | b'{' => {
                depth += 1;
                if depth > 32 {
                    return false;
                }
            }
            b']' | b'}' => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            b'-' | b'0'..=b'9' => {
                let first = cursor - 1;
                while json
                    .get(cursor)
                    .is_some_and(|c| matches!(c, b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'))
                {
                    cursor += 1;
                }
                let number = &json[first..cursor];
                if !number.iter().any(|c| matches!(c, b'.' | b'e' | b'E'))
                    && std::str::from_utf8(number)
                        .ok()
                        .and_then(|n| n.parse::<i64>().ok())
                        .is_none_or(|n| n.unsigned_abs() >= (1 << 53))
                {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_grant_capability_requires_a_built_in_standalone_offer() {
        let response: InitializeResponse = serde_json::from_value(json!({
            "protocolVersion": 1,
            "agentInfo": {"name": "aelix-acp", "version": "fixture"},
            "agentCapabilities": {"_meta": {
                "aelix/sessionRelay": {"version": 1, "requests": ["_aelix/session/probe"], "notifications": []},
                "aelix/hostBytes": {"version": 1}
            }}
        }))
        .unwrap();
        for standalone in [true, false] {
            let relay = RelayConnection::new(true, standalone);
            relay.negotiate(&response);
            let mut meta = None;
            let attempt = relay.prepare_open(&mut meta, None);
            relay.opened(SessionId::new("s"), attempt, meta.as_ref());
            let discovery = relay.discovery().unwrap();
            assert_eq!(discovery.requests, ["_aelix/session/probe"]);
            assert_eq!(discovery.host_bytes, standalone);
            assert_eq!(relay.byte_grants(&discovery.binding_id).is_ok(), standalone);
        }
    }

    use futures_util::StreamExt;
    use tokio_util::codec::FramedRead;

    #[tokio::test]
    async fn acp_relay_standard_stdio_line_limit_counts_bytes_without_delimiter() {
        let start = r#"{"jsonrpc":"2.0","id":9,"result":{"large":"한"#;
        let end = r#""}}"#;
        for (bytes, delimiter, accepted) in [
            (16 * 1024 * 1024 + 58, "\n", true),
            (STDIO_LINE_LIMIT - 1, "\n", true),
            (STDIO_LINE_LIMIT, "\r\n", true),
            (STDIO_LINE_LIMIT + 1, "\n", false),
            (STDIO_LINE_LIMIT + 1, "\r\n", false),
        ] {
            let mut frame = Vec::with_capacity(bytes + delimiter.len());
            frame.extend_from_slice(start.as_bytes());
            frame.resize(bytes - end.len(), b'x');
            frame.extend_from_slice(end.as_bytes());
            frame.extend_from_slice(delimiter.as_bytes());
            let mut reader = FramedRead::new(frame.as_slice(), stdio_codec(true));
            let received = reader
                .next()
                .await
                .expect("frame or size error")
                .and_then(check_stdio_line);
            assert_eq!(received.is_ok(), accepted);
            if let Ok(received) = received {
                assert_eq!(received.len(), bytes);
            }
        }
    }

    #[test]
    fn acp_relay_json_bounds_ignore_escaped_strings_and_reject_unsafe_integers() {
        assert!(valid_json_bounds(
            br#"{"text":"\\\"]}]","integer":9007199254740991,"real":1.2e47}"#
        ));
        for number in ["9007199254740992", "-9007199254740992", "99999999999999999999999"] {
            assert!(!valid_json_bounds(number.as_bytes()));
        }
        let nested = |depth| format!("{}null{}", "[".repeat(depth), "]".repeat(depth));
        assert!(valid_json_bounds(nested(32).as_bytes()));
        assert!(!valid_json_bounds(nested(33).as_bytes()));
    }
}
