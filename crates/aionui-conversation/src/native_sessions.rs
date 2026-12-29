//! Sessions an agent stores outside Studio: listing them, and giving one a
//! conversation that continues it.
//!
//! The agent's own store stays the source of truth. A conversation only holds
//! the binding, and the first open replays the history from the agent.

use std::collections::HashSet;
use std::sync::Arc;

use aionui_ai_agent::{NativeSession, NativeSessionCatalog};
use aionui_api_types::{
    AssistantConversationRequest, ConversationResponse, CreateConversationRequest, NativeSessionListResponse,
    NativeSessionResponse,
};
use aionui_common::{AgentType, TimestampMs};
use aionui_db::ConversationRowUpdate;
use serde_json::json;
use tracing::warn;

use crate::chat_starter::ChatStarter;
use crate::error::ConversationError;
use crate::service::ConversationService;

/// The catalog and the lock that keeps one session from getting two conversations.
#[derive(Default)]
pub(crate) struct NativeSessions {
    catalog: std::sync::RwLock<Option<Arc<dyn NativeSessionCatalog>>>,
    opening: tokio::sync::Mutex<()>,
}

impl NativeSessions {
    fn catalog(&self) -> Option<Arc<dyn NativeSessionCatalog>> {
        self.catalog.read().ok().and_then(|guard| guard.clone())
    }
}

impl ConversationService {
    pub fn with_native_session_catalog(&self, catalog: Arc<dyn NativeSessionCatalog>) {
        if let Ok(mut guard) = self.native_sessions.catalog.write() {
            *guard = Some(catalog);
        }
    }

    /// The agent's sessions that no conversation of this user shows yet.
    #[tracing::instrument(skip_all, fields(user_id = %user_id))]
    pub async fn list_native_sessions(&self, user_id: &str) -> Result<NativeSessionListResponse, ConversationError> {
        let listed = match self.native_sessions.catalog() {
            Some(catalog) => catalog.list(user_id).await?,
            None => None,
        };
        let Some(listed) = listed else {
            return Ok(NativeSessionListResponse {
                supported: false,
                partial: false,
                sessions: Vec::new(),
            });
        };
        let ids: Vec<&str> = listed.sessions.iter().map(|session| session.id.as_str()).collect();
        let shown: HashSet<String> = self
            .acp_session_repo
            .conversations_for_sessions(user_id, &ids)
            .await?
            .into_iter()
            .map(|(session_id, _)| session_id)
            .collect();
        Ok(NativeSessionListResponse {
            supported: true,
            partial: listed.partial,
            sessions: listed
                .sessions
                .iter()
                .filter(|session| !shown.contains(&session.id))
                .map(|session| NativeSessionResponse {
                    session_id: session.id.clone(),
                    title: session.title.clone(),
                    workspace: session.workspace.clone(),
                    updated_at: activity(session).unwrap_or_default(),
                })
                .collect(),
        })
    }

    /// Give a listed session a conversation bound to it, or return the one it has.
    ///
    /// Nothing is read from the session here. Opening the conversation loads it
    /// like any saved session, so the agent's writer lock decides who may write.
    #[tracing::instrument(skip_all, fields(user_id = %user_id))]
    pub async fn open_native_session(
        &self,
        user_id: &str,
        session_id: &str,
    ) -> Result<ConversationResponse, ConversationError> {
        let _opening = self.native_sessions.opening.lock().await;
        let bound = self
            .acp_session_repo
            .conversations_for_sessions(user_id, &[session_id])
            .await?;
        if let Some((_, conversation_id)) = bound.first() {
            return self.get(user_id, conversation_id).await;
        }

        let not_found =
            || ConversationError::not_found_reason("NATIVE_SESSION_NOT_FOUND: the agent no longer lists this session");
        let catalog = self.native_sessions.catalog().ok_or_else(not_found)?;
        let session = catalog.find(user_id, session_id).await?.ok_or_else(not_found)?;

        let request = self
            .native_session_request(user_id, catalog.agent_id(), &session)
            .await?;
        let created = self.create_started_by(user_id, request, ChatStarter::Person).await?;
        if let Err(error) = self.bind_native_session(user_id, &created.id, &session).await {
            if let Err(cleanup) = self.delete(user_id, &created.id).await {
                warn!(conversation_id = %created.id, error = %cleanup, "Could not remove an unbound native session conversation");
            }
            return Err(error);
        }
        self.broadcast_list_changed(user_id, &created.id, "updated", created.source.as_ref());
        self.get(user_id, &created.id).await
    }

    /// The conversation a user would get by starting this agent in that folder.
    async fn native_session_request(
        &self,
        user_id: &str,
        agent_id: &str,
        session: &NativeSession,
    ) -> Result<CreateConversationRequest, ConversationError> {
        let assistant = match self.assistant_definition_repo() {
            Some(repo) => repo.get_by_source_ref_for_user(user_id, "generated", agent_id).await?,
            None => None,
        };
        let mut extra = json!({ "workspace": session.workspace });
        if assistant.is_none() {
            extra["agent_id"] = json!(agent_id);
        }
        Ok(CreateConversationRequest {
            r#type: Some(AgentType::Acp),
            name: Some(session.title.clone()).filter(|title| !title.is_empty()),
            model: None,
            assistant: assistant.map(|assistant| AssistantConversationRequest {
                id: assistant.assistant_id,
                locale: None,
                conversation_overrides: None,
            }),
            source: None,
            channel_chat_id: None,
            extra,
        })
    }

    async fn bind_native_session(
        &self,
        user_id: &str,
        conversation_id: &str,
        session: &NativeSession,
    ) -> Result<(), ConversationError> {
        if !self
            .acp_session_repo
            .update_session_id_for_user(user_id, conversation_id, &session.id)
            .await?
        {
            return Err(ConversationError::internal("The conversation has no ACP session row"));
        }
        // Sort it by when it was used, not by when Studio first showed it.
        let update = ConversationRowUpdate {
            updated_at: activity(session),
            ..Default::default()
        };
        self.conversation_repo.update(user_id, conversation_id, &update).await?;
        Ok(())
    }
}

fn activity(session: &NativeSession) -> Option<TimestampMs> {
    chrono::DateTime::parse_from_rfc3339(&session.updated_at)
        .ok()
        .map(|time| time.timestamp_millis())
}
