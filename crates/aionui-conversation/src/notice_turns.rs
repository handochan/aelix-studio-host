//! Turns that no user message started.
//!
//! An extension request, such as a wake for queued notices, can start a turn
//! at the agent. Its output is stored like that of any other turn, under a
//! host turn of its own and without a user message. It is shown only to the
//! subscribers of its binding.
use std::sync::Arc;
use std::time::Duration;

use aionui_ai_agent::protocol::acp_relay::{NoticeTurn, Subscribers};
use aionui_api_types::WebSocketMessage;
use aionui_db::IConversationRepository;
use aionui_realtime::{EventBroadcaster, SCOPED_QUEUE_FRAMES};
use serde_json::Value;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinSet;

use crate::ConversationService;
use crate::runtime_persistence::RuntimePersistenceCoordinator;
use crate::runtime_state::ConversationRuntimeStateService;
use crate::stream_relay::StreamRelay;

/// Events between the agent and the writer. Each makes at most two frames,
/// which fit into a socket's queue together with [`BACKLOG`].
const IN_FLIGHT: usize = 8;
/// Frames that may wait for the slowest socket before the writer pauses.
const BACKLOG: usize = SCOPED_QUEUE_FRAMES / 4;
const PAUSE: Duration = Duration::from_millis(2);
/// How long one full socket may hold up the others before its queue decides.
const PATIENCE: Duration = Duration::from_millis(250);

pub(crate) struct NoticeWriter {
    pub conversation_id: String,
    pub user_id: String,
    pub repo: Arc<dyn IConversationRepository>,
    /// For what concerns the conversation list, not this turn.
    pub broadcaster: Arc<dyn EventBroadcaster>,
    pub persistence: RuntimePersistenceCoordinator,
    pub runtime_state: Arc<ConversationRuntimeStateService>,
}

impl NoticeWriter {
    /// Store every turn until the agent is gone.
    pub(crate) async fn run(self, mut turns: mpsc::UnboundedReceiver<NoticeTurn>) {
        let writer = Arc::new(self);
        // The set ends its writers if this task is aborted.
        let mut writing = JoinSet::new();
        loop {
            tokio::select! {
                turn = turns.recv() => {
                    let Some(turn) = turn else { break };
                    let writer = writer.clone();
                    writing.spawn(async move { writer.store(turn).await });
                }
                Some(_) = writing.join_next() => {}
            }
        }
        while writing.join_next().await.is_some() {}
    }

    async fn store(&self, turn: NoticeTurn) {
        let NoticeTurn {
            turn_id,
            mut events,
            subscribers,
            stored,
        } = turn;
        let frames = NoticeFrames {
            conversation_id: self.conversation_id.clone(),
            subscribers: subscribers.clone(),
            broadcaster: self.broadcaster.clone(),
            runtime_state: self.runtime_state.clone(),
        };
        let relay = StreamRelay::new(
            self.conversation_id.clone(),
            ConversationService::mint_msg_id(),
            turn_id,
            self.user_id.clone(),
            self.repo.clone(),
            Arc::new(frames),
        )
        .with_runtime_state(self.runtime_state.clone())
        .with_persistence(self.persistence.clone())
        .with_turn_completion(false);
        let (tx, rx) = broadcast::channel(2 * IN_FLIGHT);
        let feed = async move {
            let mut patient = true;
            while let Some(event) = events.recv().await {
                // The writer must miss nothing, and a burst must not cost a
                // working socket its subscription.
                while tx.len() >= IN_FLIGHT && tx.receiver_count() > 0 {
                    tokio::time::sleep(PAUSE).await;
                }
                patient = patient || subscribers.backlog() < BACKLOG;
                if patient {
                    patient = tokio::time::timeout(PATIENCE, drained(&subscribers)).await.is_ok();
                }
                if tx.send(event).is_err() {
                    break;
                }
            }
        };
        tokio::join!(relay.consume(rx), feed);
        // The HTTP request that started the turn answers now.
        drop(stored);
    }
}

async fn drained(subscribers: &Subscribers) {
    while subscribers.backlog() >= BACKLOG {
        tokio::time::sleep(PAUSE).await;
    }
}

/// Where the frames of a notice turn go.
struct NoticeFrames {
    conversation_id: String,
    subscribers: Subscribers,
    broadcaster: Arc<dyn EventBroadcaster>,
    runtime_state: Arc<ConversationRuntimeStateService>,
}

impl EventBroadcaster for NoticeFrames {
    fn broadcast(&self, mut event: WebSocketMessage<Value>) {
        if event.name != "message.stream" {
            return self.broadcaster.broadcast(event);
        }
        match event.data["type"].as_str() {
            // A tool row is stored under its call ID.
            Some("acp_tool_call") => event.data["msg_id"] = event.data["data"]["update"]["tool_call_id"].clone(),
            // A user turn that waits behind this one goes on.
            Some("finish") if self.runtime_state.active_turn_id_for(&self.conversation_id).is_some() => return,
            _ => {}
        }
        self.subscribers.broadcast(event);
    }
}
