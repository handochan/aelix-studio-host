use agent_client_protocol::schema::v1::RequestId;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::Instant;

use super::{DEADLINE, OpenAttempt, RelayConnection, RelayError, sdk_ack};

pub(crate) const LOCAL_TIMEOUT: &str = "hostRequestDeadline";

pub(super) struct PendingStandard {
    pub method: String,
    pub written: bool,
    pub deadline: Instant,
    /// The open attempt this request belongs to.
    pub open: Option<u64>,
    session_id: Option<String>,
}

impl PendingStandard {
    fn deadline_for(method: &str) -> Instant {
        let budget = if method == "session/prompt" {
            Duration::from_secs(3600)
        } else {
            DEADLINE
        };
        Instant::now() + budget
    }

    fn new(method: &str, deadline: Instant) -> Self {
        Self {
            method: method.to_owned(),
            written: false,
            deadline,
            open: None,
            session_id: None,
        }
    }
}

impl RelayConnection {
    /// The SDK registers the subscriber synchronously and allocates the ID.
    /// Hold the wire ledger lock across that operation so a queued write
    /// cannot outrun registration. The deadline includes queue/backpressure time.
    pub(in crate::protocol) fn start_standard<T>(
        &self,
        method: &str,
        send: impl FnOnce() -> agent_client_protocol::SentRequest<T>,
    ) -> agent_client_protocol::SentRequest<T> {
        self.start_before(method, PendingStandard::deadline_for(method), send)
    }

    /// Start `session/new`, `load` or `fork` for one open attempt. Admitting
    /// its reply binds the session before the next line is read.
    pub(in crate::protocol) fn start_open<T>(
        &self,
        method: &str,
        attempt: &OpenAttempt,
        send: impl FnOnce() -> agent_client_protocol::SentRequest<T>,
    ) -> agent_client_protocol::SentRequest<T> {
        let mut request = PendingStandard::new(method, PendingStandard::deadline_for(method));
        request.open = Some(attempt.generation);
        self.start(request, send)
    }

    pub(in crate::protocol) fn start_before<T>(
        &self,
        method: &str,
        deadline: Instant,
        send: impl FnOnce() -> agent_client_protocol::SentRequest<T>,
    ) -> agent_client_protocol::SentRequest<T> {
        self.start(PendingStandard::new(method, deadline), send)
    }

    fn start<T>(
        &self,
        request: PendingStandard,
        send: impl FnOnce() -> agent_client_protocol::SentRequest<T>,
    ) -> agent_client_protocol::SentRequest<T> {
        if !self.aelix_admission() && request.method != "initialize" {
            return send();
        }
        let mut pending = self.standard_pending.lock().unwrap();
        let sent = send();
        pending.insert(sent.id().clone(), request);
        self.pending_changed.notify_one();
        sent
    }

    pub(super) fn prepare_standard_write(
        &self,
        id: &RequestId,
        method: &str,
        params: Option<&serde_json::value::RawValue>,
        legacy: bool,
    ) -> bool {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Session {
            session_id: String,
        }
        let mut pending = self.standard_pending.lock().unwrap();
        if !self.aelix_admission() && method != "initialize" {
            return true;
        }
        let Some(request) = pending.get_mut(id) else {
            return false;
        };
        if request.deadline <= Instant::now() || request.method != method {
            return false;
        }
        if method == "session/prompt" {
            request.session_id = params
                .and_then(|p| serde_json::from_str::<Session>(p.get()).ok())
                .map(|p| p.session_id);
        }
        request.written = legacy;
        true
    }

    #[cfg(test)]
    pub(in crate::protocol) fn register_test_request(&self, id: RequestId, method: &str) {
        self.standard_pending
            .lock()
            .unwrap()
            .insert(id, PendingStandard::new(method, PendingStandard::deadline_for(method)));
    }

    /// One written open request of `attempt`, as `start_open` registers it.
    #[cfg(test)]
    pub(in crate::protocol) fn register_test_open(&self, id: RequestId, method: &str, attempt: &OpenAttempt) {
        let mut request = PendingStandard::new(method, PendingStandard::deadline_for(method));
        request.open = Some(attempt.generation);
        request.written = true;
        self.standard_pending.lock().unwrap().insert(id, request);
    }

    pub(in crate::protocol) fn pending_method(&self, id: &RequestId) -> Option<String> {
        self.standard_pending
            .lock()
            .unwrap()
            .get(id)
            .filter(|r| r.written && r.deadline > Instant::now())
            .map(|r| r.method.clone())
    }

    pub(super) fn retire_standard_if(
        &self,
        id: &RequestId,
        admit: impl FnOnce(&PendingStandard) -> bool,
    ) -> Option<PendingStandard> {
        let request = {
            let mut pending = self.standard_pending.lock().unwrap();
            if !admit(pending.get(id)?) {
                return None;
            }
            pending.remove(id)?
        };
        let mut session = self.session.lock().unwrap();
        if let Some(prompt) = session.prompt.as_mut().filter(|prompt| &prompt.request_id == id) {
            prompt.receiving_on_wire = false;
            // ACP does not wait for them any more, whether it said so or not.
            let turn = prompt.turn_id.clone();
            if let Some(live) = &mut session.binding {
                live.withdraw_questions(|question| question.is_of(&turn));
            }
        }
        Some(request)
    }

    // Called by the API-side awaiter, outside the SDK's private tracing
    // dispatch. Only Host method names and counts cross this boundary.
    pub(in crate::protocol) fn log_settlement(&self, method: &str) {
        if self.aelix_admission() && tracing::enabled!(tracing::Level::DEBUG) {
            let standard = self.standard_pending.lock().unwrap().len();
            let extensions = self.wire.lock().unwrap().len();
            tracing::debug!(
                method,
                pending_standard = standard,
                pending_extensions = extensions,
                "ACP request settled"
            );
        }
    }

    pub(super) fn observe_cancel(&self, method: &str, params: Option<&serde_json::value::RawValue>) {
        if !self.aelix_admission() || !matches!(method, "$/cancel_request" | "session/cancel") {
            return;
        }
        let Some(params) = params.and_then(|p| serde_json::from_str::<Value>(p.get()).ok()) else {
            return;
        };
        if method == "$/cancel_request" {
            if let Ok(id) = serde_json::from_value::<RequestId>(params["requestId"].clone()) {
                self.cancel_standard(&id);
            }
        } else if let Some(sid) = params["sessionId"].as_str() {
            // Standard session/cancel allows final updates and a cancelled prompt
            // result. Bound that drain even when the child stays alive and silent.
            for request in self.standard_pending.lock().unwrap().values_mut() {
                if request.session_id.as_deref() == Some(sid) {
                    request.deadline = request.deadline.min(Instant::now() + DEADLINE);
                }
            }
            self.pending_changed.notify_one();
        }
    }

    pub(crate) fn cancel_standard(&self, id: &RequestId) {
        if self.retire_standard_if(id, |_| true).is_some()
            && let Some(local) = self.local_incoming.get()
        {
            let reply = json!({"jsonrpc":"2.0","id":id,"error":{"code":-32800,"message":"Request cancelled"}});
            let _ = local.send(Ok(reply.to_string()));
        }
    }

    /// This future runs alongside stdout, including while the child is silent.
    /// It has one waiter per connection and never creates per-request timer tasks.
    pub(crate) async fn next_timeout(&self) -> String {
        loop {
            let changed = self.pending_changed.notified();
            let deadline = if self.aelix_admission() || !self.peer_identified() {
                let standard = self.standard_pending.lock().unwrap().values().map(|r| r.deadline).min();
                let extension = self.wire.lock().unwrap().values().map(|r| r.deadline).min();
                standard.into_iter().chain(extension).min()
            } else {
                None
            };
            let Some(deadline) = deadline else {
                changed.await;
                continue;
            };
            tokio::select! {
                _ = changed => continue,
                _ = tokio::time::sleep_until(deadline) => {}
            }
            let now = Instant::now();
            let expired = self
                .standard_pending
                .lock()
                .unwrap()
                .iter()
                .find(|(_, request)| request.deadline <= now)
                .map(|(id, _)| id.clone());
            if let Some(id) = expired
                && self.retire_standard_if(&id, |r| r.deadline <= now).is_some()
            {
                return json!({"jsonrpc":"2.0","id":id,"error":{"code":-32603,"message":"ACP request timed out",
                    "data":{(LOCAL_TIMEOUT):true}}})
                .to_string();
            }
            let expired = {
                let mut wire = self.wire.lock().unwrap();
                let id = wire.iter().find(|(_, r)| r.deadline <= now).map(|(id, _)| id.clone());
                id.and_then(|id| wire.remove(&id).map(|request| (id, request)))
            };
            if let Some((id, request)) = expired {
                let outcome = Err(RelayError::DeadlineUnknown);
                self.extension_retired(&id, &outcome);
                let _ = request.reply.send(outcome);
                return sdk_ack(&id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::acp_transcript::TranscriptCapture;
    use serde_json::value::to_raw_value;

    #[tokio::test(start_paused = true)]
    async fn stop_bounds_only_the_matching_prompt_and_its_delimiter_cannot_reopen_it() {
        let relay = RelayConnection::new(true, true);
        relay.identify_peer(true);
        let id = RequestId::Number(3);
        relay.register_test_request(id.clone(), "session/prompt");
        let session = to_raw_value(&json!({"sessionId":"test-session"})).unwrap();
        assert!(relay.prepare_standard_write(&id, "session/prompt", Some(&session), false));
        relay.session.lock().unwrap().prompt = Some(super::super::ActivePrompt {
            turn_id: "turn".into(),
            seen: Default::default(),
            request_id: id.clone(),
            written: false,
            receiving_on_wire: false,
        });
        let other = to_raw_value(&json!({"sessionId":"other-session"})).unwrap();
        relay.observe_cancel("session/cancel", Some(&other));
        assert!(relay.standard_pending.lock().unwrap()[&id].deadline > Instant::now() + DEADLINE);
        relay.observe_cancel("session/cancel", Some(&session));
        assert_eq!(
            relay.standard_pending.lock().unwrap()[&id].deadline,
            Instant::now() + DEADLINE
        );
        tokio::time::advance(DEADLINE).await;
        let timeout: Value = serde_json::from_str(&relay.next_timeout().await).unwrap();
        assert_eq!(timeout["error"]["data"][LOCAL_TIMEOUT], true);
        assert!(
            relay
                .write_standard_delimiter(&id, || std::task::Poll::Ready(Ok(1)))
                .is_ready()
        );
        assert!(!relay.session.lock().unwrap().prompt.as_ref().unwrap().receiving_on_wire);
        assert!(relay.standard_pending.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_queued_request_cannot_be_written_or_resurrected() {
        let relay = RelayConnection::new(true, true);
        relay.identify_peer(true);
        let id = RequestId::Number(5);
        relay.register_test_request(id.clone(), "session/load");
        assert!(relay.pending_method(&id).is_none());
        tokio::time::advance(DEADLINE).await;
        let result: Value = serde_json::from_str(&relay.next_timeout().await).unwrap();
        assert_eq!(result["id"], 5);
        assert!(!relay.prepare_standard_write(&id, "session/load", None, false));
        assert!(
            relay
                .first_standard_write(&id, || panic!("a retired request must never reach stdin"))
                .is_none()
        );
        assert!(relay.standard_pending.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn silence_expires_the_entry_and_late_input_is_dropped() {
        let relay = RelayConnection::new(true, true);
        relay.identify_peer(true);
        let id = RequestId::Number(1);
        relay.observe_test_request(&json!({"jsonrpc":"2.0","id":id,"method":"session/load","params":{}}).to_string());
        tokio::time::advance(DEADLINE).await;
        let timeout: Value = serde_json::from_str(&relay.next_timeout().await).unwrap();
        assert_eq!(timeout["error"]["data"][LOCAL_TIMEOUT], true);
        assert!(relay.standard_pending.lock().unwrap().is_empty());
        assert!(
            relay
                .admit_aelix(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#, &TranscriptCapture::default())
                .is_none()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_retires_only_its_request_and_cannot_complete_it_twice() {
        let relay = RelayConnection::new(false, false);
        let (local, mut rx) = tokio::sync::mpsc::unbounded_channel();
        relay.local_incoming.set(local).unwrap();
        for id in [1, 2] {
            relay.observe_test_request(
                &json!({"jsonrpc":"2.0","id":id,"method":"session/set_mode","params":{}}).to_string(),
            );
        }
        let params = to_raw_value(&json!({"requestId":1})).unwrap();
        relay.observe_cancel("$/cancel_request", Some(&params));
        let reply: Value = serde_json::from_str(&rx.recv().await.unwrap().unwrap()).unwrap();
        assert_eq!(reply["error"]["code"], -32800);
        relay.observe_cancel("$/cancel_request", Some(&params));
        assert!(rx.try_recv().is_err());
        assert!(relay.pending_method(&RequestId::Number(2)).is_some());
        assert!(
            relay
                .admit_aelix(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#, &TranscriptCapture::default())
                .is_none()
        );
        relay.disconnected();
        assert!(relay.standard_pending.lock().unwrap().is_empty());
    }
}
