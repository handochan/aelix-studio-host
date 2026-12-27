//! Standard output that belongs to a subscribed scope instead of the ordinary
//! conversation stream.
//!
//! A child's own tool calls name the call that launched the child. They are
//! live records for the subscribers and never become messages.
//!
//! An extension request can start a turn of its own, such as a wake for queued
//! notices. ACP marks the output of that turn with the ID of the request. No
//! prompt asked for it, so it must not end up in the stream of a user turn.
//! The conversation stores it under a host turn of its own and shows it to the
//! subscribers.
use std::convert::Infallible;
use std::sync::Mutex;

use agent_client_protocol::schema::v1::{Meta, RequestId, SessionId, SessionNotification, SessionUpdate};
use aionui_common::normalize_keys_to_snake_case;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::feed::Subscribers;
use super::questions::Question;
use super::{LiveBinding, RelayConnection};
use crate::protocol::events::{AgentStreamEvent, FinishEventData, session_notification_to_events};

/// Outer metadata of a marked update or permission request.
const MARK: &str = "aelix/noticeTurn";
const PARENT_CALL: &str = "parentToolCallId";
/// Dispatched requests that ACP has not answered. The call limits keep a
/// working peer far below this.
const MAX_ORIGINS: usize = 256;
/// Starts a turn of its own, which holds the session at ACP.
pub(super) const WAKE: &str = "_aelix/session/children/notices";
/// How often a held prompt looks whether it can go.
const HOLD_STEP: std::time::Duration = std::time::Duration::from_millis(20);

/// The stream of one turn that an extension request started.
pub struct NoticeTurn {
    pub turn_id: String,
    /// Ends with `Finish` when ACP answers the request, and without it when
    /// the binding retires first.
    pub events: mpsc::UnboundedReceiver<AgentStreamEvent>,
    pub subscribers: Subscribers,
    /// Keep this until the rows are stored: the answer to the HTTP request
    /// waits for it.
    pub stored: Option<mpsc::Sender<Infallible>>,
}

/// One dispatched extension request. It stays reserved after its HTTP
/// deadline, until ACP answers it or the binding retires.
pub(super) struct Origin {
    turn: Option<(String, mpsc::UnboundedSender<AgentStreamEvent>)>,
    stored: Option<mpsc::Sender<Infallible>>,
    wake: bool,
}

impl Origin {
    /// ACP refuses prompts and a close until it has answered this request.
    fn holds_session(&self) -> bool {
        self.wake || self.turn.is_some()
    }
}

/// How the wait of a prompt behind notice turns ended.
pub(crate) enum Hold {
    /// No notice turn holds the session. The number of wakes so far tells
    /// later whether another one came first.
    Over(u64),
    Stopped,
    TooLong,
}

/// Hands the turns to the one consumer that stores them.
pub(super) struct NoticeTurns {
    tx: mpsc::UnboundedSender<NoticeTurn>,
    rx: Mutex<Option<mpsc::UnboundedReceiver<NoticeTurn>>>,
}

impl Default for NoticeTurns {
    fn default() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            tx,
            rx: Mutex::new(Some(rx)),
        }
    }
}

/// Remove the mark, which names the request that started a turn.
pub(super) fn take_mark(meta: &mut Option<Meta>) -> Option<Value> {
    let mark = meta.as_mut()?.remove(MARK);
    if meta.as_ref().is_some_and(Meta::is_empty) {
        *meta = None;
    }
    mark
}

fn is_nested(update: &SessionUpdate) -> bool {
    let meta = match update {
        SessionUpdate::ToolCall(call) => call.meta.as_ref(),
        SessionUpdate::ToolCallUpdate(call) => call.meta.as_ref(),
        _ => None,
    };
    meta.is_some_and(|meta| meta.contains_key(PARENT_CALL))
}

/// Whether an update is a child's own tool call.
pub(crate) fn is_nested_call(notification: &SessionNotification) -> bool {
    is_nested(&notification.update)
}

impl LiveBinding {
    /// Reserve a request whose first byte is on the pipe.
    pub(super) fn reserve_origin(&mut self, id: &RequestId, stored: Stored, wake: bool) {
        self.wakes += u64::from(wake);
        if self.origins.len() < MAX_ORIGINS {
            let origin = Origin {
                turn: None,
                stored,
                wake,
            };
            self.origins.insert(id.clone(), origin);
        }
    }

    pub(super) fn notice_turns(&self) -> usize {
        self.origins.values().filter(|origin| origin.holds_session()).count()
    }

    /// The host turn of the request that `mark` names. The first use starts
    /// it. `None` when the request is unknown or already answered.
    pub(super) fn notice_turn(
        &mut self,
        mark: &Value,
        turns: &NoticeTurns,
    ) -> Option<(String, mpsc::UnboundedSender<AgentStreamEvent>)> {
        let subscribers = self.feed.as_ref()?.subscribers();
        let id: RequestId = serde_json::from_value(mark["requestId"].clone()).ok()?;
        let origin = self.origins.get_mut(&id)?;
        if origin.turn.is_none() {
            let turn_id = format!("turn_{}", aionui_common::generate_short_id());
            let (tx, events) = mpsc::unbounded_channel();
            tracing::info!(turn_id, "ACP extension request started a turn");
            let _ = turns.tx.send(NoticeTurn {
                turn_id: turn_id.clone(),
                events,
                subscribers,
                stored: origin.stored.take(),
            });
            origin.turn = Some((turn_id, tx));
        }
        origin.turn.clone()
    }
}

impl RelayConnection {
    pub(crate) fn take_notice_turns(&self) -> Option<mpsc::UnboundedReceiver<NoticeTurn>> {
        self.notice_turns.rx.lock().unwrap().take()
    }

    /// ACP answered the request, in time or late. Its turn, if any, is over.
    pub(super) fn end_origin(&self, id: &RequestId) -> bool {
        let mut session = self.session.lock().unwrap();
        let Some(live) = session.binding.as_mut() else {
            return false;
        };
        let Some(origin) = live.origins.remove(id) else {
            return false;
        };
        // ACP does not wait for an answer to its questions any more.
        if origin.holds_session() && live.notice_turns() == 0 {
            live.withdraw_questions(Question::is_of_unnamed_notice_turn);
        }
        if let Some((turn_id, events)) = origin.turn {
            live.withdraw_questions(|question| question.is_of(&turn_id));
            let _ = events.send(AgentStreamEvent::Finish(FinishEventData::default()));
        }
        true
    }

    /// ACP refuses a prompt while a notice turn holds the session. Wait until
    /// none does, the prompt is stopped or `deadline` has passed.
    pub(crate) async fn notice_turns_over(
        &self,
        sid: &SessionId,
        deadline: Instant,
        stopped: impl Fn() -> bool,
    ) -> Hold {
        loop {
            if stopped() {
                return Hold::Stopped;
            }
            let (turns, wakes) = self.wakes(sid);
            if turns == 0 {
                return Hold::Over(wakes);
            }
            if Instant::now() >= deadline {
                return Hold::TooLong;
            }
            tokio::time::sleep(HOLD_STEP).await;
        }
    }

    /// A wake that came after `wakes` can be the reason for a refusal.
    pub(crate) fn woken_since(&self, sid: &SessionId, wakes: u64) -> bool {
        let (turns, now) = self.wakes(sid);
        turns > 0 || now != wakes
    }

    pub(crate) fn runs_notice_turn(&self) -> bool {
        let session = self.session.lock().unwrap();
        session.binding.as_ref().is_some_and(|live| live.notice_turns() > 0)
    }

    fn wakes(&self, sid: &SessionId) -> (usize, u64) {
        let session = self.session.lock().unwrap();
        let live = session.binding.as_ref().filter(|live| live.session == *sid);
        live.map_or((0, 0), |live| (live.notice_turns(), live.wakes))
    }

    /// Take a scoped update out of the ordinary stream. `None` leaves it
    /// there. `Some(false)` refuses it, because its mark names no live request.
    /// A child's call without a live scope is only a record that nobody asked
    /// for.
    pub(super) fn scoped_output(&self, params: &Value) -> Option<bool> {
        let mut notification: SessionNotification = serde_json::from_value(params.clone()).ok()?;
        let nested = is_nested(&notification.update);
        let mark = take_mark(&mut notification.meta);
        if !nested && mark.is_none() {
            return None;
        }
        let mut session = self.session.lock().unwrap();
        let mut turn_id = session.prompt_on_wire().unwrap_or_default().to_owned();
        let Some(live) = session
            .binding
            .as_mut()
            .filter(|live| live.feed.is_some() && live.session == notification.session_id)
        else {
            return Some(mark.is_none());
        };
        let mut output = None;
        if let Some(mark) = mark {
            let Some((id, events)) = live.notice_turn(&mark, &self.notice_turns) else {
                return Some(false);
            };
            (turn_id, output) = (id, Some(events));
        }
        self.note_activity();
        for event in session_notification_to_events(&notification) {
            if !nested {
                if let Some(events) = &output {
                    let _ = events.send(event);
                }
            } else if let (AgentStreamEvent::AcpToolCall(call), Some(feed)) = (&event, &live.feed) {
                let mut data = json!(call);
                normalize_keys_to_snake_case(&mut data);
                feed.stream("acp_tool_call", &call.update.tool_call_id, &turn_id, data);
            }
        }
        Some(true)
    }

    /// The session in which Stop has something to end without a user turn: a
    /// dispatched request that ACP has not answered. `turn_id` names the turn
    /// that the request started. Empty means any request, because its turn is
    /// unknown until the first output.
    pub(crate) fn notice_session(&self, turn_id: &str) -> Option<SessionId> {
        let session = self.session.lock().unwrap();
        let live = session.binding.as_ref().filter(|live| live.feed.is_some())?;
        let runs =
            |origin: &Origin| turn_id.is_empty() || origin.turn.as_ref().is_some_and(|(started, _)| started == turn_id);
        live.origins.values().any(runs).then(|| live.session.clone())
    }
}

pub(super) type Stored = Option<mpsc::Sender<Infallible>>;

#[cfg(test)]
mod tests;
