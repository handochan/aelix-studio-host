#![allow(clippy::disallowed_types)]

use axum::Router;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Json, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};

use aionui_api_types::{
    ActiveCountResponse, ApiResponse, ApprovalCheckQuery, ApprovalCheckResponse, CancelConversationRequest,
    CancelConversationResponse, CloneConversationRequest, ConfirmRequest, ConfirmationListResponse,
    ConversationArtifactListResponse, ConversationArtifactResponse, ConversationListResponse, ConversationResponse,
    ConversationViewRequest, CreateConversationRequest, EnsureConversationRuntimeResponse, EnsureConversationViewQuery,
    ForkConversationRequest, ListConversationsQuery, ListMessagesQuery, MessageListResponse, MessageResponse,
    MessageSearchResponse, ReleaseConversationRuntimeResponse, SearchMessagesQuery, SendMessageRequest,
    SendMessageResponse, UpdateConversationArtifactRequest, UpdateConversationRequest,
};
use aionui_auth::CurrentUser;
use aionui_common::ApiError;

use crate::ConversationError;
use crate::chat_starter::ChatStarter;
use crate::state::ConversationRouterState;

impl From<ConversationError> for ApiError {
    fn from(error: ConversationError) -> Self {
        match error {
            ConversationError::NotFound { id } => ApiError::NotFound(format!("Conversation {id} not found")),
            ConversationError::MessageNotFound { id } => ApiError::NotFound(format!("Message {id} not found")),
            ConversationError::ArtifactNotFound { id } => ApiError::NotFound(format!("Artifact {id} not found")),
            ConversationError::ActiveAgentNotFound { .. } => {
                ApiError::NotFound("No active agent for this conversation".into())
            }
            ConversationError::Archived { reason, .. } => ApiError::ConversationArchived(reason),
            ConversationError::BadRequest { reason } => ApiError::BadRequest(reason),
            ConversationError::ReferenceResolution(error) => Self::from(*error),
            ConversationError::Busy { reason } if reason.starts_with("CROSS_ACCOUNT_REFERENCE:") => {
                ApiError::coded(StatusCode::CONFLICT, "CROSS_ACCOUNT_REFERENCE", reason, None)
            }
            ConversationError::Busy { reason } => ApiError::Conflict(reason),
            ConversationError::Forbidden { reason } => ApiError::Forbidden(reason),
            ConversationError::NotFoundReason { reason } => ApiError::NotFound(reason),
            ConversationError::Unauthorized { reason } => ApiError::Unauthorized(reason),
            ConversationError::RateLimited => ApiError::RateLimited,
            ConversationError::BadGateway { reason } => ApiError::BadGateway(reason),
            ConversationError::Timeout { reason } => ApiError::Timeout(reason),
            ConversationError::ConfigConfirmationTimeout {
                conversation_id,
                option_id,
                requested,
                last_observed,
            } => ApiError::coded(
                StatusCode::GATEWAY_TIMEOUT,
                "confirmation_timeout",
                "ACP runtime did not confirm the requested config option before timeout",
                Some(serde_json::json!({
                    "conversation_id": conversation_id,
                    "option_id": option_id,
                    "requested": requested,
                    "last_observed": last_observed,
                })),
            ),
            ConversationError::ConfigUpdateInProgress {
                conversation_id,
                option_id,
                requested,
            } => ApiError::coded(
                StatusCode::CONFLICT,
                "config_update_in_progress",
                "ACP config update is already in progress",
                Some(serde_json::json!({
                    "conversation_id": conversation_id,
                    "option_id": option_id,
                    "requested": requested,
                })),
            ),
            ConversationError::RuntimeRestarting { conversation_id } => ApiError::coded(
                StatusCode::CONFLICT,
                "runtime_restarting",
                "Conversation runtime is restarting",
                Some(serde_json::json!({ "conversation_id": conversation_id })),
            ),
            ConversationError::TeamRuntimeRequired {
                conversation_id,
                team_id,
            } => ApiError::coded(
                StatusCode::CONFLICT,
                "TEAM_RUNTIME_REQUIRED",
                "This conversation belongs to a team; use the team runtime session",
                Some(serde_json::json!({
                    "conversation_id": conversation_id,
                    "team_id": team_id,
                })),
            ),
            ConversationError::Unprocessable { reason } => ApiError::UnprocessableEntity(reason),
            ConversationError::Internal { reason } => ApiError::Internal(reason),
            ConversationError::WorkspacePathUnavailable { path } => ApiError::WorkspacePathUnavailable(path),
            ConversationError::WorkspacePathRuntimeUnavailable { path } => {
                ApiError::WorkspacePathRuntimeUnavailable(path)
            }
            ConversationError::OpenClawGatewayUnreachable { detail } => ApiError::coded(
                StatusCode::BAD_GATEWAY,
                "USER_AGENT_OPENCLAW_GATEWAY_UNREACHABLE",
                "OpenClaw Gateway is not reachable",
                Some(serde_json::json!({
                    "detail": detail,
                    "error_kind": "openclaw_gateway_unreachable",
                    "backend": "openclaw",
                    "port": 18789
                })),
            ),
            ConversationError::Acp(error) => {
                let error = aionui_ai_agent::AgentSendError::from(error);
                if let Some(code) = error.protocol_error_code() {
                    ApiError::coded(
                        StatusCode::BAD_GATEWAY,
                        code,
                        error.stream_error().message.clone(),
                        Some(serde_json::to_value(error.stream_error()).expect("agent error is JSON serializable")),
                    )
                } else {
                    ApiError::BadGateway("Agent protocol error".into())
                }
            }
        }
    }
}

/// Build the conversation router (CRUD + message flow + confirmation + extended operations).
///
/// All routes require authentication (applied by the caller).
pub fn conversation_routes(state: ConversationRouterState) -> Router {
    Router::new()
        .route("/api/conversations", post(create).get(list))
        .route("/api/conversations/{id}", get(get_one).patch(update).delete(delete_one))
        .route("/api/conversations/{id}/reset", post(reset))
        .route("/api/conversations/{id}/fork", post(fork))
        .route("/api/conversations/{id}/associated", get(associated))
        .route("/api/conversations/{id}/messages", get(list_msg).post(send_msg))
        // MUST precede the `{messageId}` wildcard below: registered after it,
        // "latest" would be captured as a message id and 404.
        .route("/api/conversations/{id}/messages/latest", get(latest_msg))
        .route("/api/conversations/{id}/messages/{messageId}", get(get_msg))
        .route("/api/conversations/{id}/artifacts", get(list_artifacts))
        .route("/api/conversations/{id}/artifacts/{artifactId}", patch(update_artifact))
        .route("/api/conversations/{id}/cancel", post(cancel))
        .route(
            "/api/conversations/{id}/terminals/{terminalId}/kill",
            post(kill_terminal),
        )
        .route("/api/conversations/{id}/runtime/ensure", post(ensure_runtime))
        .route("/api/conversations/{id}/runtime/restart", post(restart_runtime))
        .route("/api/conversations/{id}/runtime/release", post(release_runtime))
        .route("/api/conversations/{id}/active-lease", post(active_lease))
        // Confirmation system
        .route("/api/conversations/{id}/confirmations", get(list_confirmations))
        .route("/api/conversations/{id}/confirmations/{callId}/confirm", post(confirm))
        .route("/api/conversations/{id}/asks/{requestId}/answer", post(answer_ask))
        .route("/api/conversations/{id}/approvals/check", get(check_approval))
        .route("/api/conversations/active-count", get(active_count))
        .route("/api/conversations/clone", post(clone))
        .route("/api/messages/search", get(search_messages))
        .with_state(state.clone())
        .merge(crate::native_session_routes::native_session_routes(state))
}

// ── Handlers ───────────────────────────────────────────────────────

async fn create(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    body: Result<Json<CreateConversationRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ApiResponse<ConversationResponse>>), ApiError> {
    let Json(req) = body.map_err(ApiError::from)?;
    reject_team_permission_override(&req.extra)?;
    let conversation = state
        .service
        .create_started_by(&user.id, req, ChatStarter::Person)
        .await
        .map_err(ApiError::from)?;
    Ok((StatusCode::CREATED, Json(ApiResponse::ok(conversation))))
}

async fn list(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Query(query): Query<ListConversationsQuery>,
) -> Result<Json<ApiResponse<ConversationListResponse>>, ApiError> {
    let result = state.service.list(&user.id, query).await.map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(result)))
}

async fn clone(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    body: Result<Json<CloneConversationRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ApiResponse<ConversationResponse>>), ApiError> {
    let Json(req) = body.map_err(ApiError::from)?;
    reject_team_permission_override(&req.conversation.extra)?;
    let conversation = state
        .service
        .clone_create(&user.id, req)
        .await
        .map_err(ApiError::from)?;
    Ok((StatusCode::CREATED, Json(ApiResponse::ok(conversation))))
}

fn reject_team_permission_override(extra: &serde_json::Value) -> Result<(), ApiError> {
    if extra.get("team_permission_mode").is_some() {
        return Err(ApiError::BadRequest(
            "Team permission mode must be selected through the Team API".to_owned(),
        ));
    }
    Ok(())
}

async fn get_one(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<ConversationResponse>>, ApiError> {
    let conversation = state.service.get(&user.id, &id).await.map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(conversation)))
}

async fn update(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    body: Result<Json<UpdateConversationRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<ConversationResponse>>, ApiError> {
    let Json(req) = body.map_err(ApiError::from)?;
    if let Some(extra) = &req.extra {
        reject_team_permission_override(extra)?;
        if extra.get("teamId").is_some() {
            return Err(ApiError::BadRequest(
                "Team ownership cannot be changed through conversation metadata".into(),
            ));
        }
    }
    let conversation = state
        .service
        .update(&user.id, &id, req, &state.task_manager)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(conversation)))
}

async fn delete_one(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    state.service.delete(&user.id, &id).await.map_err(ApiError::from)?;
    Ok(Json(ApiResponse::success()))
}

async fn reset(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    state.service.reset(&user.id, &id).await.map_err(ApiError::from)?;
    Ok(Json(ApiResponse::success()))
}

async fn fork(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    body: Result<Json<ForkConversationRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ApiResponse<ConversationResponse>>), ApiError> {
    let Json(req) = body.map_err(ApiError::from)?;
    let conversation = state.service.fork(&user.id, &id, req).await.map_err(ApiError::from)?;
    Ok((StatusCode::CREATED, Json(ApiResponse::ok(conversation))))
}

async fn associated(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<Vec<ConversationResponse>>>, ApiError> {
    let items = state
        .service
        .list_associated(&user.id, &id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(items)))
}

async fn list_msg(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    Query(query): Query<ListMessagesQuery>,
) -> Result<Json<ApiResponse<MessageListResponse>>, ApiError> {
    let result = state
        .service
        .list_messages(&user.id, &id, query)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(result)))
}

#[derive(serde::Deserialize)]
struct MessagePathParams {
    id: String,
    #[serde(rename = "messageId")]
    message_id: String,
}

#[derive(serde::Deserialize)]
struct LatestMessageQuery {
    r#type: String,
}

async fn latest_msg(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    Query(query): Query<LatestMessageQuery>,
) -> Result<Json<ApiResponse<Option<MessageResponse>>>, ApiError> {
    let result = state
        .service
        .latest_message_of_type(&user.id, &id, &query.r#type)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(result)))
}

async fn get_msg(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(params): Path<MessagePathParams>,
) -> Result<Json<ApiResponse<MessageResponse>>, ApiError> {
    let result = state
        .service
        .get_message(&user.id, &params.id, &params.message_id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(result)))
}

async fn send_msg(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    body: Result<Json<SendMessageRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ApiResponse<SendMessageResponse>>), Response> {
    let Json(req) = body.map_err(|error| ApiError::from(error).into_response())?;
    let response = state
        .service
        .send_message(&user.id, &id, req, &state.task_manager)
        .await
        .map_err(|error| match error {
            ConversationError::ReferenceResolution(source) => {
                ApiError::from(*source).into_response_with_code_only_log()
            }
            error => ApiError::from(error).into_response(),
        })?;
    // B5: a mid-turn delivery already handed the message to the RUNNING turn —
    // that is a completed delivery (200), not a scheduled one (202).
    let status = if response.delivered_midturn {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    Ok((status, Json(ApiResponse::ok(response))))
}

async fn list_artifacts(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<ConversationArtifactListResponse>>, ApiError> {
    let result = state
        .service
        .list_artifacts(&user.id, &id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(result)))
}

#[derive(serde::Deserialize)]
struct ArtifactPathParams {
    id: String,
    #[serde(rename = "artifactId")]
    artifact_id: String,
}

async fn update_artifact(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(params): Path<ArtifactPathParams>,
    body: Result<Json<UpdateConversationArtifactRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<ConversationArtifactResponse>>, ApiError> {
    let Json(req) = body.map_err(ApiError::from)?;
    let artifact = state
        .service
        .update_artifact(&user.id, &params.id, &params.artifact_id, req)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(artifact)))
}

async fn kill_terminal(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path((id, terminal_id)): Path<(String, String)>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    state
        .service
        .kill_terminal(&user.id, &id, &terminal_id, &state.task_manager)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(())))
}

async fn cancel(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    body: Result<Json<CancelConversationRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<CancelConversationResponse>>, ApiError> {
    let Json(req) = body.map_err(ApiError::from)?;
    let response = state
        .service
        .cancel(&user.id, &id, &req.turn_id, &state.task_manager)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(response)))
}

async fn ensure_runtime(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    Query(view): Query<EnsureConversationViewQuery>,
) -> Result<Json<ApiResponse<EnsureConversationRuntimeResponse>>, ApiError> {
    if let Some(id) = &view.view_id {
        validate_view_id(id)?;
    }
    let response = state
        .service
        .ensure_runtime_for_view(
            &user.id,
            &id,
            view.view_id.as_deref(),
            &state.active_leases,
            &state.task_manager,
        )
        .await
        .map_err(runtime_ensure_error)?;
    Ok(Json(ApiResponse::ok(response)))
}

fn runtime_ensure_error(error: ConversationError) -> ApiError {
    let ConversationError::Acp(error) = error else {
        return error.into();
    };
    if let Some((hint, details)) = error.public_startup_diagnostic() {
        let code = aionui_ai_agent::AgentSendError::from(error.without_remote_detail("runtime/ensure"))
            .protocol_error_code()
            .unwrap_or("BAD_GATEWAY");
        return ApiError::coded(StatusCode::BAD_GATEWAY, code, hint, Some(details));
    }
    ConversationError::Acp(error).into()
}

async fn restart_runtime(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<EnsureConversationRuntimeResponse>>, ApiError> {
    let response = state
        .service
        .restart_runtime(&user.id, &id, &state.task_manager)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(response)))
}

async fn active_lease(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    body: Result<Option<Json<ConversationViewRequest>>, JsonRejection>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    if let Some(Json(request)) = body.map_err(ApiError::from)? {
        validate_view_id(&request.view_id)?;
        state
            .service
            .renew_active_view(&user.id, &id, &request.view_id, &state.active_leases)
            .await
            .map_err(ApiError::from)?;
        return Ok(Json(ApiResponse::success()));
    }
    state
        .service
        .renew_active_lease(&user.id, &id, &state.active_leases)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::success()))
}

async fn release_runtime(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    body: Result<Json<ConversationViewRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<ReleaseConversationRuntimeResponse>>, ApiError> {
    let Json(request) = body.map_err(ApiError::from)?;
    validate_view_id(&request.view_id)?;
    let outcome = state
        .service
        .release_runtime(&user.id, &id, &request.view_id, &state.active_leases)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(ReleaseConversationRuntimeResponse { outcome })))
}

fn validate_view_id(view_id: &str) -> Result<(), ApiError> {
    if view_id.is_empty() || view_id.len() > 64 || !view_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Err(ApiError::BadRequest("Invalid conversation view id".into()));
    }
    Ok(())
}

async fn search_messages(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Query(query): Query<SearchMessagesQuery>,
) -> Result<Json<ApiResponse<MessageSearchResponse>>, ApiError> {
    let result = state
        .service
        .search_messages(&user.id, query)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(result)))
}

// ── Confirmation handlers ─────────────────────────────────────────

async fn list_confirmations(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    admission: Option<Extension<crate::AcpExtensionAdmission>>,
) -> Result<Json<ApiResponse<ConfirmationListResponse>>, ApiError> {
    let questions = admission.is_some_and(|Extension(access)| access.owner == user.id);
    let items = state
        .service
        .list_confirmations(&user.id, &id, questions, &state.task_manager)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(items)))
}

#[derive(serde::Deserialize)]
struct ConfirmPathParams {
    id: String,
    #[serde(rename = "callId")]
    call_id: String,
}

async fn confirm(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(params): Path<ConfirmPathParams>,
    admission: Option<Extension<crate::AcpExtensionAdmission>>,
    body: Result<Json<ConfirmRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<()>>, Response> {
    let Json(req) = body.map_err(|e| ApiError::from(e).into_response())?;
    let manual = aionui_ai_agent::protocol::acp_relay::is_manual_card_id(&params.call_id);
    // The instance decides, whatever is live now: a late answer to a retired
    // question must not reach a new call with the same ID.
    if manual || aionui_ai_agent::protocol::acp_relay::is_question_id(&req.msg_id) {
        let Extension(access) = admission.filter(|Extension(a)| a.owner == user.id).ok_or_else(|| {
            ApiError::coded(
                StatusCode::UNAUTHORIZED,
                "AUTH_REQUIRED",
                "Studio authentication required",
                None,
            )
            .into_response()
        })?;
        if !access.csrf_checked {
            return Err(ApiError::CsrfInvalid("CSRF token validation failed".into()).into_response());
        }
        if manual {
            state
                .service
                .confirm_bound_approval(&access, &params.id, &params.call_id, req)
                .await
                .map_err(crate::acp_extension_routes::extension_error)?;
        } else {
            state
                .service
                .answer_question(&access, &params.id, &params.call_id, req)
                .await
                .map_err(crate::acp_extension_routes::answer_error)?;
        }
        return Ok(Json(ApiResponse::success()));
    }
    state
        .service
        .confirm(&user.id, &params.id, &params.call_id, req, &state.task_manager)
        .await
        .map_err(|e| ApiError::from(e).into_response())?;
    Ok(Json(ApiResponse::success()))
}

#[derive(serde::Deserialize)]
struct AskPathParams {
    id: String,
    #[serde(rename = "requestId")]
    request_id: String,
}

/// Dedicated answer channel for the structured question card (AskUserQuestion).
/// Body: `{answers:[{question, labels[]}]}` to answer, `{decline:true}` to
/// dismiss. Exactly one shape must be present — an empty answer set is
/// rejected rather than forwarded (claude silently drops unanswered questions
/// on an allow, so an "empty allow" is silent data loss).
async fn answer_ask(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(params): Path<AskPathParams>,
    body: Result<Json<aionui_api_types::AskAnswerRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    let Json(req) = body.map_err(ApiError::from)?;
    let answers = if req.decline {
        if !req.answers.is_empty() {
            return Err(ApiError::BadRequest(
                "decline and answers are mutually exclusive".into(),
            ));
        }
        None
    } else {
        if req.answers.is_empty() {
            return Err(ApiError::BadRequest(
                "answers must not be empty unless decline is true".into(),
            ));
        }
        if req.answers.iter().any(|a| a.question.trim().is_empty()) {
            return Err(ApiError::BadRequest("every answer must name its question".into()));
        }
        Some(req.answers)
    };
    state
        .service
        .answer_ask(&user.id, &params.id, &params.request_id, answers, &state.task_manager)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::success()))
}

async fn check_approval(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    Query(query): Query<ApprovalCheckQuery>,
) -> Result<Json<ApiResponse<ApprovalCheckResponse>>, ApiError> {
    if query.action.trim().is_empty() {
        return Err(ApiError::BadRequest("action must not be empty".into()));
    }

    let result = state
        .service
        .check_approval(
            &user.id,
            &id,
            &query.action,
            query.command_type.as_deref(),
            &state.task_manager,
        )
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(result)))
}

async fn active_count(
    State(state): State<ConversationRouterState>,
    Extension(user): Extension<CurrentUser>,
) -> Result<Json<ApiResponse<ActiveCountResponse>>, ApiError> {
    let count = state.service.active_count_for_user(&user.id).await?;
    Ok(Json(ApiResponse::ok(ActiveCountResponse { count })))
}

#[cfg(test)]
mod error_mapping_tests {
    use super::*;

    #[test]
    fn acp_startup_unknown_kind_and_unavailability_keep_generic_gateway_error() {
        use aionui_ai_agent::AcpError;

        let unknown = AcpError::OtherProtocolError {
            code: -33004,
            message: "/private/error".into(),
            data: Some(serde_json::json!({"kind":"unknown","limitBytes":104})),
        };
        for error in [unknown, AcpError::NotConnected] {
            let app = runtime_ensure_error(ConversationError::Acp(error));
            assert_eq!(app.status_code(), StatusCode::BAD_GATEWAY);
            assert_eq!(app.error_code(), "BAD_GATEWAY");
            assert_eq!(app.public_message(), "Upstream service unavailable.");
            assert_eq!(app.error_details(), None);
        }
    }

    #[test]
    fn acp_startup_keeps_the_existing_operation_refused_mapping() {
        let protocol_error = aionui_ai_agent::AcpError::ApplicationError {
            code: -32004,
            message: "The requested profile is unavailable".into(),
            data: Some(serde_json::json!({"kind":"profile_unavailable","profile":"fixture-profile"})),
        };
        let base = ApiError::from(ConversationError::Acp(protocol_error.clone()));
        let app = runtime_ensure_error(ConversationError::Acp(protocol_error));
        assert_eq!(app.status_code(), base.status_code());
        assert_eq!(app.error_code(), "USER_AGENT_OPERATION_REFUSED");
        assert_eq!(app.public_message(), base.public_message());
        assert_eq!(app.error_details(), base.error_details());
    }

    #[test]
    fn conversation_not_found_maps_to_app_not_found() {
        let app = ApiError::from(ConversationError::NotFound { id: "conv_1".into() });
        assert!(matches!(app, ApiError::NotFound(message) if message == "Conversation conv_1 not found"));
    }

    #[test]
    fn cross_account_reference_maps_to_stable_conflict_code() {
        let app = ApiError::from(ConversationError::Busy {
            reason: "CROSS_ACCOUNT_REFERENCE: acp_session conversation 'conv-1' belongs to another user".into(),
        });

        assert_eq!(app.status_code(), StatusCode::CONFLICT);
        assert_eq!(app.error_code(), "CROSS_ACCOUNT_REFERENCE");
    }

    #[test]
    fn conversation_archived_maps_to_app_conversation_archived() {
        let app = ApiError::from(ConversationError::Archived {
            id: "conv_1".into(),
            reason: "legacy runtime".into(),
        });
        assert!(matches!(app, ApiError::ConversationArchived(message) if message == "legacy runtime"));
    }

    #[test]
    fn message_not_found_maps_to_app_not_found() {
        let app = ApiError::from(ConversationError::MessageNotFound { id: "msg_1".into() });
        assert!(matches!(app, ApiError::NotFound(message) if message == "Message msg_1 not found"));
    }

    #[test]
    fn artifact_not_found_maps_to_app_not_found() {
        let app = ApiError::from(ConversationError::ArtifactNotFound {
            id: "artifact_1".into(),
        });
        assert!(matches!(app, ApiError::NotFound(message) if message == "Artifact artifact_1 not found"));
    }

    #[test]
    fn active_agent_not_found_maps_to_app_not_found() {
        let app = ApiError::from(ConversationError::ActiveAgentNotFound {
            conversation_id: "conv_1".into(),
        });
        assert!(matches!(app, ApiError::NotFound(message) if message == "No active agent for this conversation"));
    }

    #[test]
    fn conversation_api_error_compat_preserves_special_codes() {
        let app = ApiError::from(ConversationError::WorkspacePathRuntimeUnavailable {
            path: "/tmp/my project".into(),
        });
        assert!(matches!(
            app,
            ApiError::WorkspacePathRuntimeUnavailable(message) if message == "/tmp/my project"
        ));
    }

    #[test]
    fn openclaw_gateway_unreachable_maps_to_coded_bad_gateway() {
        let app = ApiError::from(ConversationError::OpenClawGatewayUnreachable {
            detail: "OpenClaw Gateway is not running or cannot be reached at 127.0.0.1:18789.".into(),
        });

        assert_eq!(app.status_code(), StatusCode::BAD_GATEWAY);
        assert_eq!(app.error_code(), "USER_AGENT_OPENCLAW_GATEWAY_UNREACHABLE");
        assert_eq!(app.public_message(), "OpenClaw Gateway is not reachable");
        let details = app.error_details().expect("details should be present");
        assert_eq!(details["backend"], "openclaw");
        assert_eq!(details["port"], 18789);
    }
}

#[cfg(test)]
mod route_shape_tests {
    /// axum builds its route trie eagerly, so an overlapping registration panics
    /// at construction, not at request time — `cargo check` would never catch it.
    /// `/messages/latest` deliberately sits before the `{messageId}` wildcard;
    /// this test is the guard that the pair stays registrable together.
    #[test]
    fn latest_message_route_coexists_with_the_message_id_wildcard() {
        let router: axum::Router<()> = axum::Router::new()
            .route(
                "/api/conversations/{id}/messages/latest",
                axum::routing::get(|| async { "latest" }),
            )
            .route(
                "/api/conversations/{id}/messages/{messageId}",
                axum::routing::get(|| async { "by-id" }),
            );
        let _ = router.into_make_service();
    }
}
