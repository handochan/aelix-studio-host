//! One relay connection whose peer and subscriber are the test.
use std::sync::Arc;

use agent_client_protocol::schema::v1::SessionId;
use aionui_realtime::{BroadcastEventBus, ConnectionId, ScopedQueue};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::output::WAKE;
use super::{IncomingFrame, META_KEY, RelayConnection, StandardFrame};
use crate::protocol::acp_transcript::TranscriptCapture;
use crate::protocol::bound_approval::{ApprovalContext, BoundApprovals};

pub(super) const NOTIFY: &str = "_aelix/session/fixture/changed";
pub(super) const CALL: &str = "_aelix/session/fixture/wake";

pub(super) struct Peer {
    pub relay: RelayConnection,
    /// What the Host has queued for ACP's stdin.
    pub stdin: mpsc::Receiver<StandardFrame>,
    _stdin: mpsc::Sender<StandardFrame>,
    subscriber: Arc<ScopedQueue>,
}

impl Peer {
    /// A connection whose peer relays `notifications`, before any open.
    pub fn connected(notifications: &[&str]) -> Self {
        let mut relay = RelayConnection::new(true, true);
        relay.approvals = Arc::new(BoundApprovals::new(Some(ApprovalContext::new(
            "owner",
            "conversation",
            Arc::new(BroadcastEventBus::new(16)),
        ))));
        let (tx, stdin) = mpsc::channel(8);
        relay.approvals.attach_writer(tx.downgrade());
        relay.negotiate(
            &serde_json::from_value(
                json!({"protocolVersion":1,"agentInfo":{"name":"aelix-acp","version":"1"},
                "agentCapabilities":{"_meta":{(META_KEY):{"version":1,"requests":[CALL, WAKE],"notifications":notifications}}}}),
            )
            .unwrap(),
        );
        Self {
            relay,
            stdin,
            _stdin: tx,
            subscriber: Arc::default(),
        }
    }

    /// One session whose only subscriber is `subscriber`.
    pub fn subscribed() -> Self {
        let peer = Self::connected(&[NOTIFY]);
        let binding = peer.open(&[NOTIFY]);
        peer.relay
            .subscribe(&binding, ConnectionId(1), &peer.subscriber)
            .unwrap();
        peer.shown();
        peer
    }

    pub fn open(&self, notifications: &[&str]) -> String {
        let mut meta = None;
        let attempt = self.relay.prepare_open(&mut meta, Some(&SessionId::new("s")));
        let mut echo = meta.unwrap()[META_KEY].clone();
        let binding = echo["bindingId"].as_str().unwrap().to_owned();
        echo["requests"] = json!([CALL, WAKE]);
        echo["notifications"] = json!(notifications);
        let meta = json!({(META_KEY):echo});
        self.relay.opened(SessionId::new("s"), attempt, meta.as_object());
        binding
    }

    pub fn says(&self, frame: Value) -> Vec<IncomingFrame> {
        self.relay
            .admit_incoming(frame.to_string(), &TranscriptCapture::default())
    }

    /// Frames for the subscriber since the last call.
    pub fn shown(&self) -> Vec<Value> {
        let mut frames = Vec::new();
        loop {
            let mut next = None;
            self.subscriber
                .take(|text| next = Some(serde_json::from_str(&text).unwrap()));
            match next {
                Some(frame) => frames.push(frame),
                None => return frames,
            }
        }
    }

    /// Complete replies for ACP since the last call.
    pub fn replies(&mut self) -> Vec<Value> {
        std::iter::from_fn(|| self.stdin.try_recv().ok())
            .filter(|frame| frame.answer.is_none())
            .map(|frame| serde_json::from_str(&frame.line).unwrap())
            .collect()
    }
}
