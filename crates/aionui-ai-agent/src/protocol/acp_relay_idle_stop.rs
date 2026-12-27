//! A protected idle Stop joins the peer's cancel reply and the original H1
//! replies. This receipt belongs to one binding, independently of HTTP waiters.
use super::*;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::time::Instant;

#[derive(Clone)]
pub struct ManualStopWait {
    result: watch::Receiver<Option<Result<(), RelayError>>>,
    deadline: Instant,
}

impl ManualStopWait {
    pub async fn wait(mut self) -> Result<(), RelayError> {
        let result = tokio::time::timeout_at(self.deadline, self.result.wait_for(Option::is_some))
            .await
            .map_err(|_| RelayError::DeadlineUnknown)?
            .map_err(|_| RelayError::TransportUnknown)?;
        result.expect("settled receipt")
    }
}

pub(super) struct IdleStop {
    cancel_id: RequestId,
    cancel_written: bool,
    cancel_replied: bool,
    writes: HashSet<RequestId>,
    result: watch::Sender<Option<Result<(), RelayError>>>,
    deadline: Instant,
}

impl IdleStop {
    fn receipt(&self) -> Option<ManualStopWait> {
        (*self.result.borrow() != Some(Ok(()))).then(|| ManualStopWait {
            result: self.result.subscribe(),
            deadline: self.deadline,
        })
    }

    /// Waiters are refused rather than held once the outcome failed or its
    /// deadline passed. A late confirmation can still settle the receipt.
    fn unconfirmed(&self) -> bool {
        match &*self.result.borrow() {
            Some(Ok(())) => false,
            Some(Err(_)) => true,
            None => Instant::now() >= self.deadline,
        }
    }

    pub(super) fn fail(&self, reason: RelayError) {
        self.result.send_if_modified(|outcome| {
            if outcome.is_some() {
                return false;
            }
            *outcome = Some(Err(reason));
            true
        });
    }

    fn check_settled(&self) {
        if self.cancel_replied && self.writes.is_empty() && self.result.borrow().is_none() {
            self.result.send_replace(Some(Ok(())));
        }
    }

    pub(super) fn write_settled(&mut self, id: &RequestId, outcome: &Result<Value, RelayError>) {
        if self.writes.remove(id) {
            match outcome {
                Ok(_) | Err(RelayError::Agent(_)) => self.check_settled(),
                Err(reason) => self.fail(*reason),
            }
        }
    }

    /// Count the cancel's reply once, after inbound admission checked its
    /// envelope. A reply before the cancel's LF, or a repeated one, counts
    /// for nothing.
    fn cancel_reply(&mut self, reply: Result<Value, RelayError>) -> bool {
        if !self.cancel_written || self.cancel_replied {
            return false;
        }
        self.cancel_replied = true;
        match reply {
            Ok(Value::Object(fields)) if fields.is_empty() => self.check_settled(),
            Err(error) => self.fail(error),
            Ok(_) => self.fail(RelayError::TransportUnknown),
        }
        true
    }
}

pub(in crate::protocol) struct IdleCancelFrame {
    id: RequestId,
    retired: watch::Receiver<Option<RelayError>>,
}

impl IdleCancelFrame {
    pub(in crate::protocol) async fn write(
        mut self,
        writer: &mut (impl AsyncWrite + Unpin),
        relay: &RelayConnection,
        line: &str,
    ) -> std::io::Result<()> {
        use std::pin::Pin;
        use std::task::Poll;
        let mut sent = 0;
        while sent < line.len() {
            let attempt = std::future::poll_fn(|cx| {
                let mut session = relay.session.lock().unwrap();
                let stop = session.idle_stop.as_mut().filter(|s| s.cancel_id == self.id);
                // A committed partial frame must finish on this pipe before a
                // replacement open. A retired, entirely unsent cancel is dropped.
                if sent == 0 && stop.is_none() {
                    return Poll::Ready(Ok(None));
                }
                let result = Pin::new(&mut *writer).poll_write(cx, &line.as_bytes()[sent..]);
                if let Poll::Ready(Ok(n)) = result
                    && sent + n == line.len()
                    && let Some(stop) = stop
                {
                    stop.cancel_written = true;
                }
                result.map(|r| r.map(Some))
            });
            let n = tokio::select! {
                biased;
                _ = self.retired.changed(), if sent == 0 => return Ok(()),
                result = attempt => result?,
            };
            match n {
                None => return Ok(()),
                Some(0) => return Err(std::io::ErrorKind::WriteZero.into()),
                Some(n) => sent += n,
            }
        }
        writer.flush().await
    }
}

impl RelayConnection {
    pub(crate) fn stop_idle_approvals(&self) -> Option<ManualStopWait> {
        let mut session = self.session.lock().unwrap();
        self.approvals.stop();
        if let Some(receipt) = session.idle_stop.as_ref().and_then(IdleStop::receipt) {
            return Some(receipt);
        }
        let sid = &session.binding.as_ref()?.session;
        let mut writes = HashSet::new();
        for (id, request) in self.wire.lock().unwrap().iter() {
            if request.manual_generation == Some(session.open_generation) {
                if request.started.load(Ordering::Acquire) {
                    writes.insert(id.clone());
                } else {
                    request.revoked.cancel();
                }
            }
        }
        if writes.is_empty() {
            return None;
        }
        let cancel_id = RequestId::Str(format!("studio-idle-stop-{}", uuid::Uuid::new_v4()));
        let frame = StandardFrame {
            line: json!({"jsonrpc":"2.0","id":cancel_id,"method":"session/cancel","params":{"sessionId":sid}})
                .to_string()
                + "\n",
            request_id: None,
            manual: None,
            idle_cancel: Some(IdleCancelFrame {
                id: cancel_id.clone(),
                retired: session.binding_generation.subscribe(),
            }),
        };
        let stop = IdleStop {
            cancel_id,
            writes,
            cancel_written: false,
            cancel_replied: false,
            result: watch::channel(None).0,
            deadline: Instant::now() + DEADLINE,
        };
        let receipt = stop.receipt();
        tracing::info!(
            generation = session.open_generation,
            pending_writes = stop.writes.len(),
            "Stopping protected idle ACP writes"
        );
        if let Some(writer) = self.approvals.writer() {
            let done = stop.result.clone();
            let deadline = stop.deadline;
            tokio::spawn(async move {
                if !matches!(tokio::time::timeout_at(deadline, writer.send(frame)).await, Ok(Ok(()))) {
                    done.send_if_modified(|v| {
                        if v.is_some() {
                            return false;
                        }
                        *v = Some(Err(RelayError::TransportUnknown));
                        true
                    });
                }
            });
        } else {
            stop.fail(RelayError::TransportUnknown);
        }
        session.idle_stop = Some(stop);
        receipt
    }

    pub(crate) fn manual_write_wait(&self, request: &AcpExtensionRequest) -> Option<ManualStopWait> {
        let session = self.session.lock().unwrap();
        session.binding.as_ref().filter(|live| live.id == request.binding_id)?;
        session.write_wait(&request.method)
    }

    pub(crate) fn prompt_stop_wait(&self, sid: &SessionId) -> Option<ManualStopWait> {
        let session = self.session.lock().unwrap();
        session.binding.as_ref().filter(|live| live.session == *sid)?;
        session.idle_stop.as_ref()?.receipt()
    }

    /// The live binding refuses new prompts after an unconfirmed idle Stop.
    pub(crate) fn refuses_prompts(&self) -> bool {
        let session = self.session.lock().unwrap();
        session.binding.is_some() && session.idle_stop.as_ref().is_some_and(IdleStop::unconfirmed)
    }

    pub(super) fn is_idle_cancel(&self, id: &RequestId) -> bool {
        let session = self.session.lock().unwrap();
        session.idle_stop.as_ref().is_some_and(|stop| &stop.cancel_id == id)
    }

    /// `None` when `id` names no idle cancel; otherwise whether the admitted
    /// reply counted.
    pub(super) fn idle_cancel_reply(
        &self,
        id: &RequestId,
        reply: impl FnOnce() -> Result<Value, RelayError>,
    ) -> Option<bool> {
        let mut session = self.session.lock().unwrap();
        let stop = session.idle_stop.as_mut().filter(|stop| &stop.cancel_id == id)?;
        Some(stop.cancel_reply(reply()))
    }

    /// An extension request left the wire: end its approval operation and
    /// settle it in a captured idle Stop.
    pub(super) fn extension_retired(&self, id: &RequestId, outcome: &Result<Value, RelayError>) {
        self.approvals.end_operation(id);
        if let Some(stop) = self.session.lock().unwrap().idle_stop.as_mut() {
            stop.write_settled(id, outcome);
        }
    }
}

impl RelaySession {
    pub(super) fn write_wait(&self, method: &str) -> Option<ManualStopWait> {
        if !matches!(
            method,
            "_aelix/session/profiles/use"
                | "_aelix/session/selections/set"
                | "_aelix/session/tools/set-active"
                | "_aelix/session/extensions/overrides/set"
        ) {
            return None;
        }
        self.idle_stop.as_ref()?.receipt()
    }
}
