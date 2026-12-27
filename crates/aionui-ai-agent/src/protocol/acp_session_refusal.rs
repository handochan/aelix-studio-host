//! Session startup refusal data from aelix-acp@31928497, with the reselection
//! `detail` from aelix-acp@2fca8d21.

use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::Value;

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Refusal {
    ProfileUnavailable {
        profile: String,
    },
    ProfileReselectionRequired {
        reason: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_string"
        )]
        detail: Option<String>,
        #[serde(deserialize_with = "object")]
        recovery: Recovery,
    },
    RestrictionsUnenforceable {
        methods: Vec<String>,
    },
    RuntimeControlRequired {
        required: u8,
    },
    ManagedExtensionConflict {},
    ManagedExtensionNotApplied {
        // Validate that the peer sent an identifier, then omit it from public errors.
        #[serde(
            rename = "extensionId",
            default,
            skip_serializing,
            deserialize_with = "present_string"
        )]
        extension_id: Option<String>,
        reason: String,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Recovery {
    action: String,
    original: OriginalProfile,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum OriginalProfile {
    Ref(#[serde(deserialize_with = "object")] ProfileRef),
    Missing(()),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProfileRef {
    name: String,
    scope: String,
    revision: String,
}

pub(super) fn is_kind(kind: &str) -> bool {
    matches!(
        kind,
        "profile_unavailable"
            | "profile_reselection_required"
            | "restrictions_unenforceable"
            | "runtime_control_required"
            | "managed_extension_conflict"
            | "managed_extension_not_applied"
    )
}

pub(super) fn from_wire(raw: &str) -> Option<Value> {
    if !raw.trim_start().starts_with('{') {
        return None;
    }
    project(serde_json::from_str(raw).ok()?, true)
}

pub(super) fn from_public_value(data: &Value) -> Option<Value> {
    project(Refusal::deserialize(data).ok()?, false)
}

fn project(refusal: Refusal, on_wire: bool) -> Option<Value> {
    let valid = match &refusal {
        Refusal::ProfileUnavailable { profile } => valid_profile_name(profile),
        Refusal::ProfileReselectionRequired {
            reason,
            detail,
            recovery,
        } => {
            // runtime/profile_reselection.py and runtime/studio_resources.py
            matches!(
                reason.as_str(),
                "declined"
                    | "cancelled"
                    | "unanswered"
                    | "changed-again"
                    | "invalid-record"
                    | "guard-unavailable"
                    | "outcome-unknown"
            )
                // runtime/manual_approval.py: ACP could not send a card at all.
                && detail
                    .as_deref()
                    .is_none_or(|detail| detail == "undisplayable-change" && reason == "unanswered")
                && recovery.action == "restore-original-and-reopen"
                && match &recovery.original {
                    OriginalProfile::Ref(profile) => {
                        valid_profile_name(&profile.name)
                            && matches!(profile.scope.as_str(), "bundled" | "user" | "project")
                            && valid_revision(&profile.revision)
                    }
                    OriginalProfile::Missing(()) => reason == "invalid-record",
                }
        }
        Refusal::RestrictionsUnenforceable { methods } => {
            (1..=3).contains(&methods.len())
                && methods.iter().enumerate().all(|(index, method)| {
                    matches!(method.as_str(), "agents/use" | "tools/set_active" | "permissions/set")
                        && !methods[..index].contains(method)
                })
        }
        Refusal::RuntimeControlRequired { required } => *required == 1,
        Refusal::ManagedExtensionConflict {} => true,
        Refusal::ManagedExtensionNotApplied { extension_id, reason } => {
            // runtime/managed_extensions.py: verify_start without require_complete.
            reason == "unexpectedly_loaded"
                && match extension_id {
                    Some(id) => valid_extension_id(id),
                    None => !on_wire,
                }
        }
    };
    valid.then(|| serde_json::to_value(refusal).ok()).flatten()
}

pub(super) fn valid_profile_name(name: &str) -> bool {
    // aelix-acp@31928497/src/aelix_acp/runtime/profile_refs.py: valid_name.
    // The delimiter check rules out the path, URL and colon-key branches of
    // ACP's redactor. Match the remaining credential markers using Python's
    // word boundary (letters, numbers, underscore) and case-insensitive I.
    static UNSAFE_NAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?ix)
            \p{C}
            | (?:\A|[^\p{L}\p{N}_]) (?:
                ["']? (?:ap[iİı][_\x20-]?key|password|passwd|secret|
                    (?:access|refresh|auth)[_\x20-]?token|author[iİı]zat[iİı]on) ["']? [\x20\t]* =
                | bearer [\x20\t]+
                | (?:sk-(?:proj-|ant-)?|gh[pousr]_|g[iİı]thub_pat_|xox[baprs]-) [a-zİı0-9_-]{8,}
            )"#,
        )
        .expect("valid D16 name redaction pattern")
    });
    (1..=256).contains(&name.chars().count())
        && name == name.trim()
        && !matches!(name, "." | ".." | "--none")
        && !name.contains(['/', '\\', ':'])
        && !UNSAFE_NAME.is_match(name)
}

fn valid_revision(revision: &str) -> bool {
    revision.strip_prefix("sha256:").is_some_and(|hash| {
        hash.len() == 64
            && hash
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

// src/aelix_acp/runtime/managed_extensions.py: IDENTIFIER.
pub(super) fn valid_extension_id(id: &str) -> bool {
    id.len() <= 256
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.:-".contains(&byte))
}

fn present_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

// Serde structs also accept positional arrays. These contract fields require JSON objects.
fn object<'de, D: Deserializer<'de>, T: Deserialize<'de>>(deserializer: D) -> Result<T, D::Error> {
    struct Object<T>(std::marker::PhantomData<T>);

    impl<'de, T: Deserialize<'de>> de::Visitor<'de> for Object<T> {
        type Value = T;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an object")
        }

        fn visit_map<M: de::MapAccess<'de>>(self, map: M) -> Result<T, M::Error> {
            T::deserialize(de::value::MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(Object(std::marker::PhantomData))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn original_profile_identity_uses_d16_name_rules() {
        let original = |name: &str| {
            json!({
                "kind":"profile_reselection_required", "reason":"invalid-record",
                "recovery":{"action":"restore-original-and-reopen","original":{
                    "name":name,"scope":"user","revision":format!("sha256:{}", "a".repeat(64))
                }}
            })
        };
        for name in [
            "Quiet",
            "한국어 Review",
            "review-sketch",
            "tasksk-abcdefgh",
            &"한".repeat(256),
        ] {
            let data = original(name);
            assert_eq!(from_wire(&data.to_string()), Some(data.clone()), "{name:?}");
            assert_eq!(from_public_value(&data), Some(data), "{name:?}");
        }
        for name in [
            "",
            " Quiet ",
            ".",
            "..",
            "--none",
            "/tmp/Quiet",
            r"C:\Quiet",
            "C:Quiet",
            "a\nQuiet",
            "Quiet\u{200b}",
            "Quiet\u{e000}",
            "Quiet\u{0378}",
            "API Key = example",
            "Bearer example",
            "sk-proj-abcdefgh",
            "prefix \u{0301}ghp_abcdefgh",
            "authorİzatıon = example",
            &"한".repeat(257),
        ] {
            let data = original(name);
            assert_eq!(from_wire(&data.to_string()), None, "{name:?}");
            assert_eq!(from_public_value(&data), None, "{name:?}");
        }
    }

    #[test]
    fn an_undisplayable_change_keeps_its_recovery() {
        // aelix-acp@2fca8d21/tests/fixtures/acp-manual-approval-v1.json: undisplayableLoad.data
        let data = json!({
            "kind": "profile_reselection_required",
            "reason": "unanswered",
            "detail": "undisplayable-change",
            "recovery": {
                "action": "restore-original-and-reopen",
                "original": {
                    "name": "quiet",
                    "scope": "user",
                    "revision": "sha256:1db1f5963ef9139b31457b3d0d9ca7cf56ccda47688c029724745b86195f0c2a"
                }
            }
        });
        assert_eq!(from_wire(&data.to_string()), Some(data.clone()));
        assert_eq!(from_public_value(&data), Some(data.clone()));

        let with = |field: &str, value: Value| {
            let mut data = data.clone();
            data[field] = value;
            data
        };
        for refused in [
            with("detail", json!("another-detail")),
            with("detail", json!("")),
            with("detail", Value::Null),
            with("detail", json!(["undisplayable-change"])),
            with("reason", json!("declined")),
            with("reason", json!("invalid-record")),
        ] {
            assert_eq!(from_wire(&refused.to_string()), None, "{refused}");
            assert_eq!(from_public_value(&refused), None, "{refused}");
        }
        let repeated = data.to_string().replacen(
            r#""detail":"undisplayable-change""#,
            r#""detail":"undisplayable-change","detail":"undisplayable-change""#,
            1,
        );
        assert_eq!(repeated.matches("undisplayable-change").count(), 2);
        assert_eq!(from_wire(&repeated), None);
    }

    #[test]
    fn ordinary_startup_accepts_only_unexpectedly_loaded_for_managed_extensions() {
        for reason in [
            "unexpectedly_loaded",
            "load_failed",
            "not_registered",
            "activation_unverified",
            "activation_failed",
        ] {
            let wire = json!({"kind":"managed_extension_not_applied","extensionId":"example:tool","reason":reason});
            let public = json!({"kind":"managed_extension_not_applied","reason":reason});
            let expected = (reason == "unexpectedly_loaded").then(|| public.clone());
            assert_eq!(from_wire(&wire.to_string()), expected, "{reason}");
            assert_eq!(from_public_value(&public), expected, "{reason}");
        }
    }
}
