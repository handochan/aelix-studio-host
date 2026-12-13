//! Public application error validation at the ACP stdio boundary.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet},
};

use agent_client_protocol::schema::v1::RequestId;
use serde::{Deserialize, Deserializer, Serialize, de::IgnoredAny};
use serde_json::{Value, json, value::RawValue};

use super::acp_relay::StandardRequestKind;
use super::error::{
    ACP_REQUEST_FAILED, MODEL_SELECTION_REQUIRED, TURN_FAILED_AFTER_DISPATCH, safe_application_data,
    safe_provider_cause, turn_failure_data,
};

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
#[serde(deny_unknown_fields)]
struct TurnFailure<'a> {
    kind: String,
    retryable: bool,
    #[serde(borrow)]
    cause: &'a RawValue,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderCause {
    kind: String,
    retryable: bool,
}

#[derive(Deserialize)]
struct ResponseEnvelope<'a> {
    #[serde(borrow)]
    jsonrpc: Option<&'a RawValue>,
    id: Option<RequestId>,
    #[serde(default, borrow)]
    error: Option<&'a RawValue>,
    #[serde(default, deserialize_with = "member_present")]
    method: bool,
    #[serde(default, deserialize_with = "member_present")]
    result: bool,
}

type PendingRequestLookup<'a> = dyn Fn(&RequestId) -> Option<StandardRequestKind> + 'a;

struct AelixReplies<'a> {
    pending: &'a PendingRequestLookup<'a>,
    completed: HashSet<RequestId>,
}

impl AelixReplies<'_> {
    fn is_session_open(&self, id: &RequestId) -> bool {
        (self.pending)(id) == Some(StandardRequestKind::SessionOpen)
    }

    fn complete(&mut self, id: &RequestId) -> bool {
        (self.pending)(id).is_some() && self.completed.insert(id.clone())
    }
}

fn member_present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    IgnoredAny::deserialize(deserializer).map(|_| true)
}

#[derive(Deserialize)]
struct ErrorHeader<'a> {
    code: i32,
    #[serde(default, borrow)]
    message: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct ErrorData<'a> {
    #[serde(borrow)]
    data: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct ErrorTag {
    kind: Option<String>,
}

fn raw_error_data(error: &RawValue) -> Option<&RawValue> {
    serde_json::from_str::<ErrorData<'_>>(error.get()).ok()?.data
}

fn raw_error_kind(data: Option<&RawValue>) -> Option<String> {
    let data = data?.get();
    if !data.trim_start().starts_with('{') {
        return None;
    }
    serde_json::from_str::<ErrorTag>(data).ok()?.kind
}

fn is_unrelated_provider_kind(kind: Option<&str>) -> bool {
    kind.is_some_and(|kind| !kind.is_empty() && kind != TURN_FAILED_AFTER_DISPATCH)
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

fn wire_provider_cause(data: &RawValue) -> Option<Value> {
    let data = data.get();
    if !data.trim_start().starts_with('{') {
        return None;
    }
    let failure: TurnFailure<'_> = serde_json::from_str(data).ok()?;
    let cause = failure.cause.get();
    // Derived structs also accept positional arrays, which are outside this contract.
    if failure.kind != TURN_FAILED_AFTER_DISPATCH || failure.retryable || !cause.trim_start().starts_with('{') {
        return None;
    }
    let cause: ProviderCause = serde_json::from_str(cause).ok()?;
    safe_provider_cause(&cause.kind, cause.retryable)
}

fn sanitize_aelix_reply(raw: &str, normalized: Option<&Value>, replies: &mut AelixReplies<'_>) -> Option<String> {
    if !raw.trim_start().starts_with('{') {
        return None;
    }
    let envelope: ResponseEnvelope<'_> = serde_json::from_str(raw).ok()?;
    let id = envelope.id.filter(|id| *id != RequestId::Null)?;
    let valid_version = envelope
        .jsonrpc
        .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok())
        .is_some_and(|version| version == "2.0");
    let Some(error) = envelope.error else {
        if valid_version
            && !envelope.method
            && envelope.result
            && normalized.is_some_and(|value| value.get("error").is_none())
        {
            replies.complete(&id);
        }
        return None;
    };
    let hybrid = envelope.method || envelope.result;
    if !error.get().trim_start().starts_with('{') {
        return is_refusal_sequence(error)
            .then(|| malformed_refusal_reply(id, envelope.method, envelope.result).to_string());
    }
    // Identify the error from the raw code independently of data. A duplicated
    // data member or tag is ambiguous, so it cannot opt out of redaction.
    let header: ErrorHeader<'_> = serde_json::from_str(error.get()).ok()?;
    let has_message = header.message.is_some_and(is_string);
    let data = raw_error_data(error);
    let session_open = header.code == -32004 && replies.is_session_open(&id);
    if !valid_version {
        // A startup refusal can leave session open waiting for a replacement
        // reply. Recover only an unambiguous -32004 response to that request.
        return (session_open && has_message && !hybrid && replies.complete(&id))
            .then(|| refusal_reply(id, false, false, None).to_string());
    }
    if header.code == -32004 && (session_open || !has_message || wire_refusal_applies(error)) {
        if has_message && !hybrid && !replies.complete(&id) {
            return None;
        }
        let reply = if has_message {
            let data = data.and_then(|raw| {
                if session_open {
                    super::acp_session_refusal::from_wire(raw.get())
                } else {
                    wire_refusal(raw)
                }
            });
            refusal_reply(id, envelope.method, envelope.result, data)
        } else {
            malformed_refusal_reply(id, envelope.method, envelope.result)
        };
        return Some(reply.to_string());
    }
    if !has_message {
        return None;
    }
    if header.code != -33002 || is_unrelated_provider_kind(raw_error_kind(data).as_deref()) {
        if !hybrid && normalized.is_some_and(|value| value["error"]["message"].is_string()) {
            replies.complete(&id);
        }
        return None;
    }
    if !hybrid && !replies.complete(&id) {
        return None;
    }
    Some(provider_reply(id, envelope.method, envelope.result, data.and_then(wire_provider_cause)).to_string())
}

fn provider_reply(id: RequestId, method: bool, result: bool, cause: Option<Value>) -> Value {
    redacted_reply(id, method, result, -33002, Some(turn_failure_data(cause)))
}

fn refusal_reply(id: RequestId, method: bool, result: bool, data: Option<Value>) -> Value {
    redacted_reply(id, method, result, -32004, data)
}

fn malformed_refusal_reply(id: RequestId, method: bool, result: bool) -> Value {
    // Preserve SDK rejection of an invalid message without exposing its bytes.
    let mut reply = refusal_reply(id, method, result, None);
    reply["error"]["message"] = Value::Null;
    reply
}

fn is_string(raw: &RawValue) -> bool {
    serde_json::from_str::<String>(raw.get()).is_ok()
}

fn is_refusal_sequence(raw: &RawValue) -> bool {
    // The SDK's Error struct accepts positional arrays. They are not JSON-RPC
    // error objects and must not carry peer bytes or confirm a refusal.
    raw.get().trim_start().starts_with('[')
        && serde_json::from_str::<Vec<&RawValue>>(raw.get())
            .ok()
            .and_then(|fields| serde_json::from_str::<i32>(fields.first()?.get()).ok())
            == Some(-32004)
}

fn redacted_reply(id: RequestId, method: bool, result: bool, code: i32, data: Option<Value>) -> Value {
    let mut error = json!({"code":code,"message":ACP_REQUEST_FAILED});
    if let Some(data) = data {
        error["data"] = data;
    }
    let mut reply = json!({"jsonrpc":"2.0", "id":id, "error":error});
    // Preserve the SDK's rejection of hybrids without retaining their payloads.
    if method {
        reply["method"] = Value::Null;
    }
    if result {
        reply["result"] = Value::Null;
    }
    reply
}

fn wire_refusal(raw: &RawValue) -> Option<Value> {
    if let Some(data) = super::acp_session_refusal::from_wire(raw.get()) {
        return Some(data);
    }
    // Model selection already has a wire schema. Other operation refusals
    // retain their legacy behavior, including any protected projection.
    if raw_error_kind(Some(raw)).as_deref() != Some(MODEL_SELECTION_REQUIRED) || !valid_model_selection_data(raw) {
        return None;
    }
    let data = serde_json::from_str(raw.get()).ok()?;
    safe_application_data(-32004, Some(&data))
}

fn is_wire_refusal_kind(kind: &str) -> bool {
    kind == MODEL_SELECTION_REQUIRED || super::acp_session_refusal::is_kind(kind)
}

fn wire_refusal_applies(error: &RawValue) -> bool {
    let Ok(fields) = serde_json::from_str::<ErrorData<'_>>(error.get()) else {
        // Ambiguous duplicate data cannot opt out of redaction.
        return true;
    };
    fields.data.is_some_and(|data| {
        let raw = data.get();
        raw.trim_start().starts_with('{')
            && serde_json::from_str::<ErrorTag>(raw)
                .map_or(true, |tag| tag.kind.as_deref().is_some_and(is_wire_refusal_kind))
    })
}

fn raw_refusal_scope(line: &str) -> Option<bool> {
    #[derive(Deserialize)]
    struct ErrorMember<'a> {
        #[serde(borrow)]
        error: Option<&'a RawValue>,
    }

    match serde_json::from_str::<ErrorMember<'_>>(line) {
        Ok(member) => member.error.map(wire_refusal_applies),
        Err(_) => Some(true), // Ambiguous raw header. Do not trust the normalized tag.
    }
}

pub(super) enum PublicReply {
    ProviderFailure,
    Refusal,
    MalformedRefusal,
}

impl PublicReply {
    fn refusal(has_message: bool) -> Self {
        if has_message {
            Self::Refusal
        } else {
            Self::MalformedRefusal
        }
    }

    fn redact(self, id: RequestId, method: bool, result: bool) -> Value {
        match self {
            Self::ProviderFailure => provider_reply(id, method, result, None),
            Self::Refusal => refusal_reply(id, method, result, None),
            Self::MalformedRefusal => malformed_refusal_reply(id, method, result),
        }
    }
}

pub(super) fn normalized_public_reply(
    reply: &Value,
    raw: Option<&str>,
    is_session_open: &dyn Fn(&RequestId) -> bool,
) -> Option<(RequestId, PublicReply)> {
    if reply["jsonrpc"] != "2.0" {
        return None;
    }
    let id = RequestId::deserialize(&reply["id"])
        .ok()
        .filter(|id| *id != RequestId::Null)?;
    let error = &reply["error"];
    let kind = if error.get(0).and_then(Value::as_i64) == Some(-32004) {
        PublicReply::MalformedRefusal
    } else {
        let has_message = error["message"].is_string();
        match error["code"].as_i64()? {
            -32004
                if is_session_open(&id)
                    || !has_message
                    || raw
                        .and_then(raw_refusal_scope)
                        .unwrap_or_else(|| error["data"]["kind"].as_str().is_some_and(is_wire_refusal_kind)) =>
            {
                PublicReply::refusal(has_message)
            }
            -33002
                if has_message
                    && (!is_unrelated_provider_kind(error["data"]["kind"].as_str())
                        || !raw.is_none_or(raw_reply_allows_unrelated_provider_kind)) =>
            {
                PublicReply::ProviderFailure
            }
            _ => return None,
        }
    };
    Some((id, kind))
}

fn raw_reply_allows_unrelated_provider_kind(line: &str) -> bool {
    let error = serde_json::from_str::<BTreeMap<String, &RawValue>>(line)
        .ok()
        .and_then(|envelope| envelope.get("error").copied());
    // The normalized view may synthesize a reply with no direct raw error.
    // When raw data is available, duplicated data or kind cannot opt out.
    error.is_none_or(|error| is_unrelated_provider_kind(raw_error_kind(raw_error_data(error)).as_deref()))
}

pub(super) fn undecodable_public_reply(
    line: &str,
    is_session_open: &dyn Fn(&RequestId) -> bool,
) -> Option<(RequestId, PublicReply)> {
    // Like the SDK's Value decoder, the maps keep the last occurrence of a
    // header member. RawValue lets us read those headers even when a number
    // inside the error data is out of range for Value.
    let envelope: BTreeMap<String, &RawValue> = serde_json::from_str(line).ok()?;
    if envelope.contains_key("method") || envelope.contains_key("result") {
        return None;
    }
    let raw_error = envelope.get("error")?;
    let member = |object: &BTreeMap<String, &RawValue>, key| serde_json::from_str::<Value>(object.get(key)?.get()).ok();
    if member(&envelope, "jsonrpc")? != "2.0" {
        return None;
    }
    let id = RequestId::deserialize(member(&envelope, "id")?)
        .ok()
        .filter(|id| *id != RequestId::Null)?;
    let kind = if is_refusal_sequence(raw_error) {
        PublicReply::MalformedRefusal
    } else {
        let error: BTreeMap<String, &RawValue> = serde_json::from_str(raw_error.get()).ok()?;
        let has_message = error.get("message").is_some_and(|raw| is_string(raw));
        match member(&error, "code")?.as_i64()? {
            -32004 if is_session_open(&id) || !has_message || raw_refusal_scope(line) == Some(true) => {
                PublicReply::refusal(has_message)
            }
            -33002
                if has_message && !is_unrelated_provider_kind(raw_error_kind(raw_error_data(raw_error)).as_deref()) =>
            {
                PublicReply::ProviderFailure
            }
            _ => return None,
        }
    };
    Some((id, kind))
}

fn sanitize_normalized_aelix_reply(reply: &mut Value, raw: Option<&str>, replies: &mut AelixReplies<'_>) -> bool {
    let Some((id, kind)) = normalized_public_reply(reply, raw, &|id| replies.is_session_open(id)) else {
        return false;
    };
    let method = reply.get("method").is_some();
    let result = reply.get("result").is_some();
    if !matches!(kind, PublicReply::MalformedRefusal) && !method && !result && !replies.complete(&id) {
        return false;
    }
    // Value can synthesize replies or collapse ambiguous keys. Keep only the
    // generic error when the recognized reply lacks directly validated data.
    *reply = kind.redact(id, method, result);
    true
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

fn recover_undecodable_aelix_reply(line: &str, replies: &mut AelixReplies<'_>) -> Option<String> {
    let (id, kind) = undecodable_public_reply(line, &|id| replies.is_session_open(id))?;
    (matches!(kind, PublicReply::MalformedRefusal) || replies.complete(&id))
        .then(|| kind.redact(id, false, false).to_string())
}

/// Project public application errors from raw replies for the initialized Aelix
/// peer. The original JSON retains duplicate keys and types.
pub(super) fn sanitize_public_errors(
    line: String,
    normalized: Option<Value>,
    pending_aelix_reply: Option<&PendingRequestLookup<'_>>,
) -> (String, HashSet<RequestId>) {
    let check_batch = normalized.is_none() && line.trim_start().starts_with('[');
    let mut replies = pending_aelix_reply.map(|pending| AelixReplies {
        pending,
        completed: HashSet::new(),
    });
    let rewritten = project_public_errors(line, normalized, replies.as_mut());
    let mut completed = replies.map_or_else(HashSet::new, |replies| replies.completed);
    // The SDK has to decode the whole batch before correlating any member.
    if check_batch && !completed.is_empty() && serde_json::from_str::<Value>(&rewritten).is_err() {
        completed.clear();
    }
    (rewritten, completed)
}

fn project_public_errors(
    line: String,
    normalized: Option<Value>,
    mut aelix_replies: Option<&mut AelixReplies<'_>>,
) -> String {
    if line.trim_start().starts_with('[')
        && let Ok(raw) = serde_json::from_str::<Vec<&RawValue>>(&line)
    {
        // Legacy stdio supports batches. Preserve the raw text of siblings
        // since reserializing a Value can change how the SDK parses them.
        let mut changed = false;
        let entries: Vec<_> =
            raw.into_iter()
                .map(|raw| {
                    let raw = raw.get();
                    let normalized = serde_json::from_str::<Value>(raw).ok();
                    let rewritten = aelix_replies
                        .as_deref_mut()
                        .and_then(|replies| sanitize_aelix_reply(raw, normalized.as_ref(), replies))
                        .or_else(|| match normalized {
                            Some(mut reply) => (aelix_replies.as_deref_mut().is_some_and(|replies| {
                                sanitize_normalized_aelix_reply(&mut reply, Some(raw), replies)
                            }) || sanitize_model_refusal(&mut reply, Some(raw)))
                            .then(|| reply.to_string()),
                            None => aelix_replies
                                .as_deref_mut()
                                .and_then(|replies| recover_undecodable_aelix_reply(raw, replies))
                                .or_else(|| recover_undecodable_model_refusal(raw)),
                        });
                    match rewritten {
                        Some(entry) => {
                            changed = true;
                            Cow::Owned(entry)
                        }
                        None => Cow::Borrowed(raw),
                    }
                })
                .collect();
        if changed {
            return format!("[{}]", entries.join(","));
        }
        return line;
    }
    if let Some(replies) = aelix_replies.as_deref_mut()
        && let Some(reply) = sanitize_aelix_reply(&line, normalized.as_ref(), replies)
    {
        return reply;
    }
    let Some(mut normalized) = normalized else {
        // A syntactically valid data object can also fail Value decoding.
        return aelix_replies
            .and_then(|replies| recover_undecodable_aelix_reply(&line, replies))
            .or_else(|| recover_undecodable_model_refusal(&line))
            .unwrap_or(line);
    };
    let changed = if let Some(entries) = normalized.as_array_mut() {
        // The normalized view can expose a batch synthesized from a raw
        // object. No entry has an original JSON object to validate against.
        let mut changed = false;
        for reply in entries {
            changed |= aelix_replies
                .as_deref_mut()
                .is_some_and(|replies| sanitize_normalized_aelix_reply(reply, None, replies))
                || sanitize_model_refusal(reply, None);
        }
        changed
    } else {
        aelix_replies.is_some_and(|replies| sanitize_normalized_aelix_reply(&mut normalized, Some(&line), replies))
            || sanitize_model_refusal(&mut normalized, Some(&line))
    };
    if changed { normalized.to_string() } else { line }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sanitize_public_errors(
        line: String,
        normalized: Option<Value>,
        pending: Option<&dyn Fn(&RequestId) -> bool>,
    ) -> (String, HashSet<RequestId>) {
        match pending {
            Some(pending) => super::sanitize_public_errors(
                line,
                normalized,
                Some(&|id| pending(id).then_some(StandardRequestKind::Other)),
            ),
            None => super::sanitize_public_errors(line, normalized, None),
        }
    }

    fn project_session_open_reply(line: String) -> String {
        let normalized = serde_json::from_str(&line).ok();
        super::sanitize_public_errors(line, normalized, Some(&|_| Some(StandardRequestKind::SessionOpen))).0
    }

    fn session_refusal_line(data: &str) -> String {
        format!(
            r#"{{"jsonrpc":"2.0","id":1,"error":{{"code":-32004,"message":"/private/peer-message","data":{data}}}}}"#
        )
    }

    #[test]
    fn profile_reselection_reasons_and_original_references_are_public() {
        let revision = format!("sha256:{}", "a".repeat(64));
        for reason in [
            "declined",
            "cancelled",
            "unanswered",
            "changed-again",
            "invalid-record",
            "guard-unavailable",
            "outcome-unknown",
        ] {
            let data = json!({"kind":"profile_reselection_required","reason":reason,
            "recovery":{"action":"restore-original-and-reopen","original":{
                "name":"quiet-review","scope":"project","revision":revision,
            }}});
            let line = session_refusal_line(&data.to_string());
            let output = project_aelix_reply(line.clone(), serde_json::from_str(&line).ok());
            let output: Value = serde_json::from_str(&output).unwrap();
            assert_eq!(
                output["error"],
                json!({"code":-32004,"message":ACP_REQUEST_FAILED,"data":data})
            );
        }
        let data = json!({"kind":"profile_reselection_required","reason":"invalid-record",
            "recovery":{"action":"restore-original-and-reopen","original":null}});
        let line = session_refusal_line(&data.to_string());
        let output = project_aelix_reply(line.clone(), serde_json::from_str(&line).ok());
        assert_eq!(serde_json::from_str::<Value>(&output).unwrap()["error"]["data"], data);
    }

    #[test]
    fn malformed_session_refusal_data_is_removed_before_sdk_dispatch() {
        let revision = format!(r#""sha256:{}""#, "a".repeat(64));
        let valid_ref = format!(r#"{{"name":"quiet","scope":"user","revision":{revision}}}"#);
        let profile_recovery = |reason: &str, recovery: &str| {
            format!(r#"{{"kind":"profile_reselection_required","reason":{reason},"recovery":{recovery}}}"#)
        };
        let recovery = |original: &str| format!(r#"{{"action":"restore-original-and-reopen","original":{original}}}"#);
        let invalid = [
            r#"{"kind":"profile_unavailable","profile":"/private/quiet"}"#.into(),
            r#"{"kind":"profile_unavailable","profile":"C:quiet"}"#.into(),
            r#"{"kind":"profile_unavailable","profile":"../quiet"}"#.into(),
            r#"{"kind":"profile_unavailable","profile":"sk-proj-abcdefgh"}"#.into(),
            r#"{"kind":"profile_unavailable","profile":false}"#.into(),
            r#"{"kind":"profile_unavailable","profile":"quiet","profile":"quiet"}"#.into(),
            format!(r#"{{"kind":"profile_unavailable","profile":"{}"}}"#, "a".repeat(257)),
            r#"{"kind":"restrictions_unenforceable","methods":["tools/set_active","tools/set_active"]}"#.into(),
            r#"{"kind":"restrictions_unenforceable","methods":["tools/set_active","/private/path"]}"#.into(),
            r#"{"kind":"restrictions_unenforceable","methods":"tools/set_active"}"#.into(),
            r#"{"kind":"runtime_control_required","required":1.0}"#.into(),
            r#"{"kind":"runtime_control_required","required":1e400}"#.into(),
            r#"{"kind":"runtime_control_required","required":true}"#.into(),
            r#"{"kind":"runtime_control_required","required":2}"#.into(),
            r#"{"kind":"managed_extension_conflict","private":"/private/path"}"#.into(),
            r#"{"kind":"managed_extension_not_applied","reason":"unexpectedly_loaded"}"#.into(),
            r#"{"kind":"managed_extension_not_applied","reason":"unexpectedly_loaded","extensionId":null}"#.into(),
            r#"{"kind":"managed_extension_not_applied","reason":"/private/path","extensionId":"some-extension"}"#
                .into(),
            profile_recovery(r#""invalid-record""#, r#"["restore-original-and-reopen",null]"#),
            profile_recovery(r#"{"invalid-record":null}"#, &recovery("null")),
            profile_recovery(r#""none""#, &recovery("null")),
            profile_recovery(r#""declined""#, &recovery("null")),
            profile_recovery(r#""invalid-record""#, r#"{"action":"restore-original-and-reopen"}"#),
            profile_recovery(
                r#""invalid-record""#,
                &recovery(&format!(r#"["quiet","user",{revision}]"#)),
            ),
            profile_recovery(
                r#""cancelled""#,
                &recovery(&valid_ref.replace(r#""user""#, r#""system""#)),
            ),
            profile_recovery(r#""cancelled""#, &recovery(&valid_ref.replace("sha256:", "sha512:"))),
            profile_recovery(
                r#""cancelled""#,
                &recovery(&valid_ref.replace("quiet", "/private/quiet.md")),
            ),
            profile_recovery(
                r#""cancelled""#,
                &recovery(&valid_ref.replace(r#""name":"quiet""#, r#""na\u006de":"first","name":"quiet""#)),
            ),
            profile_recovery(
                r#""cancelled""#,
                &recovery(&valid_ref).replace("restore-original-and-reopen", "reopen"),
            ),
        ];
        for data in invalid {
            let line = session_refusal_line(&data);
            let output = project_session_open_reply(line);
            let output: Value = serde_json::from_str(&output).unwrap();
            assert_eq!(
                output["error"],
                json!({"code":-32004,"message":ACP_REQUEST_FAILED}),
                "{data}"
            );
        }
    }

    #[test]
    fn profile_refusal_projection_requires_an_aelix_peer() {
        let line = session_refusal_line(r#"{"kind":"profile_unavailable","profile":"quiet"}"#);
        let (output, completed) = sanitize_public_errors(line.clone(), serde_json::from_str(&line).ok(), None);
        assert_eq!(output, line);
        assert!(completed.is_empty());
    }

    #[test]
    fn malformed_reply_version_redacts_and_completes_only_pending_aelix_session_opens() {
        for version in [
            r#""jsonrpc":2,"#,
            "",
            r#""jsonrpc":{},"#,
            r#""jsonrpc":2,"jsonrpc":"2.0","#,
        ] {
            let line = format!(
                r#"{{{version}"id":1,"error":{{"code":-32004,"message":"/private/message","data":{{"secret":1e400}}}}}}"#
            );
            let normalized = serde_json::from_str(&line).ok();
            let (rewritten, completed) = super::sanitize_public_errors(
                line.clone(),
                normalized.clone(),
                Some(&|id| (*id == RequestId::Number(1)).then_some(StandardRequestKind::SessionOpen)),
            );
            assert_eq!(completed, HashSet::from([RequestId::Number(1)]), "{version}");
            assert_eq!(
                serde_json::from_str::<Value>(&rewritten).unwrap(),
                json!({"jsonrpc":"2.0","id":1,"error":{"code":-32004,"message":ACP_REQUEST_FAILED}})
            );
            let (unrelated, completed) = sanitize_public_errors(line.clone(), normalized, Some(&|_| false));
            assert_eq!(unrelated, line);
            assert!(completed.is_empty());
        }
        let line = session_refusal_line(r#"{"kind":"profile_unavailable","profile":"quiet"}"#)
            .replace(r#""jsonrpc":"2.0""#, r#""jsonrpc":2"#);
        let rewritten = project_session_open_reply(line.clone());
        assert_eq!(
            serde_json::from_str::<Value>(&rewritten).unwrap()["error"],
            json!({"code":-32004,"message":ACP_REQUEST_FAILED})
        );
        let (legacy_other_peer, _) = sanitize_public_errors(line.clone(), serde_json::from_str(&line).ok(), None);
        assert_eq!(legacy_other_peer, line);
    }

    #[test]
    fn invalid_version_does_not_convert_other_errors_or_hybrids_to_refusals() {
        for (code, extra) in [
            (-32603, ""),
            (-33002, ""),
            (-32004, r#""method":"session/update","#),
            (-32004, r#""result":null,"#),
        ] {
            let line = format!(r#"{{"jsonrpc":2,"id":1,{extra}"error":{{"code":{code},"message":"peer text"}}}}"#);
            let normalized = serde_json::from_str(&line).ok();
            let (output, completed) = super::sanitize_public_errors(
                line.clone(),
                normalized,
                Some(&|_| Some(StandardRequestKind::SessionOpen)),
            );
            assert_eq!(output, line);
            assert!(completed.is_empty(), "{line}");
        }

        let line = r#"{"jsonrpc":2,"id":1,"error":{"code":-32004,"message":"peer text"}}"#.to_owned();
        let normalized = serde_json::from_str(&line).ok();
        let (output, completed) = sanitize_public_errors(line.clone(), normalized, Some(&|_| true));
        assert_eq!(output, line);
        assert!(completed.is_empty());
    }

    #[test]
    fn session_open_redacts_unknown_and_untagged_refusal_data() {
        for data in [
            r#"{"kind":"unrecognized","private":"secret"}"#,
            r#"{"private":"secret"}"#,
            r#"["secret"]"#,
            r#""secret""#,
            "null",
        ] {
            let line = session_refusal_line(data);
            let output: Value = serde_json::from_str(&project_session_open_reply(line)).unwrap();
            assert_eq!(output["error"], json!({"code":-32004,"message":ACP_REQUEST_FAILED}));
        }
        let line = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32004,"message":"peer text"}}"#.to_owned();
        let output: Value = serde_json::from_str(&project_session_open_reply(line)).unwrap();
        assert_eq!(output["error"], json!({"code":-32004,"message":ACP_REQUEST_FAILED}));
    }

    #[test]
    fn legacy_managed_extension_change_failure_preserves_base_wire_reply() {
        let line = session_refusal_line(
            r#"{"kind":"managed_extension_change_failed","extensionId":"example:tool","reason":"load_failed","recovered":true}"#,
        );
        let (output, completed) =
            sanitize_public_errors(line.clone(), serde_json::from_str(&line).ok(), Some(&|_| true));
        assert_eq!(output, line);
        assert_eq!(completed, HashSet::from([RequestId::Number(1)]));
    }

    fn project_aelix_reply(line: String, normalized: Option<Value>) -> String {
        sanitize_public_errors(line, normalized, Some(&|_| true)).0
    }

    #[test]
    fn malformed_turn_failure_data_keeps_the_correlated_error_without_peer_text() {
        let cases = [
            r#"{"kind":false,"detail":"private peer data"}"#,
            r#"{"kind":"turn_failed_after_dispatch","kind":"unrelated","retryable":false,"cause":{"kind":"provider_auth","retryable":1e400}}"#,
            r#"{"kind":"unrelated","kind":"turn_failed_after_dispatch","cause":{"kind":"provider_auth","retryable":1e400}}"#,
            r#"{"kind":"unrelated"},"data":{"kind":"unrelated","number":1e400}"#,
            r#"["unrelated"]"#,
            "null",
        ];
        let errors: Vec<_> = cases
            .iter()
            .map(|data| {
                let line = format!(
                    r#"{{"jsonrpc":"2.0","id":1,"error":{{"code":-33002,"message":"private peer text","data":{data}}}}}"#
                );
                let normalized = serde_json::from_str(&line).ok();
                serde_json::from_str::<Value>(&project_aelix_reply(line, normalized)).ok()
            })
            .collect();
        let expected = json!({"jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":ACP_REQUEST_FAILED,
            "data":{"kind":"turn_failed_after_dispatch","retryable":false}}});
        assert_eq!(errors, vec![Some(expected); cases.len()]);
    }

    #[test]
    fn provider_rewrite_uses_pending_ids_and_preserves_other_tagged_errors() {
        let other = r#"{"jsonrpc":"2.0", "id":1, "error":{"code":-33002,"message":"other failure","data":{"kind":"other_failure"}}}"#;
        let success = r#"{"jsonrpc":"2.0", "id":2, "result":null}"#;
        let reply = |id| {
            format!(
                r#"{{"jsonrpc":"2.0", "id":{id}, "error":{{"code":-33002,"message":"peer text","data":{{"kind":false}}}}}}"#
            )
        };
        let late = reply(2);
        let correlated = reply(3);
        let line = format!("[{other},{success},{late},{correlated}]");
        let normalized = serde_json::from_str(&line).ok();
        let pending = HashSet::from([RequestId::Number(1), RequestId::Number(2), RequestId::Number(3)]);
        let (output, completed) = sanitize_public_errors(line, normalized, Some(&|id| pending.contains(id)));
        assert_eq!(completed, pending);
        assert!(output.contains(other) && output.contains(success) && output.contains(&late));
        let rewritten: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(rewritten[3]["id"], 3);
        assert_eq!(
            rewritten[3]["error"],
            json!({"code":-33002,"message":ACP_REQUEST_FAILED,
            "data":{"kind":"turn_failed_after_dispatch","retryable":false}})
        );
    }

    #[test]
    fn provider_rewrite_does_not_claim_invalid_reply_headers() {
        for reply in [
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-33002,"data":{"kind":false}}}"#,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":null,"data":{"kind":false}}}"#,
        ] {
            let (rewritten, completed) = sanitize_public_errors(
                reply.into(),
                serde_json::from_str(reply).ok(),
                Some(&|_| panic!("invalid or ambiguous reply header consumed a request")),
            );
            assert_eq!(rewritten, reply);
            assert!(completed.is_empty());
        }
    }

    fn assert_generic_provider_reply(line: &str) {
        let pending = |id: &RequestId| id == &RequestId::Number(1);
        let (rewritten, completed) =
            sanitize_public_errors(line.into(), serde_json::from_str(line).ok(), Some(&pending));
        assert_eq!(completed, HashSet::from([RequestId::Number(1)]), "{line}");
        assert_eq!(
            serde_json::from_str::<Value>(&rewritten).unwrap(),
            json!({"jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":ACP_REQUEST_FAILED,
                "data":{"kind":"turn_failed_after_dispatch","retryable":false}}}),
            "{line}"
        );
    }

    #[test]
    fn provider_rewrite_redacts_sdk_accepted_duplicate_headers_with_malformed_tags() {
        for line in [
            r#"{"jsonrpc":"2.0","id":2,"id":1,"error":{"code":-33002,"message":"peer text","data":{"kind":false}}}"#,
            r#"{"jsonrpc":"1.0","jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":"peer text","data":{}}}"#,
            r#"{"jsonrpc":"2.0","id":1,"error":null,"error":{"code":-33002,"message":"peer text","data":{"kind":17}}}"#,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-1,"code":-33002,"message":"peer text"}}"#,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":"first","message":"peer text","data":{"kind":""}}}"#,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":"first","message":"peer text","data":{"kind":"turn_failed_after_dispatch","kind":"other_failure"}}}"#,
        ] {
            assert_generic_provider_reply(line);
        }
        let wrapped = json!({"$serde_json::private::RawValue":
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":"peer text","data":{"kind":false}}}"#
        });
        assert_generic_provider_reply(&wrapped.to_string());
    }

    #[test]
    fn provider_rewrite_recovers_duplicate_headers_when_data_cannot_normalize() {
        for line in [
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":"first","message":"peer text","data":{"kind":false,"private":1e400}}}"#,
            r#"{"jsonrpc":"2.0","id":2,"id":1,"error":{"code":-33002,"message":"peer text","data":{"private":1e400}}}"#,
            r#"{"jsonrpc":"2.0","id":2,"id":1,"error":{"code":-33002,"message":"peer text","data":{"private":1e400},"data":{"kind":"other_failure"}}}"#,
        ] {
            assert!(serde_json::from_str::<Value>(line).is_err());
            assert_generic_provider_reply(line);
        }
    }

    #[test]
    fn provider_rewrite_preserves_explicit_unrelated_kinds_and_uncorrelated_replies() {
        let pending = |id: &RequestId| id == &RequestId::Number(1);
        for line in [
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":"first","message":"other failure","data":{"kind":"other_failure"}}}"#,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":"first","message":"other failure","data":{"kind":"other_failure","number":1e400}}}"#,
            r#"{"jsonrpc":"2.0","id":1,"id":2,"error":{"code":-33002,"message":"peer text","data":{"kind":false}}}"#,
            r#"{"jsonrpc":"2.0","id":1,"id":null,"error":{"code":-33002,"message":"peer text","data":{"kind":false}}}"#,
        ] {
            let (rewritten, _) = sanitize_public_errors(line.into(), serde_json::from_str(line).ok(), Some(&pending));
            assert_eq!(rewritten, line);
        }
    }

    #[test]
    fn undecodable_legacy_batch_does_not_complete_requests() {
        let line = r#"[{"jsonrpc":"2.0","id":1,"result":null},{"private":1e400}]"#;
        let pending = |id: &RequestId| id == &RequestId::Number(1);
        let (rewritten, completed) = sanitize_public_errors(line.into(), None, Some(&pending));
        assert_eq!(rewritten, line);
        assert!(completed.is_empty());

        let reply = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":"peer text","data":{"kind":false}}}"#;
        let (rewritten, completed) =
            sanitize_public_errors(reply.into(), serde_json::from_str(reply).ok(), Some(&pending));
        assert_eq!(completed, HashSet::from([RequestId::Number(1)]));
        assert!(!rewritten.contains("peer text"));
    }

    #[test]
    fn provider_replies_known_only_after_normalization_lose_the_cause() {
        let reply = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-33002,"message":"peer text","data":{"kind":"turn_failed_after_dispatch","retryable":false,"cause":{"kind":"provider_auth","retryable":false}}}}"#;
        let duplicate_code = reply.replace("\"code\":-33002", "\"code\":-1,\"code\":-33002");
        let wrapped = json!({"$serde_json::private::RawValue": reply}).to_string();
        let wrapped_batch = json!({"$serde_json::private::RawValue": format!("[{reply}]")}).to_string();
        let pending = |id: &RequestId| id == &RequestId::Number(1);
        for line in [duplicate_code, wrapped, wrapped_batch] {
            let normalized = serde_json::from_str(&line).unwrap();
            let (rewritten, completed) = sanitize_public_errors(line, Some(normalized), Some(&pending));
            assert_eq!(completed, HashSet::from([RequestId::Number(1)]));
            assert!(!rewritten.contains("peer text"));
            let value: Value = serde_json::from_str(&rewritten).unwrap();
            let error = if value.is_array() {
                &value[0]["error"]
            } else {
                &value["error"]
            };
            assert_eq!(
                error,
                &json!({"code":-33002,"message":ACP_REQUEST_FAILED,
                "data":{"kind":"turn_failed_after_dispatch","retryable":false}})
            );
        }
    }

    #[test]
    fn provider_cause_requires_a_strict_raw_object() {
        for cause in [
            r#"{"kind":"provider_auth","retryable":true}"#,
            r#"{"kind":"provider_auth","retryable":"false"}"#,
            r#"{"kind":"provider_auth","retryable":null}"#,
            r#"{"kind":"provider_auth","retryable":0}"#,
            r#"{"kind":"provider_auth","retryable":false,"detail":"private peer data"}"#,
            r#"{"kind":"provider_auth","kind":"unknown","retryable":false}"#,
            r#"{"kind":"provider_auth","retryable":true,"retryable":false}"#,
            r#"{"kind":"provider_auth","retryable":{"$serde_json::private::RawValue":"false"}}"#,
            r#"{"kind":"provider_auth","retryable":{"$serde_json::private::RawValue":"private peer data"}}"#,
            r#"{"kind":"provider_auth","retryable":1e400}"#,
            r#"{"kind":"private peer data","retryable":false}"#,
            r#"{"kind":false,"retryable":false}"#,
            r#"{"kind":"provider_auth"}"#,
            r#"{"retryable":false}"#,
            r#"["provider_auth",false]"#,
            "null",
        ] {
            let line = format!(
                r#"{{"jsonrpc":"2.0","id":1,"error":{{"code":-33002,"message":"private peer text","data":{{"kind":"turn_failed_after_dispatch","retryable":false,"cause":{cause}}}}}}}"#
            );
            let normalized = serde_json::from_str(&line).ok();
            let output = project_aelix_reply(line, normalized);
            let actual: Value = serde_json::from_str(&output).unwrap();
            assert_eq!(
                actual["error"],
                serde_json::json!({"code":-33002,"message":"ACP request failed",
                    "data":{"kind":"turn_failed_after_dispatch","retryable":false}}),
                "{cause}",
            );
        }
    }

    #[test]
    fn legacy_batch_preserves_a_valid_provider_cause_and_drops_duplicates() {
        let base = r#""kind":"turn_failed_after_dispatch","retryable":false"#;
        let cause = r#""cause":{"kind":"provider_network","retryable":false}"#;
        let reply = |id, data| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-33002,"message":"private peer text","data":{{{data}}}}}}}"#
            )
        };
        let sibling = r#"{"jsonrpc":"2.0", "id":4, "result":null}"#;
        let line = format!(
            "[{},{},{},{sibling}]",
            reply(1, format!("{base},{cause}")),
            reply(2, format!("{base},{cause},{cause}")),
            reply(3, format!("{base},\"retryable\":false,{cause}")),
        );
        let normalized = serde_json::from_str(&line).unwrap();
        let output = project_aelix_reply(line, Some(normalized));
        let actual: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(
            actual[0]["error"]["data"]["cause"],
            serde_json::json!({"kind":"provider_network","retryable":false})
        );
        for entry in &actual.as_array().unwrap()[1..3] {
            assert_eq!(
                entry["error"]["data"],
                serde_json::json!({"kind":"turn_failed_after_dispatch","retryable":false})
            );
        }
        assert!(!output.contains("private peer text"));
        assert!(output.contains(sibling));
    }

    #[test]
    fn provider_failure_drops_extra_envelope_fields_without_accepting_hybrids() {
        let data = r#"{"kind":"turn_failed_after_dispatch","retryable":false,"cause":{"kind":"provider_auth","retryable":false}}"#;
        for hybrid in ["", r#", "method": "private method""#, r#", "result": "private result""#] {
            let line = format!(
                r#"{{"jsonrpc":"2.0","id":1,"error":{{"code":-33002,"message":"private peer text","data":{data}}},"detail":"private envelope"{hybrid}}}"#
            );
            let normalized = serde_json::from_str(&line).unwrap();
            let output = project_aelix_reply(line, Some(normalized));
            let actual: Value = serde_json::from_str(&output).unwrap();
            assert!(!output.contains("private"));
            assert_eq!(actual["error"]["data"], serde_json::from_str::<Value>(data).unwrap());
            if !hybrid.is_empty() {
                assert!(matches!(
                    agent_client_protocol::TransportFrame::parse_json(&output),
                    agent_client_protocol::TransportFrame::Malformed { .. }
                ));
            }
        }
    }

    #[test]
    fn model_refusal_drops_extra_error_members_before_sdk_trace() {
        let line = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32004,"message":"peer refusal","detail":"SECRET2",
            "data":{"kind":"model_selection_required","configId":"model","availableModels":2,"retryable":false}}}"#;
        let original: Value = serde_json::from_str(line).unwrap();
        let output = project_aelix_reply(line.into(), Some(original.clone()));
        let actual: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(
            actual["error"],
            serde_json::json!({"code":-32004,"message":ACP_REQUEST_FAILED,"data":original["error"]["data"]})
        );
        assert!(!output.contains("SECRET2"));
    }

    #[test]
    fn legacy_batch_preserves_valid_data_and_strips_only_invalid_refusal_data() {
        let line = r#"[
            {"jsonrpc":"2.0","id":1,"error":{"code":-32004,"message":"refusal",
                "data":{"kind":"model_selection_required","configId":"model","availableModels":0,"retryable":false}}},
            {"jsonrpc":"2.0","id":2,"error":{"code":-32004,"message":"refusal",
                "data":{"kind":"model_selection_required","configId":"model","availableModels":0,"availableModels":2,"retryable":false}}},
            {"jsonrpc":"2.0","id":3,"error":{"code":-32004,"message":"other refusal",
                "data":{"kind":"profile_unavailable","profile":"sample"}}},
            {"jsonrpc":"2.0","id":4,"result":null}
        ]"#;
        let original: Value = serde_json::from_str(line).unwrap();
        let output = project_aelix_reply(line.into(), Some(original.clone()));
        let actual: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(actual[0]["id"], 1);
        assert_eq!(actual[0]["error"]["code"], -32004);
        assert_eq!(actual[0]["error"]["message"], ACP_REQUEST_FAILED);
        assert_eq!(actual[0]["error"]["data"], original[0]["error"]["data"]);
        assert_eq!(actual[1]["id"], 2);
        assert_eq!(actual[1]["error"]["code"], -32004);
        assert_eq!(actual[1]["error"]["message"], ACP_REQUEST_FAILED);
        assert!(actual[1]["error"].get("data").is_none());
        assert_eq!(
            actual[2]["error"],
            json!({"code":-32004,"message":ACP_REQUEST_FAILED,
            "data": original[2]["error"]["data"]})
        );
        assert_eq!(actual[3], original[3]);
    }

    #[test]
    fn refusal_survives_a_data_value_that_the_sdk_cannot_normalize() {
        let line = r#"{"jsonrpc":"2.0","id":"prompt","error":{"code":-32004,"message":"refusal",
            "data":{"kind":"model_selection_required","configId":"model",
                "availableModels":{"$serde_json::private::RawValue":"invalid numeric content"},"retryable":false}}}"#;
        assert!(serde_json::from_str::<Value>(line).is_err());
        let output = project_aelix_reply(line.into(), None);
        let actual: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(actual["id"], "prompt");
        assert_eq!(actual["error"]["code"], -32004);
        assert_eq!(actual["error"]["message"], ACP_REQUEST_FAILED);
        assert!(actual["error"].get("data").is_none());

        let sibling = r#"{"jsonrpc":"2.0", "id":2, "result":null}"#;
        let batch = format!("[{line},{sibling}]");
        let output = project_aelix_reply(batch, None);
        let actual: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(actual[0]["error"]["code"], -32004);
        assert!(actual[0]["error"].get("data").is_none());
        assert_eq!(actual[1]["id"], 2);
        assert!(output.contains(sibling));
    }

    #[test]
    fn recovery_does_not_make_malformed_envelopes_into_error_responses() {
        let data =
            r#"{"kind":"model_selection_required","availableModels":{"$serde_json::private::RawValue":"invalid"}}"#;
        for hybrid in ["method", "result"] {
            let frame = format!(
                r#"{{"jsonrpc":"2.0","id":1,"{hybrid}":null,"error":{{"code":-32004,"message":"raw","data":{data}}}}}"#
            );
            assert!(serde_json::from_str::<Value>(&frame).is_err());
            let output: Value = serde_json::from_str(&project_aelix_reply(frame, None)).unwrap();
            assert_eq!(output.get(hybrid), Some(&Value::Null), "must remain a hybrid");
            assert_eq!(output["error"], json!({"code":-32004,"message":ACP_REQUEST_FAILED}));
        }
        let frame = format!(r#"{{"jsonrpc":"2.0","id":1,"error":[-32004,"raw",{data}]}}"#);
        assert!(serde_json::from_str::<Value>(&frame).is_err());
        let output: Value = serde_json::from_str(&project_aelix_reply(frame, None)).unwrap();
        assert_eq!(output["error"], json!({"code":-32004,"message":null}));
    }

    #[test]
    fn positional_aelix_refusal_is_redacted_without_admitting_it_as_an_error() {
        let line = r#"{"jsonrpc":"2.0","id":1,"error":[-32004,"/private/message",{"kind":"profile_unavailable","profile":"quiet"}]}"#;
        let normalized: Value = serde_json::from_str(line).unwrap();
        assert!(agent_client_protocol::Error::deserialize(&normalized["error"]).is_ok());
        let (output, completed) = sanitize_public_errors(line.into(), Some(normalized), Some(&|_| true));
        assert!(completed.is_empty());
        let output: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(output["error"], json!({"code":-32004,"message":null}));
        assert!(agent_client_protocol::Error::deserialize(&output["error"]).is_err());
    }

    #[test]
    fn aelix_refusal_with_invalid_message_is_redacted_and_still_invalid() {
        let data = r#"{"kind":"model_selection_required","configId":"model","availableModels":2,"retryable":false}"#;
        for message in ["", r#""message":{"private":"peer-text"},"#, r#""message":null,"#] {
            let frame = format!(r#"{{"jsonrpc":"2.0","id":1,"error":{{{message}"code":-32004,"data":{data}}}}}"#);
            let normalized: Value = serde_json::from_str(&frame).unwrap();
            let (output, completed) = sanitize_public_errors(frame, Some(normalized), Some(&|_| true));
            assert!(completed.is_empty());
            let output: Value = serde_json::from_str(&output).unwrap();
            assert_eq!(output["error"], json!({"code":-32004,"message":null}));
        }
    }
}
