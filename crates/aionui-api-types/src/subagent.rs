//! Conversation-level subagent runtime types.
//!
//! A subagent is a conversation spawned BY another conversation (the parent)
//! through the `subagent_*` MCP tool surface. The binding is persisted in the
//! child conversation's `extra` (`parentConversationId` marker), mirroring the
//! team binding pattern but deliberately simpler: no roster, no mailbox, no
//! run state machine — spawn → run one turn → project the result back into the
//! parent conversation.

use serde::{Deserialize, Serialize};

/// Fixed wire-level MCP server name for the subagent stdio bridge.
///
/// The wire-level tool name is `mcp__<server_name>__<tool>`; Anthropic caps
/// total tool names at 64 chars (see the ELECTRON-1JY regression test in
/// `team_mcp.rs`). `aionui-subagent` keeps the longest tool name below the
/// bound via `subagent_tool_names_stay_within_anthropic_64_char_limit`.
pub const SUBAGENT_MCP_SERVER_NAME: &str = "aionui-subagent";

/// Guidance injected into the agent's own instructions when the conversation
/// has the subagent bridge available.
///
/// Without it the model sees three MCP tools with neutral descriptions and
/// keeps doing everything itself — the tools were connected, but never called.
/// Telling the agent WHEN to delegate is what turns them into an actual
/// capability.
///
/// Injected into:
/// - the aionrs system prompt (`custom_prompt`), and
/// - the ACP first-message `[Assistant Rules]` block.
pub const SUBAGENT_DELEGATION_INSTRUCTIONS: &str = "\
[Subagent delegation]
This conversation can delegate independent pieces of work to background subagents.
- Use the `subagent_spawn` MCP tool whenever the request contains two or more independent parts (several files or modules, research plus implementation, several parallel questions). Prefer delegating over doing everything yourself.
- `subagent_spawn` takes:
  - `task` (required): a self-contained brief — the goal, every piece of context or path the subagent needs, and the acceptance criteria. The subagent sees nothing else.
  - `title` (optional): a short human-readable summary of at most 40 characters, in the user's language. It is shown in the user's task list.
  - `name` (optional): a display name for the subagent.
- The call returns immediately with a subagent id. Call `subagent_wait` (with no argument it waits for every subagent) to collect the results, then summarize them for the user.
- `subagent_wait` returns each subagent's final output in its `result` field. Once every subagent is in a terminal state, the delegation is over: consolidate the returned results into one final answer for the user and end your turn. Do not start more tool calls, do not redo the delegated work yourself, and do not spawn further subagents for it.
- Keep single trivial steps yourself; delegate only work that genuinely benefits from parallelism.";

/// Stdio connection config for the subagent session MCP server.
///
/// Persisted in the PARENT conversation's `extra` under
/// `subagent_mcp_stdio_config`. Routing happens via the per-parent TCP port +
/// auth token (same shape as the team bridge), so no id is embedded in the
/// wire-level server name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentMcpStdioConfig {
    pub parent_conversation_id: String,
    pub port: u16,
    pub token: String,
    /// Absolute path of the `aioncore` binary that runs the stdio bridge.
    pub binary_path: String,
}

impl SubagentMcpStdioConfig {
    /// env key the stdio bridge reads to learn the backend TCP port.
    pub const ENV_PORT: &'static str = "SUBAGENT_MCP_PORT";
    /// env key the stdio bridge reads to learn the auth token.
    pub const ENV_TOKEN: &'static str = "SUBAGENT_MCP_TOKEN";
    /// env key the stdio bridge reads to learn which parent conversation it
    /// represents.
    pub const ENV_PARENT_ID: &'static str = "SUBAGENT_PARENT_CONVERSATION_ID";
}

// ---------------------------------------------------------------------------
// Persisted conversation.extra contract
// ---------------------------------------------------------------------------

/// Typed subagent binding decoded from a subagent-owned conversation's `extra`.
///
/// `parent_conversation_id` is the ownership marker. A subagent conversation
/// is driven exclusively by its parent agent's turn — the ordinary user-facing
/// conversation APIs reject it (gateway), but it stays viewable and forkable
/// like any other conversation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubagentSessionBinding {
    pub parent_conversation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<SubagentMcpRuntimeConfig>,
}

impl SubagentSessionBinding {
    pub fn from_extra_value(extra: &serde_json::Value) -> Result<Option<Self>, serde_json::Error> {
        let Some(parent_conversation_id) = subagent_extra_string_field(extra, "parentConversationId") else {
            return Ok(None);
        };

        let mcp = match extra.get("subagent_mcp_stdio_config").cloned() {
            Some(value) if !value.is_null() => Some(SubagentMcpRuntimeConfig {
                stdio: serde_json::from_value(value)?,
            }),
            _ => None,
        };

        Ok(Some(Self {
            parent_conversation_id,
            backend: subagent_extra_string_field(extra, "backend"),
            session_mode: subagent_extra_string_field(extra, "session_mode"),
            current_model_id: subagent_extra_string_field(extra, "current_model_id"),
            mcp,
        }))
    }

    /// Cheap marker check used by conversation-service gates: returns the
    /// parent id when the extra carries the subagent marker, else `None`.
    pub fn parent_marker_from_extra_str(extra: &str) -> Option<String> {
        let value: serde_json::Value = serde_json::from_str(extra).ok()?;
        subagent_extra_string_field(&value, "parentConversationId")
    }
}

fn subagent_extra_string_field(extra: &serde_json::Value, key: &str) -> Option<String> {
    extra
        .get(key)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
}

/// Typed subagent MCP runtime configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubagentMcpRuntimeConfig {
    pub stdio: SubagentMcpStdioConfig,
}

// ---------------------------------------------------------------------------
// Runtime status (WS events + HTTP)
// ---------------------------------------------------------------------------

/// Lifecycle status of a subagent task, as carried by WS events and the
/// roster endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    /// Conversation created; runtime attach + first turn not started yet.
    Starting,
    /// The subagent's agent turn is running.
    Running,
    /// Turn finished successfully; result projected into the parent.
    Completed,
    /// Turn failed or errored; error projected into the parent.
    Failed,
    /// Cancelled through the cancel endpoint while running.
    Cancelled,
}

/// One subagent entry in the parent's roster.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentItem {
    pub subagent_id: String,
    pub parent_conversation_id: String,
    pub conversation_id: String,
    pub name: String,
    /// Short display title (may equal `task` when the parent agent did not
    /// supply one).
    #[serde(default)]
    pub title: String,
    /// The spawn task description (what the parent asked for).
    pub task: String,
    pub status: SubagentStatus,
    /// Last known error message (failed/cancelled only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The subagent's final output (completed only).
    ///
    /// This is what the parent agent needs to summarize the delegated work:
    /// without it `subagent_wait` only reports that a task finished, not what
    /// it found, and the parent has no material to consolidate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    pub created_at: aionui_common::TimestampMs,
    pub updated_at: aionui_common::TimestampMs,
}

/// WS event payload: a subagent's status transitioned.
///
/// Event name: `subagent.statusChanged`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentStatusChangedPayload {
    pub user_id: String,
    pub parent_conversation_id: String,
    pub subagent_id: String,
    pub conversation_id: String,
    pub name: String,
    /// Short display title for the task.
    #[serde(default)]
    pub title: String,
    pub status: SubagentStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// WS event payload: a subagent task was accepted and is starting.
///
/// Event name: `subagent.spawned`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentSpawnedPayload {
    pub user_id: String,
    pub parent_conversation_id: String,
    pub subagent_id: String,
    pub conversation_id: String,
    pub name: String,
    /// Short display title for the task.
    pub title: String,
    pub task: String,
    pub created_at: aionui_common::TimestampMs,
}

// ---------------------------------------------------------------------------
// HTTP DTOs
// ---------------------------------------------------------------------------

/// Response for `GET /api/conversations/{id}/subagents`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentListResponse {
    pub parent_conversation_id: String,
    /// Whether the conversation's agent currently has the `subagent_*` tools.
    pub enabled: bool,
    pub subagents: Vec<SubagentItem>,
    /// Guidance for the model that called the tool, e.g. what to do once
    /// every subagent reached a terminal state (consolidate and end the
    /// turn) or on a wait timeout. `None` for plain roster listings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Response for `POST /api/conversations/{id}/subagents/{subagentId}/cancel`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentCancelResponse {
    pub subagent_id: String,
    pub status: SubagentStatus,
}

/// Response for the subagent enable/disable endpoints.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentEnableResponse {
    pub parent_conversation_id: String,
    pub enabled: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_roundtrip_preserves_all_fields() {
        let cfg = SubagentMcpStdioConfig {
            parent_conversation_id: "conv-1".into(),
            port: 54321,
            token: "tok-abc".into(),
            binary_path: "/usr/bin/aioncore".into(),
        };
        let json = serde_json::to_string(&cfg).unwrap();
        let parsed: SubagentMcpStdioConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg, parsed);
    }

    /// The delegation instructions must tell the model to STOP once the
    /// delegated work is done. Without this the parent agent keeps
    /// executing follow-up work (or ends without any summary) after the
    /// subagents completed — the observed failure mode.
    #[test]
    fn delegation_instructions_require_a_consolidated_final_answer() {
        let instructions = SUBAGENT_DELEGATION_INSTRUCTIONS;
        assert!(
            instructions.contains("subagent_wait"),
            "the model must be told to collect the results: {instructions}"
        );
        assert!(
            instructions.contains("consolidate"),
            "the model must be told to consolidate the results: {instructions}"
        );
        assert!(
            instructions.contains("end your turn"),
            "the model must be told to end its turn: {instructions}"
        );
    }

    /// Mirror of the team-side 64-char regression (ELECTRON-1JY): wire-level
    /// name is `mcp__<server_name>__<tool>`, Anthropic caps at 64 chars.
    #[test]
    fn subagent_tool_names_stay_within_anthropic_64_char_limit() {
        for longest_tool in ["subagent_status", "subagent_spawn", "subagent_wait"] {
            let wire_name = format!("mcp__{SUBAGENT_MCP_SERVER_NAME}__{longest_tool}");
            assert!(
                wire_name.len() <= 64,
                "Anthropic 64-char tool-name limit exceeded: {} ({} chars)",
                wire_name,
                wire_name.len()
            );
        }
    }

    #[test]
    fn binding_parses_from_extra_marker() {
        let extra = serde_json::json!({
            "parentConversationId": "conv-parent",
            "backend": "claude",
            "session_mode": "bypassPermissions",
            "current_model_id": "claude-sonnet",
            "workspace": "/tmp/ws",
        });
        let binding = SubagentSessionBinding::from_extra_value(&extra).unwrap().unwrap();
        assert_eq!(binding.parent_conversation_id, "conv-parent");
        assert_eq!(binding.backend.as_deref(), Some("claude"));
        assert_eq!(binding.session_mode.as_deref(), Some("bypassPermissions"));
        assert_eq!(binding.current_model_id.as_deref(), Some("claude-sonnet"));
        assert!(binding.mcp.is_none());
    }

    #[test]
    fn binding_returns_none_without_marker() {
        let extra = serde_json::json!({"teamId": "team-1"});
        assert!(SubagentSessionBinding::from_extra_value(&extra).unwrap().is_none());
        assert!(SubagentSessionBinding::parent_marker_from_extra_str("{}").is_none());
    }

    #[test]
    fn marker_check_accepts_non_empty_string_only() {
        assert!(SubagentSessionBinding::parent_marker_from_extra_str(r#"{"parentConversationId":"  "}"#).is_none());
        assert_eq!(
            SubagentSessionBinding::parent_marker_from_extra_str(r#"{"parentConversationId":"conv-x"}"#).as_deref(),
            Some("conv-x")
        );
    }
}
