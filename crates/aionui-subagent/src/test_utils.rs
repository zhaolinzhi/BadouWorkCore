//! Test harness for `aionui-subagent`: in-memory conversation port, no real
//! CLI processes. Unit tests exercise registry/validation/MCP logic here;
//! turn-execution behaviour is covered by integration tests that stub the
//! conversation service at the boundary they need.

use std::sync::Arc;

use aionui_conversation::skill_resolver::SkillResolver;
use async_trait::async_trait;

use crate::error::SubagentError;
use crate::events::SubagentEventEmitter;
use crate::ports::{
    ParentRuntimeProfile, SubagentConversationCreateRequest, SubagentConversationCreateResult, SubagentConversationPort,
};
use crate::service::SubagentService;

/// In-memory conversation port for unit tests.
#[derive(Default)]
pub struct InMemoryConversationPort {
    pub conversations: tokio::sync::Mutex<std::collections::HashMap<String, InMemoryConversation>>,
    pub projections: tokio::sync::Mutex<Vec<(String, String, serde_json::Value)>>,
    /// Child conversations whose runtime was killed (assertion hook for the
    /// parent-delete cascade).
    pub killed_children: tokio::sync::Mutex<Vec<String>>,
    /// Extra patches applied to a conversation (assertion hook for the
    /// bridge-config re-persist).
    pub extra_patches: tokio::sync::Mutex<Vec<(String, serde_json::Value)>>,
    /// Create requests issued for child conversations (assertion hook for the
    /// provider binding inherited from the parent).
    pub create_requests: tokio::sync::Mutex<Vec<crate::ports::SubagentConversationCreateRequest>>,
}

#[derive(Clone)]
pub struct InMemoryConversation {
    pub owner_user_id: String,
    pub backend: String,
    pub model: String,
    pub workspace: String,
    /// Mirrors `extra.subagent_enabled`.
    pub subagent_enabled: bool,
    /// Mirrors `extra.subagent_mcp_stdio_config`.
    pub persisted_stdio_config: Option<aionui_api_types::SubagentMcpStdioConfig>,
    /// Mirrors the conversation row's `model` column (provider binding).
    pub provider: Option<aionui_common::ProviderWithModel>,
}

impl InMemoryConversationPort {
    pub async fn insert_conversation(
        &self,
        conversation_id: &str,
        owner_user_id: &str,
        backend: &str,
        model: &str,
        workspace: &str,
    ) {
        self.conversations.lock().await.insert(
            conversation_id.to_owned(),
            InMemoryConversation {
                owner_user_id: owner_user_id.to_owned(),
                backend: backend.to_owned(),
                model: model.to_owned(),
                workspace: workspace.to_owned(),
                subagent_enabled: false,
                persisted_stdio_config: None,
                provider: None,
            },
        );
    }

    /// Set a conversation's subagent capability state — used by the
    /// bridge-config repair tests.
    pub async fn set_subagent_state(
        &self,
        conversation_id: &str,
        subagent_enabled: bool,
        persisted_stdio_config: Option<aionui_api_types::SubagentMcpStdioConfig>,
    ) {
        let mut guard = self.conversations.lock().await;
        if let Some(row) = guard.get_mut(conversation_id) {
            row.subagent_enabled = subagent_enabled;
            row.persisted_stdio_config = persisted_stdio_config;
        }
    }
}

#[async_trait]
impl SubagentConversationPort for InMemoryConversationPort {
    async fn create_subagent_conversation(
        &self,
        request: SubagentConversationCreateRequest,
    ) -> Result<SubagentConversationCreateResult, SubagentError> {
        let conversation_id = aionui_common::generate_id();
        self.create_requests.lock().await.push(request.clone());
        self.conversations.lock().await.insert(
            conversation_id.clone(),
            InMemoryConversation {
                owner_user_id: request.user_id,
                backend: request.backend,
                model: request.model,
                workspace: request.workspace,
                subagent_enabled: false,
                persisted_stdio_config: None,
                provider: request.provider,
            },
        );
        Ok(SubagentConversationCreateResult { conversation_id })
    }

    async fn owner_user_id(&self, conversation_id: &str) -> Result<Option<String>, SubagentError> {
        Ok(self
            .conversations
            .lock()
            .await
            .get(conversation_id)
            .map(|row| row.owner_user_id.clone()))
    }

    async fn parent_runtime_profile(&self, conversation_id: &str) -> Result<ParentRuntimeProfile, SubagentError> {
        Ok(self
            .conversations
            .lock()
            .await
            .get(conversation_id)
            .map(|row| ParentRuntimeProfile {
                backend: row.backend.clone(),
                model: row.model.clone(),
                workspace: row.workspace.clone(),
                provider: row.provider.clone(),
            })
            .unwrap_or_default())
    }

    async fn latest_assistant_text(
        &self,
        _user_id: &str,
        _conversation_id: &str,
    ) -> Result<Option<String>, SubagentError> {
        Ok(Some("final answer".into()))
    }

    async fn insert_projection_message(
        &self,
        user_id: &str,
        conversation_id: &str,
        _msg_id: &str,
        content: serde_json::Value,
    ) -> Result<(), SubagentError> {
        self.projections
            .lock()
            .await
            .push((user_id.to_owned(), conversation_id.to_owned(), content));
        Ok(())
    }

    async fn delete_conversation(&self, _user_id: &str, conversation_id: &str) -> Result<(), SubagentError> {
        self.conversations.lock().await.remove(conversation_id);
        Ok(())
    }

    async fn patch_extra(
        &self,
        _user_id: &str,
        conversation_id: &str,
        patch: serde_json::Value,
    ) -> Result<(), SubagentError> {
        self.extra_patches
            .lock()
            .await
            .push((conversation_id.to_owned(), patch.clone()));
        let mut guard = self.conversations.lock().await;
        let Some(row) = guard.get_mut(conversation_id) else {
            return Ok(());
        };
        if let Some(enabled) = patch.get("subagent_enabled").and_then(serde_json::Value::as_bool) {
            row.subagent_enabled = enabled;
        }
        if let Some(value) = patch.get("subagent_mcp_stdio_config") {
            row.persisted_stdio_config = if value.is_null() {
                None
            } else {
                serde_json::from_value(value.clone()).ok()
            };
        }
        Ok(())
    }

    async fn restart_runtime(&self, _conversation_id: &str) -> Result<(), SubagentError> {
        Ok(())
    }

    async fn kill_child_runtime(&self, conversation_id: &str) {
        self.killed_children.lock().await.push(conversation_id.to_owned());
    }

    async fn subagent_enabled(&self, conversation_id: &str) -> Result<bool, SubagentError> {
        Ok(self
            .conversations
            .lock()
            .await
            .get(conversation_id)
            .map(|row| row.subagent_enabled)
            .unwrap_or(false))
    }

    async fn subagent_stdio_config(
        &self,
        conversation_id: &str,
    ) -> Result<Option<aionui_api_types::SubagentMcpStdioConfig>, SubagentError> {
        Ok(self
            .conversations
            .lock()
            .await
            .get(conversation_id)
            .and_then(|row| row.persisted_stdio_config.clone()))
    }

    async fn projected_subagent_states(
        &self,
        _conversation_id: &str,
    ) -> Result<Vec<crate::ProjectedSubagentState>, SubagentError> {
        Ok(Vec::new())
    }
}

/// No-op skill resolver for unit tests.
struct EmptySkillResolver;

#[async_trait]
impl SkillResolver for EmptySkillResolver {
    async fn auto_inject_names(&self) -> Vec<String> {
        Vec::new()
    }
    async fn resolve_skills(&self, _names: &[String]) -> Vec<aionui_conversation::skill_resolver::ResolvedAgentSkill> {
        Vec::new()
    }
    async fn load_skill_bodies(&self, _names: &[String]) -> Vec<aionui_conversation::skill_resolver::LoadedAgentSkill> {
        Vec::new()
    }
    async fn link_workspace_skills(
        &self,
        _workspace: &std::path::Path,
        _rel_dirs: &[&str],
        _skills: &[aionui_conversation::skill_resolver::ResolvedAgentSkill],
    ) -> usize {
        0
    }
}

/// Build a service backed by the in-memory port and an inert task manager.
///
/// The `ConversationService` is constructed with real in-memory repositories
/// so the struct is fully functional; tests that drive `spawn` should not
/// assert on turn completion (no real CLI exists — the background task fails
/// fast through `run_agent_turn`'s error path and finalizes as `failed`).
///
/// Async because the in-memory DB init is async; call from `#[tokio::test]`
/// contexts (a sync helper here cannot await without a multi-thread runtime).
pub async fn build_test_service(port: Arc<InMemoryConversationPort>) -> SubagentService {
    let broadcaster = Arc::new(aionui_realtime::BroadcastEventBus::new(64));
    let database = aionui_db::init_database_memory()
        .await
        .expect("in-memory test database");
    let pool = database.pool().clone();
    let repo = Arc::new(aionui_db::SqliteConversationRepository::new(pool.clone()));
    let metadata_repo = Arc::new(aionui_db::SqliteAgentMetadataRepository::new(pool.clone()));
    let acp_repo = Arc::new(aionui_db::SqliteAcpSessionRepository::new(pool));
    let task_manager: Arc<dyn aionui_ai_agent::IWorkerTaskManager> = Arc::new(NoopTaskManager);
    let conversation_service = aionui_conversation::ConversationService::new(
        std::env::temp_dir().join("aionui-subagent-tests"),
        broadcaster.clone(),
        Arc::new(EmptySkillResolver),
        task_manager,
        repo,
        metadata_repo,
        acp_repo,
    );
    SubagentService::new(
        conversation_service,
        port,
        SubagentEventEmitter::new(broadcaster),
        "/usr/bin/aioncore-test".into(),
    )
}

/// `IWorkerTaskManager` stub that errors on every build and reports zero
/// active tasks — enough to construct a `ConversationService` in unit tests.
struct NoopTaskManager;

#[async_trait]
impl aionui_ai_agent::IWorkerTaskManager for NoopTaskManager {
    fn get_task(&self, _conversation_id: &str) -> Option<aionui_ai_agent::AgentInstance> {
        None
    }

    async fn get_or_build_task(
        &self,
        _conversation_id: &str,
        _options: aionui_ai_agent::types::BuildTaskOptions,
    ) -> Result<aionui_ai_agent::AgentInstance, aionui_ai_agent::AgentError> {
        Err(aionui_ai_agent::AgentError::Internal(
            "noop task manager (unit test)".into(),
        ))
    }

    fn kill(
        &self,
        _conversation_id: &str,
        _reason: Option<aionui_common::AgentKillReason>,
    ) -> Result<(), aionui_ai_agent::AgentError> {
        Ok(())
    }

    fn kill_and_wait(
        &self,
        _conversation_id: &str,
        _reason: Option<aionui_common::AgentKillReason>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(std::future::ready(()))
    }

    async fn clear(&self) {}

    fn active_count(&self) -> usize {
        0
    }

    fn collect_idle(&self, _idle_threshold_ms: aionui_common::TimestampMs) -> Vec<String> {
        Vec::new()
    }
}
