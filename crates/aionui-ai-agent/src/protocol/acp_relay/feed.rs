//! What one live binding delivers to its subscribed sockets alone. The Host
//! reads only the envelope of a relayed notification. The payload crosses as
//! it is, and only `children/activity` tells the Host which children run.
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aionui_api_types::WebSocketMessage;
use aionui_realtime::{ConnectionId, EventBroadcaster, SCOPED_QUEUE_FRAMES, ScopedFeed, ScopedQueue, SubscribeError};
use serde_json::{Value, json};
use tokio::time::Instant;

use super::inbound::json as peer_json;
use super::{EXT_FRAME_LIMIT, RelayConnection, RelayError, children, valid_json_bounds};

const PER_SECOND: f64 = 30.0;
const BURST: f64 = 60.0;

/// The subscribers of one binding as an event sink. They receive nothing more
/// once the binding has retired.
#[derive(Clone)]
pub struct Subscribers {
    conversation: String,
    binding: String,
    sockets: Arc<ScopedFeed>,
}

impl Subscribers {
    /// Frames that wait for the slowest subscriber.
    pub fn backlog(&self) -> usize {
        self.sockets.backlog()
    }
}

impl EventBroadcaster for Subscribers {
    fn broadcast(&self, mut event: WebSocketMessage<Value>) {
        event.data["conversation_id"] = json!(self.conversation);
        event.data["bindingId"] = json!(self.binding);
        self.sockets
            .publish(json!({"name":event.name,"data":event.data}).to_string());
    }
}

/// Lets the sockets send while the reader works through a burst of lines.
/// Their tasks can share its worker thread, and then only a pause of the
/// reader gives them a turn before their queues overflow.
pub(crate) struct Pace {
    relay: Arc<RelayConnection>,
    /// How long the reader may still pause, and when that was last counted.
    patience: Duration,
    counted: Instant,
}

impl Pace {
    /// Frames that may wait before the reader pauses.
    const BACKLOG: usize = SCOPED_QUEUE_FRAMES / 2;
    const YIELDS: usize = 64;
    const STEP: Duration = Duration::from_millis(1);
    /// The reader serves every window, so a slow one must not set its pace.
    /// The pauses take at most this long at once, and a tenth of the time.
    const PATIENCE: Duration = Duration::from_millis(100);

    pub(crate) fn new(relay: Arc<RelayConnection>) -> Self {
        Self {
            relay,
            patience: Self::PATIENCE,
            counted: Instant::now(),
        }
    }

    pub(crate) async fn let_sockets_send(&mut self) {
        let now = Instant::now();
        self.patience = Self::PATIENCE.min(self.patience + (now - self.counted) / 10);
        self.counted = now;
        let mut yields = 0;
        while self.relay.backlog() >= Self::BACKLOG {
            if yields < Self::YIELDS {
                yields += 1;
                tokio::task::yield_now().await;
            } else if self.patience < Self::STEP {
                return;
            } else {
                let paused = Instant::now();
                tokio::time::sleep(Self::STEP).await;
                self.patience = self.patience.saturating_sub(paused.elapsed());
            }
        }
    }
}

pub(super) struct ExtensionFeed {
    owner: String,
    subscribers: Subscribers,
    /// Remaining frames and when they were last counted.
    budget: Mutex<(f64, Instant)>,
}

impl ExtensionFeed {
    pub(super) fn new(owner: &str, conversation: &str, binding: &str) -> Self {
        let resync = json!({"name":"conversation.acpExtensionError","data":{
            "conversationId":conversation, "bindingId":binding, "code":"EXT_RESYNC_REQUIRED"
        }});
        Self {
            owner: owner.into(),
            subscribers: Subscribers {
                conversation: conversation.into(),
                binding: binding.into(),
                sockets: ScopedFeed::new(conversation, resync.to_string()),
            },
            budget: Mutex::new((BURST, Instant::now())),
        }
    }

    fn subscribe(&self, conn: ConnectionId, queue: &Arc<ScopedQueue>) -> Result<(), SubscribeError> {
        let to = &self.subscribers;
        to.sockets.subscribe(conn, queue, |sequence| {
            json!({"name":"conversation.acpExtensionsSubscribed","data":{
                "conversationId":to.conversation, "bindingId":to.binding, "relaySeq":sequence
            }})
            .to_string()
        })
    }

    /// Relay one frame. `false` when the binding exceeded its rate: the frame
    /// is lost, so every subscription has to resynchronize.
    fn relay(&self, method: &str, payload: Value) -> bool {
        let to = &self.subscribers;
        if !self.charge() {
            to.sockets.resync("rate");
            return false;
        }
        to.sockets.publish_next(|sequence| {
            json!({"name":"conversation.acpExtension","data":{
                "conversationId":to.conversation, "bindingId":to.binding, "relaySeq":sequence,
                "method":method, "payload":payload
            }})
            .to_string()
        });
        true
    }

    fn charge(&self) -> bool {
        let mut budget = self.budget.lock().unwrap();
        let now = Instant::now();
        let left = (budget.0 + now.duration_since(budget.1).as_secs_f64() * PER_SECOND).min(BURST);
        let admitted = left >= 1.0;
        *budget = (if admitted { left - 1.0 } else { left }, now);
        admitted
    }

    pub(super) fn subscribers(&self) -> Subscribers {
        self.subscribers.clone()
    }

    /// Deliver a frame of the ordinary conversation surface. It takes no
    /// number of the relayed sequence.
    pub(super) fn publish(&self, name: &str, data: Value) {
        self.subscribers.broadcast(WebSocketMessage::new(name, data));
    }

    /// Deliver a `message.stream` frame.
    pub(super) fn stream(&self, kind: &str, msg_id: &str, turn_id: &str, data: Value) {
        self.publish(
            "message.stream",
            json!({"user_id":self.owner, "type":kind, "msg_id":msg_id, "turn_id":turn_id, "hidden":false, "data":data}),
        );
    }

    pub(super) fn close(&self) {
        self.subscribers.sockets.close();
    }
}

impl RelayConnection {
    /// Frames that wait for the slowest subscriber of the live binding.
    fn backlog(&self) -> usize {
        let session = self.session.lock().unwrap();
        let feed = session.binding.as_ref().and_then(|live| live.feed.as_ref());
        feed.map_or(0, |feed| feed.subscribers.backlog())
    }

    /// The subscribers of the live binding, if it can have any.
    pub(crate) fn subscribers(&self) -> Option<Subscribers> {
        let session = self.session.lock().unwrap();
        Some(session.binding.as_ref()?.feed.as_ref()?.subscribers())
    }

    /// Register one socket under the live binding and queue its ACK.
    pub(crate) fn subscribe(
        &self,
        binding: &str,
        conn: ConnectionId,
        queue: &Arc<ScopedQueue>,
    ) -> Result<(), RelayError> {
        let session = self.session.lock().unwrap();
        if !session.open {
            return Err(RelayError::NoLiveTask);
        }
        let live = session.binding.as_ref().ok_or(RelayError::Unavailable)?;
        if live.id != binding {
            return Err(RelayError::StaleBinding);
        }
        let feed = live.feed.as_ref().ok_or(RelayError::Unavailable)?;
        feed.subscribe(conn, queue).map_err(|error| match error {
            SubscribeError::Closed => RelayError::StaleBinding,
            SubscribeError::TooMany => RelayError::RateLimited,
        })
    }

    /// Release one socket. A replaced binding has released it already.
    pub(crate) fn unsubscribe(&self, binding: &str, conn: ConnectionId) {
        let session = self.session.lock().unwrap();
        if let Some(live) = session.binding.as_ref().filter(|live| live.id == binding)
            && let Some(feed) = &live.feed
        {
            feed.subscribers.sockets.unsubscribe(conn);
        }
    }

    /// Relay an agent notification of the extension namespace. `false` when it
    /// was refused. A frame of the live binding that cannot be relayed whole
    /// is a gap in the sequence, so subscribers have to resynchronize. A frame
    /// of another binding belongs to a retired generation and leaves no trace.
    pub(super) fn relay_notification(
        &self,
        raw: &str,
        fields: &BTreeMap<String, &str>,
        version: Option<&str>,
        method: &str,
    ) -> bool {
        // A line can be long, and other requests wait for the session lock.
        // Read everything before taking it.
        let params = fields
            .get("params")
            .and_then(|params| peer_json::fields(params))
            .unwrap_or_default();
        let scope = |name: &str| {
            params
                .get(name)
                .and_then(|value| serde_json::from_str::<String>(value).ok())
        };
        let (session_id, binding) = (scope("sessionId"), scope("bindingId"));
        let whole = version == Some("2.0")
            && fields.len() == 3
            && params.len() == 3
            && session_id.is_some()
            && binding.is_some()
            && raw.len() <= EXT_FRAME_LIMIT
            && valid_json_bounds(raw.as_bytes());
        let payload = params
            .get("payload")
            .filter(|_| whole)
            .and_then(|payload| peer_json::value(payload));

        // The lock orders the frame with a replacement of the binding.
        let mut session = self.session.lock().unwrap();
        let Some(live) = session.binding.as_mut().filter(|live| live.feed.is_some()) else {
            return true;
        };
        if !live.methods.notifications.iter().any(|known| known == method)
            || session_id.as_deref().is_some_and(|id| id != live.session.0.as_ref())
            || binding.as_deref().is_some_and(|id| id != live.id)
        {
            return false;
        }
        if method == children::ACTIVITY
            && let Some(payload) = &payload
        {
            live.note_activity_rows(payload);
        }
        let Some(feed) = &live.feed else { return true };
        match payload {
            Some(payload) => {
                self.note_activity();
                feed.relay(method, payload)
            }
            None => {
                feed.subscribers.sockets.resync("frame not relayed whole");
                false
            }
        }
    }

    pub(super) fn note_activity(&self) {
        self.relayed_at.store(aionui_common::now_ms(), Ordering::Relaxed);
    }

    pub(crate) fn last_relayed_at(&self) -> aionui_common::TimestampMs {
        self.relayed_at.load(Ordering::Relaxed)
    }

    /// Input that cannot be read, or a request under a notification's name,
    /// may have been a relayed frame.
    pub(super) fn notification_gap(&self, method: Option<&str>) {
        let session = self.session.lock().unwrap();
        if let Some(live) = &session.binding
            && let Some(feed) = &live.feed
            && method.is_none_or(|method| live.methods.notifications.iter().any(|known| known == method))
        {
            feed.subscribers.sockets.resync("unreadable input");
        }
    }
}

#[cfg(test)]
mod tests;
