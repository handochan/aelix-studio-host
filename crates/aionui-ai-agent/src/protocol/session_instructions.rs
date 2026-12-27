//! Session context for an agent that takes it beside the conversation.
//!
//! Wire extension from aelix-acp docs/studio-integration.md, "Session
//! instructions". The agent hands the text to the model as system prompt and
//! keeps it out of the stored conversation, so it has to be sent again with
//! every session/new, session/load and session/fork.

use agent_client_protocol::schema::v1::{AgentCapabilities, Meta};
use serde_json::json;

use super::acp_transcript::version_one;

const META: &str = "aelix/sessionInstructions";
/// The agent refuses to open a session with a longer text (aelix-acp
/// runtime/session_instructions.py MAX_BYTES).
const MAX_BYTES: usize = 1024 * 1024;

pub(crate) fn offered(capabilities: Option<&AgentCapabilities>) -> bool {
    capabilities.is_some_and(|capabilities| version_one(capabilities.meta.as_ref(), META))
}

/// Request metadata carrying `text`, or `None` when the agent would refuse it.
pub(crate) fn request_meta(text: &str) -> Option<Meta> {
    (text.len() <= MAX_BYTES).then(|| Meta::from_iter([(META.to_owned(), json!({ "version": 1, "text": text }))]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_version_one_of_the_extension_is_an_offer() {
        for (meta, expected) in [
            (json!({ META: { "version": 1 } }), true),
            (json!({ META: { "version": 2 } }), false),
            (json!({ META: true }), false),
            (json!({ "aelix/transcript": { "version": 1 } }), false),
        ] {
            let capabilities: AgentCapabilities = serde_json::from_value(json!({ "_meta": meta })).unwrap();
            assert_eq!(offered(Some(&capabilities)), expected, "{meta}");
        }
        assert!(!offered(Some(&AgentCapabilities::default())));
        assert!(!offered(None));
    }

    #[test]
    fn a_text_the_agent_would_refuse_gets_no_metadata() {
        let longest = "가".repeat(MAX_BYTES / 3);
        assert_eq!(
            request_meta(&longest).map(serde_json::Value::Object),
            Some(json!({ META: { "version": 1, "text": longest } }))
        );
        assert!(request_meta(&format!("{longest}가")).is_none());
    }
}
