use std::collections::HashMap;

use agent_client_protocol::schema::v1::{ContentBlock, SessionUpdate};
use aionui_db::models::MessageRow;
use aionui_db::{AcpTranscriptRow, NativeMessageKey};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::protocol::acp_transcript::{Coordinate, IMAGE_PLACEHOLDER, ReplayFrame, Role};
use crate::protocol::events::{AgentStreamEvent, session_notification_to_events};

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextKind {
    User,
    Assistant,
    Thought,
}

struct DisplayRow {
    id: String,
    native: Option<NativeMessageKey>,
    /// The time of the native message, or 0.
    created_at: i64,
    content: Content,
}

enum Content {
    Text(TextKind, String),
    Tool { content: Value, status: &'static str },
    Plan(Value),
}

impl DisplayRow {
    fn into_row(self, conversation_id: &str) -> AcpTranscriptRow {
        let (kind, position, status, content) = match self.content {
            Content::Text(TextKind::User, text) => ("text", "right", "finish", json!({"content": text})),
            Content::Text(TextKind::Assistant, text) => ("text", "left", "finish", json!({"content": text})),
            Content::Text(TextKind::Thought, text) => (
                "thinking",
                "left",
                "finish",
                json!({"content": text, "status": "done", "duration_ms": 0}),
            ),
            Content::Tool { content, status } => ("acp_tool_call", "left", status, content),
            Content::Plan(content) => ("plan", "left", "finish", content),
        };
        AcpTranscriptRow {
            message: MessageRow {
                id: self.id.clone(),
                msg_id: Some(self.id),
                conversation_id: conversation_id.to_owned(),
                r#type: kind.to_owned(),
                position: Some(position.to_owned()),
                status: Some(status.to_owned()),
                content: content.to_string(),
                hidden: false,
                // Storage fits it to the replay order.
                created_at: self.created_at,
                backend_turn_id: None,
            },
            native: self.native,
        }
    }
}

/// Convert one complete replay or page to the same row shapes as the live
/// stream. Only ACP's verified card association is used to fold tool results.
pub(super) fn project(frames: Vec<ReplayFrame>, conversation_id: &str) -> Result<Vec<AcpTranscriptRow>, &'static str> {
    let mut rows: Vec<DisplayRow> = Vec::new();
    let mut tools = HashMap::new();
    let mut contiguous_text = false;
    for frame in frames {
        // A child's own calls are live records, not messages of the parent.
        if crate::protocol::acp_relay::is_nested_call(&frame.notification) {
            continue;
        }
        let (native, role, created_at, identity) = match &frame.coord {
            Coordinate::Replay { entry, part } => (
                Some(entry.key()),
                Some(entry.role),
                entry.timestamp.unwrap_or_default(),
                json!([conversation_id, "native", entry.native_session_id, entry.entry_id, part]),
            ),
            Coordinate::Adapter { event_id, .. } => (None, None, 0, json!([conversation_id, "adapter", event_id])),
        };
        let id = || format!("acp-transcript-{}", hex::encode(Sha256::digest(identity.to_string())));
        let text = match &frame.notification.update {
            SessionUpdate::UserMessageChunk(chunk) if matches!(role, None | Some(Role::User)) => {
                Some((TextKind::User, &chunk.content))
            }
            SessionUpdate::AgentMessageChunk(chunk) if role != Some(Role::User) => {
                Some((TextKind::Assistant, &chunk.content))
            }
            SessionUpdate::AgentThoughtChunk(chunk) if matches!(role, None | Some(Role::Assistant)) => {
                Some((TextKind::Thought, &chunk.content))
            }
            _ => None,
        };
        if let Some((kind, content)) = text {
            let text = match content {
                ContentBlock::Text(content) => content.text.as_str(),
                // The native projection emits text placeholders. ACP-only
                // image echoes can still arrive as ordinary ACP image blocks.
                ContentBlock::Image(_) if native.is_none() => IMAGE_PLACEHOLDER,
                _ => return Err("unsupported_transcript_content"),
            };
            if !text.is_empty() {
                if contiguous_text
                    && native.is_some()
                    && let Some(last) = rows.last_mut()
                    && last.native == native
                    && let Content::Text(previous_kind, previous_text) = &mut last.content
                    && *previous_kind == kind
                {
                    previous_text.push_str(text);
                } else {
                    rows.push(DisplayRow {
                        id: id(),
                        native,
                        created_at,
                        content: Content::Text(kind, text.to_owned()),
                    });
                }
            } else if let Some(question) = rows.last_mut()
                && question.created_at == 0
                && matches!(question.content, Content::Text(TextKind::User, _))
            {
                // An answer that failed before its first text has a time and
                // nothing to display. Its question was asked right before.
                question.created_at = created_at;
            }
            contiguous_text = !text.is_empty();
            continue;
        }
        contiguous_text = false;

        match session_notification_to_events(&frame.notification).into_iter().next() {
            Some(AgentStreamEvent::AcpToolCall(data)) if role != Some(Role::User) => {
                let call_id = data.update.tool_call_id.clone();
                let (patch, display_status) = data.message_fields();
                if matches!(frame.notification.update, SessionUpdate::ToolCall(_)) {
                    if call_id.is_empty() || tools.insert(call_id, rows.len()).is_some() {
                        return Err("duplicate_transcript_tool_card");
                    }
                    rows.push(DisplayRow {
                        id: id(),
                        native,
                        created_at,
                        content: Content::Tool {
                            content: patch,
                            status: display_status,
                        },
                    });
                } else {
                    let index = *tools.get(&call_id).ok_or("missing_transcript_tool_card")?;
                    let Content::Tool { content, status } = &mut rows[index].content else {
                        unreachable!("only tool cards are indexed");
                    };
                    merge_patch(content, patch);
                    if data.update.status.is_some() {
                        *status = display_status;
                    }
                }
            }
            Some(AgentStreamEvent::Plan(plan)) if native.is_none() => {
                rows.push(DisplayRow {
                    id: id(),
                    native,
                    created_at,
                    content: Content::Plan(json!(plan)),
                });
            }
            _ => return Err("unsupported_transcript_update"),
        }
    }
    // A load starts a new worker. Its replay and the pages in front of that
    // show only children of earlier ones.
    for row in &mut rows {
        if let Content::Tool { content, status } = &mut row.content {
            close_lost_children(content, status);
        }
    }
    Ok(rows.into_iter().map(|row| row.into_row(conversation_id)).collect())
}

/// A child that a card shows as running belonged to a worker that is gone.
/// Close it as ACP does when it can still report the loss itself.
fn close_lost_children(content: &mut Value, status: &mut &'static str) {
    let Some(meta) = content.get_mut("_meta") else { return };
    let mut lost = None;
    let children = meta.pointer_mut("/aelix~1subagents/children");
    for child in children.and_then(Value::as_array_mut).into_iter().flatten() {
        if child["end"].is_null() && matches!(child["state"].as_str(), Some("starting" | "running")) {
            child["state"] = json!("stopped");
            child["end"] = json!("stopped");
            child["currentTool"] = Value::Null;
            lost = Some(child["id"].clone());
        }
    }
    let last = &meta["aelix/child"];
    if last.is_object() && last["end"].is_null() {
        lost = Some(last["id"].clone());
    }
    let Some(id) = lost else { return };
    meta["aelix/child"] = json!({"id":id, "epoch":last["epoch"], "seq":last["seq"], "event":"state",
        "end":"stopped", "closedBy":"adapter"});
    let update = &mut content["update"];
    if update["tool_call_id"]
        .as_str()
        .is_some_and(|id| id.starts_with("aelix-child:"))
    {
        update["status"] = json!("failed");
        *status = "error";
    }
}

// Same RFC 7396 semantics as a live ACP tool upsert. In particular, a
// status-only frame keeps _meta, null removes a key, and arrays replace.
fn merge_patch(target: &mut Value, patch: Value) {
    if let Value::Object(fields) = patch {
        if !target.is_object() {
            *target = json!({});
        }
        let target = target.as_object_mut().unwrap();
        for (key, value) in fields {
            if value.is_null() {
                target.remove(&key);
            } else {
                merge_patch(target.entry(key).or_insert(Value::Null), value);
            }
        }
    } else {
        *target = patch;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(coordinate: Value, update: Value) -> ReplayFrame {
        ReplayFrame {
            coord: serde_json::from_value(coordinate).unwrap(),
            notification: serde_json::from_value(json!({"sessionId": "session", "update": update})).unwrap(),
        }
    }

    fn replay(entry: &str, sequence: usize, part: usize, role: &str, update: Value) -> ReplayFrame {
        frame(
            json!({
                "source": "replay", "nativeSessionId": "native", "entryId": entry, "parentEntryId": null,
                "sequence": sequence, "part": part, "role": role, "timestamp": sequence * 1000,
            }),
            update,
        )
    }

    #[test]
    fn projection_keeps_segments_tools_and_adapter_display_in_order() {
        let text = |text| json!({"sessionUpdate":"agent_message_chunk", "content":{"type":"text","text":text}});
        let frames = vec![
            replay("assistant", 1, 0, "assistant", text("a")),
            // A child's own call neither becomes a card nor splits the text,
            // whether or not its start was recorded.
            replay(
                "assistant",
                1,
                1,
                "assistant",
                json!({
                    "sessionUpdate":"tool_call_update", "toolCallId":"sub-a:t1", "status":"completed",
                    "_meta":{"parentToolCallId":"tool","aelix/child":{"id":"sub-a"}},
                }),
            ),
            replay("assistant", 1, 2, "assistant", text("b")),
            replay(
                "assistant",
                1,
                3,
                "assistant",
                json!({
                    "sessionUpdate":"tool_call", "toolCallId":"tool", "title":"agent", "status":"in_progress",
                    "_meta":{"aelix/subagents":{"children":[{"id":"fixture","currentTool":"read"}]}},
                }),
            ),
            replay("assistant", 1, 4, "assistant", text("c")),
            replay(
                "result",
                2,
                0,
                "toolResult",
                json!({
                    "sessionUpdate":"tool_call_update", "toolCallId":"tool", "status":"completed",
                    "content":[{"type":"content","content":{"type":"text","text":"done"}}],
                }),
            ),
            frame(
                json!({"source":"adapter","eventId":"event","bindingId":"binding","sequence":1}),
                text("adapter"),
            ),
        ];
        let rows = project(frames, "conversation").unwrap();
        assert_eq!(rows.len(), 4);
        let display = |index: usize| serde_json::from_str::<Value>(&rows[index].message.content).unwrap();
        assert_eq!(display(0)["content"], "ab");
        assert_eq!(rows[1].message.r#type, "acp_tool_call");
        assert_eq!(rows[1].message.status.as_deref(), Some("finish"));
        assert_eq!(display(1)["update"]["content"][0]["content"]["text"], "done");
        assert_eq!(
            display(1)["_meta"]["aelix/subagents"]["children"][0]["currentTool"],
            "read"
        );
        assert_eq!(rows[1].native.as_ref().unwrap().entry_id, "assistant");
        assert_eq!(display(2)["content"], "c");
        assert_eq!(display(3)["content"], "adapter");
        assert!(rows[3].native.is_none());
        let times: Vec<_> = rows.iter().map(|row| row.message.created_at).collect();
        assert_eq!(times, [1000, 1000, 1000, 0]);
    }

    /// Native stores no time for a question. One whose answer failed before any
    /// text (aelix-ai@b7859fbc, loop.py) must not move to the next answer.
    #[test]
    fn a_question_takes_the_time_of_its_failed_answer() {
        let entry = |id: &str, sequence: usize, role: &str, time: Option<i64>, text: &str| {
            let kind = if role == "user" {
                "user_message_chunk"
            } else {
                "agent_message_chunk"
            };
            let mut coordinate = json!({
                "source": "replay", "nativeSessionId": "native", "entryId": id, "parentEntryId": null,
                "sequence": sequence, "part": 0, "role": role,
            });
            if let Some(time) = time {
                coordinate["timestamp"] = json!(time);
            }
            frame(
                coordinate,
                json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}}),
            )
        };
        let next_day = 86_400_000;
        let frames = vec![
            entry("q1", 1, "user", None, "failed"),
            entry("a1", 2, "assistant", Some(1_000), ""),
            entry("q2", 3, "user", None, "answered"),
            entry("a2", 4, "assistant", Some(next_day), "answer"),
            entry("r2", 5, "toolResult", Some(next_day + 1), ""),
            entry("q3", 6, "user", None, "waits"),
        ];
        let rows = project(frames, "conversation").unwrap();
        let times: Vec<_> = rows.iter().map(|row| row.message.created_at).collect();
        assert_eq!(times, [1_000, 0, next_day, 0]);
    }

    #[test]
    fn children_of_an_earlier_worker_are_shown_as_ended() {
        let child = |id: &str, state: &str, end: Value| {
            let entry = json!({"id":id, "state":state, "end":end, "currentTool":null, "lastText":"so far"});
            json!({"aelix/subagents":{"version":1,"children":[entry]},
                "aelix/child":{"id":id, "epoch":"e", "seq":8, "event":"text"}})
        };
        let card = |call: &str, status: &str, meta: Value| json!({"sessionUpdate":"tool_call", "toolCallId":call, "title":"agent", "status":status, "_meta":meta});
        let mut ended = child("sub-c", "done", json!("completed"));
        ended["aelix/child"]["end"] = json!("completed");
        let updates = [
            card("call", "completed", child("sub-a", "running", Value::Null)),
            card(
                "aelix-child:sub-b",
                "in_progress",
                child("sub-b", "starting", Value::Null),
            ),
            card("done", "completed", ended.clone()),
        ];
        let frames = updates
            .into_iter()
            .enumerate()
            .map(|(part, update)| replay("assistant", 1, part, "assistant", update))
            .collect();
        let rows = project(frames, "conversation").unwrap();
        let shown = |index: usize| {
            let content: Value = serde_json::from_str(&rows[index].message.content).unwrap();
            (content["_meta"].clone(), rows[index].message.status.clone().unwrap())
        };
        for (index, id, status) in [(0, "sub-a", "finish"), (1, "sub-b", "error")] {
            let (meta, shown_status) = shown(index);
            let entry = &meta["aelix/subagents"]["children"][0];
            assert_eq!((&entry["state"], &entry["end"]), (&json!("stopped"), &json!("stopped")));
            assert_eq!(entry["lastText"], "so far");
            let closed = json!({"id":id, "epoch":"e", "seq":8, "event":"state", "end":"stopped", "closedBy":"adapter"});
            assert_eq!(meta["aelix/child"], closed);
            assert_eq!(shown_status, status);
        }
        assert_eq!(shown(2), (ended, "finish".into()));
    }
}
