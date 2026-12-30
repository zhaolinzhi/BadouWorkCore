use std::sync::Arc;

use aionui_api_types::CreateConversationRequest;
use aionui_common::{AgentKillReason, AgentType, ProviderWithModel};
use aionui_conversation::ConversationService;
use aionui_db::IConversationRepository;
use aionui_db::models::MessageRow;
use aionui_subagent::{
    ParentRuntimeProfile, SubagentConversationCreateRequest, SubagentConversationCreateResult,
    SubagentConversationPort, SubagentError,
};
use async_trait::async_trait;
use tracing::debug;

use aionui_ai_agent::IWorkerTaskManager;

/// Conversation-side adapter for the subagent domain.
///
/// Mirrors the team domain's `TeamConversationAdapters`: the domain crate
/// owns the orchestration, this adapter owns the storage/runtime calls.
pub struct SubagentConversationAdapters {
    conversation_service: ConversationService,
    conversation_repo: Arc<dyn IConversationRepository>,
    task_manager: Arc<dyn IWorkerTaskManager>,
}

impl SubagentConversationAdapters {
    pub fn new(
        conversation_service: ConversationService,
        conversation_repo: Arc<dyn IConversationRepository>,
        task_manager: Arc<dyn IWorkerTaskManager>,
    ) -> Self {
        Self {
            conversation_service,
            conversation_repo,
            task_manager,
        }
    }

    async fn extra_of(&self, user_id: &str, conversation_id: &str) -> Result<serde_json::Value, SubagentError> {
        let row = self
            .conversation_repo
            .get(user_id, conversation_id)
            .await
            .map_err(|e| SubagentError::internal(format!("conversation lookup failed: {e}")))?
            .ok_or_else(|| SubagentError::NotFound(conversation_id.to_owned()))?;
        Ok(serde_json::from_str(&row.extra).unwrap_or(serde_json::Value::Null))
    }

    /// The conversation row's `model` column, decoded into a provider/model
    /// binding.
    ///
    /// aionrs resolves the provider from this binding; ACP rows leave the
    /// column empty (their model lives in `extra`). A malformed or missing
    /// binding yields `None` so the caller can decide the fallback.
    async fn conversation_model_binding(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> Result<Option<ProviderWithModel>, SubagentError> {
        let row = self
            .conversation_repo
            .get(user_id, conversation_id)
            .await
            .map_err(|e| SubagentError::internal(format!("conversation lookup failed: {e}")))?
            .ok_or_else(|| SubagentError::NotFound(conversation_id.to_owned()))?;
        let Some(raw) = row.model.as_deref().filter(|value| !value.trim().is_empty()) else {
            return Ok(None);
        };
        let parsed: ProviderWithModel = match serde_json::from_str(raw) {
            Ok(parsed) => parsed,
            Err(err) => {
                debug!(
                    conversation_id,
                    error = %err,
                    "subagent: parent model column is not a provider binding"
                );
                return Ok(None);
            }
        };
        Ok(Some(parsed))
    }
}

#[async_trait]
impl SubagentConversationPort for SubagentConversationAdapters {
    async fn create_subagent_conversation(
        &self,
        request: SubagentConversationCreateRequest,
    ) -> Result<SubagentConversationCreateResult, SubagentError> {
        let agent_type = agent_type_for_backend(&request.backend);
        let mut extra = request.extra;
        // ACP conversations carry the model in extra (same contract as the
        // team provisioning path); aionrs carries it top-level.
        let top_level_model = if agent_type == AgentType::Aionrs {
            if let Some(obj) = extra.as_object_mut() {
                obj.remove("provider_id");
                obj.remove("current_model_id");
            }
            // aionrs resolves the provider from the conversation row's `model`
            // column. The parent's binding must be inherited verbatim — the
            // backend slug ("aionrs") is NOT a provider id, and guessing one
            // makes the child's turn fail with "Provider not found".
            Some(request.provider.clone().unwrap_or_else(|| ProviderWithModel {
                provider_id: request.backend.clone(),
                model: request.model.clone(),
                use_model: None,
            }))
        } else {
            if let Some(obj) = extra.as_object_mut() {
                obj.insert(
                    "provider_id".to_owned(),
                    serde_json::Value::String(request.backend.clone()),
                );
                obj.insert(
                    "current_model_id".to_owned(),
                    serde_json::Value::String(request.model.clone()),
                );
            }
            None
        };

        let created = self
            .conversation_service
            .create(
                &request.user_id,
                CreateConversationRequest {
                    r#type: Some(agent_type),
                    name: Some(request.name),
                    model: top_level_model,
                    assistant: None,
                    source: None,
                    channel_chat_id: None,
                    extra,
                },
            )
            .await
            .map_err(|e| SubagentError::internal(format!("failed to create subagent conversation: {e}")))?;

        Ok(SubagentConversationCreateResult {
            conversation_id: created.id,
        })
    }

    async fn owner_user_id(&self, conversation_id: &str) -> Result<Option<String>, SubagentError> {
        self.conversation_repo
            .owner_user_id(conversation_id)
            .await
            .map_err(|e| SubagentError::internal(format!("owner lookup failed: {e}")))
    }

    async fn parent_runtime_profile(&self, conversation_id: &str) -> Result<ParentRuntimeProfile, SubagentError> {
        let Some(user_id) = self.owner_user_id(conversation_id).await? else {
            return Ok(ParentRuntimeProfile::default());
        };
        let extra = self.extra_of(&user_id, conversation_id).await?;
        // The provider binding lives in the conversation row's `model` column
        // (aionrs resolves its provider from there). ACP rows leave it empty
        // and carry the model in `extra` instead.
        let provider = self.conversation_model_binding(&user_id, conversation_id).await?;
        Ok(ParentRuntimeProfile {
            backend: extra
                .get("backend")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .unwrap_or_default(),
            model: extra
                .get("current_model_id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .unwrap_or_default(),
            workspace: extra
                .get("workspace")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .unwrap_or_default(),
            provider,
        })
    }

    async fn latest_assistant_text(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> Result<Option<String>, SubagentError> {
        let rows = self
            .conversation_repo
            .list_messages_page(
                user_id,
                conversation_id,
                &aionui_db::MessagePageParams {
                    limit: 50,
                    direction: aionui_db::MessagePageDirection::InitialLatest,
                },
            )
            .await
            .map_err(|e| SubagentError::internal(format!("message lookup failed: {e}")))?;

        // Walk backwards for the last visible assistant (left-position) text.
        for row in rows.items.iter().rev() {
            if row.position.as_deref() != Some("left") {
                continue;
            }
            if let Some(text) = extract_text(&row.content)
                && !text.trim().is_empty()
            {
                return Ok(Some(text));
            }
        }
        Ok(None)
    }

    async fn insert_projection_message(
        &self,
        user_id: &str,
        conversation_id: &str,
        msg_id: &str,
        content: serde_json::Value,
    ) -> Result<(), SubagentError> {
        let row = MessageRow {
            id: msg_id.to_owned(),
            conversation_id: conversation_id.to_owned(),
            msg_id: Some(msg_id.to_owned()),
            r#type: "text".into(),
            content: serde_json::to_string(&content)
                .map_err(|e| SubagentError::internal(format!("failed to serialize projection: {e}")))?,
            position: Some("left".into()),
            status: Some("finish".into()),
            hidden: false,
            created_at: aionui_common::now_ms(),
            backend_turn_id: None,
        };
        self.conversation_repo
            .insert_message(user_id, &row)
            .await
            .map_err(|e| SubagentError::internal(format!("failed to insert projection: {e}")))
    }

    async fn delete_conversation(&self, user_id: &str, conversation_id: &str) -> Result<(), SubagentError> {
        self.conversation_service
            .delete(user_id, conversation_id)
            .await
            .map_err(|e| SubagentError::internal(format!("failed to delete subagent conversation: {e}")))
    }

    async fn patch_extra(
        &self,
        user_id: &str,
        conversation_id: &str,
        patch: serde_json::Value,
    ) -> Result<(), SubagentError> {
        self.conversation_service
            .update_extra(user_id, conversation_id, patch)
            .await
            .map_err(|e| SubagentError::internal(format!("failed to patch conversation extra: {e}")))
    }

    async fn restart_runtime(&self, conversation_id: &str) -> Result<(), SubagentError> {
        // The MCP bridge is injected when the agent session is created, so a
        // running process must be replaced for the new tools to appear.
        self.task_manager.kill_and_wait(conversation_id, None).await;
        debug!(conversation_id, "subagent: runtime restarted for bridge injection");
        Ok(())
    }

    async fn kill_child_runtime(&self, conversation_id: &str) {
        // Same teardown as the task manager's own delete hook; kill is
        // idempotent, so a child already being deleted cascades harmlessly.
        self.task_manager
            .kill_and_wait(conversation_id, Some(AgentKillReason::ConversationDeleted))
            .await;
        debug!(conversation_id, "subagent: child runtime killed after parent deletion");
    }

    async fn subagent_enabled(&self, conversation_id: &str) -> Result<bool, SubagentError> {
        let Some(user_id) = self.owner_user_id(conversation_id).await? else {
            return Ok(false);
        };
        let extra = self.extra_of(&user_id, conversation_id).await?;
        Ok(extra.get("subagent_enabled").and_then(serde_json::Value::as_bool) == Some(true))
    }

    async fn subagent_stdio_config(
        &self,
        conversation_id: &str,
    ) -> Result<Option<aionui_api_types::SubagentMcpStdioConfig>, SubagentError> {
        let Some(user_id) = self.owner_user_id(conversation_id).await? else {
            return Ok(None);
        };
        let extra = self.extra_of(&user_id, conversation_id).await?;
        let Some(value) = extra.get("subagent_mcp_stdio_config") else {
            return Ok(None);
        };
        if value.is_null() {
            return Ok(None);
        }
        // A malformed persisted config is treated as "no config" so the
        // caller re-persists a fresh one instead of trusting garbage.
        Ok(serde_json::from_value(value.clone()).ok())
    }

    async fn projected_subagent_states(
        &self,
        conversation_id: &str,
    ) -> Result<Vec<aionui_subagent::ProjectedSubagentState>, SubagentError> {
        let Some(user_id) = self.owner_user_id(conversation_id).await? else {
            return Ok(Vec::new());
        };
        let rows = self
            .conversation_repo
            .list_messages_page(
                &user_id,
                conversation_id,
                &aionui_db::MessagePageParams {
                    limit: 200,
                    direction: aionui_db::MessagePageDirection::InitialLatest,
                },
            )
            .await
            .map_err(|e| SubagentError::internal(format!("message lookup failed: {e}")))?;

        // Keep the LAST projection per subagent: the newest bubble carries the
        // current status.
        let mut latest: std::collections::HashMap<String, aionui_subagent::ProjectedSubagentState> =
            std::collections::HashMap::new();
        for row in rows.items.iter() {
            let Ok(content) = serde_json::from_str::<serde_json::Value>(&row.content) else {
                continue;
            };
            let Some(status) = aionui_subagent::status_from_projection_content(&content) else {
                continue;
            };
            let Some(subagent_id) = content
                .get("subagent_id")
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
            else {
                continue;
            };
            let name = content
                .get("subagent_name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(subagent_id)
                .to_owned();
            let title = content
                .get("subagent_title")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(&name)
                .to_owned();
            latest.insert(
                subagent_id.to_owned(),
                aionui_subagent::ProjectedSubagentState {
                    subagent_id: subagent_id.to_owned(),
                    name,
                    title,
                    status,
                },
            );
        }
        Ok(latest.into_values().collect())
    }
}

/// Extract the plain text of a message's content JSON.
fn extract_text(content: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(content).ok()?;
    value
        .get("content")
        .and_then(|c| match c {
            serde_json::Value::String(text) => Some(text.clone()),
            serde_json::Value::Array(parts) => {
                let mut buffer = String::new();
                for part in parts {
                    if let Some(text) = part.get("text").and_then(serde_json::Value::as_str) {
                        buffer.push_str(text);
                    }
                }
                (!buffer.is_empty()).then_some(buffer)
            }
            _ => None,
        })
        .or_else(|| value.as_str().map(str::to_owned))
}

/// Runtime `AgentType` for a backend slug.
fn agent_type_for_backend(backend: &str) -> AgentType {
    serde_json::from_value::<AgentType>(serde_json::Value::String(backend.to_owned())).unwrap_or(AgentType::Acp)
}
