//! One-shot Studio permission cards share a generation lock with the physical ACP reply.
//! [`Delivery`] writes that reply, and the answers of the scoped questions.
use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::Poll;
use std::time::Duration;

use agent_client_protocol::schema::v1::{PermissionOptionKind, RequestId, RequestPermissionRequest, SessionId};
use aionui_api_types::WebSocketMessage;
use aionui_common::Confirmation;
use aionui_realtime::EventBroadcaster;
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use tokio::io::AsyncWrite;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use super::acp_relay::{RelayError, RelayWriteAdmission, StandardFrame};
use super::events::permission_request_to_event_data;

pub(crate) const META: &str = "aelix/manualApproval";
const PREFIX: &str = "studio-manual-";
const TTL: Duration = Duration::from_secs(45);

/// Permanent across launches, including IDs issued by earlier host builds.
pub fn is_manual_card_id(id: &str) -> bool {
    id.starts_with(PREFIX)
}

#[derive(Clone)]
pub(crate) struct ApprovalContext {
    owner: String,
    conversation: String,
    bus: Arc<dyn EventBroadcaster>,
}

impl std::fmt::Debug for ApprovalContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApprovalContext").finish_non_exhaustive()
    }
}

impl ApprovalContext {
    pub(crate) fn new(owner: &str, conversation: &str, bus: Arc<dyn EventBroadcaster>) -> Self {
        Self {
            owner: owner.into(),
            conversation: conversation.into(),
            bus,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CardMeta {
    binding_id: String,
    purpose: String,
    nonce: String,
    operation: String,
}

fn nonce(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn marked(request: &RequestPermissionRequest) -> bool {
    request.meta.as_ref().is_some_and(|m| m.contains_key(META))
}

struct Card {
    rpc_id: RequestId,
    original_call: String,
    tag: CardMeta,
    confirmation: Confirmation,
    expires: Instant,
    receipt: Option<oneshot::Sender<()>>,
    context: ApprovalContext,
    timer: tokio::task::AbortHandle,
    withdrawn: tokio_util::sync::CancellationToken,
}

impl Drop for Card {
    fn drop(&mut self) {
        self.timer.abort();
        self.withdrawn.cancel();
        self.context.bus.broadcast(WebSocketMessage::new(
            "confirmation.remove",
            json!({
                "user_id":self.context.owner, "conversation_id":self.context.conversation, "id":self.confirmation.id
            }),
        ));
    }
}

struct Operation {
    token: String,
    purpose: &'static str,
    deadline: Instant,
}

struct Binding {
    id: String,
    sid: Option<SessionId>,
    opening: bool,
    cards: HashMap<String, Card>,
    operations: HashMap<RequestId, Operation>,
}

#[derive(Default)]
pub(crate) struct BoundApprovals {
    context: Option<ApprovalContext>,
    negotiated: std::sync::atomic::AtomicBool,
    disabled: std::sync::atomic::AtomicBool,
    binding: Mutex<Option<Binding>>,
    writer: OnceLock<mpsc::WeakSender<StandardFrame>>,
}

impl BoundApprovals {
    pub(crate) fn new(context: Option<ApprovalContext>) -> Self {
        Self {
            context,
            ..Default::default()
        }
    }

    pub(super) fn offered(&self) -> bool {
        self.context.is_some()
    }

    /// Owner and conversation of a protected standalone task.
    pub(super) fn audience(&self) -> Option<(&str, &str)> {
        let context = self.context.as_ref()?;
        Some((&context.owner, &context.conversation))
    }

    pub(super) fn attach_writer(&self, writer: mpsc::WeakSender<StandardFrame>) {
        let _ = self.writer.set(writer);
    }

    pub(super) fn writer(&self) -> Option<mpsc::Sender<StandardFrame>> {
        self.writer.get()?.upgrade()
    }

    pub(super) fn weak_writer(&self) -> Option<mpsc::WeakSender<StandardFrame>> {
        self.writer.get().cloned()
    }

    pub(super) fn negotiate(&self, offer: Option<&Value>) {
        self.negotiated.store(
            self.offered() && offer == Some(&json!({"version":1})),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    pub(super) fn opening(&self, id: &str, sid: Option<&SessionId>) {
        let mut binding = self.binding.lock().unwrap();
        if !self.negotiated() || self.disabled.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        *binding = Some(Binding {
            id: id.into(),
            sid: sid.cloned(),
            opening: true,
            cards: HashMap::new(),
            operations: HashMap::new(),
        });
    }

    pub(super) fn opened(&self, id: &str, sid: &SessionId) {
        let mut state = self.binding.lock().unwrap();
        if let Some(b) = state.as_mut().filter(|b| b.id == id) {
            b.cards.clear();
            b.opening = false;
            b.sid = Some(sid.clone());
        }
    }

    pub(super) fn abandon_open(&self, id: &str) {
        let mut state = self.binding.lock().unwrap();
        if state.as_ref().is_some_and(|b| b.opening && b.id == id) {
            *state = None;
        }
    }

    pub(crate) fn disable(&self) {
        let mut binding = self.binding.lock().unwrap();
        self.disabled.store(true, std::sync::atomic::Ordering::Relaxed);
        *binding = None;
    }

    pub(crate) fn retire(&self) {
        *self.binding.lock().unwrap() = None;
    }

    pub(crate) fn negotiated(&self) -> bool {
        self.negotiated.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn stop(&self) {
        let mut state = self.binding.lock().unwrap();
        if let Some(b) = state.as_mut() {
            if b.opening {
                *state = None
            } else {
                b.cards.clear();
                b.operations.clear();
            }
        }
    }

    pub(super) fn begin_operation(&self, id: &RequestId, method: &str, params: &mut Value, deadline: Instant) -> bool {
        let purpose = match method {
            "_aelix/session/profiles/use" => "profile-reselection",
            "_aelix/session/selections/set" => "project-file-create",
            "_aelix/session/extensions/overrides/set" => "extension-override",
            _ => return false,
        };
        if let Some(b) = self.binding.lock().unwrap().as_mut().filter(|b| !b.opening) {
            let token = uuid::Uuid::new_v4().to_string();
            params["_meta"] = json!({(META):{"operation":token}});
            b.operations.insert(
                id.clone(),
                Operation {
                    token,
                    purpose,
                    deadline,
                },
            );
            return true;
        }
        false
    }

    pub(super) fn end_operation(&self, id: &RequestId) {
        if let Some(b) = self.binding.lock().unwrap().as_mut()
            && let Some(operation) = b.operations.remove(id)
        {
            b.cards.retain(|_, c| c.tag.operation != operation.token);
        }
    }

    pub(super) fn withdraw(&self, rpc_id: &RequestId) {
        if let Some(b) = self.binding.lock().unwrap().as_mut() {
            b.cards.retain(|_, c| &c.rpc_id != rpc_id);
        }
    }

    /// Identify the current session and binding independently of the typed
    /// card. A malformed replacement still withdraws its predecessor. Only a
    /// request that passed inbound admission (`admitted`) can publish a card.
    pub(super) fn receive(
        self: &Arc<Self>,
        rpc_id: Option<&RequestId>,
        params: &RawValue,
        admitted: Option<RequestPermissionRequest>,
    ) -> bool {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Scope<'a> {
            session_id: String,
            #[serde(borrow, rename = "_meta")]
            meta: Marker<'a>,
        }
        #[derive(Deserialize)]
        struct Marker<'a> {
            #[serde(rename = "aelix/manualApproval", borrow)]
            card: &'a RawValue,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct BindingEcho {
            binding_id: String,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ToolIdentity {
            tool_call: ToolId,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ToolId {
            tool_call_id: String,
        }

        let Ok(scope) = serde_json::from_str::<Scope>(params.get()) else {
            return false;
        };
        let Some(ctx) = &self.context else { return true };
        let Ok(echo) = serde_json::from_str::<BindingEcho>(scope.meta.card.get()) else {
            return true;
        };
        let mut state = self.binding.lock().unwrap();
        let Some(b) = state.as_mut().filter(|b| {
            b.id == echo.binding_id && b.sid.as_ref().is_some_and(|sid| sid.0.as_ref() == scope.session_id)
        }) else {
            return true;
        };
        let original = serde_json::from_str::<ToolIdentity>(params.get()).ok();
        b.cards.retain(|_, card| {
            Some(&card.rpc_id) != rpc_id
                && original
                    .as_ref()
                    .is_none_or(|tool| tool.tool_call.tool_call_id != card.original_call)
        });
        if let (Some(rpc_id), Some(request)) = (rpc_id, admitted)
            && let Ok(tag) = serde_json::from_str::<CardMeta>(scope.meta.card.get())
        {
            self.register(b, ctx, rpc_id.clone(), tag, request);
        }
        true
    }

    fn register(
        self: &Arc<Self>,
        b: &mut Binding,
        ctx: &ApprovalContext,
        rpc_id: RequestId,
        tag: CardMeta,
        mut request: RequestPermissionRequest,
    ) {
        debug_assert_eq!(b.id, tag.binding_id);
        request.meta.take();
        let mut expires = Instant::now() + TTL;
        if b.opening {
            if tag.purpose != "profile-reselection" || tag.operation != "load" {
                return;
            }
        } else {
            let Some(operation) = b
                .operations
                .values()
                .find(|op| op.token == tag.operation && op.purpose == tag.purpose)
            else {
                return;
            };
            expires = expires.min(operation.deadline);
            if expires <= Instant::now() {
                return;
            }
        }
        let original_call = request.tool_call.tool_call_id.to_string();
        if !matches!(&rpc_id, RequestId::Str(s) if !s.is_empty() && s.len() <= 128)
            || !matches!(
                tag.purpose.as_str(),
                "profile-reselection" | "project-file-create" | "extension-override"
            )
            || !nonce(&tag.nonce)
            || b.cards.len() >= 16
            || request.options.len() != 2
            || !request
                .options
                .iter()
                .any(|o| o.kind == PermissionOptionKind::AllowOnce && o.option_id.to_string() == "allow-once")
            || !request
                .options
                .iter()
                .any(|o| o.kind == PermissionOptionKind::RejectOnce && o.option_id.to_string() == "reject-once")
            || request
                .tool_call
                .fields
                .raw_input
                .as_ref()
                .and_then(|v| v["description"].as_str())
                .is_none_or(|s| s.trim().is_empty())
        {
            return;
        }
        let id = format!("{PREFIX}{}", uuid::Uuid::new_v4());
        request.tool_call.tool_call_id = id.clone().into();
        let event = permission_request_to_event_data(&request);
        let mut confirmation = event.as_confirmation().unwrap();
        confirmation.questions = None;
        let weak = Arc::downgrade(self);
        let timer_id = id.clone();
        let timer = tokio::spawn(async move {
            tokio::time::sleep_until(expires).await;
            if let Some(router) = weak.upgrade() {
                router.remove(&timer_id);
            }
        })
        .abort_handle();
        b.cards.insert(
            id.clone(),
            Card {
                rpc_id,
                original_call,
                tag,
                confirmation: confirmation.clone(),
                timer,
                withdrawn: Default::default(),
                expires,
                receipt: None,
                context: ctx.clone(),
            },
        );
        // A load can be waiting before any turn owns a stream receiver.
        // Publish directly, under the same lock as confirmation.remove.
        ctx.bus.broadcast(WebSocketMessage::new(
            "message.stream",
            json!({
                "user_id":ctx.owner, "conversation_id":ctx.conversation, "msg_id":id,
                "turn_id":"", "type":"permission", "data":confirmation, "hidden":false
            }),
        ));
    }

    fn remove(&self, id: &str) {
        if let Some(b) = self.binding.lock().unwrap().as_mut() {
            b.cards.remove(id);
        }
    }

    pub(crate) fn confirmations(&self) -> Vec<Confirmation> {
        self.binding
            .lock()
            .unwrap()
            .iter()
            .flat_map(|b| b.cards.values())
            .filter(|c| c.expires > Instant::now() && c.receipt.is_none())
            .map(|c| c.confirmation.clone())
            .collect()
    }

    pub(crate) fn confirm(
        &self,
        id: &str,
        option: &str,
        mut admission: RelayWriteAdmission,
    ) -> Result<oneshot::Receiver<()>, RelayError> {
        if !matches!(option, "allow-once" | "reject-once") {
            return Err(RelayError::MethodDenied);
        }
        let mut state = self.binding.lock().unwrap();
        let b = state.as_mut().ok_or(RelayError::StaleBinding)?;
        let card = b
            .cards
            .get_mut(id)
            .filter(|c| c.receipt.is_none() && c.expires > Instant::now())
            .ok_or(RelayError::StaleBinding)?;
        let line = json!({"jsonrpc":"2.0","id":card.rpc_id,"result":{"outcome":{"outcome":"selected","optionId":option},
            "_meta":{(META):{"nonce":card.tag.nonce}}}})
        .to_string() + "\n";
        admission.deadline = admission.deadline.min(card.expires);
        let (tx, rx) = oneshot::channel();
        let writer = self.writer().ok_or(RelayError::Unavailable)?;
        writer
            .try_send(StandardFrame {
                idle_cancel: None,
                line,
                request_id: None,
                answer: Some(Delivery::new(id, card.withdrawn.clone(), admission)),
            })
            .map_err(|_| RelayError::RateLimited)?;
        card.receipt = Some(tx);
        Ok(rx)
    }
}

/// Pending requests of the peer whose answer is written under their lock, so
/// that an answer and a withdrawal exclude each other.
pub(super) trait AnswerTable: Sync {
    /// Run `write` if `id` still waits for its answer. `write` returns whether
    /// the whole answer is on the pipe, which settles the request.
    fn write_answer(&self, id: &str, write: &mut dyn FnMut() -> bool);

    /// No byte of the answer was written, or its line stayed incomplete.
    fn unwritten(&self, id: &str, reason: RelayError);
}

impl AnswerTable for BoundApprovals {
    fn write_answer(&self, id: &str, write: &mut dyn FnMut() -> bool) {
        let mut state = self.binding.lock().unwrap();
        let Some(binding) = state.as_mut() else { return };
        let Some(card) = binding.cards.get_mut(id) else {
            return;
        };
        if card.receipt.as_ref().is_none_or(|receipt| receipt.is_closed()) {
            return;
        }
        if write() {
            let _ = card.receipt.take().unwrap().send(());
            binding.cards.remove(id);
        }
    }

    fn unwritten(&self, id: &str, _reason: RelayError) {
        self.remove(id);
    }
}

pub(super) struct Delivery {
    withdrawn: tokio_util::sync::CancellationToken,
    id: String,
    admission: RelayWriteAdmission,
}

impl Delivery {
    pub(super) fn new(
        id: &str,
        withdrawn: tokio_util::sync::CancellationToken,
        admission: RelayWriteAdmission,
    ) -> Self {
        Self {
            withdrawn,
            id: id.into(),
            admission,
        }
    }

    pub(super) fn id(&self) -> &str {
        &self.id
    }

    pub(super) async fn write(
        self,
        writer: &mut (impl AsyncWrite + Unpin),
        table: &dyn AnswerTable,
        line: &str,
    ) -> io::Result<()> {
        let mut sent = 0;
        let deadline = self.admission.deadline;
        loop {
            let lock = tokio::select! {
                biased;
                _ = self.withdrawn.cancelled() => Err(RelayError::StaleBinding),
                _ = tokio::time::sleep_until(deadline) => Err(RelayError::DeadlineUnknown),
                lock = self.admission.acquire() => lock,
            };
            let mut poll = None;
            let mut reason = RelayError::StaleBinding;
            match lock {
                Ok(_database_fence) => {
                    std::future::poll_fn(|cx| {
                        self.admission.commit(&mut || {
                            if Instant::now() >= deadline {
                                return;
                            }
                            table.write_answer(&self.id, &mut || {
                                let result = Pin::new(&mut *writer).poll_write(cx, &line.as_bytes()[sent..]);
                                let whole = matches!(result, Poll::Ready(Ok(n)) if sent + n == line.len());
                                poll = Some(result);
                                whole
                            });
                        });
                        Poll::Ready(())
                    })
                    .await;
                    if self.admission.browser.as_ref().is_some_and(|guard| !guard.valid()) {
                        reason = RelayError::AuthorizationRevoked;
                    }
                }
                Err(refused) => reason = refused,
            }
            match poll {
                None => {
                    let reason = match reason {
                        _ if sent > 0 => RelayError::TransportUnknown,
                        // Nothing was sent, so nothing is unknown either.
                        RelayError::DeadlineUnknown => RelayError::Unavailable,
                        reason => reason,
                    };
                    table.unwritten(&self.id, reason);
                    // An unterminated partial frame must never be completed by a later write.
                    return if sent == 0 {
                        Ok(())
                    } else {
                        Err(io::Error::other("ACP approval retired during write"))
                    };
                }
                Some(Poll::Ready(Ok(0))) => return Err(io::ErrorKind::WriteZero.into()),
                Some(Poll::Ready(result)) => {
                    sent += result?;
                    if sent == line.len() {
                        return Ok(());
                    }
                }
                Some(Poll::Pending) => {
                    tokio::time::sleep_until(deadline.min(Instant::now() + Duration::from_millis(5))).await
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
