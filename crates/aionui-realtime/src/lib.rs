#![warn(clippy::disallowed_types)]

//! WebSocket connection manager, event broadcasting, and token-validated upgrade handler.
pub mod broadcaster;
pub mod handler;
pub mod manager;
pub mod router;
pub mod scoped;
pub mod types;

pub use broadcaster::{BroadcastEventBus, EventBroadcaster};
pub use handler::{TokenExtractor, TokenUserResolver, WsHandlerState, ws_upgrade_handler};
pub use manager::{TokenValidator, WebSocketManager};
pub use router::{MessageRouter, NoopMessageRouter};
pub use scoped::{
    SCOPED_QUEUE_BYTES, SCOPED_QUEUE_FRAMES, SCOPED_SUBSCRIPTIONS, ScopedFeed, ScopedQueue, SubscribeError,
};
pub use types::{
    ClientInfo, ConnectionId, HEARTBEAT_INTERVAL, HEARTBEAT_TIMEOUT, PER_CONNECTION_BUFFER, WebSocketCloseCode,
    WsOutbound,
};
