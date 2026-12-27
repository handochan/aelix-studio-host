use async_trait::async_trait;

use crate::protocol::{JsonRpcRequest, JsonRpcResponse};
use aionui_mcp_http::ResponseReadError;

/// Transport abstraction for MCP communication
#[async_trait]
pub trait McpTransport: Send + Sync {
    /// Send a JSON-RPC request and receive the response
    async fn request(&self, req: &JsonRpcRequest) -> Result<JsonRpcResponse, McpError>;

    /// Send a notification (no response expected)
    async fn notify(&self, req: &JsonRpcRequest) -> Result<(), McpError>;

    /// Close the transport
    async fn close(&self) -> Result<(), McpError>;
}

/// Errors from MCP transport and protocol
#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error("Transport error: {0}")]
    Transport(String),

    /// A transport error with a cause that the log can name.
    #[error("Transport error: {message}")]
    Connection { kind: &'static str, message: String },

    #[error("Transport error: {message}")]
    HttpStatus { status: u16, message: String },

    #[error(transparent)]
    ResponseRead(#[from] ResponseReadError),

    #[error("JSON-RPC error {code}: {message}")]
    JsonRpc { code: i64, message: String },

    #[error("Server not found: {0}")]
    ServerNotFound(String),

    #[error("Tool not found: {server}/{tool}")]
    ToolNotFound { server: String, tool: String },

    #[error("Initialization failed: {0}")]
    InitFailed(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

impl McpError {
    pub(crate) fn connection(kind: &'static str, message: String) -> Self {
        Self::Connection { kind, message }
    }

    pub(crate) fn http_status(what: &str, status: reqwest::StatusCode) -> Self {
        Self::HttpStatus {
            status: status.as_u16(),
            message: format!("{what} returned status: {status}"),
        }
    }

    /// The cause without its text, for logs. The text can hold a URL with its
    /// query, a command, or what the server sent.
    pub fn kind(&self) -> String {
        match self {
            Self::Transport(_) => "transport".into(),
            Self::Connection { kind, .. } => (*kind).into(),
            Self::HttpStatus { status, .. } => format!("http_status_{status}"),
            Self::ResponseRead(_) => "response_read".into(),
            Self::JsonRpc { code, .. } => format!("json_rpc_{code}"),
            Self::ServerNotFound(_) => "server_not_found".into(),
            Self::ToolNotFound { .. } => "tool_not_found".into(),
            Self::InitFailed(_) => "init_failed".into(),
            Self::Io(_) => "io".into(),
        }
    }
}
