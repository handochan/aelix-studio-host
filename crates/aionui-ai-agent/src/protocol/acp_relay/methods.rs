//! The exact extension method names of one connection and of one binding, by
//! direction. The initialize lists are upper bounds; every open response
//! narrows them again for its own session.
use std::collections::HashSet;

use agent_client_protocol::schema::v1::InitializeResponse;
use serde::Deserialize;
use serde_json::Value;

use super::{META_KEY, valid_method};

const MAX_PER_DIRECTION: usize = 32;
const MAX_ENCODED: usize = 8 * 1024;

#[derive(Clone, Deserialize)]
pub(super) struct Methods {
    /// Host to agent.
    pub requests: Vec<String>,
    /// Agent to Host.
    pub notifications: Vec<String>,
}

impl Methods {
    /// The lists an `aelix-acp` peer advertised, or `None` to leave the relay
    /// off. `offered` tells whether this Host accepts notifications.
    pub(super) fn advertised(response: &InitializeResponse, offered: bool) -> Option<Self> {
        if response.agent_info.as_ref()?.name != "aelix-acp" {
            return None;
        }
        let raw = response.agent_capabilities.meta.as_ref()?.get(META_KEY)?;
        if raw.get("version").and_then(Value::as_u64) != Some(1) {
            return None;
        }
        Self::read(raw).filter(|methods| offered || methods.notifications.is_empty())
    }

    /// The lists of one open echo, cut to what initialize advertised. A
    /// request-only peer echoes just its nonce and keeps its requests. A peer
    /// that advertised notifications must state both lists.
    pub(super) fn narrowed(&self, echo: &Value) -> Option<Self> {
        if self.notifications.is_empty() && echo.get("requests").is_none() && echo.get("notifications").is_none() {
            return Some(self.clone());
        }
        let mut echoed = Self::read(echo)?;
        echoed.requests.retain(|method| self.requests.contains(method));
        echoed
            .notifications
            .retain(|method| self.notifications.contains(method));
        Some(echoed)
    }

    fn read(raw: &Value) -> Option<Self> {
        if serde_json::to_vec(raw).ok()?.len() > MAX_ENCODED {
            return None;
        }
        let methods = Self::deserialize(raw).ok()?;
        let names = || methods.requests.iter().chain(&methods.notifications);
        // One set over both lists also refuses a name in both directions.
        let distinct = names().collect::<HashSet<_>>().len() == methods.requests.len() + methods.notifications.len();
        (methods.requests.len() <= MAX_PER_DIRECTION
            && methods.notifications.len() <= MAX_PER_DIRECTION
            && distinct
            && names().all(|method| valid_method(method)))
        .then_some(methods)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn response(name: &str, relay: Value) -> InitializeResponse {
        serde_json::from_value(json!({
            "protocolVersion":1, "agentInfo":{"name":name,"version":"1"},
            "agentCapabilities":{"_meta":{(META_KEY):relay}}
        }))
        .unwrap()
    }

    fn numbered(count: usize, prefix: &str) -> Vec<String> {
        (0..count).map(|n| format!("_aelix/session/{prefix}{n}")).collect()
    }

    #[test]
    fn an_advertisement_is_refused_as_a_whole() {
        let list = |requests: Value, notifications: Value| json!({"version":1,"requests":requests,"notifications":notifications});
        let valid = list(json!(["_aelix/session/a"]), json!(["_aelix/session/b"]));
        assert!(Methods::advertised(&response("aelix-acp", valid.clone()), true).is_some());
        // The Host that did not offer notifications accepts none.
        assert!(Methods::advertised(&response("aelix-acp", valid.clone()), false).is_none());
        assert!(Methods::advertised(&response("someone-else", valid), true).is_none());
        for refused in [
            json!({"version":2,"requests":[],"notifications":[]}),
            json!({"version":1,"requests":[]}),
            json!({"version":1,"notifications":[]}),
            list(json!("_aelix/session/a"), json!([])),
            list(json!(["_aelix/session/bad_method"]), json!([])),
            list(json!([]), json!(["_aelix/manage"])),
            list(json!(["_aelix/session/a", "_aelix/session/a"]), json!([])),
            list(json!([]), json!(["_aelix/session/a", "_aelix/session/a"])),
            list(json!(["_aelix/session/a"]), json!(["_aelix/session/a"])),
            list(json!(numbered(33, "r")), json!([])),
            list(json!([]), json!(numbered(33, "n"))),
        ] {
            let shown = refused.to_string();
            assert!(
                Methods::advertised(&response("aelix-acp", refused), true).is_none(),
                "{shown}"
            );
        }
        let full = list(json!(numbered(32, "r")), json!(numbered(32, "n")));
        assert!(Methods::advertised(&response("aelix-acp", full), true).is_some());
    }

    #[test]
    fn the_encoded_lists_share_eight_kibibytes() {
        // 64 names of 96 bytes fit the count and length limits together.
        let name = |n: usize, len: usize| {
            let head = format!("_aelix/session/m{n:02}");
            format!("{head}{}", "x".repeat(len - head.len()))
        };
        let lists = |len: usize| {
            json!({"version":1,
                "requests":(0..32).map(|n| name(n, len)).collect::<Vec<_>>(),
                "notifications":(32..64).map(|n| name(n, len)).collect::<Vec<_>>(),
                "note":""})
        };
        let mut relay = lists(96);
        let size = serde_json::to_vec(&relay).unwrap().len();
        assert!(size < MAX_ENCODED);
        relay["note"] = json!("x".repeat(MAX_ENCODED - size));
        assert!(Methods::advertised(&response("aelix-acp", relay.clone()), true).is_some());
        relay["note"] = json!("x".repeat(MAX_ENCODED - size + 1));
        assert!(Methods::advertised(&response("aelix-acp", relay), true).is_none());
    }

    #[test]
    fn an_echo_narrows_each_direction_and_never_adds() {
        let advertised = Methods {
            requests: vec!["_aelix/session/a".into(), "_aelix/session/b".into()],
            notifications: vec!["_aelix/session/n".into()],
        };
        let echo = json!({"bindingId":"b","requests":["_aelix/session/b","_aelix/session/new"],
            "notifications":["_aelix/session/a","_aelix/session/n"]});
        let effective = advertised.narrowed(&echo).unwrap();
        assert_eq!(effective.requests, ["_aelix/session/b"]);
        // A request name does not become a notification.
        assert_eq!(effective.notifications, ["_aelix/session/n"]);
        for refused in [
            json!({"bindingId":"b"}),
            json!({"bindingId":"b","requests":["_aelix/session/a"]}),
            json!({"bindingId":"b","notifications":["_aelix/session/n"]}),
            json!({"bindingId":"b","requests":["_aelix/session/a","_aelix/session/a"],"notifications":[]}),
            json!({"bindingId":"b","requests":["_aelix/session/a"],"notifications":["_aelix/session/a"]}),
        ] {
            assert!(advertised.narrowed(&refused).is_none(), "{refused}");
        }
    }

    #[test]
    fn a_request_only_peer_keeps_its_requests_with_the_nonce_alone() {
        let advertised = Methods {
            requests: vec!["_aelix/session/a".into()],
            notifications: Vec::new(),
        };
        let kept = advertised.narrowed(&json!({"bindingId":"b"})).unwrap();
        assert_eq!(kept.requests, ["_aelix/session/a"]);
        let none = advertised
            .narrowed(&json!({"bindingId":"b","requests":[],"notifications":["_aelix/session/n"]}))
            .unwrap();
        assert!(none.requests.is_empty() && none.notifications.is_empty());
    }
}
