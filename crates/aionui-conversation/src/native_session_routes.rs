#![allow(clippy::disallowed_types)]

use axum::Router;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Json, State};
use axum::routing::{get, post};

use aionui_api_types::{ApiResponse, ConversationResponse, NativeSessionListResponse, OpenNativeSessionRequest};
use aionui_auth::CurrentUser;
use aionui_common::ApiError;

use crate::state::ConversationRouterState;

pub(crate) fn native_session_routes(state: ConversationRouterState) -> Router {
    Router::new()
        .route("/api/native-sessions", get(list))
        .route("/api/native-sessions/open", post(open))
        .with_state(state)
}

async fn list(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
) -> Result<Json<ApiResponse<NativeSessionListResponse>>, ApiError> {
    let sessions = state.service.list_native_sessions(&user.id).await?;
    Ok(Json(ApiResponse::ok(sessions)))
}

async fn open(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    body: Result<Json<OpenNativeSessionRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<ConversationResponse>>, ApiError> {
    let Json(request) = body?;
    let conversation = state.service.open_native_session(&user.id, &request.session_id).await?;
    Ok(Json(ApiResponse::ok(conversation)))
}
