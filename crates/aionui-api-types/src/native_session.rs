//! Sessions an agent stores that have no Studio conversation yet.

use aionui_common::TimestampMs;
use serde::{Deserialize, Serialize};

/// Response of `GET /api/native-sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeSessionListResponse {
    /// False when no agent of this user can list its own sessions. The client
    /// then shows no entry point.
    pub supported: bool,
    /// The list was cut off: older sessions are missing.
    pub partial: bool,
    /// Newest first.
    pub sessions: Vec<NativeSessionResponse>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeSessionResponse {
    pub session_id: String,
    /// The saved name or the first message. Empty when the session has no text.
    pub title: String,
    pub workspace: String,
    pub updated_at: TimestampMs,
}

/// Body of `POST /api/native-sessions/open`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenNativeSessionRequest {
    pub session_id: String,
}
