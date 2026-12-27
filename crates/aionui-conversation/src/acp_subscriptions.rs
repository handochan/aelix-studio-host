//! WebSocket subscriptions to the agent notifications of one conversation.
//! The protected Studio listener alone installs this router.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use aionui_ai_agent::protocol::acp_relay::RelayError;
use aionui_api_types::{AcpExtensionTarget, WebSocketMessage};
use aionui_realtime::types::RealtimeError;
use aionui_realtime::{ConnectionId, MessageRouter, ScopedQueue, WebSocketManager};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::acp_extension::ExtensionError;
use crate::{ConversationError, ConversationService};

const SUBSCRIBE: &str = "conversation.subscribeAcpExtensions";
const UNSUBSCRIBE: &str = "conversation.unsubscribeAcpExtensions";
/// Changes of one socket that may wait. The budget admits fewer subscriptions
/// at once, so only a flood of releases gets here.
const WAITING: usize = 64;
/// Longest conversation or binding ID in a request.
const MAX_ID: usize = 96;

enum Change {
    Subscribe(AcpExtensionTarget),
    Unsubscribe(AcpExtensionTarget),
}

/// Applies the changes of each socket in the order it sent them. The socket's
/// authenticated user is the only principal; the frame names a conversation
/// and a binding.
pub struct AcpSubscriptionRouter {
    service: ConversationService,
    sockets: Arc<WebSocketManager>,
    changes: Mutex<HashMap<ConnectionId, mpsc::Sender<Change>>>,
}

impl AcpSubscriptionRouter {
    pub fn new(service: ConversationService, sockets: Arc<WebSocketManager>) -> Self {
        Self {
            service,
            sockets,
            changes: Mutex::default(),
        }
    }

    fn enqueue(&self, conn: ConnectionId, owner: &str, change: Change) {
        let mut sockets = self.changes.lock().unwrap();
        let changes = sockets.entry(conn).or_insert_with(|| {
            let (tx, rx) = mpsc::channel(WAITING);
            tokio::spawn(apply(
                self.service.clone(),
                self.sockets.clone(),
                conn,
                owner.to_owned(),
                rx,
            ));
            tx
        });
        if changes.try_send(change).is_err() {
            // A lost release would keep delivering. End the connection, and
            // all of its subscriptions with it.
            self.sockets.remove_client(conn);
        }
    }
}

impl MessageRouter for AcpSubscriptionRouter {
    fn route(&self, conn_id: ConnectionId, user_id: &str, name: &str, data: Value) -> bool {
        let subscribe = match name {
            SUBSCRIBE => true,
            UNSUBSCRIBE => false,
            _ => return false,
        };
        let bounded = |id: &str| !id.is_empty() && id.len() <= MAX_ID;
        let Some(target) = serde_json::from_value::<AcpExtensionTarget>(data)
            .ok()
            .filter(|target| bounded(&target.conversation_id) && bounded(&target.binding_id))
        else {
            self.sockets
                .send_to(conn_id, RealtimeError::InvalidMessage.into_event());
            return true;
        };
        let charged = self.service.charge_acp_extension(user_id);
        match charged {
            Err(error) if subscribe => refuse(&self.sockets, conn_id, &target, &error),
            // A release costs budget as well, but it is never refused.
            _ if subscribe => self.enqueue(conn_id, user_id, Change::Subscribe(target)),
            _ => self.enqueue(conn_id, user_id, Change::Unsubscribe(target)),
        }
        true
    }

    fn on_disconnect(&self, conn_id: ConnectionId) {
        self.changes.lock().unwrap().remove(&conn_id);
    }
}

async fn apply(
    service: ConversationService,
    sockets: Arc<WebSocketManager>,
    conn: ConnectionId,
    owner: String,
    mut changes: mpsc::Receiver<Change>,
) {
    while let Some(change) = changes.recv().await {
        match change {
            Change::Subscribe(target) => {
                let Some(queue) = sockets.scoped_queue(conn) else {
                    return;
                };
                if let Err(error) = service.subscribe_acp_extensions(&owner, &target, conn, &queue).await {
                    refuse(&sockets, conn, &target, &error);
                }
            }
            Change::Unsubscribe(target) => service.unsubscribe_acp_extensions(&owner, &target, conn),
        }
    }
}

/// Only the requesting socket learns why it holds no subscription.
fn refuse(sockets: &WebSocketManager, conn: ConnectionId, target: &AcpExtensionTarget, error: &ExtensionError) {
    let code = match error {
        ExtensionError::Conversation(ConversationError::NotFound { .. }) => "CONVERSATION_NOT_FOUND",
        ExtensionError::Relay(RelayError::NoLiveTask) => "EXT_NO_LIVE_TASK",
        ExtensionError::Relay(RelayError::StaleBinding) => "EXT_STALE_BINDING",
        ExtensionError::Relay(RelayError::RateLimited) => "EXT_RATE_LIMITED",
        _ => "EXT_UNAVAILABLE",
    };
    sockets.send_to(
        conn,
        WebSocketMessage::new(
            "conversation.acpExtensionError",
            json!({"conversationId":target.conversation_id, "bindingId":target.binding_id, "code":code}),
        ),
    );
}

impl ConversationService {
    async fn subscribe_acp_extensions(
        &self,
        owner: &str,
        target: &AcpExtensionTarget,
        conn: ConnectionId,
        queue: &Arc<ScopedQueue>,
    ) -> Result<(), ExtensionError> {
        let conversation = &target.conversation_id;
        self.ensure_owned_conversation(owner, conversation)
            .await
            .map_err(ExtensionError::Conversation)?;
        self.runtime_state()
            .with_relay_admission(conversation, || {
                self.with_extension_agent(owner, conversation, |agent| {
                    Ok(agent.relay_subscribe(&target.binding_id, conn, queue)?)
                })
            })
            .ok_or(RelayError::StaleBinding)?
    }

    fn unsubscribe_acp_extensions(&self, owner: &str, target: &AcpExtensionTarget, conn: ConnectionId) {
        // Without a live task the binding is gone, and its subscriptions too.
        let _ = self.with_extension_agent(owner, &target.conversation_id, |agent| {
            agent.relay_unsubscribe(&target.binding_id, conn);
            Ok(())
        });
    }
}
