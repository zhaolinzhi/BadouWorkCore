//! Shared test doubles for the subagent integration tests.

use std::sync::Arc;

use aionui_ai_agent::{AgentError, IWorkerTaskManager};
use aionui_common::{AgentKillReason, TimestampMs};
use aionui_conversation::skill_resolver::{ResolvedAgentSkill, SkillResolver};
use aionui_subagent::{
    ParentRuntimeProfile, SubagentConversationCreateRequest, SubagentConversationCreateResult,
    SubagentConversationPort, SubagentError,
};
use async_trait::async_trait;

/// In-memory conversation port for integration tests.
#[derive(Default)]
pub struct InMemoryConversationPort {
    pub conversations: tokio::sync::Mutex<std::collections::HashMap<String, TestParent>>,
    pub projections: tokio::sync::Mutex<Vec<(String, String, serde_json::Value)>>,
    /// Child conversations whose runtime was killed (assertion hook for the
    /// parent-delete cascade).
    pub killed_children: tokio::sync::Mutex<Vec<String>>,
}

#[derive(Clone)]
pub struct TestParent {
    pub owner_user_id: String,
    pub backend: String,
    pub model: String,
    pub workspace: String,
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
            TestParent {
                owner_user_id: owner_user_id.to_owned(),
                backend: backend.to_owned(),
                model: model.to_owned(),
                workspace: workspace.to_owned(),
                provider: None,
            },
        );
    }
}

#[async_trait]
impl SubagentConversationPort for InMemoryConversationPort {
    async fn create_subagent_conversation(
        &self,
        request: SubagentConversationCreateRequest,
    ) -> Result<SubagentConversationCreateResult, SubagentError> {
        let conversation_id = format!("conv-child-{}", aionui_common::generate_id());
        self.conversations.lock().await.insert(
            conversation_id.clone(),
            TestParent {
                owner_user_id: request.user_id,
                backend: request.backend,
                model: request.model,
                workspace: request.workspace,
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
        _conversation_id: &str,
        _patch: serde_json::Value,
    ) -> Result<(), SubagentError> {
        Ok(())
    }

    async fn restart_runtime(&self, _conversation_id: &str) -> Result<(), SubagentError> {
        Ok(())
    }

    async fn kill_child_runtime(&self, conversation_id: &str) {
        self.killed_children.lock().await.push(conversation_id.to_owned());
    }

    async fn subagent_enabled(&self, _conversation_id: &str) -> Result<bool, SubagentError> {
        Ok(false)
    }

    async fn subagent_stdio_config(
        &self,
        _conversation_id: &str,
    ) -> Result<Option<aionui_api_types::SubagentMcpStdioConfig>, SubagentError> {
        Ok(None)
    }

    async fn projected_subagent_states(
        &self,
        _conversation_id: &str,
    ) -> Result<Vec<aionui_subagent::ProjectedSubagentState>, SubagentError> {
        Ok(Vec::new())
    }
}

/// `IWorkerTaskManager` stub: no real agent process is ever spawned.
pub struct NoopTaskManager;

#[async_trait]
impl IWorkerTaskManager for NoopTaskManager {
    fn get_task(&self, _conversation_id: &str) -> Option<aionui_ai_agent::AgentInstance> {
        None
    }

    async fn get_or_build_task(
        &self,
        _conversation_id: &str,
        _options: aionui_ai_agent::types::BuildTaskOptions,
    ) -> Result<aionui_ai_agent::AgentInstance, AgentError> {
        Err(AgentError::internal("noop task manager (integration test)"))
    }

    fn kill(&self, _conversation_id: &str, _reason: Option<AgentKillReason>) -> Result<(), AgentError> {
        Ok(())
    }

    fn kill_and_wait(
        &self,
        _conversation_id: &str,
        _reason: Option<AgentKillReason>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(std::future::ready(()))
    }

    async fn clear(&self) {}

    fn active_count(&self) -> usize {
        0
    }

    fn collect_idle(&self, _idle_threshold_ms: TimestampMs) -> Vec<String> {
        Vec::new()
    }
}

/// No-op skill resolver.
pub struct EmptySkillResolver;

#[async_trait]
impl SkillResolver for EmptySkillResolver {
    async fn auto_inject_names(&self) -> Vec<String> {
        Vec::new()
    }
    async fn resolve_skills(&self, _names: &[String]) -> Vec<ResolvedAgentSkill> {
        Vec::new()
    }
    async fn link_workspace_skills(
        &self,
        _workspace: &std::path::Path,
        _rel_dirs: &[&str],
        _skills: &[ResolvedAgentSkill],
    ) -> usize {
        0
    }
}

/// Convenience: the shared broadcaster type used by the service.
pub fn broadcaster() -> Arc<aionui_realtime::BroadcastEventBus> {
    Arc::new(aionui_realtime::BroadcastEventBus::new(64))
}
