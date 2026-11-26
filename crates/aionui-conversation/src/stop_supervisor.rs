//! Supervise a user Stop from admission through backend handoff and drain.
use std::sync::Arc;

use aionui_ai_agent::{AgentError, AgentInstance, IWorkerTaskManager, types::TurnDispatch};
use aionui_common::{AgentKillReason, AgentType, ErrorChain};
use tokio::{
    sync::watch,
    time::{Instant, timeout},
};
use tracing::warn;

use crate::{
    runtime_state::{ConversationRuntimeStateService, ReadyStop},
    service::ACP_CANCEL_DRAIN_TIMEOUT,
};

struct Targets {
    manager: Arc<dyn IWorkerTaskManager>,
    conversation: String,
    turn: String,
    agents: Vec<Arc<AgentInstance>>,
    dispatch: Arc<TurnDispatch>,
}

impl Targets {
    fn retire(&self) -> watch::Receiver<bool> {
        self.dispatch.retire_submission(|| {
            let mut workers = tokio::task::JoinSet::new();
            for agent in &self.agents {
                // An eviction may already have replaced the slot since admission.
                // The fallback addresses the captured object, never its successor.
                let shutdown = self
                    .manager
                    .retire_cancelled_task(&self.conversation, agent)
                    .unwrap_or_else(|| agent.kill_and_wait(Some(AgentKillReason::UserCancelTimeout)));
                workers.spawn(shutdown);
            }
            async move {
                workers.join_all().await;
            }
        })
    }

    async fn ordered_cancel(&self) -> Result<bool, AgentError> {
        let Some(_permit) = self.dispatch.cancel_permit().await else {
            return Ok(false);
        };
        let mut first_error = None;
        for agent in &self.agents {
            if let Err(error) = agent.cancel().await {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(true), Err)
    }
}

pub(super) async fn supervise(
    runtime: Arc<ConversationRuntimeStateService>,
    manager: Arc<dyn IWorkerTaskManager>,
    conversation: String,
    turn: String,
    stop: ReadyStop,
    deadline: Instant,
) -> Result<(), AgentError> {
    let targets = Targets {
        manager,
        conversation,
        turn,
        agents: stop.targets,
        dispatch: stop.dispatch,
    };
    // Keep the polled Cancel (including its permit) alive until retirement
    // has invalidated the stream. A duplicate cannot slip into a partial frame.
    let retirement = {
        let cancel = targets.ordered_cancel();
        tokio::pin!(cancel);
        tokio::select! {
            biased;
            _ = targets.dispatch.retired() => Some(targets.retire()),
            _ = tokio::time::sleep_until(deadline) => {
                warn!(conversation_id=%targets.conversation,turn_id=%targets.turn,
                    "Stop handoff timed out; retiring the submitting transport");
                Some(targets.retire())
            }
            result = &mut cancel => match result {
                Ok(true) => None,
                Ok(false) => Some(targets.retire()),
                Err(error) => {
                    warn!(conversation_id=%targets.conversation,turn_id=%targets.turn,error=%ErrorChain(&error),"Failed to cancel agent");
                    return Err(error)
                }
            }
        }
    };
    match retirement {
        Some(mut done) => {
            let finished = async {
                done.wait_for(|done| *done)
                    .await
                    .map_err(|_| AgentError::internal("Stop transport teardown did not complete"))?;
                targets.dispatch.drain_submission().await;
                Ok::<_, AgentError>(())
            };
            timeout(ACP_CANCEL_DRAIN_TIMEOUT, finished)
                .await
                .map_err(|_| AgentError::timeout("Stop transport teardown is still in progress"))??;
        }
        None => {
            if targets
                .agents
                .iter()
                .any(|a| matches!(a.agent_type(), AgentType::Acp | AgentType::Antigravity))
            {
                tokio::spawn(async move {
                    // The receipt and Cancel consumed part of this same budget.
                    tokio::time::sleep_until(deadline).await;
                    runtime.with_cancelling_turn(&targets.conversation, &targets.turn, || {
                        let current = targets.manager.get_task(&targets.conversation)?;
                        if targets
                            .agents
                            .iter()
                            .any(|a| std::ptr::addr_eq(a.as_task(), current.as_task()))
                        {
                            warn!(conversation_id=%targets.conversation,turn_id=%targets.turn,
                                "CLI agent cancel did not drain before timeout; retiring the submitting transport");
                            targets.retire();
                        }
                        Some(())
                    });
                });
            }
        }
    }
    stop.lease.acknowledge();
    Ok(())
}
