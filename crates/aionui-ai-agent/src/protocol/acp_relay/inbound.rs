//! The only admission path for Aelix stdout. A rejected member produces no
//! SDK input and does not acknowledge, cancel, or remove a pending request.
mod codec;
mod json;

use super::{
    EXT_FRAME_LIMIT, IncomingFrame, RelayConnection, RelayError, STDIO_LINE_LIMIT, sdk_ack, valid_json_bounds,
};
use crate::protocol::{acp_error_wire, acp_transcript::TranscriptCapture};
use agent_client_protocol::schema::v1::*;
pub(crate) use codec::PeerLines;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

fn typed<T: DeserializeOwned + Serialize>(value: Value) -> Option<Value> {
    if !value.is_object() {
        return None;
    }
    let projected = serde_json::to_value(T::deserialize(&value).ok()?).ok()?;
    supplied_fields_valid(&value, &projected).then_some(projected)
}

// Some SDK optional fields default on decoding errors. Such a default must
// not turn an invalid result into an acknowledgement of a pending request.
fn supplied_fields_valid(input: &Value, projected: &Value) -> bool {
    match (input, projected) {
        (Value::Object(given), Value::Object(typed)) => given.iter().all(|(key, value)| {
            typed.get(key).map_or_else(
                || {
                    // Explicit defaults omitted by agent-client-protocol-schema
                    // 1.5.0 (v1/tool_call.rs and v1/agent.rs).
                    value.is_null()
                        || value.as_array().is_some_and(Vec::is_empty)
                        || (matches!(key.as_str(), "env" | "headers")
                            && value.as_object().is_some_and(|m| m.is_empty()))
                        || (key == "optional" && value == false)
                        || (key == "secret" && value == true)
                        || (given.get("sessionUpdate").is_some_and(|v| v == "tool_call")
                            && ((key == "kind" && value == "other") || (key == "status" && value == "pending")))
                },
                |out| supplied_fields_valid(value, out),
            )
        }),
        (Value::Array(given), Value::Array(typed)) => {
            given.len() == typed.len() && given.iter().zip(typed).all(|(a, b)| supplied_fields_valid(a, b))
        }
        _ => input == projected,
    }
}

fn success(method: &str, mut value: Value) -> Option<Value> {
    use crate::manager::acp::legacy_session_model::LegacySessionModelState;
    match method {
        "initialize" => typed::<InitializeResponse>(value),
        "session/new" | "session/load" => {
            let models = match value.as_object_mut()?.remove("models") {
                None | Some(Value::Null) => None,
                Some(models) => Some(serde_json::to_value(LegacySessionModelState::from_state_value(&models)?).ok()?),
            };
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
        "session/set_model" if value.is_null() || value.as_object().is_some_and(|o| o.is_empty()) => Some(value),
        "session/close" => typed::<CloseSessionResponse>(value),
        "session/list" => typed::<ListSessionsResponse>(value),
        "authenticate" => typed::<AuthenticateResponse>(value),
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
    Identity(bool),
    Error(&'a str),
}

impl RelayConnection {
    /// Select compatibility only after an accepted initialize result. Until
    /// then the generic launcher has no identity: hold its unsolicited lines
    /// out of every consumer. Replay them for other peers after identification.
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
                    if !self.candidate && !line.is_empty() {
                        let mut prelude = self.bootstrap_prelude.lock().unwrap();
                        if prelude.len() < 128
                            && prelude.iter().map(String::len).sum::<usize>() + line.len() <= STDIO_LINE_LIMIT
                        {
                            prelude.push(line);
                        }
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
            crate::protocol::acp::log_acp_dialect_absorbed(kind, &line);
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
            (None, Some(_)) => Some(Handshake::Error(line)),
            (Some(result), None) => {
                let result = json::value(result)?;
                if !result.is_object() {
                    return None;
                }
                let init = InitializeResponse::deserialize(&result).ok()?;
                if result.get("agentInfo").is_some_and(|info| !info.is_null()) && init.agent_info.is_none() {
                    return None;
                }
                let aelix = init.agent_info.is_some_and(|info| info.name == "aelix-acp");
                if (aelix || self.candidate) && (fields.len() != 3 || success("initialize", result).is_none()) {
                    return None;
                }
                Some(Handshake::Identity(aelix))
            }
            _ => None,
        }
    }

    pub(in crate::protocol) fn admit_aelix(&self, line: &str, transcript: &TranscriptCapture) -> Option<IncomingFrame> {
        if line.len() > STDIO_LINE_LIMIT {
            transcript.unreadable_input();
            return None;
        }
        if line.trim_start().starts_with('[') {
            if self.candidate {
                return None;
            }
            let Some(entries) = json::batch(line) else {
                transcript.unreadable_input();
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
            transcript.unreadable_input();
            return None;
        };
        let version = fields
            .get("jsonrpc")
            .and_then(|v| serde_json::from_str::<String>(v).ok());
        let id = match fields.get("id") {
            Some(raw) => Some(
                serde_json::from_str::<RequestId>(raw)
                    .ok()
                    .filter(|id| *id != RequestId::Null)?,
            ),
            None => None,
        };

        if let Some(method) = fields.get("method") {
            if version.as_deref() != Some("2.0") || fields.contains_key("error") || fields.contains_key("result") {
                return None;
            }
            if fields.len() != 3 + usize::from(id.is_some()) {
                return None;
            }
            let method: String = serde_json::from_str(method).ok()?;
            let params = fields.get("params")?;
            if self.candidate && method.starts_with("_aelix/host/") {
                return Self::reverse_request(raw, &method, id?).map(IncomingFrame::Reverse);
            }
            if self.candidate && method.starts_with(super::METHOD_PREFIX) {
                return Some(IncomingFrame::Sdk(
                    json!({"jsonrpc":"2.0","id":id?,
                    "method":"_aelix/session/unsupported","params":{}})
                    .to_string(),
                ));
            }
            let params = json::value(params)?;
            if method == "_aelix/transcript/settled" && id.is_none() {
                // TranscriptCapture validates receipt fields and binding; this
                // private notification has no SDK route.
                if params.is_object() && params["sessionId"].is_string() {
                    transcript.observe(&json!({"jsonrpc":"2.0","method":method,"params":params}).to_string());
                }
                return None;
            }
            let Some(params) = call_params(&method, id.is_some(), params) else {
                if method == "session/update" {
                    transcript.unreadable_input();
                }
                return None;
            };
            let mut call = json!({"jsonrpc":"2.0", "method":method, "params":params});
            if let Some(id) = id {
                call["id"] = json!(id);
            }
            let line = call.to_string();
            if transcript.observe(&line) {
                return None;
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
                return None;
            }
            return Some(IncomingFrame::Sdk(line));
        }

        if fields.contains_key("params") {
            return None;
        }
        let id = id?;
        match (fields.get("error"), fields.get("result")) {
            (Some(error), None) => {
                if !error.trim_start().starts_with('{') {
                    return None;
                }
                let error = json::fields(error)?;
                let code: i32 = serde_json::from_str(error.get("code")?).ok()?;
                let message: String = serde_json::from_str(error.get("message")?).ok()?;
                let version_ok = version.as_deref() == Some("2.0");
                if version_ok && self.extension_pending(&id) {
                    let outcome = if raw.len() > EXT_FRAME_LIMIT || code == -33100 {
                        RelayError::TransportUnknown
                    } else {
                        RelayError::Agent(i64::from(code))
                    };
                    return self.finish_extension(&id, Err(outcome));
                }
                let data = error.get("data").and_then(|v| json::value(v));
                self.standard_error(id, version_ok, code, &message, data.as_ref(), transcript)
            }
            (None, Some(raw_result)) if version.as_deref() == Some("2.0") && fields.len() == 3 => {
                if self.extension_pending(&id) {
                    if !valid_json_bounds(raw.as_bytes()) {
                        return None;
                    }
                    let result = json::value(raw_result)?;
                    // A valid but over-budget H1 result has an unknown public
                    // outcome. Malformed replies above leave the request live.
                    return self.finish_extension(
                        &id,
                        if raw.len() <= EXT_FRAME_LIMIT {
                            Ok(result)
                        } else {
                            Err(RelayError::TransportUnknown)
                        },
                    );
                }
                let method = self.pending_method(&id)?;
                let result = success(&method, json::value(raw_result)?)?;
                self.publish_standard(&id, json!({"jsonrpc":"2.0","id":id,"result":result}), transcript)
            }
            _ => None,
        }
    }

    fn standard_error(
        &self,
        id: RequestId,
        version_ok: bool,
        code: i32,
        message: &str,
        data: Option<&Value>,
        transcript: &TranscriptCapture,
    ) -> Option<IncomingFrame> {
        let method = self.pending_method(&id)?;
        let opening = matches!(method.as_str(), "session/load" | "session/new" | "session/fork");
        if !(version_ok || opening && code == -32004) {
            return None;
        }
        let data = if version_ok { data } else { None };
        let error = acp_error_wire::public_error(code, message, data, opening, self.negotiated_byte_source());
        self.publish_standard(&id, json!({"jsonrpc":"2.0","id":id,"error":error}), transcript)
    }

    fn publish_standard(&self, id: &RequestId, value: Value, transcript: &TranscriptCapture) -> Option<IncomingFrame> {
        self.retire_standard_if(id, |request| {
            request.written && request.deadline > tokio::time::Instant::now()
        })?;
        let line = value.to_string();
        transcript.observe(&line);
        Some(IncomingFrame::Sdk(line))
    }

    fn extension_pending(&self, id: &RequestId) -> bool {
        self.wire
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|r| r.started.load(std::sync::atomic::Ordering::Acquire))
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
        let _ = request.reply.send(result);
        Some(IncomingFrame::Sdk(sdk_ack(id)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bootstrap_keeps_unattributed_bytes_out_of_the_aelix_sdk_and_preserves_other_peers() {
        for name in ["aelix-acp", "fixture-other"] {
            let relay = RelayConnection::new(false, false);
            let capture = TranscriptCapture::default();
            let id = RequestId::Number(1);
            relay.register_test_request(id.clone(), "initialize");
            assert!(relay.prepare_standard_write(&id, "initialize", None, true));
            let prelude = "fixture text before initialize";
            assert!(relay.admit_incoming(prelude.into(), &capture).is_empty());
            let init = json!({"jsonrpc":"2.0","id":1,"result":{
                "protocolVersion":1,"agentInfo":{"name":name,"version":"1"},"agentCapabilities":{}
            }})
            .to_string();
            let output = relay.admit_incoming(init.clone(), &capture);
            if name == "aelix-acp" {
                assert!(matches!(&output[..], [IncomingFrame::Sdk(s)] if !s.contains(prelude)));
                assert!(relay.standard_pending.lock().unwrap().is_empty());
            } else {
                assert!(matches!(&output[..], [IncomingFrame::Sdk(a),IncomingFrame::Sdk(b)] if a==prelude && b==&init));
                let other =
                    r#"{"jsonrpc":"2.0","id":"foreign","error":{"code":-32603,"message":"fixture remote message"}}"#;
                assert!(
                    matches!(&relay.admit_incoming(other.into(), &capture)[..], [IncomingFrame::Sdk(s)] if s==other)
                );
            }
        }
    }
}
