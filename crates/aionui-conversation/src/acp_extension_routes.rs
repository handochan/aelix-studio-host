#![allow(clippy::disallowed_types)]

use aionui_ai_agent::protocol::acp_relay::{RelayError, valid_json_bounds, valid_method};
use aionui_ai_agent::protocol::byte_grants::ByteGrantError;
use aionui_api_types::{AcpExtensionRequest, ApiResponse, ByteGrantPrepare};
use aionui_common::{ApiError, WsSessionGuard};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Extension, FromRequest, Path, Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{
    Json, Router,
    routing::{get, post},
};

use crate::ConversationError;
use crate::acp_extension::ExtensionError;
use crate::state::ConversationRouterState;

const BODY_LIMIT: usize = 64 * 1024;

/// Created only by the protected Studio admission middleware.
#[derive(Clone)]
pub struct AcpExtensionAdmission {
    pub owner: String,
    pub browser_session: Option<(WsSessionGuard, i64)>,
    /// The request comes from the desktop app, or its CSRF cookie and header
    /// match. The routes of this module refuse any other write beforehand.
    pub csrf_checked: bool,
}

pub fn acp_extension_routes(state: ConversationRouterState) -> Router {
    Router::new()
        .route("/api/conversations/{id}/acp-extensions", get(discover).post(call))
        .route("/api/conversations/{id}/byte-grants", post(prepare_bytes))
        .with_state(state)
}

async fn discover(
    State(state): State<ConversationRouterState>,
    Path(conversation): Path<String>,
    admission: Option<Extension<AcpExtensionAdmission>>,
) -> Response {
    let result = async {
        let Extension(access) = admission.ok_or_else(auth_required)?;
        let data = state
            .service
            .discover_acp_extensions(&access.owner, &conversation)
            .await
            .map_err(extension_error)?;
        Ok::<_, Response>(Json(ApiResponse::ok(data)).into_response())
    }
    .await;
    let mut response = result.unwrap_or_else(|error| error);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    response
}

async fn call(
    State(state): State<ConversationRouterState>,
    Path(conversation): Path<String>,
    admission: Option<Extension<AcpExtensionAdmission>>,
    request: Request,
) -> Result<Response, Response> {
    let Extension(access) = admission.ok_or_else(auth_required)?;
    state
        .service
        .charge_acp_extension(&access.owner)
        .map_err(extension_error)?;
    let request: AcpExtensionRequest = bounded_json(request).await?;
    if request.binding_id.is_empty() || request.binding_id.len() > 96 {
        return Err(invalid_request());
    }
    if !valid_method(&request.method) {
        return Err(extension_error(RelayError::MethodDenied.into()));
    }
    let data = state
        .service
        .call_acp_extension(
            &access.owner,
            &conversation,
            request,
            access
                .browser_session
                .as_ref()
                .map(|(guard, generation)| (guard, *generation)),
        )
        .await
        .map_err(extension_error)?;
    Ok(Json(ApiResponse::ok(data)).into_response())
}

async fn prepare_bytes(
    State(state): State<ConversationRouterState>,
    Path(conversation): Path<String>,
    admission: Option<Extension<AcpExtensionAdmission>>,
    request: Request,
) -> Response {
    let result = async {
        let Extension(access) = admission.ok_or_else(auth_required)?;
        state
            .service
            .charge_acp_extension(&access.owner)
            .map_err(extension_error)?;
        let request: ByteGrantPrepare = bounded_json(request).await?;
        let data = state
            .service
            .prepare_byte_grants(
                &access.owner,
                &conversation,
                request,
                access
                    .browser_session
                    .as_ref()
                    .map(|(guard, generation)| (guard, *generation)),
            )
            .await
            .map_err(extension_error)?;
        Ok::<_, Response>(Json(ApiResponse::ok(data)).into_response())
    }
    .await;
    let mut response = result.unwrap_or_else(|error| error);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    response
}

async fn bounded_json<T: serde::de::DeserializeOwned>(mut request: Request) -> Result<T, Response> {
    let mut content_types = request.headers().get_all(header::CONTENT_TYPE).iter();
    let json = content_types
        .next()
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
        });
    if !json || content_types.next().is_some() || request.headers().contains_key(header::CONTENT_ENCODING) {
        return Err(coded(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "EXT_MEDIA_TYPE",
            "Expected uncompressed application/json",
        ));
    }
    DefaultBodyLimit::max(BODY_LIMIT).apply(&mut request);
    let bytes = Bytes::from_request(request, &()).await.map_err(|error| {
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            coded(
                StatusCode::PAYLOAD_TOO_LARGE,
                "EXT_TOO_LARGE",
                "ACP extension body exceeds 64 KiB",
            )
        } else {
            invalid_request()
        }
    })?;
    if !valid_json_bounds(&bytes) {
        return Err(invalid_request());
    }
    serde_json::from_slice(&bytes).map_err(|_| invalid_request())
}

fn auth_required() -> Response {
    coded(
        StatusCode::UNAUTHORIZED,
        "AUTH_REQUIRED",
        "An active Studio session is required",
    )
}

fn invalid_request() -> Response {
    coded(StatusCode::BAD_REQUEST, "EXT_INVALID", "Invalid ACP extension request")
}

fn coded(status: StatusCode, code: &'static str, message: &'static str) -> Response {
    ApiError::coded(status, code, message, None).into_response()
}

/// Whatever retired a question, a late answer gets the same error, and ACP
/// gets nothing.
pub(crate) fn answer_error(error: ExtensionError) -> Response {
    match error {
        ExtensionError::Relay(RelayError::StaleBinding | RelayError::NoLiveTask) => {
            ApiError::BadRequest("Pending permission expired".into()).into_response()
        }
        error => extension_error(error),
    }
}

pub(crate) fn extension_error(error: ExtensionError) -> Response {
    match error {
        ExtensionError::Authentication => auth_required(),
        ExtensionError::InvalidByteGrant => coded(
            StatusCode::BAD_REQUEST,
            "BYTE_GRANT_INVALID",
            "Invalid byte grant request",
        ),
        ExtensionError::ByteGrant(error) => match error {
            ByteGrantError::Conflict => coded(
                StatusCode::CONFLICT,
                "BYTE_GRANT_CONFLICT",
                "Preparation target changed",
            ),
            ByteGrantError::Limit => coded(
                StatusCode::TOO_MANY_REQUESTS,
                "BYTE_GRANT_LIMIT",
                "Byte grant capacity reached",
            ),
            ByteGrantError::File => coded(
                StatusCode::UNPROCESSABLE_ENTITY,
                "BYTE_GRANT_FILE",
                "Could not snapshot byte grant input",
            ),
            ByteGrantError::Expired => coded(
                StatusCode::GATEWAY_TIMEOUT,
                "BYTE_GRANT_TIMEOUT",
                "Byte grant preparation timed out",
            ),
            ByteGrantError::Revoked => coded(
                StatusCode::CONFLICT,
                "BYTE_GRANT_REVOKED",
                "Byte grant authorization changed",
            ),
        },
        ExtensionError::Conversation(ConversationError::NotFound { .. }) => coded(
            StatusCode::NOT_FOUND,
            "CONVERSATION_NOT_FOUND",
            "Conversation not found",
        ),
        ExtensionError::Conversation(_) => coded(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL_ERROR",
            "Could not check conversation ownership",
        ),
        ExtensionError::Relay(error) => match error {
            RelayError::AuthorizationRevoked => auth_required(),
            RelayError::NoLiveTask => coded(StatusCode::CONFLICT, "EXT_NO_LIVE_TASK", "No live ACP session"),
            RelayError::Unavailable => coded(
                StatusCode::CONFLICT,
                "EXT_UNAVAILABLE",
                "ACP extensions are unavailable",
            ),
            RelayError::StaleBinding => coded(
                StatusCode::CONFLICT,
                "EXT_STALE_BINDING",
                "ACP extension binding changed",
            ),
            RelayError::MethodDenied => coded(
                StatusCode::FORBIDDEN,
                "EXT_METHOD_DENIED",
                "ACP extension method denied",
            ),
            RelayError::RateLimited => {
                let mut response = coded(
                    StatusCode::TOO_MANY_REQUESTS,
                    "EXT_RATE_LIMITED",
                    "ACP extension limit reached",
                );
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, header::HeaderValue::from_static("1"));
                response
            }
            RelayError::Agent(code) => ApiError::coded(
                StatusCode::UNPROCESSABLE_ENTITY,
                "EXT_AGENT_ERROR",
                "ACP agent rejected the extension request",
                Some(serde_json::json!({ "rpcCode": code })),
            )
            .into_response(),
            RelayError::TransportUnknown | RelayError::BindingUnknown | RelayError::DeadlineUnknown => {
                let status = match error {
                    RelayError::DeadlineUnknown => StatusCode::GATEWAY_TIMEOUT,
                    RelayError::BindingUnknown => StatusCode::CONFLICT,
                    _ => StatusCode::BAD_GATEWAY,
                };
                ApiError::coded(
                    status,
                    "EXT_OUTCOME_UNKNOWN",
                    "ACP extension outcome is unknown",
                    Some(serde_json::json!({ "retryable": false })),
                )
                .into_response()
            }
        },
    }
}
