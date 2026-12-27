//! ACP protocol layer: SDK integration for JSON-RPC communication.
//!
//! This module owns the `agent-client-protocol` SDK connection. It provides
//! typed async methods for all ACP operations (wrappers around the SDK's
//! `send_request` / `send_notification`) plus dedicated handlers for the
//! notifications and permission requests the CLI sends back.
//!
//! # Concurrency model
//!
//! We follow the SDK's documented best practice (see
//! `jsonrpc::Builder` "Event Loop and Concurrency" and
//! `jsonrpc::SentRequest::block_task` doc comments): `connect_with` runs the
//! SDK background actors on a dedicated tokio task; its `main_fn` completes
//! the `initialize` handshake, hands the resulting [`ConnectionTo<Agent>`] out
//! to this struct, and then parks on a shutdown oneshot until
//! [`AcpProtocol`] is dropped. The connection handle is `Clone + Send` and
//! is used directly by every method — outgoing requests / notifications go
//! through the SDK's own outgoing actor, so they are naturally concurrent.
//! No hand-rolled command channel is involved.
//!
//! This is what makes `session/cancel` preempt an in-flight `session/prompt`:
//! both requests are just `send_request` / `send_notification` calls on the
//! shared connection, each awaited in its own caller task.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::schema::v1::{
    AGENT_METHOD_NAMES, AuthenticateResponse, ClientCapabilities, ClientNotification, ClientSessionCapabilities,
    CloseSessionResponse, CreateTerminalRequest, CreateTerminalResponse, ForkSessionResponse, Implementation,
    InitializeRequest, KillTerminalRequest, KillTerminalResponse, LoadSessionResponse, PromptResponse,
    ReleaseTerminalRequest, ReleaseTerminalResponse, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, ResumeSessionResponse, SelectedPermissionOutcome, SessionConfigOptionsCapabilities,
    SessionId, SessionNotification, SetSessionConfigOptionResponse, SetSessionModeResponse, TerminalExitStatus,
    TerminalOutputRequest, TerminalOutputResponse, WaitForTerminalExitRequest, WaitForTerminalExitResponse,
};
use agent_client_protocol::{
    Agent, Client, ConnectionTo, Lines, Responder, UntypedMessage, on_receive_notification, on_receive_request,
};
use futures_util::{Sink, SinkExt, StreamExt, TryStreamExt};
use tokio::process::ChildStdout;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::codec::{FramedRead, FramedWrite, LinesCodec};
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::instrument::WithSubscriber;
use tracing::{debug, info, warn};

use crate::protocol::acp_init_budget::InitBudget;
use crate::protocol::acp_relay::{self, RelayCall, RelayConnection, RelayError, RelayWriteAdmission};
use crate::protocol::acp_transcript::{self, CaptureGuard, HiddenInputStage, ReplayStage, Snapshot, TranscriptCapture};
use crate::protocol::error::AcpError;
use crate::protocol::events::{self as stream_event, AgentStreamEvent};
use crate::protocol::sdk_tracing::{self, without_sdk_diagnostics};

use agent_client_protocol::schema::v1::{
    AgentCapabilities, AuthMethod, AuthenticateRequest, CancelNotification, CloseSessionRequest, ExtNotification,
    ForkSessionRequest, InitializeResponse, ListSessionsRequest, ListSessionsResponse, LoadSessionRequest,
    NewSessionRequest, NewSessionResponse, PromptRequest, ResumeSessionRequest, SetSessionConfigOptionRequest,
    SetSessionModeRequest,
};

/// Method name of the legacy model-selection RPC. The typed request/response
/// pair was removed from the SDK (model selection moved to session config
/// options), but old-camp agents still implement the method, so the frame is
/// sent untyped. See `manager::acp::legacy_session_model` for the state DTOs.
const LEGACY_SESSION_SET_MODEL_METHOD: &str = "session/set_model";

/// Params frame for the legacy `session/set_model` request.
fn build_legacy_set_model_params(session_id: &str, model_id: &str) -> serde_json::Value {
    serde_json::json!({ "sessionId": session_id, "modelId": model_id })
}

/// Timeout for the short config/mode/model RPCs (seconds). Intentionally
/// shorter than every `initialize` budget in [`acp_init_budget`]; a
/// dropped/absent response self-heals via retry.
const CONFIG_RPC_TIMEOUT_SECS: u64 = 10;

/// How long a prompt, or a selection that its turn needs, waits behind notice
/// turns. ACP ends a turn after ten minutes itself.
pub(crate) const PROMPT_HOLD: std::time::Duration = std::time::Duration::from_secs(600);
/// ACP answers this while a turn holds the session.
pub(crate) const SESSION_BUSY: i32 = -32000;

/// Client identity reported in the ACP `initialize` handshake (`clientInfo`).
///
/// Always send non-empty name/version: regression protection for upstream #3326.
/// Mistral Vibe forwards these fields as `client_name` / `client_version` in
/// entrypoint metadata (verified: mistralai/mistral-vibe v2.4.2,
/// vibe/acp/acp_agent_loop.py:206-212, `_build_entrypoint_metadata`).
/// Source: https://github.com/mistralai/mistral-vibe/blob/v2.4.2/vibe/acp/acp_agent_loop.py#L206-L212
/// Implementation metadata, with a programmatic name and version.
/// Verified: agent-client-protocol-schema-1.5.0/src/v1/agent.rs (`Implementation`).
const ACP_CLIENT_NAME: &str = "aelix-studio-host";
const ACP_CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AcpConnectionPhase {
    Starting,
    Initializing,
    Ready,
    ShuttingDown,
}

/// This marker can enter the SDK only from the Host's local completion stream.
fn local_request_timeout(error: &agent_client_protocol::Error) -> bool {
    i32::from(error.code) == -32603 && error.data.as_ref().is_some_and(|d| d[acp_relay::LOCAL_TIMEOUT] == true)
}

/// Build the ACP `initialize` request with this host's implementation metadata.
fn build_initialize_request() -> InitializeRequest {
    // Advertised client services:
    // - terminal: full `terminal/*` suite backed by TerminalRegistry —
    //   delegated commands run in OUR process tree (live output, per-command
    //   kill, audit logging). Adoption probed 2026-08-05: codebuddy/grok/omp.
    // - session.config_options: we already consume `config_option_update`
    //   and render the options UI; declaring it stops strictly-capability-
    //   gated agents from withholding their config options.
    // fs stays undeclared (P2).
    let mut session_caps = ClientSessionCapabilities::default();
    session_caps.config_options = Some(SessionConfigOptionsCapabilities::default());
    let mut caps = ClientCapabilities::default();
    caps.terminal = true;
    caps.session = Some(session_caps);
    caps.meta = Some(serde_json::Map::from_iter([(
        acp_transcript::META.into(),
        serde_json::json!({ "version": 1, "pages": 1 }),
    )]));
    InitializeRequest::new(ProtocolVersion::LATEST)
        .client_info(Implementation::new(ACP_CLIENT_NAME, ACP_CLIENT_VERSION))
        .client_capabilities(caps)
}

/// A pending permission request from the agent, awaiting user decision.
pub struct PermissionRequest {
    /// Raw ACP permission request as defined by the SDK schema.
    pub request: RequestPermissionRequest,
    /// Channel to send the user's decision back to the SDK responder.
    pub response_tx: oneshot::Sender<PermissionDecision>,
}

/// User's decision on a permission request.
pub enum PermissionDecision {
    /// User selected a permission option.
    Selected { option_id: String },
    /// User cancelled (rejected) the request.
    Cancelled,
}

/// ACP protocol handle: wraps the SDK connection and provides typed operations.
///
/// All request methods are thin wrappers over `connection.send_request(...)
/// .block_task().await` — safe because each caller runs in its own tokio
/// task, separate from the SDK background actors spawned by `connect_with`.
pub struct AcpProtocol {
    /// SDK connection handle. Cheap to clone (channel senders only) and
    /// shared by every method. Kept alive by the background task parked
    /// on `shutdown_rx` in `connect_with`'s `main_fn`.
    connection: ConnectionTo<Agent>,
    /// Signal sent on explicit shutdown or `Drop` to make `main_fn` return.
    shutdown_tx: Mutex<Option<oneshot::Sender<()>>>,
    stdin_closed: CancellationToken,
    /// Flipped to `false` when the background task exits. Used by
    /// [`Self::is_connected`] as a fast synchronous check.
    alive: Arc<AtomicBool>,
    /// Cached initialize response from the ACP handshake.
    initialize_response: Arc<RwLock<Option<InitializeResponse>>>,
    /// Set to `true` for the duration of a `session/load` request so that
    /// the SDK notification handler skips broadcasting the CLI's historical
    /// `session/update` replay to the UI event channel. The flag does NOT
    /// affect `notification_tx` — internal session aggregate updates keep
    /// flowing so metadata like `available_commands_update` still reaches
    /// `event_tracker`.
    ///
    /// Owned by the outer struct; an `Arc` clone is captured by the SDK
    /// background task's `on_receive_notification` closure.
    replay_suppression: Arc<AtomicBool>,
    pub(crate) transcript: Arc<TranscriptCapture>,
    /// Client-hosted terminals for this connection (ACP `terminal/*`).
    /// Shared with the SDK background task's request handlers; torn down
    /// (all processes killed) when the protocol drops.
    terminal_registry: Arc<crate::terminal::TerminalRegistry>,
    relay: Arc<RelayConnection>,
    private_peer_diagnostics: bool,
}

#[allow(dead_code)] // Full ACP method set; some methods await wiring (fork, close, list, auth, ext).
impl AcpProtocol {
    /// Connect to a running CLI process and execute the ACP initialize handshake.
    ///
    /// Takes ownership of the child's stdin/stdout (from [`CliAgentProcess::take_stdio`]).
    /// Spawns the SDK background task for JSON-RPC message routing.
    /// Returns after the initialize handshake completes successfully.
    ///
    /// `init_budget` bounds the handshake. It is passed in rather than read
    /// here because only the caller knows whether this launch still has to
    /// install its package — see [`crate::protocol::acp_init_budget`].
    #[allow(clippy::too_many_arguments)]
    pub async fn connect(
        stdin: crate::capability::cli_process::AgentStdin,
        stdout: ChildStdout,
        event_tx: broadcast::Sender<AgentStreamEvent>,
        permission_tx: mpsc::Sender<PermissionRequest>,
        notification_tx: mpsc::Sender<SessionNotification>,
        terminal_label: &str,
        terminal_cwd: Option<std::path::PathBuf>,
        init_budget: InitBudget,
        relay_candidate: bool,
        approval_context: Option<super::bound_approval::ApprovalContext>,
        standalone: bool,
        private_peer_diagnostics: bool,
    ) -> Result<Self, AcpError> {
        let alive = Arc::new(AtomicBool::new(true));
        let mut relay = RelayConnection::new(relay_candidate, standalone);
        if relay_candidate && standalone {
            relay.approvals = Arc::new(super::bound_approval::BoundApprovals::new(approval_context));
        }
        let relay = Arc::new(relay);
        let private_peer_diagnostics = private_peer_diagnostics || relay.offer_host_bytes;
        let replay_suppression = Arc::new(AtomicBool::new(false));
        let transcript = Arc::new(TranscriptCapture::default());
        let terminal_registry = Arc::new(crate::terminal::TerminalRegistry::new(terminal_label, terminal_cwd));
        let started_at = std::time::Instant::now();
        log_acp_initialize_start(init_budget);

        // Signals from the background task:
        // - `init_tx`: initialize handshake result (with possible SDK error)
        // - `ready_tx`: connection handle once init succeeded; if init fails
        //   this oneshot is dropped and the caller observes `NotConnected`
        let (init_tx, init_rx) = oneshot::channel::<Result<InitializeResponse, AcpError>>();
        let (ready_tx, ready_rx) = oneshot::channel::<ConnectionTo<Agent>>();

        // Signal from us → background task telling `main_fn` to return,
        // which triggers a clean SDK shutdown.
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let stdin_closed = CancellationToken::new();

        tokio::spawn(run_sdk_background(
            stdin,
            stdout,
            event_tx,
            permission_tx,
            notification_tx,
            init_tx,
            ready_tx,
            shutdown_rx,
            Arc::clone(&alive),
            Arc::clone(&replay_suppression),
            Arc::clone(&transcript),
            Arc::clone(&terminal_registry),
            Arc::clone(&relay),
            private_peer_diagnostics,
            init_budget.timeout,
            stdin_closed.clone().drop_guard(),
        ));

        // Wait for init to complete with timeout.
        let init_response = match tokio::time::timeout(init_budget.timeout, init_rx).await {
            Ok(Ok(Ok(response))) => {
                log_acp_initialize_success(started_at.elapsed().as_millis() as u64);
                response
            }
            Ok(Ok(Err(err))) => {
                log_acp_initialize_failed("agent_error", started_at.elapsed().as_millis() as u64);
                return Err(err);
            }
            Ok(Err(_)) => {
                log_acp_initialize_failed("channel_dropped", started_at.elapsed().as_millis() as u64);
                return Err(AcpError::Disconnected {
                    exit_code: None,
                    signal: None,
                    stderr: "Init channel dropped".into(),
                });
            }
            Err(_) => {
                log_acp_initialize_failed("timeout", started_at.elapsed().as_millis() as u64);
                return Err(AcpError::InitTimeout {
                    timeout_secs: init_budget.timeout.as_secs(),
                });
            }
        };

        // `ready_rx` should resolve almost immediately after init_tx fires.
        let connection = ready_rx.await.map_err(|_| AcpError::NotConnected)?;

        Ok(Self {
            connection,
            shutdown_tx: Mutex::new(Some(shutdown_tx)),
            stdin_closed,
            alive,
            initialize_response: Arc::new(RwLock::new(Some(init_response))),
            replay_suppression,
            transcript,
            terminal_registry,
            relay,
            private_peer_diagnostics,
        })
    }

    pub fn initialize_response(&self) -> Option<InitializeResponse> {
        self.initialize_response.read().unwrap().clone()
    }

    pub(crate) fn private_peer_diagnostics(&self) -> bool {
        self.private_peer_diagnostics
    }

    fn map_sdk_error(&self, error: agent_client_protocol::Error, method: &str) -> AcpError {
        if self.relay.aelix_admission() && local_request_timeout(&error) {
            return if method == AGENT_METHOD_NAMES.session_prompt {
                AcpError::PromptOutcomeUnknown
            } else {
                AcpError::RequestTimeout {
                    method: method.to_owned(),
                    timeout_secs: acp_relay::DEADLINE.as_secs(),
                }
            };
        }
        let response = self.initialize_response.read().unwrap();
        let agent_name = response
            .as_ref()
            .and_then(|r| r.agent_info.as_ref())
            .map(|info| info.name.as_str());
        let error = AcpError::from_sdk_for_agent(error, method, agent_name);
        if self.relay.negotiated_byte_source() {
            error.without_remote_detail(method)
        } else {
            error
        }
    }

    /// Client-hosted terminals of this connection (for UI queries / kill).
    pub fn terminal_registry(&self) -> Arc<crate::terminal::TerminalRegistry> {
        Arc::clone(&self.terminal_registry)
    }

    pub fn agent_capabilities(&self) -> Option<AgentCapabilities> {
        self.initialize_response().map(|response| response.agent_capabilities)
    }

    pub fn auth_methods(&self) -> Option<Vec<AuthMethod>> {
        self.initialize_response().map(|response| response.auth_methods)
    }

    /// Create a new ACP session.
    ///
    /// Returns the typed response plus the raw top-level `models` value when
    /// the agent sent one: the legacy session-model state is no longer part
    /// of the typed schema, but old-camp agents still include it, so the
    /// response is received untyped and the key captured before typed
    /// parsing (typed parsing alone would silently drop it).
    pub async fn new_session(
        &self,
        mut req: NewSessionRequest,
    ) -> Result<(NewSessionResponse, Option<serde_json::Value>), AcpError> {
        let nonce = self.relay.prepare_open(&mut req.meta, None);
        let (response, models) = self
            .send_request_capturing_legacy_models(req, AGENT_METHOD_NAMES.session_new, &nonce, None)
            .await?;
        let response: NewSessionResponse = response;
        self.transcript.set_session(
            response.session_id.clone(),
            self.supports_session_transcript(response.meta.as_ref()),
        );
        self.relay
            .opened(response.session_id.clone(), nonce, response.meta.as_ref());
        Ok((response, models))
    }

    /// Load an existing session, suppressing historical UI events. A v1
    /// replay becomes available to storage only after its completed response.
    pub async fn load_session(
        &self,
        mut req: LoadSessionRequest,
    ) -> Result<(LoadSessionResponse, Option<serde_json::Value>, Option<Snapshot>), AcpError> {
        let _guard = ReplaySuppressionGuard::new(&self.replay_suppression);
        let nonce = self.relay.prepare_open(&mut req.meta, Some(&req.session_id));
        let sid = req.session_id.clone();
        let replay = if self.supports_transcript() {
            self.transcript.begin_load(sid.clone())
        } else {
            None
        };
        let (response, models) = self
            .send_request_capturing_legacy_models(req, AGENT_METHOD_NAMES.session_load, &nonce, replay.as_ref())
            .await?;
        let response: LoadSessionResponse = response;
        let capable = self.supports_session_transcript(response.meta.as_ref());
        self.transcript.set_session(sid.clone(), capable);
        self.relay.opened(sid, nonce, response.meta.as_ref());
        let snapshot = if let Some(stage) = replay.and_then(CaptureGuard::take).filter(|_| capable) {
            match stage.finish(response.meta.as_ref()) {
                Ok(snapshot) => snapshot,
                Err(reason) => {
                    warn!(reason, "ACP transcript replay kept the prior conversation history");
                    None
                }
            }
        } else {
            None
        };
        Ok((response, models, snapshot))
    }

    fn supports_transcript(&self) -> bool {
        self.initialize_response
            .read()
            .unwrap()
            .as_ref()
            .is_some_and(|response| {
                acp_transcript::version_one(response.agent_capabilities.meta.as_ref(), acp_transcript::META)
            })
    }

    fn supports_session_transcript(&self, meta: Option<&agent_client_protocol::schema::v1::Meta>) -> bool {
        self.supports_transcript() && acp_transcript::version_one(meta, acp_transcript::CAPABILITY)
    }

    /// Messages in front of `entry_id`, which a replay of a long session left out.
    pub(crate) async fn transcript_page(
        &self,
        session_id: &str,
        entry_id: &str,
    ) -> Result<acp_transcript::Page, AcpError> {
        let method = acp_transcript::PAGE;
        let params = serde_json::json!({"sessionId": session_id, "beforeEntryId": entry_id});
        let request = UntypedMessage::new(method, params).map_err(|e| self.map_sdk_error(e, method))?;
        let page: serde_json::Value = self.send_request(request, method).await?;
        serde_json::from_value(page).map_err(|_| AcpError::ProtocolParseError {
            message: format!("Invalid {method} response"),
        })
    }

    /// Fork an existing ACP session into a new session.
    pub async fn fork_session(&self, mut req: ForkSessionRequest) -> Result<ForkSessionResponse, AcpError> {
        let nonce = self.relay.prepare_open(&mut req.meta, None);
        let method = AGENT_METHOD_NAMES.session_fork;
        let response = self
            .send_registered(req, method, |send| self.relay.start_open(method, &nonce, send))
            .await?;
        self.transcript.set_session(
            response.session_id.clone(),
            self.supports_session_transcript(response.meta.as_ref()),
        );
        self.relay
            .opened(response.session_id.clone(), nonce, response.meta.as_ref());
        Ok(response)
    }

    /// Resume an existing ACP session.
    pub async fn resume_session(&self, req: ResumeSessionRequest) -> Result<ResumeSessionResponse, AcpError> {
        self.send_request(req, AGENT_METHOD_NAMES.session_resume).await
    }

    /// Close an ACP session. While a turn holds it, ACP refuses and the session
    /// goes on, so its binding ends only with an accepted close.
    pub async fn close_session(&self, req: CloseSessionRequest) -> Result<CloseSessionResponse, AcpError> {
        let session = req.session_id.clone();
        let response = self.send_request(req, AGENT_METHOD_NAMES.session_close).await?;
        self.relay.invalidate();
        self.transcript.set_session(session, false);
        Ok(response)
    }

    /// Send a prompt to the agent in an active session.
    ///
    /// Blocks until the agent returns a `PromptResponse` (turn completed).
    /// Streaming events arrive via the `event_tx` broadcast channel.
    pub async fn prompt(
        &self,
        req: PromptRequest,
        turn_id: Option<&str>,
        hidden: Option<&CaptureGuard<'_, HiddenInputStage>>,
        gate: &crate::types::TurnDispatch,
    ) -> Result<Option<PromptResponse>, AcpError> {
        if !self.relay.candidate {
            return self.prompt_once(req, turn_id, hidden, gate).await;
        }
        // ACP refuses a prompt while a notice turn holds the session, before
        // it does anything with it. So the prompt waits here, and goes again
        // if a wake was faster.
        let deadline = tokio::time::Instant::now() + PROMPT_HOLD;
        loop {
            let Some(wakes) = self.notice_turns_over(&req.session_id, deadline, gate).await? else {
                return Ok(None);
            };
            let result = self.prompt_once(req.clone(), turn_id, hidden, gate).await;
            let refused = matches!(result, Err(AcpError::ApplicationError { code: SESSION_BUSY, .. }));
            if !refused || !self.woken_since(&req.session_id, wakes) {
                return result;
            }
            info!(turn_id, "The prompt goes again after a notice turn that came first");
        }
    }

    /// Wait until no notice turn holds the session. The number of wakes so far
    /// tells [`Self::woken_since`] later whether another one came first. `None`
    /// after a Stop.
    pub(crate) async fn notice_turns_over(
        &self,
        sid: &SessionId,
        deadline: tokio::time::Instant,
        gate: &crate::types::TurnDispatch,
    ) -> Result<Option<u64>, AcpError> {
        match self.relay.notice_turns_over(sid, deadline, || gate.is_stopped()).await {
            acp_relay::Hold::Over(wakes) => Ok(Some(wakes)),
            acp_relay::Hold::Stopped => Ok(None),
            acp_relay::Hold::TooLong => Err(AcpError::ApplicationError {
                code: SESSION_BUSY,
                message: "Session is busy".into(),
                data: None,
            }),
        }
    }

    pub(crate) fn woken_since(&self, sid: &SessionId, wakes: u64) -> bool {
        self.relay.woken_since(sid, wakes)
    }

    async fn prompt_once(
        &self,
        req: PromptRequest,
        turn_id: Option<&str>,
        hidden: Option<&CaptureGuard<'_, HiddenInputStage>>,
        gate: &crate::types::TurnDispatch,
    ) -> Result<Option<PromptResponse>, AcpError> {
        // A failure observed before handing the prompt to the SDK retains the
        // existing retry policy. After handoff there is no delivery receipt:
        // connection loss cannot prove that the agent did not execute it.
        self.ensure_connected()?;
        // Hold a prompt behind a protected idle Stop on this binding. An
        // unconfirmed outcome is a host refusal: nothing reaches the agent.
        if let Some(stop) = self.relay.prompt_stop_wait(&req.session_id) {
            let settled = stop.wait().await;
            if gate.is_stopped() {
                return Ok(None);
            }
            if let Err(reason) = settled {
                tracing::warn!(?reason, "Prompt refused after an unconfirmed protected Stop");
                return Err(AcpError::CancellationUnconfirmed);
            }
        }
        let method = AGENT_METHOD_NAMES.session_prompt;
        if !self.private_peer_diagnostics() {
            log_client_request(method, &json_str(&req));
        }
        let sid = req.session_id.clone();
        let send = || {
            if let Some(hidden) = hidden {
                hidden.register(|| {
                    let sent = self
                        .relay
                        .start_standard(method, || without_sdk_diagnostics(|| self.connection.send_request(req)));
                    (sent.id().clone(), sent)
                })
            } else {
                self.relay
                    .start_standard(method, || without_sdk_diagnostics(|| self.connection.send_request(req)))
            }
        };
        let rsp = if let Some(turn_id) = turn_id.filter(|_| self.relay.candidate) {
            let (tx, rx) = oneshot::channel();
            let relay = self.relay.clone();
            let turn_id = turn_id.to_owned();
            let reply_turn = turn_id.clone();
            let Some(registered) = gate.handoff(|| {
                self.relay.begin_prompt(&sid, &turn_id, || {
                    let sent = send();
                    let id = sent.id().clone();
                    let registered = sent.on_receiving_result(async move |result| {
                        relay.end_prompt(&reply_turn);
                        let _ = tx.send(result);
                        Ok(())
                    });
                    (id, registered)
                })
            }) else {
                return Ok(None);
            };
            let result = match registered {
                Ok(()) => rx
                    .await
                    .unwrap_or_else(|_| Err(agent_client_protocol::Error::internal_error())),
                Err(error) => Err(error),
            };
            self.relay.end_prompt(&turn_id);
            result
        } else {
            let Some(sent) = gate.handoff(send) else {
                return Ok(None);
            };
            sent.block_task().await
        };
        self.relay.log_settlement(method);
        // Only Aelix admission sets Host deadlines; elsewhere the marker is
        // peer data, as in map_sdk_error.
        if self.relay.aelix_admission()
            && let Err(error) = &rsp
            && local_request_timeout(error)
        {
            // The Host deadline settled the prompt locally. Stop the turn at
            // the peer as well; its late result is dropped at admission.
            // `cancel` sends without SDK diagnostics.
            self.cancel(CancelNotification::new(sid.clone()));
        }
        if !self.private_peer_diagnostics() {
            log_agent_response(method, &json_or_err(&rsp));
        }
        rsp.map(Some).map_err(|err| {
            let transport_closed = agent_client_protocol::is_incoming_transport_closed(&err) || !self.is_connected();
            self.map_sdk_error(err, method).after_prompt_dispatch(transport_closed)
        })
    }

    /// Cancel the current prompt in a session (fire-and-forget notification).
    pub fn cancel(&self, notification: CancelNotification) {
        if !self.is_connected() {
            return;
        }
        if !self.private_peer_diagnostics() {
            log_client_notify(AGENT_METHOD_NAMES.session_cancel, &json_str(&notification));
        }
        let _ = without_sdk_diagnostics(|| self.connection.send_notification(notification));
    }

    /// Set the session mode.
    ///
    /// Bounded by `CONFIG_RPC_TIMEOUT_SECS`: a dropped or never-arriving
    /// response returns `AcpError::RequestTimeout` instead of hanging forever
    /// (see ELECTRON-3MS). Unlike `session/prompt`/`session/load`, this is a
    /// short config RPC, so the timeout does not truncate a long-running turn.
    /// The timeout is applied via [`Self::send_config_request`], which keeps the
    /// in-flight SDK request alive on timeout (see that method for why).
    pub async fn set_mode(&self, req: SetSessionModeRequest) -> Result<SetSessionModeResponse, AcpError> {
        self.send_config_request(
            req,
            AGENT_METHOD_NAMES.session_set_mode,
            std::time::Duration::from_secs(CONFIG_RPC_TIMEOUT_SECS),
        )
        .await
    }

    /// Set the session model via the legacy `session/set_model` RPC, sent as
    /// an untyped frame (the typed pair no longer exists in the SDK).
    ///
    /// Bounded by `CONFIG_RPC_TIMEOUT_SECS`; see [`Self::set_mode`].
    pub async fn set_model(&self, session_id: &str, model_id: &str) -> Result<(), AcpError> {
        let req = UntypedMessage::new(
            LEGACY_SESSION_SET_MODEL_METHOD,
            build_legacy_set_model_params(session_id, model_id),
        )
        .map_err(|e| self.map_sdk_error(e, LEGACY_SESSION_SET_MODEL_METHOD))?;
        self.send_config_request(
            req,
            LEGACY_SESSION_SET_MODEL_METHOD,
            std::time::Duration::from_secs(CONFIG_RPC_TIMEOUT_SECS),
        )
        .await
        .map(|_ack: serde_json::Value| ())
    }

    /// Set a session config option.
    ///
    /// Bounded by `CONFIG_RPC_TIMEOUT_SECS`; see [`Self::set_mode`].
    pub async fn set_config_option(
        &self,
        req: SetSessionConfigOptionRequest,
    ) -> Result<SetSessionConfigOptionResponse, AcpError> {
        self.send_config_request(
            req,
            AGENT_METHOD_NAMES.session_set_config_option,
            std::time::Duration::from_secs(CONFIG_RPC_TIMEOUT_SECS),
        )
        .await
    }

    /// List sessions, optionally filtered by working directory.
    pub async fn list_sessions(&self, req: ListSessionsRequest) -> Result<ListSessionsResponse, AcpError> {
        self.send_request(req, AGENT_METHOD_NAMES.session_list).await
    }

    /// Authenticate with the agent using a previously advertised auth method.
    pub async fn authenticate(&self, req: AuthenticateRequest) -> Result<AuthenticateResponse, AcpError> {
        self.send_request(req, AGENT_METHOD_NAMES.authenticate).await
    }

    pub fn relay_discovery(&self) -> Result<aionui_api_types::AcpExtensionDiscovery, RelayError> {
        if !self.is_connected() {
            return Err(RelayError::NoLiveTask);
        }
        self.relay.discovery()
    }

    pub(crate) fn byte_grants(&self, binding: &str) -> Result<Arc<super::byte_grants::ByteGrantBinding>, RelayError> {
        if !self.is_connected() {
            return Err(RelayError::NoLiveTask);
        }
        self.relay.byte_grants(binding)
    }

    pub fn relay_dispatch(
        &self,
        request: aionui_api_types::AcpExtensionRequest,
        admission: RelayWriteAdmission,
    ) -> Result<RelayCall, RelayError> {
        if !self.is_connected() {
            return Err(RelayError::StaleBinding);
        }
        let mut sent = None;
        let mut call = self.relay.dispatch(request, admission, |method| {
            // The SDK allocates and owns the ID. Sensitive params are inserted
            // at the wire sink, after the SDK's outgoing tracing.
            let request = UntypedMessage::new(method, serde_json::json!({})).expect("empty JSON object");
            let sdk_request = without_sdk_diagnostics(|| self.connection.send_request(request));
            let id = sdk_request.id().clone();
            sent = Some(sdk_request);
            id
        })?;
        let sent = sent.expect("dispatched SDK request");
        debug!("ACP session extension queued");
        let (reply_tx, reply_rx) = oneshot::channel();
        let wire_reply = std::mem::replace(&mut call.reply, reply_rx);
        let relay = self.relay.clone();
        tokio::spawn(async move {
            let id = sent.id().clone();
            // Retain the budget until the SDK has actually reclaimed its
            // pending ID, including when a standard update holds dispatch.
            let result = if sent.block_task().await.is_ok() {
                wire_reply.await.unwrap_or(Err(RelayError::TransportUnknown))
            } else {
                relay.discard_request(&id);
                Err(RelayError::TransportUnknown)
            };
            relay.log_settlement("extension");
            let _ = reply_tx.send(result);
        });
        Ok(call)
    }

    pub fn relay_input_history(&self) -> Arc<acp_relay::AcpInputHistory> {
        self.relay.input_history()
    }

    pub(crate) fn relay_binding(&self) -> Option<String> {
        self.relay.binding_id()
    }

    pub(crate) fn relay_subscribe(
        &self,
        binding: &str,
        conn: aionui_realtime::ConnectionId,
        queue: &Arc<aionui_realtime::ScopedQueue>,
    ) -> Result<(), RelayError> {
        if !self.is_connected() {
            return Err(RelayError::NoLiveTask);
        }
        self.relay.subscribe(binding, conn, queue)
    }

    pub(crate) fn relay_unsubscribe(&self, binding: &str, conn: aionui_realtime::ConnectionId) {
        self.relay.unsubscribe(binding, conn);
    }

    pub(crate) fn relay_subscribers(&self) -> Option<acp_relay::Subscribers> {
        self.relay.subscribers()
    }

    pub(crate) fn take_notice_turns(&self) -> Option<mpsc::UnboundedReceiver<acp_relay::NoticeTurn>> {
        self.relay.take_notice_turns()
    }

    pub(crate) fn runs_notice_turn(&self) -> bool {
        self.relay.runs_notice_turn()
    }

    pub(crate) fn stop_notice_turn(&self, turn_id: &str) -> bool {
        let Some(session) = self.relay.notice_session(turn_id) else {
            return false;
        };
        self.cancel(CancelNotification::new(session));
        self.relay.cancel_questions();
        true
    }

    pub(crate) fn questions(&self) -> Vec<(aionui_api_types::PendingConfirmation, bool)> {
        self.relay.questions()
    }

    pub(crate) fn cancel_questions(&self) {
        self.relay.cancel_questions();
    }

    pub(crate) fn answer_question(
        &self,
        id: &str,
        call_id: &str,
        option: &str,
        admission: acp_relay::RelayWriteAdmission,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<(), RelayError>>, RelayError> {
        self.relay.answer_question(id, call_id, option, admission)
    }

    pub(crate) fn background_work(&self) -> usize {
        self.relay.background_work()
    }

    pub(crate) fn only_children_run(&self) -> Option<String> {
        self.relay.only_children_run()
    }

    pub(crate) fn children_listed(&self, binding: &str, epoch: &str, running: &std::collections::HashSet<String>) {
        self.relay.children_listed(binding, epoch, running);
    }

    /// When the relay last delivered something, which counts as activity of
    /// an agent whose children work between turns.
    pub(crate) fn last_relayed_at(&self) -> aionui_common::TimestampMs {
        self.relay.last_relayed_at()
    }

    pub(crate) fn stop_idle_approvals(&self) -> Option<acp_relay::ManualStopWait> {
        self.relay.stop_idle_approvals()
    }

    pub(crate) fn manual_write_wait(
        &self,
        request: &aionui_api_types::AcpExtensionRequest,
    ) -> Option<acp_relay::ManualStopWait> {
        self.relay.manual_write_wait(request)
    }

    pub(crate) fn refuses_prompts(&self) -> bool {
        self.relay.refuses_prompts()
    }

    pub(crate) fn stop_bound_approvals(&self) {
        self.relay.stop_approvals();
    }

    pub(crate) fn bound_approvals(&self) -> &Arc<super::bound_approval::BoundApprovals> {
        &self.relay.approvals
    }

    pub(crate) fn invalidate_relay(&self) {
        self.relay.approvals.disable();
        self.relay.invalidate();
    }

    /// Close the relay transport after the caller has queued its final Stop.
    /// The completion signal covers the SDK and the physical stdin writer.
    pub(crate) fn drain_relay_on_shutdown(&self) -> Option<impl Future<Output = ()> + use<>> {
        if !self.relay.candidate {
            return None;
        }
        self.signal_shutdown();
        let stdin_closed = self.stdin_closed.clone();
        Some(async move {
            // Also bound SDK shutdown if its outgoing actor cannot reach EOF.
            let timeout = super::acp_relay_writer::STANDARD_DRAIN_TIMEOUT + std::time::Duration::from_secs(1);
            if tokio::time::timeout(timeout, stdin_closed.cancelled()).await.is_err() {
                warn!("Timed out waiting for ACP relay transport shutdown");
            }
        })
    }

    fn signal_shutdown(&self) {
        self.relay.approvals.disable();
        if let Some(tx) = self.shutdown_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
    }

    /// Send an extension notification (fire-and-forget, method name must start with `_`).
    pub fn ext_notify(&self, notification: ExtNotification) {
        if !self.is_connected() {
            return;
        }
        let method = format!("_{}", notification.method);
        if !self.private_peer_diagnostics() {
            log_client_notify(&method, &json_str(&notification));
        }
        let wrapped = ClientNotification::ExtNotification(notification);
        let _ = without_sdk_diagnostics(|| self.connection.send_notification(wrapped));
    }

    /// Check whether the SDK connection is still alive.
    pub fn is_connected(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    // ── Private helpers ──────────────────────────────────────────────────

    /// Bounded config RPC that keeps the in-flight SDK request alive on timeout.
    ///
    /// The naive approach — `tokio::time::timeout(dur, self.send_request(..))` —
    /// drops the `send_request` future when the timeout fires, which drops the
    /// SDK response *receiver* while the matching subscriber is still registered.
    /// A later-arriving response then fails with `failed to send response,
    /// receiver dropped`, and the SDK surfaces that as a fatal error that tears
    /// down the entire ACP connection — collaterally cancelling any concurrent
    /// `session/prompt` (observed on the Claude backend as a `-32603`
    /// "oneshot canceled" turn failure; codex happens to hit the harmless
    /// `no subscriber found` path instead, but the defect is in this shared
    /// protocol layer and is backend-agnostic). See ELECTRON-3MS follow-up.
    ///
    /// Identified Aelix requests have a Host ledger as well. On timeout its
    /// entry is retired, the detached receiver gets a Host-built completion,
    /// and subsequent peer replies are discarded before the SDK.
    ///
    /// Run the SDK call on a detached task that *owns* the receiver, and
    /// bound only the caller-side await. On timeout the task is detached (a
    /// dropped `JoinHandle` does not abort), so a late response is delivered to
    /// a live-but-ignored receiver and discarded; the task then completes and
    /// drops cleanly, leaving the connection intact. The detached task is
    /// bounded by the connection lifetime — when the agent responds or the SDK
    /// connection closes, `block_task().await` resolves and the task exits.
    async fn send_config_request<Req>(
        &self,
        req: Req,
        method: &'static str,
        duration: std::time::Duration,
    ) -> Result<Req::Response, AcpError>
    where
        Req: agent_client_protocol::JsonRpcRequest + serde::Serialize + std::fmt::Debug + Send + 'static,
        Req::Response: serde::Serialize + std::fmt::Debug + Send + 'static,
    {
        self.ensure_connected()?;
        if !self.private_peer_diagnostics() {
            log_client_request(method, &json_str(&req));
        }
        let connection = self.connection.clone();
        let method_owned = method.to_owned();
        let private = self.private_peer_diagnostics();
        let sent = self
            .relay
            .start_standard(method, || without_sdk_diagnostics(|| connection.send_request(req)));
        let id = sent.id().clone();
        let sdk_result = Self::await_config_rpc_detached(method, duration, async move {
            let rsp = sent.block_task().await;
            if !private {
                log_agent_response(&method_owned, &json_or_err(&rsp));
            }
            rsp
        })
        .await;
        if matches!(sdk_result, Err(AcpError::RequestTimeout { .. })) && self.relay.aelix_admission() {
            // Wake the detached SDK receiver. The outbound cancellation also
            // fences a request still queued at the transport when time expired.
            self.relay.cancel_standard(&id);
            let _ = without_sdk_diagnostics(|| self.connection.send_cancel_request(id));
        }
        self.relay.log_settlement(method);
        let sdk_result = sdk_result?;
        sdk_result.map_err(|e| self.map_sdk_error(e, method))
    }

    /// Await `fut` on a detached task, bounded by `duration`, mapping elapsed
    /// time into `AcpError::RequestTimeout`. On timeout the spawned task is
    /// detached (never aborted) so its in-flight work — the SDK response
    /// receiver — survives; see [`Self::send_config_request`] for why that
    /// matters. `duration` is a parameter so unit tests can drive it
    /// deterministically under a paused clock.
    async fn await_config_rpc_detached<F>(
        method: &str,
        duration: std::time::Duration,
        fut: F,
    ) -> Result<F::Output, AcpError>
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let handle = tokio::spawn(fut);
        match tokio::time::timeout(duration, handle).await {
            Ok(Ok(output)) => Ok(output),
            Ok(Err(join_err)) => Err(AcpError::AgentInternal {
                message: format!("{method} config RPC task panicked: {join_err}"),
                code: -32603,
                data: None,
            }),
            Err(_) => Err(AcpError::RequestTimeout {
                method: method.to_owned(),
                timeout_secs: duration.as_secs(),
            }),
        }
    }

    /// Shared request path: connectivity check, structured logging, SDK call.
    async fn send_request<Req>(&self, req: Req, method: &str) -> Result<Req::Response, AcpError>
    where
        Req: agent_client_protocol::JsonRpcRequest + serde::Serialize + std::fmt::Debug,
        Req::Response: serde::Serialize + std::fmt::Debug + Send,
    {
        self.send_registered(req, method, |send| self.relay.start_standard(method, send))
            .await
    }

    /// [`Self::send_request`] with the relay's bookkeeping for the request
    /// chosen by `register`, which must call the given SDK send once.
    async fn send_registered<Req>(
        &self,
        req: Req,
        method: &str,
        register: impl FnOnce(
            &mut dyn FnMut() -> agent_client_protocol::SentRequest<Req::Response>,
        ) -> agent_client_protocol::SentRequest<Req::Response>,
    ) -> Result<Req::Response, AcpError>
    where
        Req: agent_client_protocol::JsonRpcRequest + serde::Serialize + std::fmt::Debug,
        Req::Response: serde::Serialize + std::fmt::Debug + Send,
    {
        self.ensure_connected()?;
        if !self.private_peer_diagnostics() {
            log_client_request(method, &json_str(&req));
        }
        let mut req = Some(req);
        let mut send = || {
            let req = req.take().expect("a request is sent once");
            without_sdk_diagnostics(|| self.connection.send_request(req))
        };
        let rsp = register(&mut send).block_task().await;
        self.relay.log_settlement(method);
        if !self.private_peer_diagnostics() {
            log_agent_response(method, &json_or_err(&rsp));
        }
        rsp.map_err(|e| self.map_sdk_error(e, method))
    }

    /// Like [`Self::send_request`], but receives the response untyped so keys
    /// outside the typed schema survive, captures the legacy top-level
    /// `models` value, then parses the typed response from the same raw JSON.
    async fn send_request_capturing_legacy_models<Req>(
        &self,
        req: Req,
        method: &'static str,
        attempt: &acp_relay::OpenAttempt,
        replay: Option<&CaptureGuard<'_, ReplayStage>>,
    ) -> Result<(Req::Response, Option<serde_json::Value>), AcpError>
    where
        Req: agent_client_protocol::JsonRpcRequest + serde::Serialize + std::fmt::Debug,
        Req::Response: serde::de::DeserializeOwned + serde::Serialize + std::fmt::Debug + Send,
    {
        self.ensure_connected()?;
        if !self.private_peer_diagnostics() {
            log_client_request(method, &json_str(&req));
        }
        let untyped = UntypedMessage::new(method, &req).map_err(|e| self.map_sdk_error(e, method))?;
        let send = || {
            self.relay.start_open(method, attempt, || {
                without_sdk_diagnostics(|| self.connection.send_request(untyped))
            })
        };
        let sent = if let Some(replay) = replay {
            replay.register(|| {
                let sent = send();
                (sent.id().clone(), sent)
            })
        } else {
            send()
        };
        let raw = sent.block_task().await;
        self.relay.log_settlement(method);
        if !self.private_peer_diagnostics() {
            log_agent_response(method, &json_or_err(&raw));
        }
        let raw = raw.map_err(|e| self.map_sdk_error(e, method))?;
        let legacy_models = raw.get("models").cloned();
        let response: Req::Response = serde_json::from_value(raw).map_err(|e| AcpError::AgentInternal {
            message: if self.private_peer_diagnostics() {
                format!("Invalid {method} response")
            } else {
                format!("failed to parse {method} response: {e}")
            },
            code: -32603,
            data: None,
        })?;
        Ok((response, legacy_models))
    }

    /// Return `Err(NotConnected)` if the connection is dead.
    fn ensure_connected(&self) -> Result<(), AcpError> {
        if self.is_connected() {
            Ok(())
        } else {
            Err(AcpError::NotConnected)
        }
    }
}

impl Drop for AcpProtocol {
    fn drop(&mut self) {
        // Tear down every client-hosted terminal with the connection: an
        // orphaned delegated command must not outlive its agent. Drop can't
        // await, so hand the kill sweep to the runtime.
        let registry = Arc::clone(&self.terminal_registry);
        tokio::spawn(async move { registry.kill_all().await });
        // Releasing the oneshot wakes `main_fn` in the background task, which
        // returns, which drives SDK shutdown. The bg_task joins naturally
        // (we don't await it here — Drop can't be async; the task is
        // `tokio::spawn`ed, so it gets cleaned up by the runtime).
        self.signal_shutdown();
    }
}

/// Scoped guard: set an `AtomicBool` to `true` on construction, reset to
/// `false` on drop. Used to mark the inclusive time window of a
/// `session/load` request so that the SDK notification handler can
/// suppress UI broadcasts of the CLI's historical replay.
///
/// Using a guard (instead of manual `store` around `send_request`) ensures
/// the flag is cleared even if the future is cancelled, the request fails,
/// or the task panics.
struct ReplaySuppressionGuard<'a> {
    flag: &'a AtomicBool,
}

impl<'a> ReplaySuppressionGuard<'a> {
    fn new(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::Release);
        Self { flag }
    }
}

impl Drop for ReplaySuppressionGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

/// Run the SDK `connect_with` future: register notification/request
/// handlers, execute the initialize handshake, publish the connection
/// handle, then park on the shutdown signal until [`AcpProtocol`] is dropped.
#[allow(clippy::too_many_arguments)]
async fn run_sdk_background(
    stdin: crate::capability::cli_process::AgentStdin,
    stdout: ChildStdout,
    event_tx: broadcast::Sender<AgentStreamEvent>,
    permission_tx: mpsc::Sender<PermissionRequest>,
    notification_tx: mpsc::Sender<SessionNotification>,
    init_tx: oneshot::Sender<Result<InitializeResponse, AcpError>>,
    ready_tx: oneshot::Sender<ConnectionTo<Agent>>,
    shutdown_rx: oneshot::Receiver<()>,
    alive: Arc<AtomicBool>,
    replay_suppression: Arc<AtomicBool>,
    transcript: Arc<TranscriptCapture>,
    terminal_registry: Arc<crate::terminal::TerminalRegistry>,
    relay: Arc<RelayConnection>,
    private_peer_diagnostics: bool,
    init_timeout: std::time::Duration,
    mark_stdin_closed: DropGuard,
) {
    // Physical peer lines enter through RelayConnection::admit_incoming.
    // The other input stream carries only locally authored completions and
    // writer failures. The SDK transport traces only what these streams yield.
    let dialect_event_tx = event_tx.clone();
    let incoming_alive = Arc::clone(&alive);
    let eof_alive = Arc::clone(&alive);
    let eof_approvals = relay.approvals.clone();
    let failed_approvals = relay.approvals.clone();
    let wire_in = relay.clone();
    let candidate = relay.candidate;
    let stdout = FramedRead::new(stdout, acp_relay::PeerLines::new(relay.clone()));
    let (raw_incoming, drain_stdout) = if candidate {
        let stdout = Arc::new(tokio::sync::Mutex::new(stdout));
        let pace = acp_relay::Pace::new(relay.clone());
        let incoming = futures_util::stream::unfold((stdout.clone(), pace), |(stdout, mut pace)| async move {
            pace.let_sockets_send().await;
            let line = stdout.lock().await.next().await?;
            Some((line, (stdout, pace)))
        });
        (futures_util::future::Either::Left(incoming), Some(stdout))
    } else {
        (futures_util::future::Either::Right(stdout), None)
    };
    let (reverse_tx, reverse_rx) = mpsc::channel(1);
    let incoming = raw_incoming
        .map_err(std::io::Error::other)
        .inspect(move |line| {
            if line.is_err() {
                failed_approvals.disable();
                incoming_alive.store(false, Ordering::Release);
            }
        })
        .chain(futures_util::stream::poll_fn(move |_| {
            // Mark EOF before the SDK fails pending replies. This also makes
            // subsequent pre-dispatch connectivity checks reject immediately.
            eof_approvals.disable();
            eof_alive.store(false, Ordering::Release);
            std::task::Poll::Ready(None)
        }))
        .flat_map(move |line: std::io::Result<String>| {
            let frames = match line {
                Ok(line) => wire_in.admit_incoming(line, &transcript),
                Err(error) => return futures_util::stream::iter(vec![Err(error)]),
            };
            let accepted = frames
                .into_iter()
                .filter_map(|frame| match frame {
                    acp_relay::IncomingFrame::Sdk(safe) => Some(Ok(safe)),
                    acp_relay::IncomingFrame::Dialect(kind) => {
                        let _ = dialect_event_tx.send(AgentStreamEvent::AcpDialectSignal(
                            stream_event::AcpDialectSignalData { kind },
                        ));
                        None
                    }
                    acp_relay::IncomingFrame::Reverse(request) => reverse_tx
                        .try_send(request)
                        .err()
                        .map(|_| Err(std::io::Error::other("ACP reverse request queue full"))),
                })
                .collect::<Vec<_>>();
            futures_util::stream::iter(accepted)
        });
    let (local_tx, local_rx) = mpsc::unbounded_channel();
    let _ = relay.local_incoming.set(local_tx.clone());
    let incoming = futures_util::stream::unfold(
        (Box::pin(incoming), local_rx, relay.clone()),
        |(mut wire, mut local, relay)| async move {
            let item = tokio::select! {
                biased;
                Some(line) = local.recv() => Some(line),
                timeout = relay.next_timeout() => Some(Ok(timeout)),
                item = wire.next() => item,
            };
            item.map(|item| (item, (wire, local, relay)))
        },
    );
    let mut writer_task = None;
    let outgoing: std::pin::Pin<Box<dyn Sink<String, Error = std::io::Error> + Send>> = if candidate {
        let (sink, task) =
            super::acp_relay_writer::sink_with_reverse(stdin, relay.clone(), local_tx, alive.clone(), reverse_rx);
        writer_task = Some(task);
        Box::pin(sink)
    } else {
        let alive = alive.clone();
        let legacy = relay.clone();
        let sink = SinkExt::<String>::sink_map_err(FramedWrite::new(stdin, LinesCodec::new()), move |error| {
            alive.store(false, Ordering::Release);
            std::io::Error::other(error)
        });
        Box::pin(futures_util::sink::unfold(sink, move |mut sink, line: String| {
            let accepted = legacy.observe_legacy_request(&line);
            async move {
                if accepted {
                    sink.send(line).await?;
                }
                Ok(sink)
            }
        }))
    };
    let transport = Lines::new(outgoing, Box::pin(incoming));

    // `init_tx` / `ready_tx` are consumed inside the main_fn closure; wrap
    // them in Option so we can .take() without moving out of captured state.
    let mut init_tx = Some(init_tx);
    let mut ready_tx = Some(ready_tx);
    let mut shutdown_rx = Some(shutdown_rx);
    let phase = Arc::new(Mutex::new(AcpConnectionPhase::Starting));
    let phase_for_main = Arc::clone(&phase);

    let handshake_relay = relay.clone();
    // SDK 2.0.0 traces lines before parsing and can include peer data in
    // typed dispatch errors. Every Host connection, legacy stdio included,
    // polls the SDK under a dispatcher that drops the SDK's own diagnostics
    // and forwards the Host's.
    let sdk = Client
        .builder()
        .on_receive_notification(
            {
                let event_tx = event_tx.clone();
                let notification_tx = notification_tx.clone();
                let replay_suppression = Arc::clone(&replay_suppression);
                let relay = relay.clone();
                async move |notification: SessionNotification, _cx: ConnectionTo<Agent>| {
                    // Fan out the raw SDK notification to the manager's apply-loop
                    // FIRST, so session state is consistent by the time the UI
                    // event hits the broadcast channel. Swallow send errors — if
                    // the manager has dropped the receiver, session consistency
                    // is moot anyway (we're on our way down).
                    let _ = notification_tx.send(notification.clone()).await;

                    // During a session/load request, the CLI replays historical
                    // session/update notifications back to us. The frontend
                    // already renders history from the local DB, so broadcasting
                    // the replay would produce duplicate UI blocks. Keep feeding
                    // notification_tx (event_tracker still needs metadata like
                    // available_commands_update), but skip the UI broadcast.
                    if !replay_suppression.load(Ordering::Acquire) {
                        if matches!(
                            notification.update,
                            agent_client_protocol::schema::v1::SessionUpdate::UserMessageChunk(_)
                        ) {
                            if let Some(event) = relay.consumed_input(&notification) {
                                let _ = event_tx.send(event);
                            }
                        } else {
                            handle_session_notification(notification, &event_tx).await;
                        }
                    }
                    Ok(())
                }
            },
            on_receive_notification!(),
        )
        .on_receive_request(
            {
                async move |request: RequestPermissionRequest, responder, _cx| {
                    handle_permission_request(request, responder, &permission_tx).await;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let registry = Arc::clone(&terminal_registry);
                let event_tx = event_tx.clone();
                async move |request: CreateTerminalRequest, responder, _cx| {
                    handle_terminal_create(request, responder, &registry, &event_tx).await;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let registry = Arc::clone(&terminal_registry);
                async move |request: TerminalOutputRequest, responder, _cx| {
                    handle_terminal_output(request, responder, &registry).await;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let registry = Arc::clone(&terminal_registry);
                let event_tx = event_tx.clone();
                async move |request: WaitForTerminalExitRequest, responder, _cx| {
                    handle_terminal_wait(request, responder, &registry, &event_tx).await;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let registry = Arc::clone(&terminal_registry);
                async move |request: KillTerminalRequest, responder, _cx| {
                    handle_terminal_kill(request, responder, &registry).await;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let registry = Arc::clone(&terminal_registry);
                async move |request: ReleaseTerminalRequest, responder, _cx| {
                    handle_terminal_release(request, responder, &registry).await;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            // Admission replaces a peer request to a Host method whose params
            // were refused with this stand-in; it carries no peer bytes.
            async move |request: UntypedMessage, responder: Responder<serde_json::Value>, _cx| {
                if request.method() != acp_relay::INVALID_PARAMS_STUB {
                    return Ok(agent_client_protocol::Handled::No {
                        message: (request, responder),
                        retry: false,
                    });
                }
                responder.respond_with_error(agent_client_protocol::Error::invalid_params())?;
                Ok(agent_client_protocol::Handled::Yes)
            },
            on_receive_request!(),
        )
        .connect_with(transport, async move |connection: ConnectionTo<Agent>| {
            // Step 1 — initialize handshake. main_fn is the canonical place
            // to call `block_task` (see SDK `connect_with` doc example).
            let init_result = {
                let mut req = build_initialize_request();
                if handshake_relay.candidate {
                    let meta = req.client_capabilities.meta.get_or_insert_with(Default::default);
                    meta.insert(
                        acp_relay::META_KEY.into(),
                        serde_json::json!({
                            "version": 1,
                            "notifications": handshake_relay.offers_notifications(),
                        }),
                    );
                    if handshake_relay.offers_notifications() {
                        // Subscribers see and answer what has no place in the
                        // ordinary stream.
                        for opt_in in acp_relay::SUBSCRIBER_OPT_INS {
                            meta.insert(opt_in.into(), serde_json::json!(true));
                        }
                    }
                    if handshake_relay.approvals.offered() {
                        meta.insert(super::bound_approval::META.into(), serde_json::json!({"version":1}));
                    }
                    // ADR-0316. Only the managed Aelix launch may report a known lock holder.
                    meta.insert("aelix/sessionLockHolder".into(), serde_json::json!(1));
                    if handshake_relay.offer_host_bytes {
                        meta.insert(super::byte_grants::META_KEY.into(), serde_json::json!({ "version": 1 }));
                    }
                }
                if !private_peer_diagnostics {
                    log_client_request("initialize", &json_str(&req));
                }
                *phase_for_main.lock().unwrap() = AcpConnectionPhase::Initializing;
                let raw = handshake_relay
                    .start_before("initialize", tokio::time::Instant::now() + init_timeout, || {
                        connection.send_request(req)
                    })
                    .block_task()
                    .await;
                if !private_peer_diagnostics {
                    log_agent_response("initialize", &json_or_err(&raw));
                }
                raw.map_err(|e| {
                    if local_request_timeout(&e) {
                        return AcpError::InitTimeout {
                            timeout_secs: init_timeout.as_secs(),
                        };
                    }
                    let error = AcpError::from_sdk(e, "initialize");
                    if private_peer_diagnostics {
                        error.without_remote_detail("initialize")
                    } else {
                        error
                    }
                })
            };

            let Some(tx) = init_tx.take() else {
                return Ok(());
            };
            match init_result {
                Ok(mut resp) => {
                    handshake_relay.negotiate(&resp);
                    // The initialize response also feeds the shared machine catalog.
                    if let Some(meta) = &mut resp.agent_capabilities.meta {
                        meta.remove(super::bound_approval::META);
                    }
                    let _ = tx.send(Ok(resp));
                }
                Err(err) => {
                    let _ = tx.send(Err(err));
                    // init failure: let main_fn return so SDK cleans up.
                    return Ok(());
                }
            }

            // Step 2 — publish the connection handle so the outer
            // AcpProtocol can start issuing requests.
            if let Some(tx) = ready_tx.take()
                && tx.send(connection).is_err()
            {
                // Owner dropped before we became ready — nothing more to do.
                return Ok(());
            }
            *phase_for_main.lock().unwrap() = AcpConnectionPhase::Ready;

            // Step 3 — keep the connection alive until AcpProtocol::drop
            // releases the shutdown oneshot.
            if let Some(rx) = shutdown_rx.take() {
                let _ = rx.await;
                handshake_relay.invalidate();
                *phase_for_main.lock().unwrap() = AcpConnectionPhase::ShuttingDown;
            }
            Ok(())
        });
    let host = tracing::dispatcher::get_default(Clone::clone);
    let result = sdk.with_subscriber(sdk_tracing::host_only(host)).await;

    alive.store(false, Ordering::Release);
    relay.disconnected();
    let close_phase = *phase.lock().unwrap();
    if let Some(writer) = writer_task {
        let graceful = result.is_ok() && close_phase == AcpConnectionPhase::ShuttingDown;
        let finish = super::acp_relay_writer::finish(writer, graceful);
        if let Some(stdout) = drain_stdout.filter(|_| graceful) {
            // After the SDK drops its read stream, continue draining stdout
            // while writing so a full-duplex peer can still consume stdin.
            let discard_stdout = async {
                let mut stdout = stdout.lock().await;
                let _ = tokio::io::copy(stdout.get_mut(), &mut tokio::io::sink()).await;
            };
            tokio::pin!(finish, discard_stdout);
            let stdout_closed = tokio::select! {
                () = &mut finish => false,
                () = &mut discard_stdout => {
                    finish.await;
                    true
                }
            };
            drop(mark_stdin_closed);
            // A peer may finish reading the last command only after stdin
            // closes. Let it finish writing while the process exits.
            if !stdout_closed {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(1), discard_stdout).await;
            }
        } else {
            finish.await;
        }
    }

    match result {
        Ok(_) => debug!(?close_phase, "ACP SDK connection closed normally"),
        Err(_) => warn!(?close_phase, "ACP SDK connection closed with error"),
    }
}

/// Fan out a CLI session notification to the event broadcast channel.
async fn handle_session_notification(
    notification: SessionNotification,
    event_tx: &broadcast::Sender<AgentStreamEvent>,
) {
    log_agent_notify("session/update", &json_str(&notification));

    let events = stream_event::session_notification_to_events(&notification);
    for event in events {
        if let Err(e) = event_tx.send(event) {
            // broadcast::SendError means no active receivers — expected when
            // no subscribers are attached to this agent. Log at debug so it
            // doesn't spam after a turn finishes.
            debug!(error = %e, "Dropping ACP event: no active broadcast receivers");
        }
    }
}

/// Relay a CLI permission request to the pending-permission channel and
/// forward the user's decision back to the SDK responder.
async fn handle_permission_request(
    request: RequestPermissionRequest,
    responder: Responder<RequestPermissionResponse>,
    event_tx: &mpsc::Sender<PermissionRequest>,
) {
    log_agent_request("session/request_permission", &json_str(&request));

    let (response_tx, response_rx) = oneshot::channel();

    if event_tx.send(PermissionRequest { request, response_tx }).await.is_err() {
        warn!("Permission channel closed, cancelling request");
        let _ = responder.respond(RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled));
        return;
    }

    let response = match response_rx.await {
        Ok(PermissionDecision::Selected { option_id }) => RequestPermissionResponse::new(
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(option_id)),
        ),
        Ok(PermissionDecision::Cancelled) | Err(_) => {
            RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled)
        }
    };

    log_client_response("session/request_permission", &json_str(&response));
    let _ = responder.respond(response);
}

/// Convert a registry exit into the wire `TerminalExitStatus`.
fn wire_exit_status(exit: crate::terminal::TerminalExit) -> TerminalExitStatus {
    let mut status = TerminalExitStatus::new();
    status.exit_code = exit.exit_code;
    if exit.signaled {
        status.signal = Some("SIGKILL".into());
    }
    status
}

/// Broadcast one terminal snapshot to the UI event channel.
async fn emit_terminal_snapshot(
    registry: &crate::terminal::TerminalRegistry,
    terminal_id: &str,
    event_tx: &broadcast::Sender<AgentStreamEvent>,
) -> bool {
    let Some(snap) = registry.output(terminal_id).await else {
        return false;
    };
    let command = registry.command_line(terminal_id).await.unwrap_or_default();
    let done = snap.exit.is_some();
    let _ = event_tx.send(AgentStreamEvent::AcpTerminalOutput(serde_json::json!({
        "terminal_id": terminal_id,
        "command": command,
        "output": snap.output,
        "truncated": snap.truncated,
        "exit_status": snap.exit.map(|e| serde_json::json!({
            "exit_code": e.exit_code,
            "signaled": e.signaled,
        })),
    })));
    done
}

async fn handle_terminal_create(
    request: CreateTerminalRequest,
    responder: Responder<CreateTerminalResponse>,
    registry: &Arc<crate::terminal::TerminalRegistry>,
    event_tx: &broadcast::Sender<AgentStreamEvent>,
) {
    log_agent_request("terminal/create", &json_str(&request));
    let params = crate::terminal::CreateTerminalParams {
        command: request.command.clone(),
        args: request.args.clone(),
        env: request.env.iter().map(|v| (v.name.clone(), v.value.clone())).collect(),
        cwd: request.cwd.clone(),
        output_byte_limit: request.output_byte_limit,
    };
    match registry.create(params).await {
        Ok(terminal_id) => {
            // UI stream: push throttled snapshots until the command exits.
            // The agent-side contract stays pull-based (`terminal/output`);
            // this task only feeds our own frontend.
            let poll_registry = Arc::clone(registry);
            let poll_event_tx = event_tx.clone();
            let poll_id = terminal_id.clone();
            tokio::spawn(async move {
                loop {
                    let done = emit_terminal_snapshot(&poll_registry, &poll_id, &poll_event_tx).await;
                    if done {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            });
            let response = CreateTerminalResponse::new(terminal_id);
            log_client_response("terminal/create", &json_str(&response));
            let _ = responder.respond(response);
        }
        Err(err) => {
            warn!("ACP terminal creation failed");
            let _ = responder.respond_with_internal_error(err);
        }
    }
}

async fn handle_terminal_output(
    request: TerminalOutputRequest,
    responder: Responder<TerminalOutputResponse>,
    registry: &Arc<crate::terminal::TerminalRegistry>,
) {
    match registry.output(&request.terminal_id.to_string()).await {
        Some(snap) => {
            let mut response = TerminalOutputResponse::new(snap.output, snap.truncated);
            response.exit_status = snap.exit.map(wire_exit_status);
            let _ = responder.respond(response);
        }
        None => {
            let _ = responder.respond_with_internal_error(format!("unknown terminal: {}", request.terminal_id));
        }
    }
}

async fn handle_terminal_wait(
    request: WaitForTerminalExitRequest,
    responder: Responder<WaitForTerminalExitResponse>,
    registry: &Arc<crate::terminal::TerminalRegistry>,
    event_tx: &broadcast::Sender<AgentStreamEvent>,
) {
    let terminal_id = request.terminal_id.to_string();
    match registry.wait_for_exit(&terminal_id).await {
        Some(exit) => {
            // Make sure the UI sees the terminal frame even if the poller
            // lost a race with process exit.
            emit_terminal_snapshot(registry, &terminal_id, event_tx).await;
            let response = WaitForTerminalExitResponse::new(wire_exit_status(exit));
            let _ = responder.respond(response);
        }
        None => {
            let _ = responder.respond_with_internal_error(format!("unknown terminal: {terminal_id}"));
        }
    }
}

async fn handle_terminal_kill(
    request: KillTerminalRequest,
    responder: Responder<KillTerminalResponse>,
    registry: &Arc<crate::terminal::TerminalRegistry>,
) {
    if registry.kill(&request.terminal_id.to_string(), "agent").await {
        let _ = responder.respond(KillTerminalResponse::new());
    } else {
        let _ = responder.respond_with_internal_error(format!("unknown terminal: {}", request.terminal_id));
    }
}

async fn handle_terminal_release(
    request: ReleaseTerminalRequest,
    responder: Responder<ReleaseTerminalResponse>,
    registry: &Arc<crate::terminal::TerminalRegistry>,
) {
    registry.release(&request.terminal_id.to_string()).await;
    // Release is idempotent on the wire: an unknown id still gets a success
    // response (the agent's intent — "this terminal is gone" — holds).
    let _ = responder.respond(ReleaseTerminalResponse::new());
}

/// Serialize a value to a compact JSON string, falling back to Debug on failure.
fn json_str(value: &(impl serde::Serialize + std::fmt::Debug)) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| format!("{value:?}"))
}

/// Serialize the Ok side of a Result to JSON, or format the Err with Debug.
fn json_or_err<T: serde::Serialize + std::fmt::Debug, E: std::fmt::Debug>(result: &Result<T, E>) -> String {
    match result {
        Ok(v) => json_str(v),
        Err(e) => format!("{e:?}"),
    }
}

/// Returns `true` when the `session/update` notification body carries a
/// piece of the prompt-reply stream (high-frequency, high-volume content).
///
/// Unknown / new `sessionUpdate` kinds default to `false` so newly added
/// metadata events stay visible at `info!` until explicitly classified.
fn is_streaming_chunk(body: &str) -> bool {
    // Streaming chunks of the prompt reply: token-level message / thought
    // text, and the incremental tool_call / plan structures the agent emits
    // mid-response. Their `_update` siblings are part of the same stream.
    const STREAMING_KINDS: &[&str] = &[
        "agent_message_chunk",
        "agent_thought_chunk",
        "user_message_chunk",
        "tool_call",
        "tool_call_update",
        "plan",
    ];
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    let kind = value
        .pointer("/update/sessionUpdate")
        .and_then(serde_json::Value::as_str);
    matches!(kind, Some(k) if STREAMING_KINDS.contains(&k))
}

struct AcpLogSummary {
    payload_bytes: usize,
    payload_json: bool,
}

impl AcpLogSummary {
    fn from_payload(payload: &str) -> Self {
        let payload_bytes = payload.len();
        Self {
            payload_bytes,
            payload_json: serde_json::from_str::<serde::de::IgnoredAny>(payload).is_ok(),
        }
    }
}

fn log_acp_initialize_start(init_budget: InitBudget) {
    info!(
        target: "aionui_feedback_diagnostics",
        diagnostic_event = "feedback.runtime.acp_initialize_start",
        timeout_secs = init_budget.timeout.as_secs(),
        cold_start = init_budget.cold_start,
        "feedback.runtime.acp_initialize_start"
    );
}

fn log_acp_initialize_success(elapsed_ms: u64) {
    info!(
        target: "aionui_feedback_diagnostics",
        diagnostic_event = "feedback.runtime.acp_initialize_success",
        elapsed_ms,
        "feedback.runtime.acp_initialize_success"
    );
}

fn log_acp_initialize_failed(failure_class: &'static str, elapsed_ms: u64) {
    warn!(
        target: "aionui_feedback_diagnostics",
        diagnostic_event = "feedback.runtime.acp_initialize_failed",
        failure_class = %failure_class,
        elapsed_ms,
        "feedback.runtime.acp_initialize_failed"
    );
}

/// Log a JSON-RPC request from AionUi to the ACP agent.
/// `session/prompt` carries large user input and stays at debug.
fn log_client_request(method: &str, body: &str) {
    let summary = AcpLogSummary::from_payload(body);
    if method == "session/prompt" {
        debug!(
            direction = "client_request",
            method,
            payload_bytes = summary.payload_bytes,
            payload_json = summary.payload_json,
            "[ACP] ->"
        );
    } else {
        info!(
            direction = "client_request",
            method,
            payload_bytes = summary.payload_bytes,
            payload_json = summary.payload_json,
            "[ACP] ->"
        );
    }
}

/// Log a JSON-RPC response from the ACP agent.
/// `session/prompt` reply is large; stays at debug.
fn log_agent_response(method: &str, body: &str) {
    let summary = AcpLogSummary::from_payload(body);
    if method == "session/prompt" {
        debug!(
            direction = "agent_response",
            method,
            payload_bytes = summary.payload_bytes,
            payload_json = summary.payload_json,
            "[ACP] <- ${method}"
        );
    } else {
        info!(
            direction = "agent_response",
            method,
            payload_bytes = summary.payload_bytes,
            payload_json = summary.payload_json,
            "[ACP] <- ${method}"
        );
    }
}

/// Log a fire-and-forget notification from AionUi to the agent.
fn log_client_notify(method: &str, body: &str) {
    let summary = AcpLogSummary::from_payload(body);
    info!(
        direction = "client_notify",
        method,
        payload_bytes = summary.payload_bytes,
        payload_json = summary.payload_json,
        "[ACP] -> ${method}"
    );
}

/// Log an inbound notification from the agent.
/// `session/update` requires per-kind filtering — streaming chunks stay at debug.
fn log_agent_notify(method: &str, body: &str) {
    let summary = AcpLogSummary::from_payload(body);
    if method == "session/update" && is_streaming_chunk(body) {
        debug!(
            direction = "agent_notify",
            method,
            payload_bytes = summary.payload_bytes,
            payload_json = summary.payload_json,
            "[ACP] <- ${method}"
        );
    } else {
        info!(
            direction = "agent_notify",
            method,
            payload_bytes = summary.payload_bytes,
            payload_json = summary.payload_json,
            "[ACP] <- ${method}"
        );
    }
}

/// Log only the host's classified signal at the tolerant transport boundary.
pub(super) fn log_acp_dialect_absorbed(kind: stream_event::AcpDialectSignalKind) {
    info!(
        direction = "agent_notify",
        method = "session/update",
        dialect_signal = ?kind,
        "[ACP] absorbed CodeBuddy dialect notification (tolerant layer); not forwarded to SDK"
    );
}

/// Log an inbound request from the agent (e.g. session/request_permission).
fn log_agent_request(method: &str, body: &str) {
    let summary = AcpLogSummary::from_payload(body);
    info!(
        direction = "agent_request",
        method,
        payload_bytes = summary.payload_bytes,
        payload_json = summary.payload_json,
        "[ACP] <- ${method}"
    );
}

/// Log a JSON-RPC response from AionUi back to the agent.
fn log_client_response(method: &str, body: &str) {
    let summary = AcpLogSummary::from_payload(body);
    info!(
        direction = "client_response",
        method,
        payload_bytes = summary.payload_bytes,
        payload_json = summary.payload_json,
        "[ACP] -> ${method}"
    );
}

impl std::fmt::Debug for AcpProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpProtocol")
            .field("alive", &self.is_connected())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_set_model_frame_shape() {
        let frame = build_legacy_set_model_params("sess-1", "deepseek-v4-pro");
        assert_eq!(
            frame,
            serde_json::json!({"sessionId": "sess-1", "modelId": "deepseek-v4-pro"})
        );
    }

    fn capture_logs(max_level: tracing::Level, f: impl FnOnce()) -> String {
        use std::io::Write;
        use std::sync::{Arc, Mutex};
        use tracing_subscriber::fmt;

        #[derive(Clone)]
        struct SharedBuf(Arc<Mutex<Vec<u8>>>);
        impl Write for SharedBuf {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
        let make_writer = {
            let buffer = Arc::clone(&buffer);
            move || SharedBuf(Arc::clone(&buffer))
        };

        let subscriber = fmt::Subscriber::builder()
            .with_max_level(max_level)
            .with_writer(make_writer)
            .with_ansi(false)
            .finish();

        tracing::subscriber::with_default(subscriber, f);

        String::from_utf8(buffer.lock().unwrap().clone()).unwrap()
    }

    #[test]
    fn byte_grant_sdk_trace_positive_control_captures_plain_and_escaped_frames() {
        let plain = "private-h1-standard-raw";
        let escaped = r#"private-h1-standard-"quoted"\끝"#;
        let log = capture_logs(tracing::Level::TRACE, || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let (send, receive) = mpsc::channel(1);
                let outgoing = futures_util::sink::unfold(send, move |send, line: String| async move {
                    let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                    if request["method"] == "initialize" {
                        let response = serde_json::json!({
                            "jsonrpc":"2.0",
                            "id": request["id"],
                            "result": {"protocolVersion":1, "_meta":{"control":[plain,escaped]}},
                        });
                        send.send(Ok(response.to_string())).await.unwrap();
                    }
                    Ok::<_, std::io::Error>(send)
                });
                let incoming = futures_util::stream::unfold(receive, |mut receive| async {
                    receive.recv().await.map(|line| (line, receive))
                });
                let lines = Lines::new(Box::pin(outgoing), Box::pin(incoming));
                Client
                    .builder()
                    .connect_with(lines, async move |connection: ConnectionTo<Agent>| {
                        let response = connection.send_request(build_initialize_request()).block_task().await?;
                        assert_eq!(response.meta.unwrap()["control"], serde_json::json!([plain, escaped]));
                        Ok(())
                    })
                    .await
                    .unwrap();
            });
        });
        assert!(log.contains("Received JSON-RPC message"));
        assert!(log.contains(plain));
        let escaped = serde_json::to_string(escaped).unwrap();
        assert!(log.contains(&escaped[1..escaped.len() - 1]));
    }

    #[test]
    fn projected_session_refusal_is_safe_in_sdk_trace() {
        use agent_client_protocol::schema::v1::SessionId;
        use serde_json::{Value, json};

        let log = capture_logs(tracing::Level::TRACE, || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let (send, receive) = mpsc::channel(1);
                let outgoing = futures_util::sink::unfold(send, |send, line: String| async move {
                    let request: Value = serde_json::from_str(&line).unwrap();
                    let refusal = json!({"jsonrpc":"2.0","id":request["id"],"diagnostic":"/private/envelope",
                        "error":{"code":-32004,"message":"/private/message",
                            "data":{"kind":"profile_unavailable","profile":"quiet"}}});
                    let relay = RelayConnection::new(false, false);
                    relay.observe_test_request(&line);
                    let Some(acp_relay::IncomingFrame::Sdk(line)) =
                        relay.admit_aelix(&refusal.to_string(), &TranscriptCapture::default())
                    else {
                        panic!("expected sanitized response")
                    };
                    send.send(Ok(line)).await.unwrap();
                    Ok::<_, std::io::Error>(send)
                });
                let incoming = futures_util::stream::unfold(receive, |mut receive| async {
                    receive.recv().await.map(|line| (line, receive))
                });
                let lines = Lines::new(Box::pin(outgoing), Box::pin(incoming));
                Client
                    .builder()
                    .connect_with(lines, async move |connection: ConnectionTo<Agent>| {
                        let error = connection
                            .send_request(LoadSessionRequest::new(SessionId::new("s"), "/workspace"))
                            .block_task()
                            .await
                            .unwrap_err();
                        assert_eq!(i32::from(error.code), -32004);
                        assert_eq!(
                            error.data,
                            Some(json!({"kind":"profile_unavailable","profile":"quiet"}))
                        );
                        Ok(())
                    })
                    .await
                    .unwrap();
            });
        });
        assert!(
            log.lines()
                .any(|line| line.contains("Received JSON-RPC message") && line.contains("profile_unavailable"))
        );
        assert!(!log.contains("/private/message"));
        assert!(!log.contains("/private/envelope"));
    }

    #[test]
    fn replay_suppression_guard_sets_and_clears_flag() {
        let flag = AtomicBool::new(false);
        assert!(!flag.load(Ordering::Acquire));

        {
            let _guard = ReplaySuppressionGuard::new(&flag);
            assert!(flag.load(Ordering::Acquire));
        }

        assert!(!flag.load(Ordering::Acquire));
    }

    #[test]
    fn replay_suppression_guard_clears_on_panic_unwind() {
        // Use catch_unwind to ensure Drop runs even when the scope panics.
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let flag_for_closure = std::sync::Arc::clone(&flag);

        // &AtomicBool is not UnwindSafe (shared ref), so AssertUnwindSafe is required.
        // This test also relies on panic = "unwind" (the default); it would not run under panic = "abort".
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ReplaySuppressionGuard::new(&flag_for_closure);
            assert!(flag_for_closure.load(Ordering::Acquire));
            panic!("simulated failure inside load_session");
        }));

        assert!(!flag.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn replay_suppression_guard_scopes_to_future_lifetime() {
        // Simulate load_session's body: guard lives across an await point
        // then drops at function return. Verify the flag sees true during
        // the await and false afterward.
        let flag = Arc::new(AtomicBool::new(false));
        let flag_probe = Arc::clone(&flag);

        async fn simulated_load(flag: &AtomicBool, probe: Arc<AtomicBool>) -> bool {
            let _guard = ReplaySuppressionGuard::new(flag);
            // Yield to the runtime so we know the guard survives .await.
            tokio::task::yield_now().await;
            probe.load(Ordering::Acquire)
        }

        let seen_during = simulated_load(&flag, Arc::clone(&flag_probe)).await;
        assert!(seen_during, "flag should be true inside guarded scope");
        assert!(!flag.load(Ordering::Acquire), "flag should be false after guard drop");
    }

    #[test]
    fn log_agent_notify_filters_streaming_chunks_and_omits_raw_body() {
        use tracing::Level;

        let captured = capture_logs(Level::INFO, || {
            log_agent_notify(
                "session/update",
                r#"{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hidden stream text"}}}"#,
            );
            log_agent_notify(
                "session/update",
                r#"{"sessionId":"s1","update":{"sessionUpdate":"current_mode_update","modeId":"yolo"}}"#,
            );
        });

        assert!(
            !captured.contains("agent_message_chunk"),
            "streaming chunk should NOT appear at info level: {captured}"
        );
        assert!(
            captured.lines().filter(|line| line.contains("agent_notify")).count() == 1,
            "only the non-streaming update should appear at info level: {captured}"
        );
        assert!(
            !captured.contains("hidden stream text"),
            "streaming content should not be logged: {captured}"
        );
        assert!(
            !captured.contains("modeId") && !captured.contains("yolo"),
            "raw notification body should not be logged: {captured}"
        );
        assert!(
            captured.contains("agent_notify"),
            "structured `direction` field should be `agent_notify`: {captured}"
        );
        assert!(
            captured.contains("session/update"),
            "structured `method` field should be present: {captured}"
        );
        assert!(
            captured.contains("payload_bytes"),
            "payload size summary should be present: {captured}"
        );
    }

    #[test]
    fn log_client_request_omits_prompt_body_even_at_debug_level() {
        use tracing::Level;

        let captured = capture_logs(Level::DEBUG, || {
            log_client_request(
                "session/prompt",
                r#"{"sessionId":"s1","prompt":[{"type":"text","text":"secret prompt text"}]}"#,
            );
        });

        assert!(
            captured.contains("client_request"),
            "structured `direction` field should be present: {captured}"
        );
        assert!(
            captured.contains("session/prompt"),
            "structured `method` field should be present: {captured}"
        );
        assert!(
            captured.contains("payload_bytes"),
            "payload size summary should be present: {captured}"
        );
        assert!(
            !captured.contains("secret prompt text") && !captured.contains("\"prompt\""),
            "raw prompt body should not be logged: {captured}"
        );
    }

    #[test]
    fn acp_initialize_diagnostic_log_helpers_use_stable_contract() {
        use tracing::Level;

        let captured = capture_logs(Level::INFO, || {
            super::log_acp_initialize_start(steady_state_budget());
            super::log_acp_initialize_success(123);
            super::log_acp_initialize_failed("timeout", 456);
        });

        assert!(captured.contains("aionui_feedback_diagnostics"), "{captured}");
        assert!(captured.contains("feedback.runtime.acp_initialize_start"), "{captured}");
        assert!(
            captured.contains("feedback.runtime.acp_initialize_success"),
            "{captured}"
        );
        assert!(
            captured.contains("feedback.runtime.acp_initialize_failed"),
            "{captured}"
        );
        assert!(captured.contains("timeout_secs=30"), "{captured}");
        assert!(captured.contains("cold_start=false"), "{captured}");
        assert!(captured.contains("failure_class=timeout"), "{captured}");
        assert!(captured.contains("elapsed_ms=456"), "{captured}");
    }

    fn steady_state_budget() -> crate::protocol::acp_init_budget::InitBudget {
        crate::protocol::acp_init_budget::InitBudget {
            timeout: std::time::Duration::from_secs(30),
            cold_start: false,
        }
    }

    /// A cold start must be visible in the diagnostic log: a 300s wait that
    /// reads as an ordinary 30s one leaves "the agent hung" indistinguishable
    /// from "the package is still downloading".
    #[test]
    fn acp_initialize_start_log_reports_the_cold_start_budget_it_actually_used() {
        use tracing::Level;

        let captured = capture_logs(Level::INFO, || {
            super::log_acp_initialize_start(crate::protocol::acp_init_budget::InitBudget {
                timeout: std::time::Duration::from_secs(300),
                cold_start: true,
            });
        });

        assert!(captured.contains("timeout_secs=300"), "{captured}");
        assert!(captured.contains("cold_start=true"), "{captured}");
    }

    #[test]
    fn is_streaming_chunk_recognises_prompt_stream_kinds() {
        // SDK delivers `params` already unwrapped — `body` here mirrors what
        // the log helpers receive: the JSON-RPC params object with `sessionId`
        // and `update` at the top level.
        let body_chunk = r#"{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi"}}}"#;
        let mode_update = r#"{"sessionId":"s1","update":{"sessionUpdate":"current_mode_update","modeId":"yolo"}}"#;
        let unknown = r#"{"sessionId":"s1","update":{"sessionUpdate":"future_unknown_kind"}}"#;
        let malformed = "not json";

        assert!(is_streaming_chunk(body_chunk));
        assert!(!is_streaming_chunk(mode_update));
        assert!(!is_streaming_chunk(unknown), "unknown kinds default to keep");
        assert!(!is_streaming_chunk(malformed), "malformed bodies default to keep");
    }

    #[test]
    fn initialize_request_sends_non_empty_client_info() {
        // Serialize the host identity using the canonical ACP Implementation fields.
        let req = build_initialize_request();

        let client_info = req.client_info.as_ref().expect("clientInfo must be present");
        assert_eq!(client_info.name, "aelix-studio-host");
        assert!(!client_info.name.is_empty(), "client name must not be empty");
        assert!(!client_info.version.is_empty(), "client version must not be empty");

        // The serialized handshake must carry non-empty camelCase clientInfo fields.
        let json = serde_json::to_value(&req).expect("request serializes");
        assert_eq!(json["clientInfo"]["name"], "aelix-studio-host");
        assert_ne!(json["clientInfo"]["version"], "");
    }

    #[tokio::test(start_paused = true)]
    async fn await_config_rpc_detached_maps_stuck_future_to_request_timeout() {
        // A never-returning config RPC (dropped/absent response) must resolve
        // to RequestTimeout — not hang forever — for each of the three
        // set-path methods (§10.1). Under `start_paused`, the runtime
        // auto-advances the clock to the timer while the only task is blocked
        // on the timeout, so awaiting resolves deterministically without
        // wall-clock delay.
        for method in [
            AGENT_METHOD_NAMES.session_set_config_option,
            AGENT_METHOD_NAMES.session_set_mode,
            LEGACY_SESSION_SET_MODEL_METHOD,
        ] {
            let result = AcpProtocol::await_config_rpc_detached(
                method,
                std::time::Duration::from_secs(CONFIG_RPC_TIMEOUT_SECS),
                std::future::pending::<()>(),
            )
            .await;
            match result {
                Err(AcpError::RequestTimeout {
                    method: m,
                    timeout_secs,
                }) => {
                    assert_eq!(m, method);
                    assert_eq!(timeout_secs, CONFIG_RPC_TIMEOUT_SECS);
                }
                other => panic!("expected RequestTimeout for {method}, got {other:?}"),
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn await_config_rpc_detached_passes_through_ready_ok() {
        // Success path: a fast-completing RPC returns its Ok value unchanged.
        let result = AcpProtocol::await_config_rpc_detached(
            AGENT_METHOD_NAMES.session_set_config_option,
            std::time::Duration::from_secs(CONFIG_RPC_TIMEOUT_SECS),
            async { Ok::<_, AcpError>(()) },
        )
        .await;
        assert!(matches!(result, Ok(Ok(()))), "ready Ok must pass through: {result:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn await_config_rpc_detached_leaves_in_flight_task_running_on_timeout() {
        // Regression for the ELECTRON-3MS follow-up (Claude -32603 / connection
        // teardown): when a config RPC times out, the underlying SDK request
        // future must NOT be aborted. If it were, the SDK response receiver
        // would be dropped while the subscriber is still registered, and a
        // late response would hit `failed to send response, receiver dropped`,
        // tearing down the whole ACP connection and killing any concurrent
        // `session/prompt`.
        //
        // We model the SDK call as a spawned task that only finishes *after*
        // the timeout, and assert that (a) the caller sees RequestTimeout and
        // (b) the task still runs to completion — i.e. it was detached, not
        // aborted (which is what keeps the real response receiver alive).
        let completed = Arc::new(AtomicBool::new(false));
        let flag = completed.clone();

        let result = AcpProtocol::await_config_rpc_detached(
            AGENT_METHOD_NAMES.session_set_config_option,
            std::time::Duration::from_secs(CONFIG_RPC_TIMEOUT_SECS),
            async move {
                // Resolves well after the caller-side timeout fires.
                tokio::time::sleep(std::time::Duration::from_secs(CONFIG_RPC_TIMEOUT_SECS * 3)).await;
                flag.store(true, Ordering::SeqCst);
            },
        )
        .await;

        assert!(
            matches!(result, Err(AcpError::RequestTimeout { .. })),
            "timeout must map to RequestTimeout: {result:?}"
        );
        assert!(
            !completed.load(Ordering::SeqCst),
            "in-flight task must not have completed yet at the moment of timeout"
        );

        // Advance past the in-flight task's own timer; a detached (not aborted)
        // task keeps running and eventually completes.
        tokio::time::sleep(std::time::Duration::from_secs(CONFIG_RPC_TIMEOUT_SECS * 3)).await;
        tokio::task::yield_now().await;
        assert!(
            completed.load(Ordering::SeqCst),
            "timed-out config RPC task must survive the timeout (detached, not aborted)"
        );
    }

    #[test]
    fn initialize_request_declares_terminal_and_config_options_capabilities() {
        let req = build_initialize_request();
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["clientCapabilities"]["terminal"], serde_json::json!(true));
        assert!(
            v["clientCapabilities"]["session"]["configOptions"].is_object(),
            "session.configOptions must be declared: {v}"
        );
        // fs stays undeclared in P1 (read service is P2).
        assert_eq!(v["clientCapabilities"]["fs"]["readTextFile"], serde_json::json!(false));
        assert_eq!(v["clientCapabilities"]["fs"]["writeTextFile"], serde_json::json!(false));
    }
}
