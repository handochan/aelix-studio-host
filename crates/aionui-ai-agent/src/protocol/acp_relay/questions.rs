//! Questions of the live binding that wait for the operator.
//!
//! Every `session/request_permission` of a session that relays notifications
//! comes here from inbound admission, the parent's and its children's alike.
//! None of them reaches the SDK or the ordinary permission router. A question
//! is one opaque instance. ACP gets exactly one reply to it: the operator's
//! answer, or `cancelled` when the instance is withdrawn. The session lock
//! covers the table and the physical write of an answer, so both are ordered
//! with a replacement of the binding.
use std::collections::HashSet;

use agent_client_protocol::schema::v1::{RequestId, RequestPermissionRequest};
use aionui_api_types::PendingConfirmation;
use aionui_common::{Confirmation, normalize_keys_to_snake_case};
use serde_json::{Value, json};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::{LiveBinding, RelayConnection, RelayError, RelayWriteAdmission, STDIO_LINE_LIMIT, StandardFrame, output};
use crate::protocol::bound_approval::{AnswerTable, Delivery};
use crate::protocol::events::permission_request_to_event_data;

/// Children's questions, their own tool calls, and notices that wait for the
/// next turn. Only a subscribed scope has a place for them.
pub(crate) const SUBSCRIBER_OPT_INS: [&str; 3] = ["aelix/childApprovals", "aelix/nestedToolCalls", "aelix/notices"];
const PREFIX: &str = "studio-question-";
const MAX_WAITING: usize = 128;
const CHILD: &str = "aelix/child";

/// Tells the instances of this table from the calls of the ordinary router.
pub fn is_question_id(id: &str) -> bool {
    id.starts_with(PREFIX)
}

pub(super) struct Question {
    rpc_id: RequestId,
    /// Host turn that asks, or empty when none is known.
    turn_id: String,
    /// A child asks, not the parent itself.
    child: bool,
    /// The user's prompt waits for the answer. A background child or a notice
    /// turn does not keep the user from writing.
    in_prompt: bool,
    confirmation: Confirmation,
    tool_call: Value,
    /// Size of the request, which bounds what the table keeps.
    bytes: usize,
    /// The HTTP request whose answer is on its way to the pipe.
    answer: Option<oneshot::Sender<Result<(), RelayError>>>,
    withdrawn: CancellationToken,
    writer: Option<mpsc::WeakSender<StandardFrame>>,
    answered: bool,
}

impl Question {
    pub(super) fn is_of(&self, turn_id: &str) -> bool {
        self.turn_id == turn_id
    }

    /// The parent asks although no prompt runs. That can only be a notice
    /// turn. ACP does not mark its questions.
    pub(super) fn is_of_unnamed_notice_turn(&self) -> bool {
        self.turn_id.is_empty() && !self.child
    }
}

impl Drop for Question {
    fn drop(&mut self) {
        self.withdrawn.cancel();
        if !self.answered {
            reply_cancelled(self.writer.as_ref(), &self.rpc_id);
        }
    }
}

/// ACP waits for this reply, so a full queue delays it but never drops it.
fn reply_cancelled(writer: Option<&mpsc::WeakSender<StandardFrame>>, id: &RequestId) {
    let Some(writer) = writer.and_then(mpsc::WeakSender::upgrade) else {
        return;
    };
    let reply = json!({"jsonrpc":"2.0","id":id,"result":{"outcome":{"outcome":"cancelled"}}});
    if let Err(TrySendError::Full(frame)) = writer.try_send(StandardFrame::plain(reply.to_string()))
        && let Ok(runtime) = tokio::runtime::Handle::try_current()
    {
        runtime.spawn(async move {
            let _ = writer.send(frame).await;
        });
    }
}

impl LiveBinding {
    /// Withdraw the matching questions from the table and the subscribers.
    pub(super) fn withdraw_questions(&mut self, matches: impl Fn(&Question) -> bool) -> bool {
        let withdrawn: Vec<_> = self.questions.extract_if(.., |question| matches(question)).collect();
        for question in &withdrawn {
            self.publish_removal(&question.confirmation.id);
        }
        !withdrawn.is_empty()
    }

    fn publish_removal(&self, id: &str) {
        if let Some(feed) = &self.feed {
            feed.publish("confirmation.remove", json!({"id":id}));
        }
    }
}

impl RelayConnection {
    /// Take one permission request out of the ordinary route. `false` leaves
    /// it there: the session relays no notifications, so nobody could
    /// subscribe to its questions. A child's question has no other route, and
    /// neither has one that precedes the open reply. Both are cancelled.
    pub(super) fn admit_question(&self, rpc_id: &RequestId, params: &Value, bytes: usize) -> bool {
        let Ok(mut request) = serde_json::from_value::<RequestPermissionRequest>(params.clone()) else {
            return false;
        };
        // The Host reads this mark. It is no part of the question.
        let mark = output::take_mark(&mut request.meta);
        let child = request.tool_call.meta.as_ref().and_then(|meta| meta.get(CHILD));
        let background = child.is_some_and(|child| child["background"] == true);
        let from_child = child.is_some();
        let mut session = self.session.lock().unwrap();
        let prompt = session.prompt_on_wire().filter(|_| !background);
        let mut in_prompt = prompt.is_some();
        let mut turn_id = prompt.unwrap_or_default().to_owned();
        let early = !session.open
            && self
                .methods
                .get()
                .is_some_and(|methods| !methods.notifications.is_empty());
        let writer = self.approvals.weak_writer();
        let Some(live) = session.binding.as_mut().filter(|live| live.feed.is_some()) else {
            if !from_child && mark.is_none() && !early {
                return false;
            }
            self.refuse_question(rpc_id, "no open session with subscribers");
            return true;
        };
        // Two live requests with one ID share one reply, so neither can be
        // answered. Withdrawing the first one sends that reply.
        if live.withdraw_questions(|question| question.rpc_id == *rpc_id) {
            self.log_refused_question("repeated request ID");
            return true;
        }
        // The turn of an extension request asks, as long as it runs.
        let mut known = true;
        if let Some(mark) = mark {
            match live.notice_turn(&mark, &self.notice_turns) {
                Some((notice, _)) => (turn_id, in_prompt) = (notice, false),
                None => known = false,
            }
        }
        let options: HashSet<_> = request.options.iter().map(|option| &option.option_id).collect();
        let waiting: usize = live.questions.iter().map(|question| question.bytes).sum();
        let refusal = if !known {
            Some("no live notice turn")
        } else if request.session_id != live.session {
            Some("another session")
        } else if options.is_empty() || options.len() != request.options.len() {
            Some("no distinct options")
        } else if live.questions.len() >= MAX_WAITING || waiting + bytes > STDIO_LINE_LIMIT {
            Some("too many open questions")
        } else {
            None
        };
        if let Some(reason) = refusal {
            self.refuse_question(rpc_id, reason);
            return true;
        }
        let event = permission_request_to_event_data(&request);
        let mut confirmation = event.as_confirmation().expect("a request is recoverable");
        confirmation.id = format!("{PREFIX}{}", uuid::Uuid::new_v4());
        let mut data = json!(event);
        normalize_keys_to_snake_case(&mut data);
        let tool_call = data["tool_call"].clone();
        if let Some(feed) = &live.feed {
            feed.stream("acp_permission", &confirmation.id, &turn_id, data);
        }
        self.note_activity();
        live.questions.push(Question {
            rpc_id: rpc_id.clone(),
            turn_id,
            child: from_child,
            in_prompt,
            confirmation,
            tool_call,
            bytes,
            answer: None,
            withdrawn: CancellationToken::new(),
            writer,
            answered: false,
        });
        true
    }

    /// Answer `cancelled` without asking anyone.
    fn refuse_question(&self, rpc_id: &RequestId, reason: &'static str) {
        self.log_refused_question(reason);
        reply_cancelled(self.approvals.weak_writer().as_ref(), rpc_id);
    }

    fn log_refused_question(&self, reason: &'static str) {
        let conversation_id = self.approvals.audience().map(|(_, conversation)| conversation);
        tracing::warn!(conversation_id, reason, "The Host cancelled an ACP question");
    }

    /// ACP withdrew one request. `false` when no question belongs to it.
    pub(super) fn withdraw_question(&self, rpc_id: &RequestId) -> bool {
        let mut session = self.session.lock().unwrap();
        let live = session.binding.as_mut();
        live.is_some_and(|live| live.withdraw_questions(|question| question.rpc_id == *rpc_id))
    }

    /// Stop ends every question of the session.
    pub(crate) fn cancel_questions(&self) {
        if let Some(live) = &mut self.session.lock().unwrap().binding {
            live.withdraw_questions(|_| true);
        }
    }

    /// Questions without an answer on its way, in the order they arrived, and
    /// whether the user's prompt waits for them.
    pub(crate) fn questions(&self) -> Vec<(PendingConfirmation, bool)> {
        let session = self.session.lock().unwrap();
        let live = session.binding.iter();
        live.flat_map(|live| live.questions.iter().map(move |question| (live, question)))
            .filter(|(_, question)| question.answer.is_none())
            .map(|(live, question)| {
                let row = PendingConfirmation {
                    confirmation: question.confirmation.clone(),
                    binding_id: Some(live.id.clone()),
                    tool_call: Some(question.tool_call.clone()),
                };
                (row, question.in_prompt)
            })
            .collect()
    }

    /// Send one of the offered options to ACP. The receiver resolves once the
    /// reply is on the pipe. If it cannot be written, the question waits
    /// again.
    pub(crate) fn answer_question(
        &self,
        id: &str,
        call_id: &str,
        option: &str,
        admission: RelayWriteAdmission,
    ) -> Result<oneshot::Receiver<Result<(), RelayError>>, RelayError> {
        let mut session = self.session.lock().unwrap();
        let question = session
            .binding
            .as_mut()
            .and_then(|live| {
                live.questions
                    .iter_mut()
                    .find(|question| question.confirmation.id == id)
            })
            .filter(|question| {
                question.answer.is_none()
                    && question.confirmation.call_id == call_id
                    && question
                        .confirmation
                        .options
                        .iter()
                        .any(|offered| offered.value == option)
            })
            .ok_or(RelayError::StaleBinding)?;
        let reply = json!({"jsonrpc":"2.0","id":question.rpc_id,
            "result":{"outcome":{"outcome":"selected","optionId":option}}});
        let writer = self.approvals.writer().ok_or(RelayError::Unavailable)?;
        writer
            .try_send(StandardFrame {
                answer: Some(Delivery::new(id, question.withdrawn.clone(), admission)),
                ..StandardFrame::plain(reply.to_string() + "\n")
            })
            .map_err(|_| RelayError::RateLimited)?;
        let (answer, receipt) = oneshot::channel();
        question.answer = Some(answer);
        Ok(receipt)
    }
}

impl AnswerTable for RelayConnection {
    fn write_answer(&self, id: &str, write: &mut dyn FnMut() -> bool) {
        let mut session = self.session.lock().unwrap();
        let Some(live) = &mut session.binding else { return };
        let Some(index) = live.questions.iter().position(|question| {
            question.confirmation.id == id && question.answer.as_ref().is_some_and(|answer| !answer.is_closed())
        }) else {
            return;
        };
        if write() {
            let mut question = live.questions.remove(index);
            question.answered = true;
            live.publish_removal(id);
            let _ = question.answer.take().unwrap().send(Ok(()));
        }
    }

    fn unwritten(&self, id: &str, reason: RelayError) {
        let mut session = self.session.lock().unwrap();
        let questions = session.binding.iter_mut().flat_map(|live| &mut live.questions);
        for question in questions.filter(|question| question.confirmation.id == id) {
            if let Some(answer) = question.answer.take() {
                let _ = answer.send(Err(reason));
            }
        }
    }
}

#[cfg(test)]
mod tests;
