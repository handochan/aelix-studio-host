//! Production diagnostics for inbound admission. A warning names only Host
//! facts: a reason, a frame kind, a Host-known method and a Host reply code.
//! It never carries peer bytes, member names or request IDs.
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy)]
pub(super) enum Rejection {
    /// Oversized, undecodable or malformed input, or duplicate or private
    /// member names.
    Unreadable,
    /// A batch on a protected connection.
    Batch,
    /// A line before the initialize result that is not held for replay.
    Unidentified,
    /// A reply whose envelope cannot settle a request.
    Envelope,
    /// A reply for no live request: unknown, duplicate or late.
    Uncorrelated,
    /// A correlated body that its schema cannot type. It settles with a Host
    /// parse error.
    Untypeable,
    /// A refused notification or peer request.
    Call,
}

impl Rejection {
    const COUNT: usize = 7;

    fn name(self) -> &'static str {
        match self {
            Self::Unreadable => "unreadable",
            Self::Batch => "protected_batch",
            Self::Unidentified => "unidentified_peer",
            Self::Envelope => "invalid_envelope",
            Self::Uncorrelated => "uncorrelated_reply",
            Self::Untypeable => "untypeable_body",
            Self::Call => "refused_call",
        }
    }
}

/// Per-connection counts. Each reason warns on its 1st, 2nd, 4th, 8th, ...
/// occurrence, so a flooding peer adds only a logarithmic number of lines.
pub(in crate::protocol) struct Rejections {
    counts: [AtomicU64; Rejection::COUNT],
    /// The Host's dispatcher when the connection was created. A protected
    /// connection admits stdout inside the SDK's muted dispatch.
    host: tracing::Dispatch,
}

impl Default for Rejections {
    fn default() -> Self {
        Self {
            counts: Default::default(),
            host: tracing::dispatcher::get_default(Clone::clone),
        }
    }
}

impl Rejections {
    pub(super) fn note(&self, reason: Rejection, frame: &'static str, method: &str, code: Option<i32>) {
        let count = self.counts[reason as usize].fetch_add(1, Ordering::Relaxed) + 1;
        if count.is_power_of_two() {
            tracing::dispatcher::with_default(&self.host, || {
                tracing::warn!(
                    reason = reason.name(),
                    frame,
                    method,
                    code,
                    count,
                    "Rejected Aelix inbound frame"
                );
            });
        }
    }

    #[cfg(test)]
    pub(in crate::protocol::acp_relay) fn total(&self) -> u64 {
        self.counts.iter().map(|count| count.load(Ordering::Relaxed)).sum()
    }

    #[cfg(test)]
    pub(super) fn count(&self, reason: Rejection) -> u64 {
        self.counts[reason as usize].load(Ordering::Relaxed)
    }
}
