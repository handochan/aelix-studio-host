//! Frames that only the sockets subscribed to one conversation binding receive.
//!
//! Each socket keeps these frames in a [`ScopedQueue`], bounded separately from
//! its ordinary outbound channel. A slow reader loses its own subscription and
//! delays nobody else. A queued frame can be withdrawn until the send loop
//! hands it to the socket: closing the feed, unsubscribing and disconnecting
//! remove it under the lock that the hand-off takes.
//!
//! Lock order: feed, then queue.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use axum::extract::ws::Utf8Bytes;
use tokio::sync::{Notify, watch};
use tracing::warn;

use crate::types::ConnectionId;

/// Frames one socket may have waiting, over all its subscriptions.
pub const SCOPED_QUEUE_FRAMES: usize = 32;
/// UTF-8 bytes one socket may have waiting, over all its subscriptions.
pub const SCOPED_QUEUE_BYTES: usize = 512 * 1024;
/// Subscriptions one socket may hold.
pub const SCOPED_SUBSCRIPTIONS: usize = 8;

static NEXT_FEED: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscribeError {
    /// The feed or the socket is closed.
    Closed,
    /// The socket already holds [`SCOPED_SUBSCRIPTIONS`] others.
    TooMany,
}

/// The frames of one live binding and the sockets subscribed to it.
pub struct ScopedFeed {
    id: u64,
    /// Names the feed in logs.
    label: String,
    resync: Utf8Bytes,
    state: Mutex<FeedState>,
}

struct FeedState {
    open: bool,
    sequence: u64,
    subscribers: HashMap<ConnectionId, Arc<ScopedQueue>>,
}

impl ScopedFeed {
    /// `label` is the conversation ID for logs. `resync` is the single frame a
    /// socket gets when its subscription is lost.
    pub fn new(label: &str, resync: String) -> Arc<Self> {
        Arc::new(Self {
            id: NEXT_FEED.fetch_add(1, Ordering::Relaxed),
            label: label.into(),
            resync: resync.into(),
            state: Mutex::new(FeedState {
                open: true,
                sequence: 0,
                subscribers: HashMap::new(),
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, FeedState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Register `conn` and queue its acknowledgment, which `ack` builds from
    /// the last sequence number. Both happen before the next frame, so the
    /// socket misses nothing after that number. Repeating it is idempotent.
    pub fn subscribe(
        self: &Arc<Self>,
        conn: ConnectionId,
        queue: &Arc<ScopedQueue>,
        ack: impl FnOnce(u64) -> String,
    ) -> Result<(), SubscribeError> {
        let mut state = self.lock();
        if !state.open {
            return Err(SubscribeError::Closed);
        }
        queue.attach(self)?;
        state.subscribers.insert(conn, queue.clone());
        if !self.push(conn, queue, ack(state.sequence).into()) {
            state.subscribers.remove(&conn);
        }
        Ok(())
    }

    /// Drop the subscription of `conn` and its waiting frames.
    pub fn unsubscribe(&self, conn: ConnectionId) {
        let mut state = self.lock();
        if let Some(queue) = state.subscribers.remove(&conn) {
            queue.detach(self.id);
        }
    }

    /// Deliver a frame outside the sequence.
    pub fn publish(&self, frame: String) {
        self.deliver(&mut self.lock(), frame.into());
    }

    /// Deliver the next frame of the sequence. The number advances once per
    /// frame, whatever the number of subscribers.
    pub fn publish_next(&self, frame: impl FnOnce(u64) -> String) {
        let mut state = self.lock();
        if !state.open {
            return;
        }
        state.sequence += 1;
        if !state.subscribers.is_empty() {
            let frame = frame(state.sequence).into();
            self.deliver(&mut state, frame);
        }
    }

    fn deliver(&self, state: &mut FeedState, frame: Utf8Bytes) {
        state
            .subscribers
            .retain(|conn, queue| self.push(*conn, queue, frame.clone()));
    }

    /// `false` when the subscription of `conn` is over.
    fn push(&self, conn: ConnectionId, queue: &ScopedQueue, frame: Utf8Bytes) -> bool {
        match queue.push(self, frame) {
            Pushed::Queued => true,
            Pushed::Closed => false,
            Pushed::Full => {
                self.log_loss(conn, "queue full");
                false
            }
        }
    }

    /// A frame of the sequence could not be delivered to anyone. Every
    /// subscription ends with one resync notice. `reason` is for the log.
    pub fn resync(&self, reason: &'static str) {
        for (conn, queue) in self.lock().subscribers.drain() {
            queue.invalidate(self);
            self.log_loss(conn, reason);
        }
    }

    fn log_loss(&self, conn: ConnectionId, reason: &'static str) {
        warn!(conversation_id = %self.label, conn_id = %conn, reason, "subscription lost, the client has to resynchronize");
    }

    /// End the feed. Frames still waiting are withdrawn, and none follow.
    pub fn close(&self) {
        let mut state = self.lock();
        state.open = false;
        for (_, queue) in state.subscribers.drain() {
            queue.detach(self.id);
        }
    }

    /// Frames waiting for the slowest subscriber.
    pub fn backlog(&self) -> usize {
        self.lock()
            .subscribers
            .values()
            .map(|queue| queue.lock().frames.len())
            .max()
            .unwrap_or(0)
    }

    pub fn subscriber_count(&self) -> usize {
        self.lock().subscribers.len()
    }
}

/// The waiting frames of one socket.
#[derive(Default)]
pub struct ScopedQueue {
    state: Mutex<QueueState>,
    ready: Notify,
    aborted: watch::Sender<bool>,
}

#[derive(Default)]
struct QueueState {
    closed: bool,
    frames: VecDeque<QueuedFrame>,
    /// Bytes of the frames that count toward the limits.
    bytes: usize,
    /// Waiting resync notices. They do not count toward the limits.
    notices: usize,
    feeds: HashMap<u64, Weak<ScopedFeed>>,
}

enum Pushed {
    Queued,
    /// The socket or the subscription was gone already.
    Closed,
    /// The frame does not fit, which ended the subscription.
    Full,
}

struct QueuedFrame {
    /// `None` for a resync notice, which outlives its subscription.
    feed: Option<u64>,
    text: Utf8Bytes,
}

impl ScopedQueue {
    fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn attach(&self, feed: &Arc<ScopedFeed>) -> Result<(), SubscribeError> {
        let mut state = self.lock();
        if state.closed {
            return Err(SubscribeError::Closed);
        }
        state.feeds.retain(|_, feed| feed.strong_count() > 0);
        if !state.feeds.contains_key(&feed.id) && state.feeds.len() >= SCOPED_SUBSCRIPTIONS {
            return Err(SubscribeError::TooMany);
        }
        state.feeds.insert(feed.id, Arc::downgrade(feed));
        Ok(())
    }

    fn detach(&self, feed: u64) {
        self.lock().withdraw(feed);
    }

    /// Queue a frame of `feed`, or end its subscription.
    fn push(&self, feed: &ScopedFeed, text: Utf8Bytes) -> Pushed {
        let mut state = self.lock();
        if state.closed || !state.feeds.contains_key(&feed.id) {
            return Pushed::Closed;
        }
        if state.frames.len() - state.notices >= SCOPED_QUEUE_FRAMES || state.bytes + text.len() > SCOPED_QUEUE_BYTES {
            self.end_with_notice(&mut state, feed);
            return Pushed::Full;
        }
        state.bytes += text.len();
        state.frames.push_back(QueuedFrame {
            feed: Some(feed.id),
            text,
        });
        self.ready.notify_one();
        Pushed::Queued
    }

    fn invalidate(&self, feed: &ScopedFeed) {
        let mut state = self.lock();
        if !state.closed {
            self.end_with_notice(&mut state, feed);
        }
    }

    /// End one subscription with its notice. A socket that has not even taken
    /// the previous notice cannot be told, so its connection ends instead.
    fn end_with_notice(&self, state: &mut QueueState, feed: &ScopedFeed) {
        state.withdraw(feed.id);
        if state.notices > 0 {
            state.close();
            self.aborted.send_replace(true);
            return;
        }
        state.notices += 1;
        state.frames.push_back(QueuedFrame {
            feed: None,
            text: feed.resync.clone(),
        });
        self.ready.notify_one();
    }

    /// Resolves while a frame is waiting.
    pub(crate) async fn ready(&self) {
        loop {
            let notified = self.ready.notified();
            if !self.lock().frames.is_empty() {
                return;
            }
            notified.await;
        }
    }

    /// Resolves once the connection must end without sending anything else.
    pub(crate) async fn aborted(&self) {
        let _ = self.aborted.subscribe().wait_for(|aborted| *aborted).await;
    }

    /// Hand the next frame to the socket. A withdrawal either removed the
    /// frame before this call or waits until `send` has returned.
    pub fn take(&self, send: impl FnOnce(Utf8Bytes)) {
        let mut state = self.lock();
        let Some(frame) = state.frames.pop_front() else { return };
        if frame.feed.is_some() {
            state.bytes -= frame.text.len();
        } else {
            state.notices -= 1;
        }
        send(frame.text);
    }

    /// The connection is over: drop its frames and leave every feed.
    pub(crate) fn disconnect(&self, conn: ConnectionId) {
        let feeds = {
            let mut state = self.lock();
            state.close();
            std::mem::take(&mut state.feeds)
        };
        for feed in feeds.into_values().filter_map(|feed| feed.upgrade()) {
            feed.unsubscribe(conn);
        }
    }
}

impl QueueState {
    fn withdraw(&mut self, feed: u64) {
        self.feeds.remove(&feed);
        self.frames.retain(|frame| frame.feed != Some(feed));
        self.bytes = self
            .frames
            .iter()
            .filter(|frame| frame.feed.is_some())
            .map(|frame| frame.text.len())
            .sum();
    }

    fn close(&mut self) {
        self.closed = true;
        self.frames.clear();
        self.bytes = 0;
        self.notices = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RESYNC: &str = "resync";

    fn waiting(queue: &ScopedQueue) -> Vec<String> {
        let mut frames = Vec::new();
        while !queue.lock().frames.is_empty() {
            queue.take(|text| frames.push(text.to_string()));
        }
        frames
    }

    fn subscribed(feed: &Arc<ScopedFeed>, conn: u64) -> Arc<ScopedQueue> {
        let queue = Arc::new(ScopedQueue::default());
        feed.subscribe(ConnectionId(conn), &queue, |sequence| format!("ack {sequence}"))
            .unwrap();
        queue
    }

    #[test]
    fn the_acknowledgment_carries_the_sequence_that_the_next_frame_follows() {
        let feed = ScopedFeed::new("fixture", RESYNC.into());
        feed.publish_next(|_| unreachable!("nobody is subscribed"));
        let queue = subscribed(&feed, 1);
        feed.publish_next(|sequence| format!("frame {sequence}"));
        feed.subscribe(ConnectionId(1), &queue, |sequence| format!("ack {sequence}"))
            .unwrap();
        feed.publish_next(|sequence| format!("frame {sequence}"));
        assert_eq!(waiting(&queue), ["ack 1", "frame 2", "ack 2", "frame 3"]);
        assert_eq!(feed.subscriber_count(), 1);
    }

    #[test]
    fn a_full_queue_ends_only_its_own_subscription_with_one_notice() {
        let feed = ScopedFeed::new("fixture", RESYNC.into());
        let other_feed = ScopedFeed::new("fixture", "other".into());
        let (slow, fast) = (subscribed(&feed, 1), subscribed(&feed, 2));
        other_feed.subscribe(ConnectionId(1), &slow, |_| "kept".into()).unwrap();
        let mut received = waiting(&fast);
        // The two acknowledgments already wait at the slow socket.
        for _ in 0..SCOPED_QUEUE_FRAMES - 2 {
            feed.publish_next(|sequence| sequence.to_string());
            received.extend(waiting(&fast));
        }
        assert_eq!(slow.lock().frames.len(), SCOPED_QUEUE_FRAMES);
        for _ in 0..3 {
            feed.publish_next(|sequence| sequence.to_string());
            received.extend(waiting(&fast));
        }
        assert_eq!(received.len(), SCOPED_QUEUE_FRAMES + 2);
        assert_eq!(feed.subscriber_count(), 1);
        assert_eq!(waiting(&slow), ["kept", RESYNC]);
        other_feed.publish("still subscribed".into());
        assert_eq!(waiting(&slow), ["still subscribed"]);
    }

    #[test]
    fn the_byte_limit_admits_its_exact_size() {
        let feed = ScopedFeed::new("fixture", RESYNC.into());
        let queue = Arc::new(ScopedQueue::default());
        feed.subscribe(ConnectionId(1), &queue, |_| "a".into()).unwrap();
        feed.publish("b".repeat(SCOPED_QUEUE_BYTES - 1));
        assert_eq!(queue.lock().bytes, SCOPED_QUEUE_BYTES);
        assert_eq!(waiting(&queue).len(), 2);
        feed.publish("c".repeat(SCOPED_QUEUE_BYTES + 1));
        assert_eq!(waiting(&queue), [RESYNC]);
        assert_eq!(queue.lock().bytes, 0);
    }

    #[tokio::test]
    async fn a_second_notice_that_cannot_be_queued_ends_the_connection() {
        let feeds = [
            ScopedFeed::new("fixture", "one".into()),
            ScopedFeed::new("fixture", "two".into()),
        ];
        let queue = Arc::new(ScopedQueue::default());
        for feed in &feeds {
            feed.subscribe(ConnectionId(1), &queue, |_| "ack".into()).unwrap();
        }
        feeds[0].resync("fixture");
        assert!(!*queue.aborted.borrow());
        feeds[1].resync("fixture");
        queue.aborted().await;
        assert!(waiting(&queue).is_empty());
        assert_eq!(
            feeds[0].subscribe(ConnectionId(1), &queue, |_| unreachable!()),
            Err(SubscribeError::Closed)
        );
    }

    #[test]
    fn closing_unsubscribing_and_disconnecting_withdraw_waiting_frames() {
        for end in [
            (|feed, _| feed.close()) as fn(&Arc<ScopedFeed>, &ScopedQueue),
            |feed, _| feed.unsubscribe(ConnectionId(1)),
            |_, queue| queue.disconnect(ConnectionId(1)),
        ] {
            let feed = ScopedFeed::new("fixture", RESYNC.into());
            let (queue, other) = (subscribed(&feed, 1), subscribed(&feed, 2));
            feed.publish("waiting".into());
            end(&feed, &queue);
            feed.publish("late".into());
            assert!(waiting(&queue).is_empty());
            assert_eq!(queue.lock().bytes, 0);
            assert!(!waiting(&other).contains(&RESYNC.to_owned()));
        }
    }

    #[test]
    fn a_closed_feed_and_a_ninth_subscription_are_refused() {
        let queue = Arc::new(ScopedQueue::default());
        let feeds: Vec<_> = (0..=SCOPED_SUBSCRIPTIONS)
            .map(|_| ScopedFeed::new("fixture", RESYNC.into()))
            .collect();
        let subscribe = |feed: &Arc<ScopedFeed>| feed.subscribe(ConnectionId(1), &queue, |_| "ack".into());
        for feed in &feeds[..SCOPED_SUBSCRIPTIONS] {
            subscribe(feed).unwrap();
        }
        assert_eq!(subscribe(&feeds[SCOPED_SUBSCRIPTIONS]), Err(SubscribeError::TooMany));
        // A repeated subscription is not another one.
        subscribe(&feeds[0]).unwrap();
        feeds[0].close();
        assert_eq!(subscribe(&feeds[0]), Err(SubscribeError::Closed));
        subscribe(&feeds[SCOPED_SUBSCRIPTIONS]).unwrap();
    }

    /// Close the feed from another thread while the send loop is handing a
    /// frame over: the close returns only after the hand-off, and afterwards
    /// nothing more is handed over.
    #[test]
    fn closing_waits_for_a_hand_off_in_progress() {
        let feed = ScopedFeed::new("fixture", RESYNC.into());
        let queue = subscribed(&feed, 1);
        feed.publish("second".into());
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let sender = std::thread::spawn({
            let queue = queue.clone();
            move || {
                queue.take(|_| {
                    entered_tx.send(()).unwrap();
                    released.recv().unwrap();
                });
            }
        });
        entered.recv().unwrap();
        let closing = std::thread::spawn({
            let feed = feed.clone();
            move || feed.close()
        });
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(!closing.is_finished());
        release.send(()).unwrap();
        closing.join().unwrap();
        sender.join().unwrap();
        assert!(waiting(&queue).is_empty());
    }
}
