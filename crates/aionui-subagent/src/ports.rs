use async_trait::async_trait;

use aionui_common::ProviderWithModel;

use crate::error::SubagentError;

/// Request to create a subagent child conversation.
#[derive(Debug, Clone)]
pub struct SubagentConversationCreateRequest {
    pub user_id: String,
    /// Child conversation display name (usually the subagent name).
    pub name: String,
    /// Runtime backend slug inherited from the parent (e.g. `claude`).
    pub backend: String,
    /// Full-auto session mode resolved for the backend.
    pub session_mode: String,
    /// Model id inherited from the parent conversation.
    pub model: String,
    /// The parent's resolved provider/model binding.
    ///
    /// Required for aionrs: it resolves the provider from the conversation
    /// row's `model` column, so the backend slug is NOT a provider id.
    /// `None` for ACP backends (they carry the model in `extra`).
    pub provider: Option<ProviderWithModel>,
    /// Workspace path inherited from the parent conversation.
    pub workspace: String,
    /// `conversation.extra` payload (subagent binding marker + seeds).
    pub extra: serde_json::Value,
}

/// Result of creating a subagent child conversation.
pub struct SubagentConversationCreateResult {
    pub conversation_id: String,
}

/// Conversation-side operations the subagent runtime needs.
///
/// Implemented in `aionui-app` (`subagent_conversation_adapters.rs`) against
/// `ConversationService` / repositories, mirroring the team domain's
/// `TeamConversationProvisioningPort` pattern.
#[async_trait]
pub trait SubagentConversationPort: Send + Sync {
    /// Create the child conversation row (and resolve its workspace).
    async fn create_subagent_conversation(
        &self,
        request: SubagentConversationCreateRequest,
    ) -> Result<SubagentConversationCreateResult, SubagentError>;

    /// Parent conversation's owner user id.
    async fn owner_user_id(&self, conversation_id: &str) -> Result<Option<String>, SubagentError>;

    /// Parent conversation runtime facts needed to spawn children:
    /// `(backend, model, workspace)`. Empty strings mean "not recorded".
    async fn parent_runtime_profile(&self, conversation_id: &str) -> Result<ParentRuntimeProfile, SubagentError>;

    /// Latest visible message content of a conversation (text JSON).
    /// Used to project the subagent's final answer back to the parent.
    async fn latest_assistant_text(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> Result<Option<String>, SubagentError>;

    /// Persist a projection bubble into the parent conversation.
    async fn insert_projection_message(
        &self,
        user_id: &str,
        conversation_id: &str,
        msg_id: &str,
        content: serde_json::Value,
    ) -> Result<(), SubagentError>;

    /// Delete a child conversation (cleanup after terminal state).
    async fn delete_conversation(&self, user_id: &str, conversation_id: &str) -> Result<(), SubagentError>;

    /// Merge a patch into the conversation's `extra` (enable/disable the
    /// subagent bridge).
    async fn patch_extra(
        &self,
        user_id: &str,
        conversation_id: &str,
        patch: serde_json::Value,
    ) -> Result<(), SubagentError>;

    /// Restart the conversation's agent runtime so the next turn picks up a
    /// changed MCP configuration (the bridge is injected at session build).
    async fn restart_runtime(&self, conversation_id: &str) -> Result<(), SubagentError>;

    /// Kill a child conversation's agent runtime without touching its row.
    ///
    /// Used when the PARENT conversation is deleted: the child row is cleaned
    /// up by the conversation delete cascade, but its running agent process
    /// must be torn down here so it cannot outlive the parent.
    async fn kill_child_runtime(&self, conversation_id: &str);

    /// Whether the conversation currently has the subagent capability enabled
    /// (`extra.subagent_enabled`).
    async fn subagent_enabled(&self, conversation_id: &str) -> Result<bool, SubagentError>;

    /// The persisted subagent MCP stdio config of a conversation
    /// (`extra.subagent_mcp_stdio_config`).
    ///
    /// Used to detect a STALE config: the per-parent MCP server lives in
    /// memory only, so after a backend restart the persisted port/token point
    /// at a dead listener while the conversation still claims to be enabled.
    async fn subagent_stdio_config(
        &self,
        conversation_id: &str,
    ) -> Result<Option<aionui_api_types::SubagentMcpStdioConfig>, SubagentError>;

    /// Subagent states persisted as projection bubbles in the parent
    /// conversation. Used to rebuild the roster after a backend restart (the
    /// in-memory registry does not survive one).
    async fn projected_subagent_states(
        &self,
        conversation_id: &str,
    ) -> Result<Vec<ProjectedSubagentState>, SubagentError>;
}

/// A subagent state recovered from a persisted projection bubble.
#[derive(Debug, Clone)]
pub struct ProjectedSubagentState {
    pub subagent_id: String,
    pub name: String,
    /// Short display title persisted alongside the projection.
    pub title: String,
    pub status: aionui_api_types::SubagentStatus,
}

/// Runtime facts inherited from the parent conversation when spawning.
#[derive(Debug, Clone, Default)]
pub struct ParentRuntimeProfile {
    pub backend: String,
    pub model: String,
    pub workspace: String,
    /// The parent's resolved provider/model binding (the conversation row's
    /// `model` column).
    ///
    /// aionrs resolves its provider from THIS binding — `backend` is only a
    /// runtime slug (`aionrs`), never a provider id, so a child spawned
    /// without the binding fails with "Provider not found".
    pub provider: Option<ProviderWithModel>,
}
