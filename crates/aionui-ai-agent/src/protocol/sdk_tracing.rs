//! Keep the ACP SDK's own tracing out of Host diagnostics.
//!
//! SDK 2.0.0 traces complete lines before it parses them and puts the line of
//! an undecodable frame into its parse-error warning
//! (agent-client-protocol-2.0.0/src/jsonrpc/transport_actor.rs:16-24,
//! jsonrpc/incoming_actor.rs:275-279). Its schema crate warns with the serde
//! error of a skipped list entry
//! (agent-client-protocol-schema-1.5.0/src/serde_util.rs:45-51). The Host's
//! own events keep their usual routing and filters.
//!
//! This module covers the SDK connection and calls into it. The Host also
//! decodes replies outside both; the binary's log subscriber drops the SDK's
//! targets everywhere (`aionui-app`, `bootstrap/tracing_init.rs`).
use tracing::level_filters::LevelFilter;
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::Interest;
use tracing::{Dispatch, Event, Metadata, Subscriber};
use tracing_core::span::Current;

/// Target prefix of `agent-client-protocol` and its schema crate.
const SDK_TARGETS: &str = "agent_client_protocol";

fn from_sdk(metadata: &Metadata<'_>) -> bool {
    metadata.target().starts_with(SDK_TARGETS)
}

/// Run an SDK call made outside the connection future, such as enqueueing an
/// outgoing message, with no subscriber. Its diagnostics can print values
/// copied from peer frames, such as the session ID.
pub(super) fn without_sdk_diagnostics<T>(call: impl FnOnce() -> T) -> T {
    tracing::dispatcher::with_default(&Dispatch::none(), call)
}

/// The dispatcher that polls an SDK connection: it drops every SDK span and
/// event and forwards all others to `host`.
pub(super) fn host_only(host: Dispatch) -> Dispatch {
    Dispatch::new(HostOnly(host))
}

struct HostOnly(Dispatch);

impl Subscriber for HostOnly {
    fn register_callsite(&self, metadata: &'static Metadata<'static>) -> Interest {
        if from_sdk(metadata) {
            Interest::never()
        } else {
            self.0.register_callsite(metadata)
        }
    }

    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        !from_sdk(metadata) && self.0.enabled(metadata)
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        // The host dispatcher's hint is not public. No hint keeps every
        // level it enables reachable.
        None
    }

    fn new_span(&self, span: &Attributes<'_>) -> Id {
        self.0.new_span(span)
    }

    fn record(&self, span: &Id, values: &Record<'_>) {
        self.0.record(span, values);
    }

    fn record_follows_from(&self, span: &Id, follows: &Id) {
        self.0.record_follows_from(span, follows);
    }

    fn event(&self, event: &Event<'_>) {
        if !from_sdk(event.metadata()) {
            self.0.event(event);
        }
    }

    fn enter(&self, span: &Id) {
        self.0.enter(span);
    }

    fn exit(&self, span: &Id) {
        self.0.exit(span);
    }

    fn clone_span(&self, id: &Id) -> Id {
        self.0.clone_span(id)
    }

    fn try_close(&self, id: Id) -> bool {
        self.0.try_close(id)
    }

    fn current_span(&self) -> Current {
        self.0.current_span()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn host() -> (Dispatch, Buffer) {
        let buffer = Buffer::default();
        let writer = buffer.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        (Dispatch::new(subscriber), buffer)
    }

    fn text(buffer: &Buffer) -> String {
        String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap()
    }

    #[test]
    fn sdk_diagnostics_are_dropped_while_host_events_and_spans_reach_the_host() {
        let (host, buffer) = host();
        tracing::dispatcher::with_default(&host_only(host.clone()), || {
            tracing::trace!(target: "agent_client_protocol::jsonrpc", line = "PEER_CANARY", "Received JSON-RPC message");
            tracing::warn!(target: "agent_client_protocol::jsonrpc::incoming_actor", error = "PEER_CANARY", "Invalid transport input");
            tracing::warn!(target: "agent_client_protocol_schema::serde_util", error = "PEER_CANARY", "skipped entry");
            let sdk_span = tracing::info_span!(target: "agent_client_protocol", "sdk_span", line = "PEER_CANARY");
            let _sdk = sdk_span.enter();
            let span = tracing::info_span!("host_connection", conversation_id = "conv-1");
            let _entered = span.enter();
            assert_eq!(
                tracing::Span::current().metadata().map(Metadata::name),
                Some("host_connection")
            );
            let method = "initialize";
            tracing::info!(direction = "agent_response", method, "[ACP] <- ${method}");
            tracing::debug!("host debug event");
        });
        let logs = text(&buffer);
        assert!(!logs.contains("PEER_CANARY"), "{logs}");
        assert!(!logs.contains("Received JSON-RPC message"), "{logs}");
        assert!(!logs.contains("sdk_span"), "{logs}");
        assert!(
            logs.contains("[ACP] <- $initialize") && logs.contains("method=\"initialize\""),
            "{logs}"
        );
        assert!(logs.contains("host_connection{conversation_id=\"conv-1\"}"), "{logs}");
        assert!(logs.contains("host debug event"), "{logs}");
    }

    #[test]
    fn the_host_filter_still_applies_to_forwarded_events() {
        let buffer = Buffer::default();
        let writer = buffer.clone();
        let host = Dispatch::new(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::INFO)
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish(),
        );
        tracing::dispatcher::with_default(&host_only(host), || {
            tracing::debug!("filtered host event");
            tracing::info!("kept host event");
        });
        let logs = text(&buffer);
        assert!(!logs.contains("filtered host event"), "{logs}");
        assert!(logs.contains("kept host event"), "{logs}");
    }

    #[test]
    fn calls_outside_the_connection_have_no_subscriber() {
        let (host, buffer) = host();
        tracing::dispatcher::with_default(&host, || {
            without_sdk_diagnostics(|| tracing::warn!(target: "agent_client_protocol::jsonrpc", "PEER_CANARY"));
            tracing::info!("after the SDK call");
        });
        let logs = text(&buffer);
        assert!(!logs.contains("PEER_CANARY"), "{logs}");
        assert!(logs.contains("after the SDK call"), "{logs}");
    }
}
