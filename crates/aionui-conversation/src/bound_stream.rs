//! Where the stream frames of an ACP conversation go, and the binding they name.
use std::sync::{Arc, Weak};

use aionui_ai_agent::AgentInstance;
use aionui_ai_agent::manager::acp::AcpAgentManager;
use aionui_api_types::WebSocketMessage;
use aionui_realtime::EventBroadcaster;
use serde_json::{Value, json};

/// Adds `bindingId` to `message.stream`. A client that sees an unknown one
/// knows that the session was opened again and discovers its extensions.
struct BoundStream {
    /// Weak, because the watcher that owns this ends with the agent.
    agent: Weak<AcpAgentManager>,
    inner: Arc<dyn EventBroadcaster>,
    between_turns: bool,
}

/// For the output of a user turn, which every socket of the owner receives.
pub(crate) fn for_turn(inner: &Arc<dyn EventBroadcaster>, agent: &AgentInstance) -> Arc<dyn EventBroadcaster> {
    bound(inner, agent, false)
}

/// For output between turns. The subscribers of a binding receive it, or
/// every socket of the owner if the binding cannot have any.
pub(crate) fn between_turns(inner: &Arc<dyn EventBroadcaster>, agent: &AgentInstance) -> Arc<dyn EventBroadcaster> {
    bound(inner, agent, true)
}

fn bound(inner: &Arc<dyn EventBroadcaster>, agent: &AgentInstance, between_turns: bool) -> Arc<dyn EventBroadcaster> {
    match agent {
        AgentInstance::Acp(agent) => Arc::new(BoundStream {
            agent: Arc::downgrade(agent),
            inner: inner.clone(),
            between_turns,
        }),
        _ => inner.clone(),
    }
}

impl EventBroadcaster for BoundStream {
    fn broadcast(&self, mut event: WebSocketMessage<Value>) {
        // A question with a binding is answered through the subscription
        // scope. These come from the ordinary permission router.
        let question = |frame: &Value| matches!(frame["type"].as_str(), Some("permission" | "acp_permission"));
        if event.name == "message.stream"
            && !question(&event.data)
            && let Some(agent) = self.agent.upgrade()
        {
            if self.between_turns
                && let Some(subscribers) = agent.relay_subscribers()
            {
                return subscribers.broadcast(event);
            }
            if let Some(binding) = agent.relay_binding() {
                event.data["bindingId"] = json!(binding);
            }
        }
        self.inner.broadcast(event);
    }
}
