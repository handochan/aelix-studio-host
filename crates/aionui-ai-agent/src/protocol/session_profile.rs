//! A session that starts under one exact Aelix profile.
//!
//! Wire extension from aelix-acp docs/studio-integration.md, "Session profile at
//! start". The agent applies the profile before it answers session/new, or
//! refuses the session. It records the profile, so session/load and session/fork
//! need no request of their own.

use agent_client_protocol::schema::v1::{AgentCapabilities, Meta};
use aionui_api_types::AelixProfileRef;
use serde_json::json;

use super::acp_transcript::version_one;
use super::error::{ACP_REQUEST_FAILED, AcpError};

const META: &str = "aelix/sessionProfile";

/// `meta` with the profile a session/new has to start under. An agent that does
/// not offer the extension would ignore the key and run without the profile's
/// restrictions, so its session is not opened.
pub(crate) fn require(
    meta: Option<Meta>,
    profile: &AelixProfileRef,
    capabilities: Option<&AgentCapabilities>,
) -> Result<Meta, AcpError> {
    if !capabilities.is_some_and(|capabilities| version_one(capabilities.meta.as_ref(), META)) {
        return Err(unenforceable());
    }
    let mut meta = meta.unwrap_or_default();
    meta.insert(META.to_owned(), json!({ "version": 1, "profile": profile }));
    Ok(meta)
}

/// The refusal aelix-acp gives when its own runtime cannot apply a profile, so
/// Studio reads one shape for both.
pub(crate) fn unenforceable() -> AcpError {
    AcpError::ApplicationError {
        code: -32004,
        message: ACP_REQUEST_FAILED.to_owned(),
        data: Some(json!({ "kind": "restrictions_unenforceable", "methods": ["agents/use"] })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_profile_goes_only_to_an_agent_that_offers_version_one() {
        let profile = AelixProfileRef {
            name: "quiet".into(),
            scope: "user".into(),
            revision: format!("sha256:{}", "1d".repeat(32)),
        };
        let other = Meta::from_iter([("aelix/other".to_owned(), json!(1))]);
        for offer in [
            json!({}),
            json!({ META: { "version": 2 } }),
            json!({ META: true }),
            json!({ "aelix/sessionInstructions": { "version": 1 } }),
        ] {
            let capabilities: AgentCapabilities = serde_json::from_value(json!({ "_meta": offer })).unwrap();
            let refused = require(Some(other.clone()), &profile, Some(&capabilities)).unwrap_err();
            assert!(matches!(
                refused,
                AcpError::ApplicationError { code: -32004, data: Some(data), .. }
                    if data == json!({ "kind": "restrictions_unenforceable", "methods": ["agents/use"] })
            ));
        }
        assert!(require(None, &profile, None).is_err());

        let capabilities: AgentCapabilities =
            serde_json::from_value(json!({ "_meta": { META: { "version": 1 } } })).unwrap();
        // aelix-acp tests/fixtures/studio-146-session-profile-v1.json, `sessionNewMeta`.
        assert_eq!(
            serde_json::Value::Object(require(Some(other), &profile, Some(&capabilities)).unwrap()),
            json!({ "aelix/other": 1, META: { "version": 1, "profile": {
                "name": "quiet", "scope": "user", "revision": format!("sha256:{}", "1d".repeat(32))
            } } })
        );
    }
}
