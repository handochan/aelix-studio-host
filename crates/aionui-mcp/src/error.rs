/// MCP crate-level errors.
#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error("MCP server not found: {0}")]
    NotFound(String),

    #[error("MCP server name conflict: {0}")]
    Conflict(String),

    #[error("Invalid MCP server edit: {0}")]
    InvalidEdit(String),

    #[error("Invalid transport configuration: {0}")]
    InvalidTransport(String),

    #[error("Agent CLI not installed: {0}")]
    AgentNotInstalled(String),

    #[error("Agent operation failed: {0}")]
    AgentOperationFailed(String),

    #[error("Agent operation failed: {0}")]
    AgentCliNotStarted(String),

    #[error("Agent operation failed: {0}")]
    AgentCliTimedOut(String),

    /// The CLI reported an error. The text can quote its output.
    #[error("Agent operation failed: {0}")]
    AgentCliExited(String),

    #[error("Connection test failed: {0}")]
    ConnectionFailed(String),

    #[error("HTTP response body exceeds its size limit")]
    ResponseBodyTooLarge,

    #[error("OAuth error: {0}")]
    OAuth(String),

    #[error("{0}")]
    Database(#[from] aionui_db::DbError),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

impl McpError {
    /// The variant, for logs that must not carry the message.
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "not_found",
            Self::Conflict(_) => "conflict",
            Self::InvalidEdit(_) => "invalid_edit",
            Self::InvalidTransport(_) => "invalid_transport",
            Self::AgentNotInstalled(_) => "agent_not_installed",
            Self::AgentOperationFailed(_) => "agent_operation_failed",
            Self::AgentCliNotStarted(_) => "agent_cli_not_started",
            Self::AgentCliTimedOut(_) => "agent_cli_timed_out",
            Self::AgentCliExited(_) => "agent_cli_exited",
            Self::ConnectionFailed(_) => "connection_failed",
            Self::ResponseBodyTooLarge => "response_body_too_large",
            Self::OAuth(_) => "oauth",
            Self::Database(_) => "database",
            Self::Json(_) => "json",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_messages() {
        assert_eq!(
            McpError::NotFound("mcp_1".into()).to_string(),
            "MCP server not found: mcp_1"
        );
        assert_eq!(
            McpError::InvalidTransport("bad".into()).to_string(),
            "Invalid transport configuration: bad"
        );
        assert_eq!(
            McpError::InvalidEdit("rename forbidden".into()).to_string(),
            "Invalid MCP server edit: rename forbidden"
        );
    }
}
