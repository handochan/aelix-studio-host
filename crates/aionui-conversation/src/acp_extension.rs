//! Admission and pending budgets for the protected ACP extension endpoint.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use aionui_ai_agent::AgentInstance;
use aionui_ai_agent::manager::acp::AcpAgentManager;
use aionui_ai_agent::protocol::acp_relay::{DEADLINE, RelayCall, RelayError, RelayWriteAdmission};
use aionui_ai_agent::protocol::byte_grants::{ByteGrantError, REF_LIMIT};
use aionui_api_types::{
    AcpExtensionDiscovery, AcpExtensionRequest, AcpExtensionResult, ByteGrantPrepare, ByteGrantPrepared,
};
use tokio::time::Instant;

use crate::{ConversationError, ConversationService};

/// How long a result waits for the output of its turn to be stored.
const STORE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);
/// How long the operator's answer may wait for the pipe.
const ANSWER_DEADLINE: std::time::Duration = std::time::Duration::from_secs(45);
const CHILDREN_LIST: &str = "_aelix/session/children/list";

#[derive(Debug)]
pub(crate) enum ExtensionError {
    Conversation(ConversationError),
    Relay(RelayError),
    Authentication,
    InvalidByteGrant,
    ByteGrant(ByteGrantError),
}

impl From<RelayError> for ExtensionError {
    fn from(error: RelayError) -> Self {
        Self::Relay(error)
    }
}

#[derive(Default)]
pub(crate) struct ExtensionLimits(Mutex<HashMap<String, OwnerBudget>>);

struct OwnerBudget {
    tokens: f64,
    updated: Instant,
    active: usize,
    overdue: usize,
    bindings: HashMap<String, BindingBudget>,
}

#[derive(Default)]
struct BindingBudget {
    active: usize,
    overdue: usize,
}

impl ExtensionLimits {
    fn charge(&self, owner: &str) -> Result<(), RelayError> {
        let mut owners = self.0.lock().unwrap();
        let now = Instant::now();
        // A full and idle bucket has no effects worth retaining.
        owners.retain(|_, b| b.active + b.overdue > 0 || now.duration_since(b.updated).as_secs() < 2);
        let budget = owners.entry(owner.into()).or_insert_with(|| OwnerBudget {
            tokens: 20.0,
            updated: now,
            active: 0,
            overdue: 0,
            bindings: HashMap::new(),
        });
        budget.tokens = (budget.tokens + now.duration_since(budget.updated).as_secs_f64() * 10.0).min(20.0);
        budget.updated = now;
        if budget.tokens < 1.0 {
            return Err(RelayError::RateLimited);
        }
        budget.tokens -= 1.0;
        Ok(())
    }

    fn reserve(self: &Arc<Self>, owner: &str, binding: &str) -> Result<Reservation, RelayError> {
        let mut owners = self.0.lock().unwrap();
        let budget = owners.get_mut(owner).ok_or(RelayError::RateLimited)?;
        if budget.active >= 8 || budget.active + budget.overdue >= 16 || budget.overdue >= 8 {
            return Err(RelayError::RateLimited);
        }
        let binding_budget = budget.bindings.entry(binding.into()).or_default();
        if binding_budget.active >= 4 || binding_budget.overdue >= 3 {
            return Err(RelayError::RateLimited);
        }
        binding_budget.active += 1;
        budget.active += 1;
        Ok(Reservation {
            limits: self.clone(),
            owner: owner.into(),
            binding: binding.into(),
            overdue: false,
        })
    }
}

struct Reservation {
    limits: Arc<ExtensionLimits>,
    owner: String,
    binding: String,
    overdue: bool,
}

impl Reservation {
    fn expire(&mut self) {
        let mut owners = self.limits.0.lock().unwrap();
        let budget = owners.get_mut(&self.owner).unwrap();
        let binding = budget.bindings.get_mut(&self.binding).unwrap();
        budget.active -= 1;
        budget.overdue += 1;
        binding.active -= 1;
        binding.overdue += 1;
        self.overdue = true;
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut owners = self.limits.0.lock().unwrap();
        let budget = owners.get_mut(&self.owner).unwrap();
        let binding = budget.bindings.get_mut(&self.binding).unwrap();
        if self.overdue {
            budget.overdue -= 1;
            binding.overdue -= 1;
        } else {
            budget.active -= 1;
            binding.active -= 1;
        }
        if binding.active + binding.overdue == 0 {
            budget.bindings.remove(&self.binding);
        }
    }
}

impl ConversationService {
    pub(crate) fn with_extension_agent<T>(
        &self,
        owner: &str,
        conversation: &str,
        operation: impl FnOnce(&Arc<AcpAgentManager>) -> Result<T, ExtensionError>,
    ) -> Result<T, ExtensionError> {
        let mut operation = Some(operation);
        let mut result = Err(RelayError::NoLiveTask.into());
        self.task_manager().visit_task(conversation, &mut |agent| {
            result = match agent {
                AgentInstance::Acp(agent) if agent.relay_owned_by(owner) => operation.take().unwrap()(agent),
                _ => Err(RelayError::Unavailable.into()),
            };
        });
        result
    }

    fn relay_write_admission(
        &self,
        owner: &str,
        conversation: &str,
        agent: &Arc<AcpAgentManager>,
        browser_session: Option<(&aionui_common::WsSessionGuard, i64)>,
        deadline: Instant,
        manual: bool,
    ) -> RelayWriteAdmission {
        let session_generation = browser_session.map(|(_, generation)| generation);
        let browser = browser_session.map(|(guard, _)| guard.clone());
        let runtime = self.runtime_state();
        let manager = Arc::downgrade(self.task_manager());
        let conversation = conversation.to_owned();
        let owner = owner.to_owned();
        let agent = Arc::downgrade(agent);
        let repo = self.conversation_repo().clone();
        let checked_owner = owner.clone();
        let checked_conversation = conversation.clone();
        RelayWriteAdmission::new(browser.clone(), deadline, move |write| {
            let (Some(agent), Some(manager)) = (agent.upgrade(), manager.upgrade()) else {
                return;
            };
            runtime.with_approval_admission(&conversation, |restarting| {
                manager.visit_approval_task(&conversation, &mut |current, opening| {
                    if (opening && !manual) || (restarting && !opening) {
                        return;
                    }
                    if let AgentInstance::Acp(current) = current
                        && Arc::ptr_eq(current, &agent)
                        && current.relay_owned_by(&owner)
                    {
                        if let Some(browser) = &browser {
                            browser.while_current(write);
                        } else {
                            write();
                        }
                    }
                });
            });
        })
        .with_database_fence(move || {
            let repo = repo.clone();
            let owner = checked_owner.clone();
            let conversation = checked_conversation.clone();
            async move {
                repo.fence_acp_relay_write(&owner, &conversation, session_generation)
                    .await
            }
        })
    }

    pub(crate) async fn confirm_bound_approval(
        &self,
        access: &crate::AcpExtensionAdmission,
        conversation: &str,
        id: &str,
        request: aionui_api_types::ConfirmRequest,
    ) -> Result<(), ExtensionError> {
        self.charge_acp_extension(&access.owner)?;
        self.ensure_owned_conversation(&access.owner, conversation)
            .await
            .map_err(ExtensionError::Conversation)?;
        let deadline = Instant::now() + ANSWER_DEADLINE;
        let mut receipt = Err(RelayError::StaleBinding);
        self.task_manager()
            .visit_approval_task(conversation, &mut |instance, _opening| {
                let AgentInstance::Acp(agent) = instance else { return };
                if !agent.relay_owned_by(&access.owner) {
                    return;
                }
                let admission = self.relay_write_admission(
                    &access.owner,
                    conversation,
                    agent,
                    access
                        .browser_session
                        .as_ref()
                        .map(|(guard, generation)| (guard, *generation)),
                    deadline,
                    true,
                );
                receipt = agent.confirm_bound_approval(id, &request.data, request.always_allow, admission);
            });
        let receipt = receipt?;
        tokio::time::timeout_at(deadline, receipt)
            .await
            .map_err(|_| RelayError::StaleBinding)?
            .map_err(|_| RelayError::StaleBinding)?;
        Ok(())
    }

    /// Answer one question of the live binding. This works while the budget
    /// for extension calls is used up. If the answer cannot be written, the
    /// question waits again.
    pub(crate) async fn answer_question(
        &self,
        access: &crate::AcpExtensionAdmission,
        conversation: &str,
        call_id: &str,
        request: aionui_api_types::ConfirmRequest,
    ) -> Result<(), ExtensionError> {
        self.ensure_owned_conversation(&access.owner, conversation)
            .await
            .map_err(ExtensionError::Conversation)?;
        let browser = access
            .browser_session
            .as_ref()
            .map(|(guard, generation)| (guard, *generation));
        let deadline = Instant::now() + ANSWER_DEADLINE;
        let receipt = self.with_extension_agent(&access.owner, conversation, |agent| {
            let admission = self.relay_write_admission(&access.owner, conversation, agent, browser, deadline, false);
            Ok(agent.answer_question(&request.msg_id, call_id, &request.data, admission)?)
        })?;
        // The pipe can be blocked by an earlier frame. The writer sends
        // nothing after the deadline.
        tokio::time::timeout_at(deadline, receipt)
            .await
            .map_err(|_| RelayError::DeadlineUnknown)?
            .map_err(|_| RelayError::StaleBinding)??;
        Ok(())
    }

    /// Ask ACP which children still run. If the end of one never arrived here,
    /// the session would stay open for good, and no terminal could open it.
    pub(crate) async fn list_running_children(&self, owner: &str, conversation: &str, agent: &Arc<AcpAgentManager>) {
        let Some(binding) = agent.only_children_run() else {
            return;
        };
        let (mut epoch, mut running) = (String::new(), std::collections::HashSet::new());
        let mut page = None;
        // ACP pages by size. This is far more than it keeps.
        for _ in 0..64 {
            let mut payload = serde_json::Map::new();
            if let Some(page) = page.take() {
                payload.insert("epoch".into(), epoch.clone().into());
                payload.insert("page".into(), page);
            }
            let request = AcpExtensionRequest {
                binding_id: binding.clone(),
                method: CHILDREN_LIST.into(),
                payload,
            };
            if self.charge_acp_extension(owner).is_err() {
                return;
            }
            let Ok(AcpExtensionResult { result }) = self.call_acp_extension(owner, conversation, request, None).await
            else {
                return;
            };
            let (Some(listed), Some(rows)) = (result["epoch"].as_str(), result["children"].as_array()) else {
                return;
            };
            epoch = listed.to_owned();
            let live = rows.iter().filter(|row| row["end"].is_null());
            running.extend(live.filter_map(|row| row["id"].as_str().map(str::to_owned)));
            if result["nextPage"].is_null() {
                agent.children_listed(&binding, &epoch, &running);
                return;
            }
            page = Some(result["nextPage"].clone());
        }
    }

    pub(crate) fn charge_acp_extension(&self, owner: &str) -> Result<(), ExtensionError> {
        Ok(self.acp_extension_limits.charge(owner)?)
    }

    pub(crate) async fn discover_acp_extensions(
        &self,
        owner: &str,
        conversation: &str,
    ) -> Result<AcpExtensionDiscovery, ExtensionError> {
        self.acp_extension_limits.charge(owner)?;
        self.ensure_owned_conversation(owner, conversation)
            .await
            .map_err(ExtensionError::Conversation)?;
        self.runtime_state()
            .with_relay_admission(conversation, || {
                self.with_extension_agent(owner, conversation, |agent| Ok(agent.relay_discovery()?))
            })
            .ok_or(RelayError::NoLiveTask)?
    }

    pub(crate) async fn prepare_byte_grants(
        &self,
        owner: &str,
        conversation: &str,
        request: ByteGrantPrepare,
        browser_session: Option<(&aionui_common::WsSessionGuard, i64)>,
    ) -> Result<ByteGrantPrepared, ExtensionError> {
        if request.prepare_id.is_empty()
            || request.prepare_id.len() > 96
            || request.binding_id.is_empty()
            || request.binding_id.len() > 96
            || request.refs.is_empty()
            || request.refs.len() > REF_LIMIT
        {
            return Err(ExtensionError::InvalidByteGrant);
        }
        self.ensure_owned_conversation(owner, conversation)
            .await
            .map_err(ExtensionError::Conversation)?;
        if let Some((guard, _)) = browser_session
            && !guard.recheck().await
        {
            return Err(ExtensionError::Authentication);
        }
        let project = self
            .project_service
            .read()
            .ok()
            .and_then(|service| service.clone())
            .ok_or(RelayError::Unavailable)?;
        let prepared = self
            .runtime_state()
            .with_relay_admission(conversation, || {
                self.with_extension_agent(owner, conversation, |agent| {
                    let binding = agent.byte_grants(&request.binding_id)?;
                    let admission = self.relay_write_admission(
                        owner,
                        conversation,
                        agent,
                        browser_session,
                        Instant::now() + DEADLINE,
                        false,
                    );
                    let files = request.refs.clone();
                    let source_owner = owner.to_owned();
                    binding
                        .prepare(
                            &self.byte_grants,
                            owner,
                            request.prepare_id,
                            &request.refs,
                            browser_session.map(|(_, generation)| generation),
                            admission,
                            |cancel| crate::byte_grant_snapshot::snapshot_files(project, source_owner, files, cancel),
                        )
                        .map_err(ExtensionError::ByteGrant)
                })
            })
            .ok_or(RelayError::StaleBinding)??;
        let result = prepared.result().await.map_err(ExtensionError::ByteGrant)?;
        if let Some((guard, _)) = browser_session
            && !guard.recheck().await
        {
            return Err(ExtensionError::Authentication);
        }
        self.runtime_state()
            .with_relay_admission(conversation, || {
                self.with_extension_agent(owner, conversation, |agent| {
                    agent.byte_grants(&request.binding_id).map_err(Into::into)
                })
            })
            .ok_or(RelayError::StaleBinding)??;
        Ok(result)
    }

    pub(crate) async fn call_acp_extension(
        &self,
        owner: &str,
        conversation: &str,
        request: AcpExtensionRequest,
        browser_session: Option<(&aionui_common::WsSessionGuard, i64)>,
    ) -> Result<AcpExtensionResult, ExtensionError> {
        let guard = browser_session.map(|(guard, _)| guard);
        let binding = request.binding_id.clone();
        self.ensure_owned_conversation(owner, conversation)
            .await
            .map_err(ExtensionError::Conversation)?;
        if let Some(guard) = guard
            && !guard.recheck().await
        {
            return Err(ExtensionError::Authentication);
        }
        let deadline = Instant::now() + DEADLINE;
        // Stop establishes the fence under the same runtime admission lock.
        // A waiting write retains its normal budget and rechecks the original
        // binding and authorization before it can allocate an SDK request ID.
        enum Submission {
            Waiting(aionui_ai_agent::protocol::acp_relay::ManualStopWait),
            Sent(RelayCall),
        }
        let mut reservation = None;
        let mut request = Some(request);
        let call = loop {
            let outcome = self
                .runtime_state()
                .with_relay_admission(conversation, || {
                    if guard.is_some_and(|guard| !guard.valid()) {
                        return Err(ExtensionError::Authentication);
                    }
                    self.with_extension_agent(owner, conversation, |agent| {
                        let next = request.as_ref().expect("not yet dispatched");
                        let discovery = agent.relay_discovery()?;
                        if discovery.binding_id != binding {
                            return Err(RelayError::StaleBinding.into());
                        }
                        if !discovery.requests.contains(&next.method) {
                            return Err(RelayError::MethodDenied.into());
                        }
                        if reservation.is_none() {
                            reservation = Some(self.acp_extension_limits.reserve(owner, &binding)?);
                        }
                        if let Some(wait) = agent.manual_write_wait(next) {
                            return Ok(Submission::Waiting(wait));
                        }
                        let admission =
                            self.relay_write_admission(owner, conversation, agent, browser_session, deadline, false);
                        Ok(Submission::Sent(
                            agent.relay_dispatch(request.take().unwrap(), admission)?,
                        ))
                    })
                })
                .ok_or(RelayError::StaleBinding)??;
            match outcome {
                Submission::Sent(call) => break call,
                Submission::Waiting(wait) => {
                    // This request has no SDK ID and no bytes on the wire.
                    // A failure of the previous operation is not its outcome.
                    match tokio::time::timeout_at(deadline, wait.wait()).await {
                        Ok(Ok(())) => {}
                        Ok(Err(RelayError::BindingUnknown)) => return Err(RelayError::StaleBinding.into()),
                        _ => return Err(RelayError::Unavailable.into()),
                    }
                }
            }
        };
        let reservation = reservation.expect("reserved before dispatch");

        // The task keeps the execution/pending budgets across HTTP aborts and
        // releases them only when the session's SDK correlation is recovered.
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(settle_call(call, reservation, deadline, tx));
        let result = rx.await.map_err(|_| RelayError::TransportUnknown)?;
        if matches!(result, Ok(_) | Err(RelayError::Agent(_))) {
            if let Some(guard) = guard
                && !guard.recheck().await
            {
                return Err(RelayError::BindingUnknown.into());
            }
            self.runtime_state()
                .with_relay_admission(conversation, || {
                    self.with_extension_agent(owner, conversation, |agent| match agent.relay_discovery() {
                        Ok(current) if current.binding_id == binding => Ok(()),
                        _ => Err(RelayError::BindingUnknown.into()),
                    })
                })
                .ok_or(RelayError::BindingUnknown)?
                .map_err(|_| RelayError::BindingUnknown)?;
        }
        Ok(AcpExtensionResult { result: result? })
    }
}

async fn settle_call(
    mut call: RelayCall,
    mut reservation: Reservation,
    deadline: Instant,
    tx: tokio::sync::oneshot::Sender<Result<serde_json::Value, RelayError>>,
) {
    let mut result_tx = Some(tx);
    tokio::select! {
        biased;
        result = &mut call.reply => {
            // Whoever reads the messages after this answer finds the output
            // of the turn that the request started.
            let _ = tokio::time::timeout(STORE_DEADLINE, call.output.recv()).await;
            report_result(result_tx.take(), response(&call, result));
            return;
        }
        _ = call.binding_generation.changed() => {
            let reason = (*call.binding_generation.borrow()).unwrap_or(RelayError::BindingUnknown);
            report_result(result_tx.take(), Err(binding_failure(&call, reason)));
        }
        _ = tokio::time::sleep_until(deadline) => {}
    }
    // A binding can be replaced while its old request is still pending.
    // Retain the underlying slot until its own deadline even in that case.
    if let Ok(result) = tokio::time::timeout_at(deadline, &mut call.reply).await {
        report_result(result_tx.take(), response(&call, result));
        return;
    }
    reservation.expire();
    report_result(result_tx.take(), Err(RelayError::DeadlineUnknown));
    let _ = call.reply.await;
}

fn response(
    call: &RelayCall,
    reply: Result<Result<serde_json::Value, RelayError>, tokio::sync::oneshot::error::RecvError>,
) -> Result<serde_json::Value, RelayError> {
    // The writer reports these only before the first byte: nothing was sent.
    if matches!(
        reply,
        Ok(Err(RelayError::AuthorizationRevoked
            | RelayError::StaleBinding
            | RelayError::Unavailable))
    ) {
        return reply.unwrap();
    }
    if let Some(reason) = *call.binding_generation.borrow() {
        return Err(binding_failure(call, reason));
    }
    reply.map_err(|_| RelayError::TransportUnknown)?
}

fn binding_failure(call: &RelayCall, reason: RelayError) -> RelayError {
    if reason == RelayError::BindingUnknown && !call.started.load(std::sync::atomic::Ordering::Acquire) {
        RelayError::StaleBinding
    } else {
        reason
    }
}

fn report_result(
    tx: Option<tokio::sync::oneshot::Sender<Result<serde_json::Value, RelayError>>>,
    result: Result<serde_json::Value, RelayError>,
) {
    if let Some(tx) = tx {
        if let Err(error @ (RelayError::TransportUnknown | RelayError::BindingUnknown | RelayError::DeadlineUnknown)) =
            &result
        {
            tracing::info!(?error, "ACP session extension outcome unknown");
        }
        let _ = tx.send(result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn acp_relay_rate_budget_is_shared_and_refills_at_ten_per_second() {
        let limits = ExtensionLimits::default();
        for _ in 0..20 {
            limits.charge("same user").unwrap();
        }
        assert_eq!(limits.charge("same user"), Err(RelayError::RateLimited));
        limits.charge("another user").unwrap();
        tokio::time::advance(std::time::Duration::from_millis(99)).await;
        assert_eq!(limits.charge("same user"), Err(RelayError::RateLimited));
        tokio::time::advance(std::time::Duration::from_millis(1)).await;
        limits.charge("same user").unwrap();
        assert_eq!(limits.charge("same user"), Err(RelayError::RateLimited));
    }

    #[tokio::test(start_paused = true)]
    async fn acp_relay_deadline_reports_unknown_and_accounts_for_a_late_reply() {
        let limits = Arc::new(ExtensionLimits::default());
        limits.charge("owner").unwrap();
        let reservation = limits.reserve("owner", "binding").unwrap();
        let (peer, reply) = tokio::sync::oneshot::channel();
        let (_live, binding_generation) = tokio::sync::watch::channel(None);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(settle_call(
            RelayCall {
                reply,
                binding_generation,
                started: Arc::default(),
                output: tokio::sync::mpsc::channel(1).1,
            },
            reservation,
            Instant::now() + DEADLINE,
            tx,
        ));
        assert_eq!(rx.await.unwrap(), Err(RelayError::DeadlineUnknown));
        {
            let owners = limits.0.lock().unwrap();
            let budget = &owners["owner"];
            assert_eq!((budget.active, budget.overdue), (0, 1));
        }
        assert!(!task.is_finished());
        peer.send(Ok(serde_json::Value::Null)).unwrap();
        task.await.unwrap();
        assert_eq!(limits.0.lock().unwrap()["owner"].overdue, 0);
    }

    #[test]
    fn acp_relay_pending_limits_release_and_quarantine_by_binding() {
        let limits = Arc::new(ExtensionLimits::default());
        limits.charge("owner").unwrap();
        let mut a = (0..4)
            .map(|_| limits.reserve("owner", "a").unwrap())
            .collect::<Vec<_>>();
        let b = (0..4)
            .map(|_| limits.reserve("owner", "b").unwrap())
            .collect::<Vec<_>>();
        assert!(matches!(limits.reserve("owner", "a"), Err(RelayError::RateLimited)));
        assert!(matches!(limits.reserve("owner", "c"), Err(RelayError::RateLimited)));
        for request in a.iter_mut().take(2) {
            request.expire();
        }
        let extra = [
            limits.reserve("owner", "a").unwrap(),
            limits.reserve("owner", "a").unwrap(),
        ];
        a[2].expire();
        assert!(matches!(limits.reserve("owner", "a"), Err(RelayError::RateLimited)));
        limits.reserve("owner", "new generation").unwrap();
        drop(a.remove(0));
        limits.reserve("owner", "a").unwrap();
        drop((a, b, extra));
        assert!(limits.0.lock().unwrap()["owner"].bindings.is_empty());
    }
}
