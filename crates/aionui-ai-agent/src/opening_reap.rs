//! A saved conversation may have only one provisional Studio ACP writer.
//! The completion outlives both the requesting future and its worker map entry.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use tokio::sync::watch;

use crate::AgentError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Pending,
    Released,
    Failed,
}

#[derive(Clone, Debug)]
pub(crate) struct Reap(watch::Receiver<Outcome>);

impl Reap {
    pub(crate) async fn wait(mut self) -> Result<(), AgentError> {
        let result = self.0.wait_for(|v| *v != Outcome::Pending).await;
        match result {
            Ok(status) if *status == Outcome::Released => Ok(()),
            _ => Err(AgentError::ProvisionalReapUnconfirmed),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct OpeningReaps(Arc<Mutex<HashMap<String, Reap>>>);

impl OpeningReaps {
    pub(crate) async fn wait_previous(&self, id: &str) -> Result<(), AgentError> {
        let previous = self.0.lock().unwrap().get(id).cloned();
        if let Some(reap) = previous {
            tracing::debug!(name: "waiting_for_previous_acp_exit", conversation_id = id, "Waiting for the previous provisional ACP load");
            reap.wait().await?;
        }
        Ok(())
    }

    pub(crate) async fn reserve(&self, id: &str) -> Result<OpeningPermit, AgentError> {
        loop {
            let previous = {
                let mut slots = self.0.lock().unwrap();
                if let Some(previous) = slots.get(id) {
                    previous.clone()
                } else {
                    let (done, wait) = watch::channel(Outcome::Pending);
                    slots.insert(id.into(), Reap(wait));
                    return Ok(OpeningPermit {
                        id: id.into(),
                        slots: self.clone(),
                        done: Some(done),
                        published: false,
                    });
                }
            };
            previous.wait().await?;
        }
    }

    fn release(&self, id: &str, done: watch::Sender<Outcome>) {
        // Only the holder can remove its own entry. A failed reap retains it.
        self.0.lock().unwrap().remove(id);
        done.send_replace(Outcome::Released);
    }
}

#[derive(Debug)]
pub(crate) struct OpeningPermit {
    id: String,
    slots: OpeningReaps,
    done: Option<watch::Sender<Outcome>>,
    published: bool,
}

impl OpeningPermit {
    pub(crate) fn publish(&mut self) {
        self.published = true;
    }
    pub(crate) fn ready(mut self) {
        if let Some(done) = self.done.take() {
            self.slots.release(&self.id, done);
        }
    }

    pub(crate) fn reap(
        mut self,
        kill: tokio::task::JoinHandle<Result<(), AgentError>>,
        observed_exit: impl FnOnce() -> bool + Send + 'static,
    ) -> Reap {
        let done = self.done.take().expect("opening owns its completion");
        let wait = Reap(done.subscribe());
        let id = self.id.clone();
        let slots = self.slots.clone();
        tokio::spawn(async move {
            // A returned kill error, a lost worker, or an exit monitor that
            // closed without publishing a status cannot release the next writer.
            if matches!(kill.await, Ok(Ok(()))) && observed_exit() {
                slots.release(&id, done);
            } else {
                tracing::error!(conversation_id=%id,"Provisional ACP exit unconfirmed; blocking session reopen");
                done.send_replace(Outcome::Failed);
            }
        });
        wait
    }
}

impl Drop for OpeningPermit {
    fn drop(&mut self) {
        // An abandoned reservation is harmless before publication. A published
        // process needs either an explicit ready handoff or a checked reap.
        if let Some(done) = self.done.take() {
            if self.published {
                done.send_replace(Outcome::Failed);
            } else {
                self.slots.release(&self.id, done);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_reap_survives_cancelled_waiter_and_blocks_only_its_conversation() {
        let slots = OpeningReaps::default();
        let owner = slots.reserve("saved").await.unwrap();
        let (release, hold) = tokio::sync::oneshot::channel();
        let reap = owner.reap(
            tokio::spawn(async {
                hold.await.unwrap();
                Err(AgentError::internal("fixture kill failed"))
            }),
            || true,
        );
        let mut original = Box::pin(reap.wait());
        assert!(futures_util::poll!(&mut original).is_pending());
        drop(original);
        let retry = slots.reserve("saved");
        tokio::pin!(retry);
        assert!(futures_util::poll!(&mut retry).is_pending());
        release.send(()).unwrap();
        assert!(matches!(retry.await, Err(AgentError::ProvisionalReapUnconfirmed)));
        assert!(matches!(
            slots.reserve("saved").await,
            Err(AgentError::ProvisionalReapUnconfirmed)
        ));
        slots.reserve("independent").await.unwrap();
    }

    #[tokio::test]
    async fn kill_without_an_observed_exit_keeps_retry_closed() {
        let slots = OpeningReaps::default();
        let permit = slots.reserve("saved").await.unwrap();
        let reap = permit.reap(tokio::spawn(async { Ok(()) }), || false);
        assert!(matches!(reap.wait().await, Err(AgentError::ProvisionalReapUnconfirmed)));
        assert!(matches!(
            slots.wait_previous("saved").await,
            Err(AgentError::ProvisionalReapUnconfirmed)
        ));
    }
}
