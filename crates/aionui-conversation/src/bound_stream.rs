//! Names the live ACP binding on a conversation's stream frames.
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
}

pub(crate) fn for_agent(inner: &Arc<dyn EventBroadcaster>, agent: &AgentInstance) -> Arc<dyn EventBroadcaster> {
    match agent {
        AgentInstance::Acp(agent) => Arc::new(BoundStream {
            agent: Arc::downgrade(agent),
            inner: inner.clone(),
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
            && let Some(binding) = self.agent.upgrade().and_then(|agent| agent.relay_binding())
            && let Some(frame) = event.data.as_object_mut()
        {
            frame.insert("bindingId".into(), json!(binding));
        }
        self.inner.broadcast(event);
    }
}
