//! Error projections. Only the non-Aelix compatibility adapter returns raw lines.
use super::acp_relay::peer_json;
use super::error::{
    ACP_REQUEST_FAILED, MODEL_SELECTION_REQUIRED, TURN_FAILED_AFTER_DISPATCH, safe_application_data, turn_failure_data,
};
use agent_client_protocol::schema::v1::RequestId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};
use std::borrow::Cow;
use std::collections::BTreeMap;

#[derive(Deserialize, Serialize)]
struct WireReply<'a> {
    jsonrpc: &'a RawValue,
    id: &'a RawValue,
    #[serde(borrow)]
    error: WireError<'a>,
}

#[derive(Deserialize, Serialize)]
struct WireError<'a> {
    code: i32,
    message: &'a RawValue,
    #[serde(borrow, skip_serializing_if = "Option::is_none")]
    data: Option<&'a RawValue>,
}

/// aelix-acp@a6545f0b/src/aelix_acp/wire/errors.py defines the refusal.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ModelSelectionRefusal {
    kind: String,
    config_id: String,
    #[serde(rename = "availableModels")]
    _available_models: u32,
    retryable: bool,
}

#[derive(Deserialize)]
struct ErrorTag {
    kind: Option<String>,
}

fn wire_reply(raw: &str, code: i32) -> Option<WireReply<'_>> {
    let reply: WireReply<'_> = serde_json::from_str(raw).ok()?;
    (reply.error.code == code).then_some(reply)
}

fn valid_model_selection_refusal(raw: &str) -> bool {
    wire_reply(raw, -32004)
        .and_then(|reply| reply.error.data)
        .is_some_and(valid_model_selection_data)
}

fn valid_model_selection_data(raw: &RawValue) -> bool {
    serde_json::from_str::<ModelSelectionRefusal>(raw.get())
        .ok()
        .is_some_and(|data| data.kind == MODEL_SELECTION_REQUIRED && data.config_id == "model" && !data.retryable)
}

fn sanitize_model_refusal(reply: &mut Value, raw: Option<&str>) -> bool {
    if !reply["error"]["message"].is_string()
        || reply["error"]["code"].as_i64() != Some(-32004)
        || reply["error"]["data"]["kind"].as_str() != Some(MODEL_SELECTION_REQUIRED)
    {
        return false;
    }
    let mut error = json!({"code": -32004, "message": ACP_REQUEST_FAILED});
    if raw.is_some_and(valid_model_selection_refusal) {
        error["data"] = reply["error"]["data"].take();
    }
    reply["error"] = error;
    true
}

fn recover_undecodable_model_refusal(line: &str) -> Option<String> {
    // Match the SDK's response boundary. Projecting a hybrid or a
    // sequence-shaped error into a response would falsely confirm rejection.
    let envelope: BTreeMap<String, &RawValue> = serde_json::from_str(line).ok()?;
    if envelope.contains_key("method")
        || envelope.contains_key("result")
        || !envelope.get("error")?.get().trim_start().starts_with('{')
    {
        return None;
    }
    let mut reply = wire_reply(line, -32004)?;
    // A response with a missing or non-string message is invalid even if the
    // error's code and kind can be read from the raw bytes.
    serde_json::from_str::<String>(reply.error.message.get()).ok()?;
    let data = reply.error.data?.get();
    if !data.trim_start().starts_with('{')
        || serde_json::from_str::<ErrorTag>(data).ok()?.kind.as_deref() != Some(MODEL_SELECTION_REQUIRED)
    {
        return None;
    }
    let message = serde_json::value::to_raw_value(ACP_REQUEST_FAILED).ok()?;
    reply.error.message = &message;
    reply.error.data = None;
    serde_json::to_string(&reply).ok()
}

/// serde_json 1.0.157 refuses to capture a RawValue that contains its private
/// token (serde_json-1.0.157/src/de.rs:1396-1398), which Value still decodes,
/// so the recovery above misses such a refusal. Read its members
/// syntactically instead; a repeated or private member name defeats recovery.
fn recover_model_refusal_from_headers(line: &str) -> Option<String> {
    let envelope = peer_json::fields(line)?;
    if envelope.contains_key("method")
        || envelope.contains_key("result")
        || serde_json::from_str::<String>(envelope.get("jsonrpc")?).ok()? != "2.0"
    {
        return None;
    }
    let id: RequestId = serde_json::from_str(envelope.get("id")?).ok()?;
    let error = peer_json::fields(envelope.get("error")?)?;
    serde_json::from_str::<String>(error.get("message")?).ok()?;
    let data = error.get("data")?;
    if serde_json::from_str::<i32>(error.get("code")?).ok()? != -32004
        || !data.trim_start().starts_with('{')
        || serde_json::from_str::<ErrorTag>(data).ok()?.kind.as_deref() != Some(MODEL_SELECTION_REQUIRED)
    {
        return None;
    }
    Some(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32004,"message":ACP_REQUEST_FAILED}}).to_string())
}

fn recover_model_refusal(line: &str) -> Option<String> {
    recover_undecodable_model_refusal(line).or_else(|| recover_model_refusal_from_headers(line))
}

/// Historical model-refusal compatibility for peers outside the Aelix boundary.
pub(super) fn other_peer(line: String, normalized: Option<Value>) -> String {
    // Split a batch syntactically: a RawValue capture fails for the private
    // token, and siblings keep their raw text either way.
    if line.trim_start().starts_with('[')
        && let Some(entries) = peer_json::batch(&line)
    {
        let entries: Vec<_> = entries
            .into_iter()
            .map(|raw| {
                let replacement = match serde_json::from_str(raw) {
                    Ok(mut value) => sanitize_model_refusal(&mut value, Some(raw)).then(|| value.to_string()),
                    Err(_) => recover_model_refusal(raw),
                };
                replacement.map_or(Cow::Borrowed(raw), Cow::Owned)
            })
            .collect();
        if entries.iter().any(|entry| matches!(entry, Cow::Owned(_))) {
            return format!("[{}]", entries.join(","));
        }
        return line;
    }
    project_other(&line, normalized).unwrap_or(line)
}

fn project_other(line: &str, normalized: Option<Value>) -> Option<String> {
    let Some(mut value) = normalized else {
        return recover_model_refusal(line);
    };
    let changed = if let Some(entries) = value.as_array_mut() {
        let mut changed = false;
        for entry in entries {
            changed |= sanitize_model_refusal(entry, None);
        }
        changed
    } else {
        sanitize_model_refusal(&mut value, Some(line))
    };
    changed.then(|| value.to_string())
}

/// Called only with a positively identified response header. The admitted
/// data has already passed the duplicate-key and JSON-value checks.
pub(super) fn public_error(
    code: i32,
    peer_message: &str,
    data: Option<&Value>,
    opening: bool,
    protected: bool,
) -> Value {
    let mut message = ACP_REQUEST_FAILED.to_owned();
    let public = match code {
        -32004 if opening => data.and_then(|data| super::acp_session_refusal::from_wire(&data.to_string())),
        -33002 => match data.and_then(|d| d.get("kind")).and_then(Value::as_str) {
            Some(kind) if !kind.is_empty() && kind != TURN_FAILED_AFTER_DISPATCH => None,
            _ => Some(safe_application_data(code, data).unwrap_or_else(|| turn_failure_data(None))),
        },
        -32603 if data.is_some_and(|d| d == &json!({"kind":"native_history_unavailable"})) => {
            // aelix-acp@31928497/src/aelix_acp/runtime/native_history.py::unavailable
            message = "Native session history is unavailable".into();
            Some(json!({"kind":"native_history_unavailable"}))
        }
        -32003 | -32004 if !protected && !opening && data.is_some_and(|d| d["kind"] == "managed_extension_change_failed") => {
            data.and_then(|value| {
                let fields = value.as_object()?;
                let id = fields.get("extensionId")?.as_str()?;
                let reason = fields.get("reason")?.as_str()?;
                let recovered = fields.get("recovered")?.as_bool()?;
                if fields.len() != 4 || !super::acp_session_refusal::valid_extension_id(id)
                    || !id.split(':').all(super::acp_session_refusal::valid_profile_name)
                    || !matches!(reason, "cancelled" | "load_failed" | "restart_failed" | "not_registered"
                        | "unexpectedly_loaded" | "activation_unverified" | "activation_failed") {
                    return None;
                }
                message = if code == -32003 { "Extension change was cancelled" } else { "Could not apply the managed extension override" }.into();
                Some(json!({"kind":"managed_extension_change_failed","extensionId":id,"reason":reason,"recovered":recovered}))
            })
        }
        -33004 => super::error::safe_startup_diagnostic(data).map(|(_, details)| details),
        -33001 if !protected => {
            let mut public = safe_application_data(code, data);
            if let Some(fields) = public.as_mut()
                && let Some(sid) = data.and_then(|d| d["sessionId"].as_str())
                && sid.len() <= 256
                && !sid.is_empty()
                && sid.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                && super::acp_session_refusal::valid_profile_name(sid)
            {
                fields["sessionId"] = json!(sid);
                // Keep the checked compatibility fixture and reconstruct the
                // adapter's canonical lock text (wire/errors.py::session_locked).
                let native = fields["lockedBy"] == "native";
                message = match (native, peer_message) {
                    (true, "Session lock held by native peer") => "Session lock held by native peer",
                    (false, "Session lock held by acp peer") => "Session lock held by acp peer",
                    (true, _) => "This session is open in the Aelix CLI or another Aelix process. Close it there, then open it again.",
                    (false, _) => "This session is open in another Aelix Studio window. Close it there, then open it again.",
                }.into();
            }
            public
        }
        -32004 if !protected && data.is_some_and(|d| d["kind"] == "client_action_required") => {
            let action = data.and_then(|d| d["action"].as_str()).filter(|action| matches!(*action,
                "new_session" | "open_session" | "dialog" | "login" | "logout" | "trust" | "agents" | "statusline" | "hotkeys" | "expand" | "import"));
            if let Some(action) = action {
                message = format!("/{action} requires Aelix Studio's client-action integration");
                Some(json!({"kind":"client_action_required","action":action}))
            } else { Some(json!({"kind":"client_action_required"})) }
        }
        -32004 if data.is_some_and(|d| d["kind"].as_str().is_some_and(super::acp_session_refusal::is_kind)) => {
            data.and_then(|v| super::acp_session_refusal::from_wire(&v.to_string()))
        }
        -32000 | -32004 | -33001 | -33003 => safe_application_data(code, data),
        _ => super::error::public_resource_diagnostic(code, data),
    };
    let mut error = json!({"code":code,"message":message});
    if let Some(data) = public {
        error["data"] = data;
    }
    error
}
#[cfg(test)]
mod tests;
