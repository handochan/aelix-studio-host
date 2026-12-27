use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use aionui_ai_agent::{AgentInstance, types::TurnDispatch};
use aionui_api_types::{ConversationRuntimeStateKind, ConversationRuntimeSummary};
use aionui_common::ConversationStatus;
use tokio::sync::Notify;
use tracing::{info, warn};

use crate::ConversationError;

#[derive(Debug, Default)]
pub struct ConversationRuntimeStateService {
    state: Mutex<ConversationRuntimeState>,
    release_notify: Notify,
}

#[derive(Debug, Default)]
struct ConversationRuntimeState {
    active_turns: HashMap<String, String>,
    idle_openings: HashMap<String, Vec<Arc<AtomicBool>>>,
    ordered_message_times: HashMap<String, i64>,
    deleting_conversations: HashSet<String>,
    cancelling_conversations: HashSet<String>,
    restarting_conversations: HashSet<String>,
    turn_stops: HashMap<String, TurnStop>,
    /// Keep a successor turn out until the preceding turn's Stop has settled. A
    /// ready agent may be reused by the successor, and the Stop's hooks act on
    /// everything queued for the conversation.
    pending_stops: HashMap<String, PendingStop>,
    /// User Stops admitted per conversation; see [`ActiveTurn`].
    user_stops: HashMap<String, u64>,
    /// The turn each (event, conversation) pair has already been reported for.
    /// One entry per pair, overwritten as turns advance, so it cannot grow with
    /// time. See [`ConversationRuntimeStateService::should_log_once_for_turn`].
    logged_once_per_turn: HashMap<(OncePerTurn, String), String>,
    shutting_down: bool,
}

impl ConversationRuntimeState {
    fn is_cancelling(&self, id: &str) -> bool {
        self.pending_stops.contains_key(id) || self.cancelling_conversations.contains(id)
    }
}

#[derive(Debug)]
struct PendingStop {
    turn_id: String,
    leases: usize,
}

/// The running turn an input was read for.
#[derive(Debug, Clone)]
pub(crate) struct ActiveTurn {
    pub(crate) turn_id: String,
    /// The conversation's user Stops at that time. Any later one covers the
    /// input, even if this turn had ended by then and its successor was stopped.
    stops: u64,
}

struct TurnStop {
    turn_id: String,
    gate: Arc<TurnDispatch>,
    deferred: bool,
    acknowledged: bool,
    sender: Option<AgentInstance>,
}

impl std::fmt::Debug for TurnStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnStop")
            .field("turn_id", &self.turn_id)
            .field("stopped", &self.gate.is_stopped())
            .field("sender", &self.sender.as_ref().map(AgentInstance::agent_type))
            .finish_non_exhaustive()
    }
}

pub(crate) enum StopAction {
    Unmatched,
    Idle,
    Deferred(StopLease),
    Ready(AgentInstance, StopLease),
}

pub(crate) struct StopLease {
    state: Arc<ConversationRuntimeStateService>,
    conversation: String,
    turn_id: String,
}

impl StopLease {
    pub(crate) fn acknowledge(&self) {
        let mut state = self.state.state.lock().unwrap();
        if let Some(stop) = state
            .turn_stops
            .get_mut(&self.conversation)
            .filter(|s| s.turn_id == self.turn_id)
        {
            stop.acknowledged = true;
        }
    }
}

impl Drop for StopLease {
    fn drop(&mut self) {
        let mut state = self.state.state.lock().unwrap();
        if let Some(count) = state.pending_stops.get_mut(&self.conversation) {
            count.leases -= 1;
            if count.leases == 0 {
                state.pending_stops.remove(&self.conversation);
                if state
                    .turn_stops
                    .get(&self.conversation)
                    .is_some_and(|s| s.turn_id == self.turn_id && !s.acknowledged)
                {
                    state.cancelling_conversations.remove(&self.conversation);
                }
                self.state.release_notify.notify_waiters();
            }
        }
    }
}

/// Events that are worth one log line per turn rather than one per attempt.
///
/// Both of these are reported from paths the cross-session drainer retries once
/// a second, so an unattended target turns each of them into hundreds of
/// identical lines. The FACT is per turn, not per attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OncePerTurn {
    /// A turn claim lost to the turn already running.
    ClaimRejected,
    /// A mid-turn write was refused because a confirmation card is pending.
    MidturnRefusal,
}

#[derive(Debug)]
pub struct TurnClaim {
    conversation_id: String,
    turn_id: String,
    state: Weak<ConversationRuntimeStateService>,
    released: bool,
    transcript_input: Option<aionui_db::AcpTranscriptInputGuard>,
}

/// One admitted ensure, warmup or replacement. The registration spans the
/// interval when no task slot exists. Its owner removes only this generation.
pub(crate) struct IdleOpening {
    conversation: String,
    state: Arc<ConversationRuntimeStateService>,
    stopped: Arc<AtomicBool>,
    restart: bool,
}

impl IdleOpening {
    pub(crate) fn stop_flag(&self) -> Arc<AtomicBool> {
        self.stopped.clone()
    }

    pub(crate) fn check(&self) -> Result<(), ConversationError> {
        if self.stopped.load(Ordering::Acquire) {
            Err(ConversationError::Busy {
                reason: "Runtime opening was stopped".into(),
            })
        } else {
            Ok(())
        }
    }
}

impl Drop for IdleOpening {
    fn drop(&mut self) {
        let mut state = self.state.state.lock().unwrap();
        if let Some(openings) = state.idle_openings.get_mut(&self.conversation)
            && let Some(index) = openings.iter().position(|g| Arc::ptr_eq(g, &self.stopped))
        {
            openings.swap_remove(index);
            if openings.is_empty() {
                state.idle_openings.remove(&self.conversation);
            }
            if self.restart {
                state.restarting_conversations.remove(&self.conversation);
                self.state.release_notify.notify_waiters();
            }
        }
    }
}

impl ConversationRuntimeState {
    fn user_stops(&self, conversation: &str) -> u64 {
        self.user_stops.get(conversation).copied().unwrap_or_default()
    }

    fn stop_idle_openings(&self, conversation: &str) {
        if let Some(openings) = self.idle_openings.get(conversation) {
            for opening in openings {
                opening.store(true, Ordering::Release);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeLifecycleState {
    Active,
    Deleting,
    Cancelling,
    ShuttingDown,
}

impl ConversationRuntimeStateService {
    pub fn try_claim_turn(
        self: &Arc<Self>,
        conversation_id: &str,
        turn_id: &str,
    ) -> Result<TurnClaim, ConversationError> {
        let mut state = self.lock_for_claim(conversation_id, turn_id)?;
        self.claim_turn(&mut state, conversation_id, turn_id)
    }

    /// Claim a turn for an input that found its own turn ended. `None` when a
    /// user Stop has arrived since the input was read: it belongs to what the
    /// user stopped.
    pub(crate) fn try_claim_turn_for_input(
        self: &Arc<Self>,
        conversation_id: &str,
        turn_id: &str,
        ended: &ActiveTurn,
    ) -> Result<Option<TurnClaim>, ConversationError> {
        let mut state = self.lock_for_claim(conversation_id, turn_id)?;
        if ended.stops != state.user_stops(conversation_id) {
            return Ok(None);
        }
        self.claim_turn(&mut state, conversation_id, turn_id).map(Some)
    }

    fn lock_for_claim(
        &self,
        conversation_id: &str,
        turn_id: &str,
    ) -> Result<MutexGuard<'_, ConversationRuntimeState>, ConversationError> {
        self.state.lock().map_err(|_| {
            warn!(
                conversation_id,
                turn_id, "conversation runtime state lock poisoned while claiming turn"
            );
            ConversationError::internal("conversation runtime state lock poisoned")
        })
    }

    fn claim_turn(
        self: &Arc<Self>,
        state: &mut ConversationRuntimeState,
        conversation_id: &str,
        turn_id: &str,
    ) -> Result<TurnClaim, ConversationError> {
        if state.shutting_down {
            info!(
                conversation_id,
                turn_id, "conversation runtime turn claim rejected because runtime is shutting down"
            );
            return Err(ConversationError::Busy {
                reason: "conversation runtime is shutting down".into(),
            });
        }

        if state.deleting_conversations.contains(conversation_id) {
            info!(
                conversation_id,
                turn_id, "conversation runtime turn claim rejected because conversation is deleting"
            );
            return Err(ConversationError::Busy {
                reason: format!("conversation {conversation_id} is being deleted"),
            });
        }

        if state.restarting_conversations.contains(conversation_id) {
            info!(
                conversation_id,
                turn_id, "conversation runtime turn claim rejected during restart"
            );
            return Err(ConversationError::RuntimeRestarting {
                conversation_id: conversation_id.to_owned(),
            });
        }

        if let Some(active_turn_id) = state.active_turns.get(conversation_id).cloned() {
            // Once per active turn, not once per attempt: the cross-session
            // drainer retries a queued delivery every second and loses the claim
            // identically each time, which is what turned this line into a
            // per-second stream.
            //
            // Keyed on the ACTIVE turn id, which is stable across those retries
            // — the REJECTED `turn_id` is freshly minted per attempt, so keying
            // on it would gate nothing. Inlined rather than calling
            // `should_log_once_for_turn`, which would deadlock on the lock this
            // scope is already holding.
            let worth_logging = {
                let key = (OncePerTurn::ClaimRejected, conversation_id.to_owned());
                let first = state
                    .logged_once_per_turn
                    .get(&key)
                    .is_none_or(|logged| *logged != active_turn_id);
                if first {
                    state.logged_once_per_turn.insert(key, active_turn_id.clone());
                }
                first
            };
            if worth_logging {
                info!(
                    conversation_id,
                    turn_id,
                    active_turn_id = %active_turn_id,
                    "conversation runtime turn claim rejected"
                );
            }
            return Err(ConversationError::Busy {
                reason: format!("conversation {conversation_id} is already running"),
            });
        }

        Self::check_stop_handoff(state, conversation_id)?;
        if let Some(old) = state.turn_stops.remove(conversation_id) {
            old.gate.stop();
        }
        state
            .active_turns
            .insert(conversation_id.to_owned(), turn_id.to_owned());

        info!(conversation_id, turn_id, "conversation runtime turn claimed");

        Ok(TurnClaim {
            conversation_id: conversation_id.to_owned(),
            turn_id: turn_id.to_owned(),
            state: Arc::downgrade(self),
            released: false,
            transcript_input: None,
        })
    }

    /// Claim a turn the AGENT started on its own (a CLI-initiated turn, or the
    /// follow-up turn claude opens for a mid-turn message it could not fold into
    /// the running one — verified in the design spec §6甲.2).
    ///
    /// Returns `None` when a turn is already claimed: for an agent-driven turn
    /// that is the NORMAL case (the message folded into the running turn), not an
    /// error, so it must not surface as 409.
    pub fn claim_for_agent_turn(self: &Arc<Self>, conversation_id: &str, turn_id: &str) -> Option<TurnClaim> {
        self.try_claim_turn(conversation_id, turn_id).ok()
    }

    pub fn is_claimed(&self, conversation_id: &str) -> bool {
        self.state
            .lock()
            .map(|state| state.active_turns.contains_key(conversation_id))
            .unwrap_or(false)
    }

    pub fn active_turn_id_for(&self, conversation_id: &str) -> Option<String> {
        self.state
            .lock()
            .ok()
            .and_then(|state| state.active_turns.get(conversation_id).cloned())
    }

    /// The running turn, as the reference point of an input meant for it.
    pub(crate) fn active_turn_for_input(&self, conversation_id: &str) -> Option<ActiveTurn> {
        let state = self.state.lock().ok()?;
        Some(ActiveTurn {
            turn_id: state.active_turns.get(conversation_id)?.clone(),
            stops: state.user_stops(conversation_id),
        })
    }

    /// Whether an input read during `turn` may still reach the agent. After a
    /// user Stop it may not, for good.
    pub(crate) fn admits_input(&self, conversation_id: &str, turn: &ActiveTurn) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.user_stops(conversation_id) == turn.stops)
    }

    pub(crate) async fn wait_for_stop_release(&self, conversation: &str, turn: &str) {
        loop {
            let released = self.release_notify.notified();
            if self
                .state
                .lock()
                .unwrap()
                .pending_stops
                .get(conversation)
                .is_none_or(|stop| stop.turn_id != turn)
            {
                return;
            }
            released.await;
        }
    }

    pub async fn wait_until_unclaimed(&self, conversation_id: &str) {
        loop {
            let notified = self.release_notify.notified();
            if self.state.lock().is_ok_and(|state| {
                !state.active_turns.contains_key(conversation_id) && !state.pending_stops.contains_key(conversation_id)
            }) {
                return;
            }
            notified.await;
        }
    }

    /// After an ACP input is interleaved, carry its ordering floor across
    /// every subsequent message row, including the next prompt's first row.
    pub(crate) fn message_time(&self, id: &str, now: i64, consumed_input: bool) -> i64 {
        let Ok(mut state) = self.state.lock() else { return now };
        if let Some(last) = state.ordered_message_times.get_mut(id) {
            *last = (*last).saturating_add(1).max(now);
            *last
        } else if consumed_input {
            let first = now.saturating_add(1);
            state.ordered_message_times.insert(id.to_owned(), first);
            first
        } else {
            now
        }
    }

    /// Serialize the SDK handoff with delete, restart and shutdown admission.
    pub(crate) fn with_relay_admission<T>(&self, id: &str, dispatch: impl FnOnce() -> T) -> Option<T> {
        self.with_approval_admission(id, |restarting| (!restarting).then(dispatch))
            .flatten()
    }

    /// A restarting runtime may confirm only the replacement slot's opening load.
    pub(crate) fn with_approval_admission<T>(&self, id: &str, dispatch: impl FnOnce(bool) -> T) -> Option<T> {
        let state = self.state.lock().ok()?;
        if state.shutting_down || state.deleting_conversations.contains(id) {
            return None;
        }
        Some(dispatch(state.restarting_conversations.contains(id)))
    }

    pub fn mark_deleting(&self, conversation_id: &str) -> bool {
        match self.state.lock() {
            Ok(mut state) => {
                state.deleting_conversations.insert(conversation_id.to_owned());
                let active = state.active_turns.contains_key(conversation_id);
                info!(conversation_id, active, "conversation marked deleting");
                active
            }
            Err(_) => {
                warn!(
                    conversation_id,
                    "conversation runtime state lock poisoned while marking delete"
                );
                false
            }
        }
    }

    pub fn clear_deleting(&self, conversation_id: &str) {
        match self.state.lock() {
            Ok(mut state) => {
                state.deleting_conversations.remove(conversation_id);
            }
            Err(_) => {
                warn!(
                    conversation_id,
                    "conversation runtime state lock poisoned while clearing delete"
                );
            }
        }
    }

    pub fn is_deleting(&self, conversation_id: &str) -> bool {
        self.state
            .lock()
            .map(|state| state.deleting_conversations.contains(conversation_id))
            .unwrap_or(false)
    }

    pub fn mark_cancelling(&self, conversation_id: &str) {
        match self.state.lock() {
            Ok(mut state) => {
                state.cancelling_conversations.insert(conversation_id.to_owned());
                info!(conversation_id, "conversation marked cancelling");
            }
            Err(_) => {
                warn!(
                    conversation_id,
                    "conversation runtime state lock poisoned while marking cancel"
                );
            }
        }
    }

    pub fn clear_cancelling(&self, conversation_id: &str) {
        match self.state.lock() {
            Ok(mut state) => {
                state.cancelling_conversations.remove(conversation_id);
            }
            Err(_) => {
                warn!(
                    conversation_id,
                    "conversation runtime state lock poisoned while clearing cancel"
                );
            }
        }
    }

    fn turn_stop<'a>(state: &'a mut ConversationRuntimeState, conversation: &str, turn: &str) -> &'a mut TurnStop {
        let stop = state
            .turn_stops
            .entry(conversation.to_owned())
            .or_insert_with(|| TurnStop {
                turn_id: turn.to_owned(),
                gate: Arc::default(),
                deferred: false,
                acknowledged: false,
                sender: None,
            });
        if stop.turn_id != turn {
            stop.gate.stop();
            *stop = TurnStop {
                turn_id: turn.to_owned(),
                gate: Arc::default(),
                deferred: false,
                acknowledged: false,
                sender: None,
            };
        }
        stop
    }

    pub(crate) fn turn_dispatch(&self, conversation: &str, turn: &str) -> Arc<TurnDispatch> {
        let mut state = self.state.lock().unwrap();
        if state.active_turns.get(conversation).map(String::as_str) == Some(turn) {
            return Self::turn_stop(&mut state, conversation, turn).gate.clone();
        }
        let expired = Arc::new(TurnDispatch::default());
        expired.stop();
        expired
    }

    /// Pin the submitting agent even if a concurrent eviction removes its
    /// task slot. Only the matching live turn can register a sender.
    pub(crate) fn register_sender(&self, id: &str, gate: &Arc<TurnDispatch>, agent: &AgentInstance) -> bool {
        let mut state = self.state.lock().unwrap();
        if let Some(stop) = state.turn_stops.get_mut(id)
            && Arc::ptr_eq(gate, &stop.gate)
            && !gate.is_stopped()
        {
            stop.sender = Some(agent.clone());
            return true;
        }
        false
    }

    pub(crate) fn finish_send(&self, id: &str, gate: &Arc<TurnDispatch>) {
        let mut state = self.state.lock().unwrap();
        if let Some(stop) = state.turn_stops.get_mut(id).filter(|s| Arc::ptr_eq(gate, &s.gate)) {
            stop.sender = None;
        }
    }

    pub fn defer_cancel(&self, conversation: &str, turn: &str) {
        let mut state = self.state.lock().unwrap();
        if state.active_turns.get(conversation).is_none_or(|active| active == turn) {
            let entry = Self::turn_stop(&mut state, conversation, turn);
            entry.gate.stop();
            entry.deferred = true;
        }
    }

    pub fn take_deferred_cancel(&self, conversation: &str, turn: &str) -> bool {
        let mut state = self.state.lock().unwrap();
        state
            .turn_stops
            .get_mut(conversation)
            .is_some_and(|s| s.turn_id == turn && std::mem::take(&mut s.deferred))
    }

    /// Mark this exact turn stopped *before* inspecting readiness. A factory
    /// can publish during lookup; it still observes this marker at submission.
    pub(crate) fn admit_stop(
        self: &Arc<Self>,
        conversation: &str,
        turn: &str,
        user_requested: bool,
        lookup_and_withdraw: impl FnOnce(bool) -> Option<AgentInstance>,
    ) -> StopAction {
        let mut state = self.state.lock().unwrap();
        let idle = match state.active_turns.get(conversation) {
            None if turn.is_empty() => true,
            Some(active) if active == turn => false,
            active => {
                info!(conversation_id=conversation,requested_turn_id=turn,active_turn_id=?active,"cancel ignored because turn id mismatched");
                return StopAction::Unmatched;
            }
        };
        if user_requested {
            *state.user_stops.entry(conversation.to_owned()).or_default() += 1;
        }
        if idle || user_requested {
            state.stop_idle_openings(conversation);
        }
        if idle {
            lookup_and_withdraw(true);
            return StopAction::Idle;
        }
        let stop = Self::turn_stop(&mut state, conversation, turn);
        stop.gate.stop();
        let registered = lookup_and_withdraw(false);
        let agent = stop.sender.clone().or(registered);
        stop.deferred |= agent.is_none();
        state
            .pending_stops
            .entry(conversation.to_owned())
            .or_insert_with(|| PendingStop {
                turn_id: turn.to_owned(),
                leases: 0,
            })
            .leases += 1;
        let lease = StopLease {
            state: self.clone(),
            conversation: conversation.to_owned(),
            turn_id: turn.to_owned(),
        };
        let Some(agent) = agent else {
            info!(
                conversation_id = conversation,
                turn_id = turn,
                "cancel deferred until the agent registers"
            );
            return StopAction::Deferred(lease);
        };
        state.cancelling_conversations.insert(conversation.to_owned());
        StopAction::Ready(agent, lease)
    }

    /// Run `action` if no turn holds the conversation, and keep one from
    /// claiming it meanwhile.
    pub(crate) fn while_unclaimed(&self, conversation: &str, action: impl FnOnce()) {
        let state = self.state.lock().unwrap();
        if !state.active_turns.contains_key(conversation) {
            action();
        }
    }

    fn check_stop_handoff(state: &ConversationRuntimeState, conversation: &str) -> Result<(), ConversationError> {
        if state.pending_stops.contains_key(conversation) {
            Err(ConversationError::Busy {
                reason: format!("conversation {conversation} already running a Stop handoff"),
            })
        } else {
            Ok(())
        }
    }

    /// Recheck the turn and detach the target without a successor claiming
    /// the conversation between the watchdog's comparison and its action.
    pub(crate) fn with_cancelling_turn<T>(
        &self,
        id: &str,
        turn: &str,
        detach: impl FnOnce() -> Option<T>,
    ) -> Option<T> {
        let state = self.state.lock().ok()?;
        if state.active_turns.get(id).map(String::as_str) == Some(turn) && state.cancelling_conversations.contains(id) {
            detach()
        } else {
            None
        }
    }

    pub fn is_cancelling(&self, conversation_id: &str) -> bool {
        self.state
            .lock()
            .map(|state| state.is_cancelling(conversation_id))
            .unwrap_or(false)
    }

    pub fn begin_restart(&self, conversation_id: &str) -> Result<(), ConversationError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| ConversationError::internal("conversation runtime state lock poisoned"))?;
        Self::begin_restart_locked(&mut state, conversation_id)
    }

    pub(crate) fn admit_opening(
        self: &Arc<Self>,
        conversation: &str,
        restart: bool,
    ) -> Result<IdleOpening, ConversationError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| ConversationError::internal("conversation runtime state lock poisoned"))?;
        Self::check_stop_handoff(&state, conversation)?;
        if restart {
            Self::begin_restart_locked(&mut state, conversation)?;
            state.stop_idle_openings(conversation);
        } else if state.restarting_conversations.contains(conversation) {
            return Err(ConversationError::RuntimeRestarting {
                conversation_id: conversation.into(),
            });
        }
        let stopped = Arc::new(AtomicBool::new(false));
        state
            .idle_openings
            .entry(conversation.to_owned())
            .or_default()
            .push(stopped.clone());
        Ok(IdleOpening {
            conversation: conversation.into(),
            state: self.clone(),
            stopped,
            restart,
        })
    }

    fn begin_restart_locked(
        state: &mut ConversationRuntimeState,
        conversation_id: &str,
    ) -> Result<(), ConversationError> {
        if state.shutting_down {
            return Err(ConversationError::Busy {
                reason: "conversation runtime is shutting down".into(),
            });
        }
        if state.deleting_conversations.contains(conversation_id) {
            return Err(ConversationError::Busy {
                reason: format!("conversation {conversation_id} is being deleted"),
            });
        }
        if !state.restarting_conversations.insert(conversation_id.to_owned()) {
            // Same condition the turn/config gates report, so it carries the same
            // code: a caller retrying on `runtime_restarting` needs one rule, not
            // one per entry point.
            return Err(ConversationError::RuntimeRestarting {
                conversation_id: conversation_id.to_owned(),
            });
        }
        info!(conversation_id, "conversation runtime marked restarting");
        Ok(())
    }

    /// Whether this event is still worth an `info` line for this turn.
    ///
    /// True once per (event, conversation, turn), then false. Both events it
    /// guards sit on paths the cross-session drainer retries every second, so
    /// an unattended target reprints them indefinitely: measured live, a single
    /// unanswered confirmation card produced exactly 600 identical lines over a
    /// 10-minute TTL. Repeats carry no information — the first line already
    /// names the conversation and the turn — so they are dropped here rather
    /// than downgraded to `debug`, which would merely move the flood into
    /// development, where that level is on.
    ///
    /// `turn_id` must be the ACTIVE turn, which is stable across retries. The
    /// claim rejection also has a rejected turn id, but the drainer mints a
    /// fresh one per attempt, so keying on that would gate nothing.
    ///
    /// A poisoned lock reports `true`: losing the gate means a noisy log, while
    /// losing the line means a silent rejection, and noisy beats silent.
    pub fn should_log_once_for_turn(&self, event: OncePerTurn, conversation_id: &str, turn_id: &str) -> bool {
        match self.state.lock() {
            Ok(mut state) => {
                let key = (event, conversation_id.to_owned());
                if state
                    .logged_once_per_turn
                    .get(&key)
                    .is_some_and(|logged| logged == turn_id)
                {
                    return false;
                }
                state.logged_once_per_turn.insert(key, turn_id.to_owned());
                true
            }
            Err(_) => true,
        }
    }

    pub fn clear_restarting(&self, conversation_id: &str) {
        match self.state.lock() {
            Ok(mut state) => {
                if state.restarting_conversations.remove(conversation_id) {
                    info!(conversation_id, "conversation runtime restart gate released");
                    self.release_notify.notify_waiters();
                }
            }
            Err(_) => warn!(
                conversation_id,
                "conversation runtime state lock poisoned while clearing restart"
            ),
        }
    }

    pub fn is_restarting(&self, conversation_id: &str) -> bool {
        self.state
            .lock()
            .map(|state| state.restarting_conversations.contains(conversation_id))
            .unwrap_or(true)
    }

    /// Clear turn-scoped state after the old process has been terminated while
    /// preserving the restart gate until the replacement runtime is ready.
    pub fn clear_turn_state_for_restart(&self, conversation_id: &str) {
        match self.state.lock() {
            Ok(mut state) => {
                let had_active_turn = state.active_turns.remove(conversation_id).is_some();
                let had_cancelling = state.cancelling_conversations.remove(conversation_id);
                if let Some(stop) = state.turn_stops.remove(conversation_id) {
                    stop.gate.stop();
                }
                if had_active_turn || had_cancelling {
                    info!(
                        conversation_id,
                        had_active_turn, had_cancelling, "conversation turn state cleared for restart"
                    );
                    self.release_notify.notify_waiters();
                }
            }
            Err(_) => warn!(
                conversation_id,
                "conversation runtime state lock poisoned while clearing restart turn"
            ),
        }
    }

    pub fn clear_conversation(&self, conversation_id: &str) {
        match self.state.lock() {
            Ok(mut state) => {
                state.stop_idle_openings(conversation_id);
                state.idle_openings.remove(conversation_id);
                let had_active_turn = state.active_turns.remove(conversation_id).is_some();
                let had_deleting = state.deleting_conversations.remove(conversation_id);
                let had_cancelling = state.cancelling_conversations.remove(conversation_id);
                let had_restarting = state.restarting_conversations.remove(conversation_id);
                if let Some(stop) = state.turn_stops.remove(conversation_id) {
                    stop.gate.stop();
                }
                state.ordered_message_times.remove(conversation_id);
                state.user_stops.remove(conversation_id);
                state
                    .logged_once_per_turn
                    .retain(|(_, conversation), _| conversation != conversation_id);
                if had_active_turn || had_deleting || had_cancelling || had_restarting {
                    info!(
                        conversation_id,
                        had_active_turn,
                        had_deleting,
                        had_cancelling,
                        had_restarting,
                        "conversation runtime state cleared"
                    );
                    drop(state);
                    self.release_notify.notify_waiters();
                }
            }
            Err(_) => {
                warn!(
                    conversation_id,
                    "conversation runtime state lock poisoned while clearing conversation"
                );
            }
        }
    }

    pub fn mark_shutting_down(&self) -> usize {
        match self.state.lock() {
            Ok(mut state) => {
                state.shutting_down = true;
                let active_turn_count = state.active_turns.len();
                info!(active_turn_count, "conversation runtime marked shutting down");
                active_turn_count
            }
            Err(_) => {
                warn!("conversation runtime state lock poisoned while marking shutdown");
                0
            }
        }
    }

    pub fn is_shutting_down(&self) -> bool {
        self.state.lock().map(|state| state.shutting_down).unwrap_or(true)
    }

    pub fn lifecycle_for(&self, conversation_id: &str) -> RuntimeLifecycleState {
        match self.state.lock() {
            Ok(state) => {
                if state.shutting_down {
                    RuntimeLifecycleState::ShuttingDown
                } else if state.deleting_conversations.contains(conversation_id) {
                    RuntimeLifecycleState::Deleting
                } else if state.is_cancelling(conversation_id) {
                    RuntimeLifecycleState::Cancelling
                } else {
                    RuntimeLifecycleState::Active
                }
            }
            Err(_) => {
                warn!(
                    conversation_id,
                    "conversation runtime state lock poisoned while reading lifecycle"
                );
                RuntimeLifecycleState::ShuttingDown
            }
        }
    }

    pub fn summary_from_parts(
        &self,
        conversation_id: &str,
        task_status: Option<ConversationStatus>,
        has_task: bool,
        pending_confirmations: usize,
        supports_midturn_delivery: bool,
    ) -> ConversationRuntimeSummary {
        let (active_turn_id, cancelling, restarting) = self
            .state
            .lock()
            .map(|state| {
                (
                    state.active_turns.get(conversation_id).cloned(),
                    state.is_cancelling(conversation_id),
                    state.restarting_conversations.contains(conversation_id),
                )
            })
            .unwrap_or((None, false, true));
        let claimed = active_turn_id.is_some();

        let state = if restarting {
            ConversationRuntimeStateKind::Restarting
        } else if pending_confirmations > 0 {
            ConversationRuntimeStateKind::WaitingConfirmation
        } else if cancelling {
            ConversationRuntimeStateKind::Cancelling
        } else if claimed && task_status != Some(ConversationStatus::Running) {
            ConversationRuntimeStateKind::Starting
        } else if claimed || task_status == Some(ConversationStatus::Running) {
            ConversationRuntimeStateKind::Running
        } else {
            ConversationRuntimeStateKind::Idle
        };

        let is_processing = state != ConversationRuntimeStateKind::Idle;

        ConversationRuntimeSummary {
            state,
            can_send_message: !is_processing,
            has_task,
            task_status,
            is_processing,
            pending_confirmations,
            turn_id: active_turn_id,
            supports_midturn_delivery,
            send_blocked_reason: None,
        }
    }

    fn release(&self, conversation_id: &str, turn_id: &str) -> bool {
        match self.state.lock() {
            Ok(mut state) => {
                let removed = match state.active_turns.get(conversation_id) {
                    Some(active_turn_id) if active_turn_id == turn_id => {
                        state.active_turns.remove(conversation_id);
                        if let Some(stop) = state.turn_stops.remove(conversation_id) {
                            stop.gate.stop();
                        }
                        true
                    }
                    Some(active_turn_id) => {
                        info!(
                            conversation_id,
                            turn_id,
                            active_turn_id = %active_turn_id,
                            "conversation runtime turn claim release ignored because turn id mismatched"
                        );
                        false
                    }
                    None => false,
                };

                if !removed {
                    return false;
                }

                let was_deleting = state.deleting_conversations.remove(conversation_id);
                state.cancelling_conversations.remove(conversation_id);
                info!(
                    conversation_id,
                    turn_id,
                    deleting = was_deleting,
                    "conversation runtime turn claim released"
                );
                drop(state);
                self.release_notify.notify_waiters();
                was_deleting
            }
            Err(_) => {
                warn!(
                    conversation_id,
                    turn_id, "conversation runtime state lock poisoned while releasing turn"
                );
                false
            }
        }
    }
}

impl TurnClaim {
    pub(crate) fn protect_transcript_input(&mut self, repo: &dyn aionui_db::IConversationRepository, id: &str) {
        self.transcript_input = repo.protect_acp_transcript_input(id);
    }

    pub fn turn_id(&self) -> &str {
        &self.turn_id
    }

    pub fn release(&mut self) -> bool {
        self.release_inner()
    }

    pub fn release_for_turn(&mut self, turn_id: &str) -> bool {
        if self.turn_id != turn_id {
            return false;
        }
        self.release_inner()
    }

    fn release_inner(&mut self) -> bool {
        if self.released {
            return false;
        }

        let was_deleting = self
            .state
            .upgrade()
            .map(|state| state.release(&self.conversation_id, &self.turn_id))
            .unwrap_or(false);
        self.transcript_input.take();
        self.released = true;
        was_deleting
    }
}

impl Drop for TurnClaim {
    fn drop(&mut self) {
        self.release_inner();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn acp_relay_message_order_survives_turn_boundary_within_one_clock_tick() {
        let state = Arc::new(ConversationRuntimeStateService::default());
        let turn = state.try_claim_turn("relay", "first").unwrap();
        assert_eq!(state.message_time("relay", 100, false), 100);
        assert_eq!(state.message_time("relay", 100, true), 101);
        assert_eq!(state.message_time("relay", 100, true), 102);
        assert_eq!(state.message_time("relay", 100, false), 103);
        drop(turn);
        let _turn = state.try_claim_turn("relay", "next").unwrap();
        assert_eq!(state.message_time("relay", 100, false), 104);
        assert_eq!(state.message_time("other", 100, false), 100);
    }

    #[test]
    fn claim_records_active_turn_id_in_summary() {
        let state = Arc::new(ConversationRuntimeStateService::default());
        let _claim = state
            .try_claim_turn("conv-1", "turn-a")
            .expect("claim should be created");

        assert_eq!(state.active_turn_id_for("conv-1").as_deref(), Some("turn-a"));

        let summary = state.summary_from_parts("conv-1", None, false, 0, false);
        assert_eq!(summary.turn_id.as_deref(), Some("turn-a"));
        assert_eq!(summary.state, ConversationRuntimeStateKind::Starting);
    }

    #[test]
    fn releasing_wrong_turn_does_not_clear_active_claim() {
        let state = Arc::new(ConversationRuntimeStateService::default());
        let mut claim = state
            .try_claim_turn("conv-1", "turn-a")
            .expect("claim should be created");

        assert!(!claim.release_for_turn("turn-b"));
        assert!(state.is_claimed("conv-1"));
        assert_eq!(state.active_turn_id_for("conv-1").as_deref(), Some("turn-a"));

        assert!(!claim.release_for_turn("turn-a"));
        assert!(!state.is_claimed("conv-1"));
    }

    #[test]
    fn a_midturn_send_does_not_mint_a_phantom_turn_id() {
        let svc = Arc::new(ConversationRuntimeStateService::default());
        let _claim = svc.try_claim_turn("conv-1", "t-1").expect("first claim");
        // A second send while t-1 runs must NOT create a second claim, and the
        // summary must keep reporting the REAL active turn.
        assert!(svc.claim_for_agent_turn("conv-1", "t-2").is_none());
        assert_eq!(svc.active_turn_id_for("conv-1").as_deref(), Some("t-1"));
    }

    #[test]
    fn an_agent_started_turn_claims_after_the_previous_one_released() {
        let svc = Arc::new(ConversationRuntimeStateService::default());
        let claim = svc.try_claim_turn("conv-1", "t-1").expect("first claim");
        drop(claim);
        let adopted = svc.claim_for_agent_turn("conv-1", "t-2").expect("adopted");
        assert_eq!(svc.active_turn_id_for("conv-1").as_deref(), Some("t-2"));
        drop(adopted);
    }

    #[test]
    fn claim_rejects_second_active_turn() {
        let state = Arc::new(ConversationRuntimeStateService::default());
        let _claim = state
            .try_claim_turn("conv-1", "turn-1")
            .expect("first claim should win");

        let err = state
            .try_claim_turn("conv-1", "turn-2")
            .expect_err("second claim should fail");
        assert!(err.to_string().contains("already running"));
    }

    #[test]
    fn claim_releases_on_drop() {
        let state = Arc::new(ConversationRuntimeStateService::default());
        {
            let _claim = state
                .try_claim_turn("conv-1", "turn-1")
                .expect("claim should be created");
            assert!(state.is_claimed("conv-1"));
        }

        assert!(!state.is_claimed("conv-1"));
        assert!(state.try_claim_turn("conv-1", "turn-2").is_ok());
    }

    #[tokio::test]
    async fn wait_until_unclaimed_completes_after_active_claim_releases() {
        let state = Arc::new(ConversationRuntimeStateService::default());
        let mut claim = state
            .try_claim_turn("conv-1", "turn-1")
            .expect("claim should be created");

        let waiter = {
            let state = state.clone();
            let (tx, rx) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                state.wait_until_unclaimed("conv-1").await;
                let _ = tx.send(());
            });
            rx
        };
        tokio::pin!(waiter);

        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut waiter)
                .await
                .is_err(),
            "waiter must stay pending while the claim is active"
        );

        let _ = claim.release();
        assert!(!state.is_claimed("conv-1"));
        tokio::time::timeout(std::time::Duration::from_secs(1), &mut waiter)
            .await
            .expect("waiter should finish after release")
            .expect("waiter task should send completion");
    }

    #[test]
    fn deleting_rejects_new_turn_claims() {
        let state = Arc::new(ConversationRuntimeStateService::default());

        state.mark_deleting("conv-1");

        let err = state
            .try_claim_turn("conv-1", "turn-1")
            .expect_err("deleting conversation should reject new turns");
        assert!(err.to_string().contains("being deleted"));
    }

    #[test]
    fn release_clears_deleting_flag_for_active_turn() {
        let state = Arc::new(ConversationRuntimeStateService::default());
        let mut claim = state
            .try_claim_turn("conv-1", "turn-1")
            .expect("claim should be created");

        state.mark_deleting("conv-1");
        assert!(state.is_deleting("conv-1"));

        assert!(claim.release());

        assert!(!state.is_deleting("conv-1"));
    }

    #[test]
    fn claim_rejects_when_shutting_down() {
        let state = Arc::new(ConversationRuntimeStateService::default());

        state.mark_shutting_down();

        let err = state
            .try_claim_turn("conv-1", "turn-1")
            .expect_err("shutting down runtime should reject new turns");
        assert!(err.to_string().contains("shutting down"));
    }

    #[test]
    fn lifecycle_prioritizes_shutdown_over_conversation_flags() {
        let state = Arc::new(ConversationRuntimeStateService::default());

        state.mark_deleting("conv-1");
        state.mark_cancelling("conv-1");
        assert_eq!(state.lifecycle_for("conv-1"), RuntimeLifecycleState::Deleting);

        state.mark_shutting_down();
        assert_eq!(state.lifecycle_for("conv-1"), RuntimeLifecycleState::ShuttingDown);
    }

    #[test]
    fn release_clears_cancelling_flag_for_active_turn() {
        let state = Arc::new(ConversationRuntimeStateService::default());
        let mut claim = state
            .try_claim_turn("conv-1", "turn-1")
            .expect("claim should be created");

        state.mark_cancelling("conv-1");
        assert!(state.is_cancelling("conv-1"));

        assert!(!claim.release());

        assert!(!state.is_cancelling("conv-1"));
    }

    #[test]
    fn clear_conversation_removes_active_turn_and_lifecycle_flags() {
        let state = Arc::new(ConversationRuntimeStateService::default());
        let _claim = state
            .try_claim_turn("conv-1", "turn-1")
            .expect("claim should be created");

        state.mark_deleting("conv-1");
        state.mark_cancelling("conv-1");
        state.clear_conversation("conv-1");

        assert!(!state.is_claimed("conv-1"));
        assert!(!state.is_deleting("conv-1"));
        assert!(!state.is_cancelling("conv-1"));
        assert!(state.active_turn_id_for("conv-1").is_none());
    }

    #[test]
    fn restart_gate_rejects_turns_and_duplicate_restarts_until_released() {
        let state = Arc::new(ConversationRuntimeStateService::default());

        state.begin_restart("conv-1").expect("first restart should claim gate");

        let duplicate = state
            .begin_restart("conv-1")
            .expect_err("duplicate restart should be rejected");
        assert!(matches!(duplicate, ConversationError::RuntimeRestarting { .. }));
        assert_eq!(duplicate.error_code(), "runtime_restarting");
        let turn = state
            .try_claim_turn("conv-1", "turn-1")
            .expect_err("send must be rejected while restart owns the runtime");
        // Asserted by CODE, not message text: clients gate on the code, so the
        // wording must stay free to change without breaking them.
        assert!(matches!(turn, ConversationError::RuntimeRestarting { .. }));
        assert_eq!(turn.error_code(), "runtime_restarting");

        let summary = state.summary_from_parts("conv-1", None, false, 0, false);
        assert_eq!(summary.state, ConversationRuntimeStateKind::Restarting);
        assert!(summary.is_processing);
        assert!(!summary.can_send_message);

        state.clear_restarting("conv-1");
        assert!(state.try_claim_turn("conv-1", "turn-2").is_ok());
    }

    #[test]
    fn clearing_old_turn_for_restart_preserves_restart_gate() {
        let state = Arc::new(ConversationRuntimeStateService::default());
        let _claim = state
            .try_claim_turn("conv-1", "turn-before-restart")
            .expect("turn should be active before restart");
        state.mark_cancelling("conv-1");
        state.begin_restart("conv-1").expect("restart should claim gate");

        state.clear_turn_state_for_restart("conv-1");

        assert!(!state.is_claimed("conv-1"));
        assert!(!state.is_cancelling("conv-1"));
        assert!(state.is_restarting("conv-1"));
        assert!(state.try_claim_turn("conv-1", "turn-during-restart").is_err());
    }

    #[test]
    fn summary_uses_claim_as_starting_state() {
        let state = Arc::new(ConversationRuntimeStateService::default());
        let _claim = state
            .try_claim_turn("conv-1", "turn-1")
            .expect("claim should be created");

        let summary = state.summary_from_parts("conv-1", None, false, 0, false);

        assert_eq!(summary.state, ConversationRuntimeStateKind::Starting);
        assert!(summary.is_processing);
        assert!(!summary.can_send_message);
    }

    /// Task-1 brief: `summary_from_parts` must pass the caller-supplied
    /// `supports_midturn_delivery` straight through, unmodified by any other
    /// runtime-state derivation.
    #[test]
    fn summary_from_parts_carries_supports_midturn_delivery_through() {
        let state = Arc::new(ConversationRuntimeStateService::default());

        let summary_true = state.summary_from_parts("conv-1", None, false, 0, true);
        assert!(summary_true.supports_midturn_delivery);

        let summary_false = state.summary_from_parts("conv-1", None, false, 0, false);
        assert!(!summary_false.supports_midturn_delivery);
    }

    #[test]
    fn summary_waiting_confirmation_takes_priority() {
        let state = Arc::new(ConversationRuntimeStateService::default());
        let _claim = state
            .try_claim_turn("conv-1", "turn-1")
            .expect("claim should be created");

        let summary = state.summary_from_parts("conv-1", Some(ConversationStatus::Running), true, 1, false);

        assert_eq!(summary.state, ConversationRuntimeStateKind::WaitingConfirmation);
        assert!(summary.is_processing);
        assert!(!summary.can_send_message);
    }

    #[test]
    fn cancelling_summary_keeps_processing_and_disables_send() {
        let state = Arc::new(ConversationRuntimeStateService::default());
        let _claim = state
            .try_claim_turn("conv-1", "turn-a")
            .expect("claim should be created");
        state.mark_cancelling("conv-1");

        let summary = state.summary_from_parts("conv-1", Some(ConversationStatus::Running), true, 0, false);

        assert_eq!(summary.state, ConversationRuntimeStateKind::Cancelling);
        assert_eq!(summary.turn_id.as_deref(), Some("turn-a"));
        assert!(summary.is_processing);
        assert!(!summary.can_send_message);
    }

    #[test]
    fn summary_uses_running_task_without_claim() {
        let state = Arc::new(ConversationRuntimeStateService::default());

        let summary = state.summary_from_parts("conv-1", Some(ConversationStatus::Running), true, 0, false);

        assert_eq!(summary.state, ConversationRuntimeStateKind::Running);
        assert!(summary.is_processing);
        assert!(!summary.can_send_message);
    }

    #[test]
    fn summary_idle_when_no_claim_running_task_or_confirmation() {
        let state = Arc::new(ConversationRuntimeStateService::default());

        let summary = state.summary_from_parts("conv-1", Some(ConversationStatus::Finished), true, 0, false);

        assert_eq!(summary.state, ConversationRuntimeStateKind::Idle);
        assert!(!summary.is_processing);
        assert!(summary.can_send_message);
    }

    // ── once-per-turn log gate ─────────────────────────────────────────

    /// The cross-session drainer retries a queued delivery once a SECOND and
    /// each retry re-reports the same rejection. Measured live: one unanswered
    /// confirmation card produced exactly 600 identical `mid-turn delivery
    /// refused` lines over a 10-minute TTL, and the claim rejection underneath
    /// it flooded at the same rate. The event is worth one entry per occasion,
    /// so the gate lets a turn's first attempt through and silences the rest.
    #[test]
    fn an_events_first_attempt_in_a_turn_is_worth_logging_once() {
        let state = ConversationRuntimeStateService::default();

        assert!(
            state.should_log_once_for_turn(OncePerTurn::MidturnRefusal, "conv-1", "turn-1"),
            "first attempt"
        );
        assert!(
            !state.should_log_once_for_turn(OncePerTurn::MidturnRefusal, "conv-1", "turn-1"),
            "the drainer's retries add no information"
        );
        assert!(
            !state.should_log_once_for_turn(OncePerTurn::MidturnRefusal, "conv-1", "turn-1"),
            "still silent however long the card stays unanswered"
        );
    }

    /// A new turn is a new occasion — otherwise a conversation that hits the
    /// same situation tomorrow would be silently un-diagnosable.
    #[test]
    fn a_later_turn_logs_again() {
        let state = ConversationRuntimeStateService::default();

        assert!(state.should_log_once_for_turn(OncePerTurn::MidturnRefusal, "conv-1", "turn-1"));
        assert!(state.should_log_once_for_turn(OncePerTurn::MidturnRefusal, "conv-1", "turn-2"));
        assert!(!state.should_log_once_for_turn(OncePerTurn::MidturnRefusal, "conv-1", "turn-2"));
    }

    #[test]
    fn conversations_are_gated_independently() {
        let state = ConversationRuntimeStateService::default();

        assert!(state.should_log_once_for_turn(OncePerTurn::MidturnRefusal, "conv-1", "turn-1"));
        assert!(
            state.should_log_once_for_turn(OncePerTurn::MidturnRefusal, "conv-2", "turn-1"),
            "another conversation's turn id must not silence this one"
        );
    }

    /// Two different events during the SAME turn each deserve a line: "the claim
    /// lost to a turn already running" and "a mid-turn write was refused because
    /// a card is pending" are different facts about that turn.
    #[test]
    fn different_events_in_one_turn_are_gated_independently() {
        let state = ConversationRuntimeStateService::default();

        assert!(state.should_log_once_for_turn(OncePerTurn::ClaimRejected, "conv-1", "turn-1"));
        assert!(
            state.should_log_once_for_turn(OncePerTurn::MidturnRefusal, "conv-1", "turn-1"),
            "a different event in the same turn is a different fact"
        );
        assert!(!state.should_log_once_for_turn(OncePerTurn::ClaimRejected, "conv-1", "turn-1"));
        assert!(!state.should_log_once_for_turn(OncePerTurn::MidturnRefusal, "conv-1", "turn-1"));
    }

    /// `try_claim_turn` cannot call `should_log_once_for_turn` — it already holds
    /// the lock that method takes — so it inlines the same compare-and-set. This
    /// pins that copy: a rejected claim must SPEND the gate for the active turn,
    /// or the inlined logic has drifted and the line floods again.
    #[test]
    fn a_rejected_claim_spends_its_own_log_gate() {
        let state = Arc::new(ConversationRuntimeStateService::default());
        let _claim = state.try_claim_turn("conv-1", "turn-1").expect("first claim wins");

        assert!(
            state.try_claim_turn("conv-1", "turn-2").is_err(),
            "a second claim loses while turn-1 runs"
        );

        assert!(
            !state.should_log_once_for_turn(OncePerTurn::ClaimRejected, "conv-1", "turn-1"),
            "the rejection already reported itself for this active turn"
        );
        assert!(
            state.should_log_once_for_turn(OncePerTurn::ClaimRejected, "conv-1", "turn-9"),
            "a different active turn is a new occasion"
        );
    }

    /// Clearing a conversation drops its gates with the rest of its state, so a
    /// deleted-then-recreated id does not inherit a stale one — and it must not
    /// take another conversation's gate with it.
    #[test]
    fn clearing_a_conversation_forgets_only_its_own_gates() {
        let state = ConversationRuntimeStateService::default();

        assert!(state.should_log_once_for_turn(OncePerTurn::MidturnRefusal, "conv-1", "turn-1"));
        assert!(state.should_log_once_for_turn(OncePerTurn::ClaimRejected, "conv-2", "turn-1"));

        state.clear_conversation("conv-1");

        assert!(
            state.should_log_once_for_turn(OncePerTurn::MidturnRefusal, "conv-1", "turn-1"),
            "conv-1 forgot"
        );
        assert!(
            !state.should_log_once_for_turn(OncePerTurn::ClaimRejected, "conv-2", "turn-1"),
            "conv-2 still remembers"
        );
    }
}
