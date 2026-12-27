//! The only admission path for Aelix stdout. A rejected member produces no
//! peer-derived SDK input and does not acknowledge, cancel, or remove a
//! pending request. A correlated reply with a valid envelope settles its
//! request once, with a Host parse error if its body cannot be typed. A
//! rejected peer request is answered by a Host stub.
mod codec;
pub(in crate::protocol) mod json;
mod rejection;

use super::{
    EXT_FRAME_LIMIT, IncomingFrame, RelayConnection, RelayError, STDIO_LINE_LIMIT, sdk_ack, valid_json_bounds,
};
use crate::protocol::{
    acp_error_wire,
    acp_transcript::{self, TranscriptCapture},
    byte_grants,
};
use agent_client_protocol::schema::v1::*;
pub(crate) use codec::PeerLines;
use rejection::Rejection;
pub(super) use rejection::Rejections;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const TRANSCRIPT_SETTLED: &str = "_aelix/transcript/settled";
/// A waiting notice, from an ACP whose binding has no relayed form for it. The
/// Host shows none.
const DIRECT_NOTICE: &str = "_aelix/notice";
/// Host-built stand-in for a peer request to a Host method whose params
/// failed admission. A Host SDK handler answers it with `-32602` and no data.
pub(crate) const INVALID_PARAMS_STUB: &str = "_aelix/session/invalid_params";
/// The SDK answers this unregistered stand-in with method-not-found.
const UNSUPPORTED_STUB: &str = "_aelix/session/unsupported";
const PEER_REQUESTS: [&str; 6] = [
    "session/request_permission",
    "terminal/create",
    "terminal/output",
    "terminal/kill",
    "terminal/release",
    "terminal/wait_for_exit",
];
const PEER_NOTIFICATIONS: [&str; 3] = ["session/update", "$/cancel_request", TRANSCRIPT_SETTLED];

/// A Host-known method name for diagnostics; anything else is "other".
fn known_method(method: Option<&str>) -> &'static str {
    PEER_REQUESTS
        .iter()
        .chain(&PEER_NOTIFICATIONS)
        .find(|known| Some(**known) == method)
        .copied()
        .unwrap_or("other")
}

/// Project a value through its schema type with the SDK's own decoding:
/// unknown members are dropped, integral numbers fill `f64` fields, and the
/// schema's `serde(other)`, `VecSkipError` and `DefaultOnError` readings
/// apply. Members of features this build compiles out are dropped. Only
/// modeled members cross.
fn typed<T: DeserializeOwned + Serialize>(value: Value) -> Option<Value> {
    if !value.is_object() {
        return None;
    }
    serde_json::to_value(T::deserialize(value).ok()?).ok()
}

fn success(method: &str, mut value: Value) -> Option<Value> {
    use crate::manager::acp::legacy_session_model::LegacySessionModelState;
    match method {
        "initialize" => typed::<InitializeResponse>(value),
        "session/new" | "session/load" => {
            // Undecodable legacy models are ignored, as the session flow
            // already does for its own reads.
            let models = value
                .as_object_mut()?
                .remove("models")
                .as_ref()
                .and_then(LegacySessionModelState::from_state_value)
                .and_then(|models| serde_json::to_value(models).ok());
            let mut result = if method == "session/new" {
                typed::<NewSessionResponse>(value)?
            } else {
                typed::<LoadSessionResponse>(value)?
            };
            if let Some(models) = models {
                result["models"] = models;
            }
            Some(result)
        }
        "session/fork" => typed::<ForkSessionResponse>(value),
        "session/resume" => typed::<ResumeSessionResponse>(value),
        "session/prompt" => typed::<PromptResponse>(value),
        "session/set_mode" => typed::<SetSessionModeResponse>(value),
        "session/set_config_option" => typed::<SetSessionConfigOptionResponse>(value),
        // No member of this unstable result is read.
        "session/set_model" if value.is_null() => Some(value),
        "session/set_model" if value.is_object() => Some(json!({})),
        "session/close" => typed::<CloseSessionResponse>(value),
        "session/list" => typed::<ListSessionsResponse>(value),
        "authenticate" => typed::<AuthenticateResponse>(value),
        acp_transcript::PAGE => typed::<acp_transcript::Page>(value),
        _ => None,
    }
}

fn call_params(method: &str, request: bool, value: Value) -> Option<Value> {
    match (method, request) {
        ("session/update", false) => {
            if !value["update"].is_object() {
                return None;
            }
            typed::<SessionNotification>(value)
        }
        ("$/cancel_request", false) => typed::<CancelRequestNotification>(value),
        ("session/request_permission", true) => typed::<RequestPermissionRequest>(value),
        ("terminal/create", true) => typed::<CreateTerminalRequest>(value),
        ("terminal/output", true) => typed::<TerminalOutputRequest>(value),
        ("terminal/kill", true) => typed::<KillTerminalRequest>(value),
        ("terminal/release", true) => typed::<ReleaseTerminalRequest>(value),
        ("terminal/wait_for_exit", true) => typed::<WaitForTerminalExitRequest>(value),
        _ => None,
    }
}

enum Handshake<'a> {
    /// A correlated initialize result; `true` for an aelix-acp claim and for
    /// a result that cannot be read, since it cannot name another agent.
    Identity(bool),
    /// A correlated initialize error. It names no peer, so its text is
    /// handled as an Aelix peer's would be.
    Error(&'a str),
}

/// Outcome of admitting one call-shaped member.
enum Call {
    Admitted(IncomingFrame),
    /// Validated input that intentionally does not reach the SDK.
    Consumed,
    /// Rejected input. `reply` is the ID of a call-shaped request that still
    /// needs one response from this client.
    Rejected {
        reply: Option<RequestId>,
    },
}

/// The SDK answers this Host-built request with invalid-params for a Host
/// method and method-not-found otherwise, so the peer's request settles
/// without any peer-provided method or params.
fn host_stub(id: RequestId, method: Option<&str>) -> Option<(IncomingFrame, i32)> {
    let (stub, code) = if method.is_some_and(|m| PEER_REQUESTS.contains(&m)) {
        (INVALID_PARAMS_STUB, -32602)
    } else {
        (UNSUPPORTED_STUB, -32601)
    };
    let frame = json!({"jsonrpc":"2.0","id":id,"method":stub,"params":{}});
    (frame["id"].to_string().len() <= byte_grants::MAX_ID_BYTES).then(|| (IncomingFrame::Sdk(frame.to_string()), code))
}

impl RelayConnection {
    /// Select compatibility only after a correlated initialize result. Until
    /// then the generic launcher has no identity: hold its unsolicited lines
    /// out of every consumer. An aelix-acp claim or an unreadable result
    /// discards them; a result for another agent replays them for the
    /// existing decoder.
    pub(in crate::protocol) fn admit_incoming(
        &self,
        line: String,
        transcript: &TranscriptCapture,
    ) -> Vec<IncomingFrame> {
        if !self.peer_identified() {
            match self.handshake(&line) {
                Some(Handshake::Identity(aelix)) => {
                    self.identify_peer(aelix);
                    let prelude = std::mem::take(&mut *self.bootstrap_prelude.lock().unwrap());
                    if !self.aelix_admission() {
                        return prelude
                            .into_iter()
                            .chain([line])
                            .filter_map(|l| self.other_peer_frame(l, transcript))
                            .collect();
                    }
                }
                Some(Handshake::Error(member)) => return self.admit_member(member, transcript).into_iter().collect(),
                None => {
                    let mut prelude = self.bootstrap_prelude.lock().unwrap();
                    if !self.candidate
                        && !line.is_empty()
                        && prelude.len() < 128
                        && prelude.iter().map(String::len).sum::<usize>() + line.len() <= STDIO_LINE_LIMIT
                    {
                        prelude.push(line);
                    } else {
                        self.rejections.note(Rejection::Unidentified, "line", "other", None);
                    }
                    return Vec::new();
                }
            }
        }
        if self.aelix_admission() {
            self.admit_aelix(&line, transcript)
        } else {
            self.other_peer_frame(line, transcript)
        }
        .into_iter()
        .collect()
    }

    fn other_peer_frame(&self, line: String, transcript: &TranscriptCapture) -> Option<IncomingFrame> {
        if transcript.observe(&line) {
            return None;
        }
        let normalized = serde_json::from_str(&line).ok();
        if let Some(kind) = normalized
            .as_ref()
            .and_then(crate::protocol::acp_dialect::absorbed_kind)
        {
            crate::protocol::acp::log_acp_dialect_absorbed(kind);
            return Some(IncomingFrame::Dialect(kind));
        }
        Some(IncomingFrame::Sdk(acp_error_wire::other_peer(line, normalized)))
    }

    fn handshake<'a>(&self, line: &'a str) -> Option<Handshake<'a>> {
        if line.len() > STDIO_LINE_LIMIT {
            return None;
        }
        if !self.candidate && line.trim_start().starts_with('[') {
            return json::batch(line)?
                .into_iter()
                .find_map(|member| self.handshake_member(member));
        }
        self.handshake_member(line)
    }

    fn handshake_member<'a>(&self, line: &'a str) -> Option<Handshake<'a>> {
        let fields = json::fields(line)?;
        if fields.contains_key("method")
            || fields.contains_key("params")
            || serde_json::from_str::<String>(fields.get("jsonrpc")?).ok()? != "2.0"
        {
            return None;
        }
        let id: RequestId = serde_json::from_str(fields.get("id")?).ok()?;
        if self.pending_method(&id).as_deref() != Some("initialize") {
            return None;
        }
        match (fields.get("result"), fields.get("error")) {
            // An error names no peer, so it keeps only its code. Startup
            // reports any connect failure as a failed handshake; the text only
            // ever reached diagnostics (manager/acp/agent.rs).
            (None, Some(_)) => Some(Handshake::Error(line)),
            // An aelix-acp claim, or a result that cannot be read, settles
            // under Aelix admission: typed, or a Host parse error. Any other
            // result is decoded by the SDK as before.
            (Some(result), None) => Some(Handshake::Identity(json::value(result).is_none_or(|result| {
                result.pointer("/agentInfo/name").and_then(Value::as_str) == Some("aelix-acp")
            }))),
            _ => None,
        }
    }

    /// Input that no consumer can read may have been part of a staged replay
    /// or of the notification sequence.
    fn unreadable(&self, transcript: &TranscriptCapture) {
        transcript.unreadable_input();
        self.notification_gap(None);
        self.rejections.note(Rejection::Unreadable, "line", "other", None);
    }

    pub(in crate::protocol) fn admit_aelix(&self, line: &str, transcript: &TranscriptCapture) -> Option<IncomingFrame> {
        if line.len() > STDIO_LINE_LIMIT {
            self.unreadable(transcript);
            return None;
        }
        if line.trim_start().starts_with('[') {
            if self.candidate {
                // ACP stdio carries one message per line. A batch could hide
                // replay frames, so a staged transcript cannot complete.
                transcript.unreadable_input();
                self.notification_gap(None);
                self.rejections.note(Rejection::Batch, "line", "other", None);
                return None;
            }
            let Some(entries) = json::batch(line) else {
                self.unreadable(transcript);
                return None;
            };
            let mut accepted = Vec::new();
            for entry in entries {
                if let Some(IncomingFrame::Sdk(safe)) = self.admit_member(entry, transcript) {
                    accepted.push(safe);
                }
            }
            return (!accepted.is_empty()).then(|| IncomingFrame::Sdk(format!("[{}]", accepted.join(","))));
        }
        self.admit_member(line, transcript)
    }

    fn admit_member(&self, raw: &str, transcript: &TranscriptCapture) -> Option<IncomingFrame> {
        let Some(fields) = json::fields(raw) else {
            self.unreadable(transcript);
            return None;
        };
        let version = fields
            .get("jsonrpc")
            .and_then(|v| serde_json::from_str::<String>(v).ok());
        // None: absent. Some(None): present but not a usable request ID.
        let id = fields.get("id").map(|raw| {
            serde_json::from_str::<RequestId>(raw)
                .ok()
                .filter(|id| *id != RequestId::Null)
        });

        if let Some(method) = fields.get("method") {
            let method = serde_json::from_str::<String>(method).ok();
            let frame = if matches!(id, Some(Some(_))) {
                "request"
            } else {
                "notification"
            };
            return match self.admit_call(raw, &fields, version.as_deref(), method.as_deref(), id, transcript) {
                Call::Admitted(frame) => Some(frame),
                Call::Consumed => None,
                Call::Rejected { reply } => {
                    // A rejected update or receipt may be part of a staged
                    // replay or hidden input, which therefore cannot complete.
                    if matches!(method.as_deref(), None | Some("session/update" | TRANSCRIPT_SETTLED)) {
                        transcript.unreadable_input();
                    }
                    let stub = reply.and_then(|id| host_stub(id, method.as_deref()));
                    let code = stub.as_ref().map(|(_, code)| *code);
                    self.rejections
                        .note(Rejection::Call, frame, known_method(method.as_deref()), code);
                    stub.map(|(stub, _)| stub)
                }
            };
        }
        match self.admit_reply(raw, &fields, version.as_deref(), id, transcript) {
            Ok(frame) => frame,
            Err(reason) => {
                self.rejections.note(reason, "response", "other", None);
                None
            }
        }
    }

    /// Settle a live request from a reply. The envelope, including the error
    /// object's code and message, is checked before any pending lookup, and
    /// a failed check leaves the request live. Unknown envelope members are
    /// dropped, as the SDK did. A correlated body that cannot be typed
    /// settles at once with a Host parse error rather than at its deadline.
    /// The reply to a protected idle Stop's cancel settles that Stop and
    /// reaches no consumer (`Ok(None)`).
    fn admit_reply(
        &self,
        raw: &str,
        fields: &BTreeMap<String, &str>,
        version: Option<&str>,
        id: Option<Option<RequestId>>,
        transcript: &TranscriptCapture,
    ) -> Result<Option<IncomingFrame>, Rejection> {
        let (false, Some(Some(id))) = (fields.contains_key("params"), id) else {
            return Err(Rejection::Envelope);
        };
        let version_ok = version == Some("2.0");
        let answered = fields.contains_key("error") != fields.contains_key("result");
        if version_ok && answered && !self.extension_pending(&id) && self.end_origin(&id) {
            // The HTTP request has timed out. The turn it started ends here.
            return Ok(None);
        }
        match (fields.get("error"), fields.get("result")) {
            (Some(error), None) => {
                let error = error
                    .trim_start()
                    .starts_with('{')
                    .then(|| json::fields(error))
                    .flatten()
                    .ok_or(Rejection::Envelope)?;
                let code: i32 = error
                    .get("code")
                    .and_then(|code| serde_json::from_str(code).ok())
                    .ok_or(Rejection::Envelope)?;
                let message: String = error
                    .get("message")
                    .and_then(|message| serde_json::from_str(message).ok())
                    .ok_or(Rejection::Envelope)?;
                let extension = self.extension_pending(&id);
                if !version_ok && (extension || self.is_idle_cancel(&id)) {
                    // The ID names a live Host request, so the reply failed
                    // its envelope check. The request stays live.
                    return Err(Rejection::Envelope);
                }
                let outcome = || {
                    Err(if raw.len() > EXT_FRAME_LIMIT || code == -33100 {
                        RelayError::TransportUnknown
                    } else {
                        RelayError::Agent(i64::from(code))
                    })
                };
                if extension {
                    return self
                        .finish_extension(&id, outcome())
                        .map(Some)
                        .ok_or(Rejection::Uncorrelated);
                }
                if let Some(counted) = self.idle_cancel_reply(&id, outcome) {
                    return counted.then_some(None).ok_or(Rejection::Uncorrelated);
                }
                let data = error.get("data").and_then(|v| json::value(v));
                self.standard_error(id, version_ok, code, &message, data.as_ref(), transcript)
                    .map(Some)
            }
            (None, Some(raw_result)) if version_ok => {
                if self.extension_pending(&id) {
                    // An unreadable or over-budget H1 result has an unknown
                    // public outcome.
                    let result = valid_json_bounds(raw.as_bytes())
                        .then(|| json::value(raw_result))
                        .flatten();
                    let readable = result.is_some();
                    let outcome = result
                        .filter(|_| raw.len() <= EXT_FRAME_LIMIT)
                        .ok_or(RelayError::TransportUnknown);
                    let frame = self.finish_extension(&id, outcome).ok_or(Rejection::Uncorrelated)?;
                    if !readable {
                        self.rejections
                            .note(Rejection::Untypeable, "response", "extension", None);
                    }
                    return Ok(Some(frame));
                }
                // Only an empty result confirms the cancel; any other,
                // unreadable or over-budget one leaves it unconfirmed.
                let cancel = || {
                    valid_json_bounds(raw.as_bytes())
                        .then(|| json::value(raw_result))
                        .flatten()
                        .filter(|_| raw.len() <= EXT_FRAME_LIMIT)
                        .ok_or(RelayError::TransportUnknown)
                };
                if let Some(counted) = self.idle_cancel_reply(&id, cancel) {
                    return counted.then_some(None).ok_or(Rejection::Uncorrelated);
                }
                let method = self.pending_method(&id).ok_or(Rejection::Uncorrelated)?;
                let result = json::value(raw_result).and_then(|result| success(&method, result));
                let typed = result.is_some();
                let reply = match result {
                    Some(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
                    None => {
                        let error =
                            acp_error_wire::public_error(-32700, "", None, false, self.negotiated_byte_source());
                        json!({"jsonrpc":"2.0","id":id,"error":error})
                    }
                };
                let frame = self
                    .publish_standard(&id, reply, transcript)
                    .ok_or(Rejection::Uncorrelated)?;
                if !typed {
                    self.rejections
                        .note(Rejection::Untypeable, "response", &method, Some(-32700));
                }
                Ok(Some(frame))
            }
            _ => Err(Rejection::Envelope),
        }
    }

    /// Rebuild a notification or peer request from its validated params.
    fn admit_call(
        &self,
        raw: &str,
        fields: &BTreeMap<String, &str>,
        version: Option<&str>,
        method: Option<&str>,
        id: Option<Option<RequestId>>,
        transcript: &TranscriptCapture,
    ) -> Call {
        if method == Some("session/request_permission")
            && let Some(call) = self.admit_manual_card(raw, fields, version, id.as_ref().and_then(Option::as_ref))
        {
            return call;
        }
        if self.candidate
            && let Some(method) = method.filter(|method| method.starts_with(super::METHOD_PREFIX))
        {
            if !matches!(id, Some(Some(_))) {
                return if self.relay_notification(raw, fields, version, method) {
                    Call::Consumed
                } else {
                    Call::Rejected { reply: None }
                };
            }
            // The relay carries no peer requests; the checks below refuse
            // this one. It still took the place of a notification.
            self.notification_gap(Some(method));
        }
        // Only an unambiguous request envelope can be answered. A hybrid or
        // wrong-version frame may share an ID with a pending Host request.
        let (Some(method), Some("2.0"), false, false) = (
            method,
            version,
            fields.contains_key("error"),
            fields.contains_key("result"),
        ) else {
            return Call::Rejected { reply: None };
        };
        let id = match id {
            None => None,
            Some(Some(id)) => Some(id),
            Some(None) => return Call::Rejected { reply: None },
        };
        let rejected = || Call::Rejected { reply: id.clone() };
        if fields.len() != 3 + usize::from(id.is_some()) {
            return rejected();
        }
        let Some(params) = fields.get("params") else {
            return rejected();
        };
        if self.candidate && method.starts_with("_aelix/host/") {
            return match id.and_then(|id| Self::reverse_request(raw, method, id)) {
                Some(request) => Call::Admitted(IncomingFrame::Reverse(request)),
                None => Call::Rejected { reply: None },
            };
        }
        if self.candidate && method.starts_with(super::METHOD_PREFIX) {
            return rejected();
        }
        let Some(params) = json::value(params) else {
            return rejected();
        };
        if method == TRANSCRIPT_SETTLED && id.is_none() {
            // TranscriptCapture validates receipt fields and binding; this
            // private notification has no SDK route.
            if params.is_object() && params["sessionId"].is_string() {
                transcript.observe(&json!({"jsonrpc":"2.0","method":method,"params":params}).to_string());
                return Call::Consumed;
            }
            return rejected();
        }
        if self.candidate && method == DIRECT_NOTICE && id.is_none() {
            return Call::Consumed;
        }
        let Some(params) = call_params(method, id.is_some(), params) else {
            return rejected();
        };
        if method == "$/cancel_request"
            && let Ok(request) = serde_json::from_value::<RequestId>(params["requestId"].clone())
        {
            // The peer withdrew its request; a manual card or a question of
            // the live binding goes too. The SDK never saw the latter.
            self.approvals.withdraw(&request);
            if self.withdraw_question(&request) {
                return Call::Consumed;
            }
        }
        if self.candidate
            && method == "session/request_permission"
            && id
                .as_ref()
                .is_some_and(|id| self.admit_question(id, &params, raw.len()))
        {
            return Call::Consumed;
        }
        let mut call = json!({"jsonrpc":"2.0", "method":method, "params":params});
        if let Some(id) = id {
            call["id"] = json!(id);
        }
        let line = call.to_string();
        if transcript.observe(&line) {
            return Call::Consumed;
        }
        if self.candidate && method == "session/update" {
            self.note_child_card(&call["params"]);
        }
        if self.candidate
            && method == "session/update"
            && let Some(delivered) = self.scoped_output(&call["params"])
        {
            return if delivered {
                Call::Consumed
            } else {
                Call::Rejected { reply: None }
            };
        }
        if self.candidate
            && call.pointer("/params/update/sessionUpdate").and_then(Value::as_str) == Some("user_message_chunk")
            && !self
                .session
                .lock()
                .unwrap()
                .prompt
                .as_ref()
                .is_some_and(|p| p.receiving_on_wire)
        {
            return Call::Consumed;
        }
        Call::Admitted(IncomingFrame::Sdk(line))
    }

    /// A manual-approval card never reaches the SDK or the transcript. A
    /// malformed request still withdraws the card it replaces, and only a
    /// request with a valid envelope and typed params can publish one.
    /// `None` when the params carry no manual-approval marker.
    fn admit_manual_card(
        &self,
        raw: &str,
        fields: &BTreeMap<String, &str>,
        version: Option<&str>,
        rpc_id: Option<&RequestId>,
    ) -> Option<Call> {
        let params: &serde_json::value::RawValue = serde_json::from_str(fields.get("params")?).ok()?;
        let admitted = (version == Some("2.0") && rpc_id.is_some() && fields.len() == 4 && raw.len() <= 64 * 1024)
            .then(|| json::value(params.get()))
            .flatten()
            .and_then(|params| call_params("session/request_permission", true, params))
            .and_then(|params| serde_json::from_value::<RequestPermissionRequest>(params).ok());
        let valid = admitted.is_some();
        if !self.approvals.receive(rpc_id, params, admitted) {
            return None;
        }
        Some(if valid {
            Call::Consumed
        } else {
            Call::Rejected { reply: None }
        })
    }

    fn standard_error(
        &self,
        id: RequestId,
        version_ok: bool,
        code: i32,
        message: &str,
        data: Option<&Value>,
        transcript: &TranscriptCapture,
    ) -> Result<IncomingFrame, Rejection> {
        let method = self.pending_method(&id).ok_or(Rejection::Uncorrelated)?;
        let opening = matches!(method.as_str(), "session/load" | "session/new" | "session/fork");
        if !(version_ok || opening && code == -32004) {
            return Err(Rejection::Envelope);
        }
        let data = if version_ok { data } else { None };
        let error = acp_error_wire::public_error(code, message, data, opening, self.negotiated_byte_source());
        self.publish_standard(&id, json!({"jsonrpc":"2.0","id":id,"error":error}), transcript)
            .ok_or(Rejection::Uncorrelated)
    }

    fn publish_standard(&self, id: &RequestId, value: Value, transcript: &TranscriptCapture) -> Option<IncomingFrame> {
        let request = self.retire_standard_if(id, |request| {
            request.written && request.deadline > tokio::time::Instant::now()
        })?;
        if let (Some(generation), Some(result)) = (request.open, value.get("result")) {
            self.open_reply(generation, result);
        }
        let line = value.to_string();
        transcript.observe(&line);
        Some(IncomingFrame::Sdk(line))
    }

    fn extension_pending(&self, id: &RequestId) -> bool {
        self.wire.lock().unwrap().get(id).is_some_and(|r| {
            r.started.load(std::sync::atomic::Ordering::Acquire) && r.deadline > tokio::time::Instant::now()
        })
    }

    fn finish_extension(&self, id: &RequestId, result: Result<Value, RelayError>) -> Option<IncomingFrame> {
        let request = {
            let mut wire = self.wire.lock().unwrap();
            let request = wire.get(id)?;
            if !request.started.load(std::sync::atomic::Ordering::Acquire)
                || request.deadline <= tokio::time::Instant::now()
            {
                return None;
            }
            wire.remove(id)?
        };
        self.extension_retired(id, &result);
        // The turn ends before its caller learns the result.
        self.end_origin(id);
        let _ = request.reply.send(result);
        Some(IncomingFrame::Sdk(sdk_ack(id)))
    }
}

#[cfg(test)]
mod tests;
