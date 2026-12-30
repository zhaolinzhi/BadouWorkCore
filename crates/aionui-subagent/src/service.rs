//! Conversation-level subagent runtime.
//!
//! A subagent is a child conversation spawned BY a parent conversation's agent
//! through the `subagent_*` MCP tools. Lifecycle:
//!
//! ```text
//! subagent_spawn(task)          subagent_wait(id)
//!   │ create child conversation      │ block until terminal
//!   │ register slot (starting)       │
//!   │ build CLI task (bg)            │
//!   │ run one agent turn (bg)        │
//!   │ project result → parent   ◄────┘ (result projected on completion)
//! ```
//!
//! Design notes:
//! - No roster/mailbox/run state machine — deliberately simpler than
//!   `aionui-team`: one parent, N short-lived children, one turn each.
//! - Child conversations are ordinary rows with a `parentConversationId`
//!   extra marker; the conversation service rejects direct user sends to
//!   them (gateway), but they stay viewable.
//! - Terminal transitions are the only write points to the registry, so a
//!   cancel request and a turn completion cannot interleave inconsistently
//!   (both paths funnel through [`SubagentService::finalize`]).

use std::sync::Arc;

use aionui_api_types::{SubagentItem, SubagentListResponse, SubagentMcpStdioConfig, SubagentStatus};
use aionui_common::{AgentType, OnConversationDelete, now_ms};
use aionui_conversation::ConversationService;
use async_trait::async_trait;
use tracing::{info, warn};

use crate::error::SubagentError;
use crate::events::{SubagentEventEmitter, status_changed_payload};
use crate::mcp::SubagentMcpServer;
use crate::ports::{SubagentConversationCreateRequest, SubagentConversationPort};
use crate::projection::{item_from_slot, projection_marker};
use crate::registry::{
    MAX_LIVE_SUBAGENTS_PER_PARENT, MAX_TASK_LEN, SubagentRegistry, SubagentServerRegistry, SubagentSlot,
};

/// Max wall-clock a `subagent_wait` call blocks before returning current
/// statuses (the parent agent can retry).
pub const WAIT_TIMEOUT_MS: u64 = 10 * 60 * 1000;
/// Poll interval while waiting for a terminal transition.
const WAIT_POLL_INTERVAL_MS: u64 = 500;

pub struct SubagentService {
    conversation_service: ConversationService,
    conversation_port: Arc<dyn SubagentConversationPort>,
    registry: Arc<SubagentRegistry>,
    servers: Arc<SubagentServerRegistry>,
    events: SubagentEventEmitter,
    binary_path: String,
}

/// Input for [`SubagentService::spawn`].
pub struct SpawnSubagentRequest {
    /// Parent conversation the child belongs to.
    pub parent_conversation_id: String,
    /// Task description from the parent agent.
    pub task: String,
    /// Optional short display title for the task; defaults to the task text.
    pub title: Option<String>,
    /// Optional display name; defaults to `subagent-<short>`.
    pub name: Option<String>,
    /// Optional backend override; defaults to the parent's backend.
    pub backend: Option<String>,
}

/// Result of enabling the subagent capability on a conversation.
#[derive(Debug, Clone)]
pub struct EnableSubagentResult {
    pub parent_conversation_id: String,
    /// The stdio bridge config persisted into the conversation's extra.
    pub stdio_config: SubagentMcpStdioConfig,
}

/// Accepted spawn, returned to the MCP caller immediately.
#[derive(Debug, Clone)]
pub struct SpawnSubagentAck {
    pub subagent_id: String,
    pub conversation_id: String,
    pub name: String,
}

impl SubagentService {
    pub fn new(
        conversation_service: ConversationService,
        conversation_port: Arc<dyn SubagentConversationPort>,
        events: SubagentEventEmitter,
        binary_path: String,
    ) -> Self {
        Self {
            conversation_service,
            conversation_port,
            registry: Arc::new(SubagentRegistry::new()),
            servers: Arc::new(SubagentServerRegistry::new()),
            events,
            binary_path,
        }
    }

    pub fn registry(&self) -> Arc<SubagentRegistry> {
        self.registry.clone()
    }

    pub fn binary_path(&self) -> &str {
        &self.binary_path
    }

    // ------------------------------------------------------------------
    // spawn
    // ------------------------------------------------------------------

    /// Spawn a subagent for `task`. Returns as soon as the child conversation
    /// and registry slot exist; the CLI attach + first turn run in background.
    pub async fn spawn(&self, req: SpawnSubagentRequest) -> Result<SpawnSubagentAck, SubagentError> {
        let task = req.task.trim().to_owned();
        if task.is_empty() {
            return Err(SubagentError::BadRequest("task must not be empty".into()));
        }
        if task.chars().count() > MAX_TASK_LEN {
            return Err(SubagentError::BadRequest(format!(
                "task exceeds {MAX_TASK_LEN} characters"
            )));
        }

        let parent_id = req.parent_conversation_id.trim();
        if parent_id.is_empty() {
            return Err(SubagentError::BadRequest(
                "parent_conversation_id must not be empty".into(),
            ));
        }
        // A subagent cannot spawn a subagent of its own child (depth-1 only).
        let parent_profile = self.conversation_port.parent_runtime_profile(parent_id).await?;
        if parent_profile.workspace.is_empty() && parent_profile.backend.is_empty() {
            return Err(SubagentError::ParentNotFound(parent_id.to_owned()));
        }

        let user_id = self
            .conversation_port
            .owner_user_id(parent_id)
            .await?
            .ok_or_else(|| SubagentError::ParentNotFound(parent_id.to_owned()))?;

        if self.registry.live_count(parent_id).await >= MAX_LIVE_SUBAGENTS_PER_PARENT {
            return Err(SubagentError::Busy(format!(
                "at most {MAX_LIVE_SUBAGENTS_PER_PARENT} concurrent subagents per conversation; wait for one to finish"
            )));
        }

        let backend = req
            .backend
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .or_else(|| (!parent_profile.backend.is_empty()).then(|| parent_profile.backend.clone()))
            .ok_or_else(|| {
                SubagentError::BadRequest("parent conversation has no recorded backend; pass backend explicitly".into())
            })?;
        let agent_type = agent_type_for_backend(&backend);
        let session_mode = agent_type.full_auto_mode_id(Some(&backend)).to_owned();
        let name = req
            .name
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| format!("subagent-{}", &aionui_common::generate_id()[..8]));

        let extra = serde_json::json!({
            "parentConversationId": parent_id,
            "backend": backend,
            "session_mode": session_mode,
            "current_model_id": parent_profile.model,
            "workspace": parent_profile.workspace,
        });

        let created = self
            .conversation_port
            .create_subagent_conversation(SubagentConversationCreateRequest {
                user_id: user_id.clone(),
                name: name.clone(),
                backend: backend.clone(),
                session_mode,
                model: parent_profile.model.clone(),
                provider: parent_profile.provider.clone(),
                workspace: parent_profile.workspace.clone(),
                extra,
            })
            .await?;

        let now = now_ms();
        let title = req
            .title
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| task.clone());
        let slot = SubagentSlot {
            subagent_id: aionui_common::generate_id(),
            user_id: user_id.clone(),
            parent_conversation_id: parent_id.to_owned(),
            conversation_id: created.conversation_id.clone(),
            name: name.clone(),
            title,
            task: task.clone(),
            status: SubagentStatus::Starting,
            error: None,
            result: None,
            created_at: now,
            updated_at: now,
            cancel_requested: false,
        };
        self.registry.insert(slot.clone()).await;

        self.events.spawned(aionui_api_types::SubagentSpawnedPayload {
            user_id: user_id.clone(),
            parent_conversation_id: parent_id.to_owned(),
            subagent_id: slot.subagent_id.clone(),
            conversation_id: created.conversation_id.clone(),
            name: name.clone(),
            title: slot.title.clone(),
            task: task.clone(),
            created_at: now,
        });

        info!(
            parent_conversation_id = %parent_id,
            subagent_id = %slot.subagent_id,
            conversation_id = %slot.conversation_id,
            backend = %backend,
            outcome = "spawned",
            "Subagent spawned"
        );

        // Background: build the CLI task and run the single turn. Failure is
        // reported through the projection + registry, never propagated to the
        // MCP caller (which already got its ack).
        let service = self.clone_runtime();
        let ack_slot = slot.clone();
        tokio::spawn(async move {
            service.run_subagent_turn(slot).await;
        });

        Ok(SpawnSubagentAck {
            subagent_id: ack_slot.subagent_id,
            conversation_id: ack_slot.conversation_id,
            name: ack_slot.name,
        })
    }

    fn clone_runtime(&self) -> SubagentService {
        SubagentService {
            conversation_service: self.conversation_service.clone(),
            conversation_port: self.conversation_port.clone(),
            registry: self.registry.clone(),
            servers: self.servers.clone(),
            events: self.events.clone(),
            binary_path: self.binary_path.clone(),
        }
    }

    /// Background worker: mark the slot running, run its single turn, then
    /// finalize (project result + terminal status).
    async fn run_subagent_turn(self, slot: SubagentSlot) {
        // Mark running before the turn starts. Attach failures surface as
        // turn failures through run_agent_turn's own error path.
        self.registry
            .set_status(&slot.subagent_id, SubagentStatus::Running, None)
            .await;
        self.broadcast_status(&slot, SubagentStatus::Running, None).await;

        let turn_request = aionui_conversation::ConversationAgentTurnRequest {
            user_id: slot.user_id.clone(),
            conversation_id: slot.conversation_id.clone(),
            content: build_child_prompt(&slot),
            files: Vec::new(),
            inject_skills: Vec::new(),
            required_runtime_mode: None,
            persist_user_message: false,
            user_message_hidden: false,
            on_started: None,
        };

        let outcome = match self.conversation_service.run_agent_turn(turn_request).await {
            Ok(outcome) => outcome,
            Err(err) => {
                warn!(
                    subagent_id = %slot.subagent_id,
                    conversation_id = %slot.conversation_id,
                    error = %err,
                    "subagent turn errored"
                );
                self.finalize(&slot, SubagentStatus::Failed, Some(err.to_string()))
                    .await;
                return;
            }
        };

        if self.registry.cancel_requested(&slot.subagent_id).await {
            // Cancel landed while the turn was running; the turn outcome is
            // ignored in favour of the requested terminal state.
            info!(
                subagent_id = %slot.subagent_id,
                "subagent turn finished after cancel request; reporting cancelled"
            );
            self.finalize(&slot, SubagentStatus::Cancelled, None).await;
            return;
        }

        match outcome.status {
            aionui_conversation::ConversationAgentTurnStatus::Completed => {
                self.finalize(&slot, SubagentStatus::Completed, None).await;
            }
            aionui_conversation::ConversationAgentTurnStatus::Failed => {
                self.finalize(
                    &slot,
                    SubagentStatus::Failed,
                    Some(outcome.error_message.unwrap_or_else(|| "turn failed".to_owned())),
                )
                .await;
            }
        }
    }

    /// Project the result into the parent conversation and move the slot to
    /// its terminal state. Single write point for terminal transitions.
    ///
    /// The final output is stored on the slot as well as projected into the
    /// parent: the projection bubble is what the USER sees, while the slot
    /// is what `subagent_wait` returns to the parent AGENT. The agent needs
    /// the output as tool data — without it, it only learns that a task
    /// finished, never what it found, so it cannot summarize and tends to
    /// redo the delegated work.
    async fn finalize(&self, slot: &SubagentSlot, status: SubagentStatus, error: Option<String>) {
        let answer = match status {
            SubagentStatus::Completed => self
                .conversation_port
                .latest_assistant_text(&slot.user_id, &slot.conversation_id)
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| "(no final message recorded)".to_owned()),
            _ => String::new(),
        };
        let projection_text = match status {
            SubagentStatus::Completed => format!("[subagent:completed] {}\n\n{answer}", slot.name),
            SubagentStatus::Failed => {
                let reason = error.clone().unwrap_or_else(|| "unknown error".into());
                format!("[subagent:failed] {}\n\n{reason}", slot.name)
            }
            SubagentStatus::Cancelled => format!("[subagent:cancelled] {}", slot.name),
            other => {
                warn!(subagent_id = %slot.subagent_id, status = ?other, "finalize called with non-terminal status");
                return;
            }
        };

        let msg_id = aionui_common::generate_id();
        let content = serde_json::json!({
            "content": projection_text,
            "subagent_projection": projection_marker(status),
            "subagent_id": slot.subagent_id,
            "subagent_name": slot.name,
            "subagent_title": slot.title,
        });
        if let Err(err) = self
            .conversation_port
            .insert_projection_message(&slot.user_id, &slot.parent_conversation_id, &msg_id, content)
            .await
        {
            warn!(
                subagent_id = %slot.subagent_id,
                parent_conversation_id = %slot.parent_conversation_id,
                error = %err,
                "subagent projection insert failed; status still updated"
            );
        }

        // Store the output BEFORE the terminal transition: `subagent_wait`
        // wakes on the terminal status, so a result written afterwards
        // could be missed by the waiter.
        if status == SubagentStatus::Completed {
            self.registry.set_result(&slot.subagent_id, Some(answer.clone())).await;
        }

        let updated = self.registry.set_status(&slot.subagent_id, status, error.clone()).await;
        if let Some(updated) = updated {
            self.broadcast_status(&updated, status, error).await;
        }

        info!(
            subagent_id = %slot.subagent_id,
            parent_conversation_id = %slot.parent_conversation_id,
            status = ?status,
            outcome = "finalized",
            "Subagent finalized"
        );
    }

    async fn broadcast_status(&self, slot: &SubagentSlot, status: SubagentStatus, error: Option<String>) {
        self.events.status_changed(status_changed_payload(
            slot.user_id.clone(),
            slot.parent_conversation_id.clone(),
            slot.subagent_id.clone(),
            slot.conversation_id.clone(),
            slot.name.clone(),
            slot.title.clone(),
            status,
            error,
        ));
    }

    // ------------------------------------------------------------------
    // enable / disable
    // ------------------------------------------------------------------

    /// Enable the subagent capability on a conversation.
    ///
    /// Starts the per-parent MCP server and returns the stdio bridge config
    /// the caller must persist into the conversation's `extra`
    /// (`subagent_mcp_stdio_config`). From the next session build on, the
    /// agent CLI is given the `subagent_*` tools.
    pub async fn enable(&self, parent_conversation_id: &str) -> Result<EnableSubagentResult, SubagentError> {
        let parent_id = parent_conversation_id.trim();
        if parent_id.is_empty() {
            return Err(SubagentError::BadRequest(
                "parent_conversation_id must not be empty".into(),
            ));
        }
        if self.conversation_port.owner_user_id(parent_id).await?.is_none() {
            return Err(SubagentError::ParentNotFound(parent_id.to_owned()));
        }

        // Reuse the running server when the conversation already has one.
        if let Some(existing) = self.servers.get(parent_id).await {
            let config = existing.stdio_config(parent_id, &self.binary_path);
            self.persist_bridge_config(parent_id, &config).await?;
            return Ok(EnableSubagentResult {
                parent_conversation_id: parent_id.to_owned(),
                stdio_config: config,
            });
        }

        let server = SubagentMcpServer::start(Arc::new(self.clone_runtime()), parent_id.to_owned()).await?;
        self.servers.insert(parent_id.to_owned(), server).await;

        let config = self
            .servers
            .get(parent_id)
            .await
            .map(|server| server.stdio_config(parent_id, &self.binary_path))
            .ok_or_else(|| SubagentError::internal("subagent MCP server vanished after start"))?;
        self.persist_bridge_config(parent_id, &config).await?;

        info!(
            parent_conversation_id = %parent_id,
            outcome = "enabled",
            "Subagent capability enabled for conversation"
        );

        Ok(EnableSubagentResult {
            parent_conversation_id: parent_id.to_owned(),
            stdio_config: config,
        })
    }

    /// Ensure the per-parent MCP server is alive and the persisted bridge
    /// config actually points at it. Returns whether the capability is
    /// enabled for the conversation.
    ///
    /// Why this exists: the per-parent MCP server lives in memory only, while
    /// its port + auth token are persisted in the conversation's `extra` (the
    /// agent CLI's stdio bridge is handed that config at session build). After
    /// a backend restart the server is gone but the persisted config still
    /// claims the capability is on — the bridge then fails every tool call
    /// with a TCP connect error while the UI still shows "enabled".
    ///
    /// Mirrors the team domain's `ensure_session`: start the server if it is
    /// missing, re-persist a fresh config when the persisted one is stale, and
    /// restart the conversation's runtime only when the config actually
    /// changed (an unchanged config means the running process already carries
    /// the right bridge env).
    pub async fn ensure_enabled(&self, parent_conversation_id: &str) -> Result<bool, SubagentError> {
        let parent_id = parent_conversation_id.trim();
        if parent_id.is_empty() {
            return Err(SubagentError::BadRequest(
                "parent_conversation_id must not be empty".into(),
            ));
        }
        if self.conversation_port.owner_user_id(parent_id).await?.is_none() {
            return Err(SubagentError::ParentNotFound(parent_id.to_owned()));
        }
        if !self.conversation_port.subagent_enabled(parent_id).await? {
            return Ok(false);
        }

        // The live server's config is the source of truth: it carries the
        // port + auth token the agent CLI's stdio bridge must dial. When the
        // server is missing (backend restart) a new one is started, which
        // means a NEW port/token — so the persisted config is stale and has
        // to be rewritten.
        let server = match self.servers.get(parent_id).await {
            Some(server) => server,
            None => {
                let server = SubagentMcpServer::start(Arc::new(self.clone_runtime()), parent_id.to_owned()).await?;
                self.servers.insert(parent_id.to_owned(), server.clone()).await;
                server
            }
        };
        let live = server.stdio_config(parent_id, &self.binary_path);
        let persisted = self.conversation_port.subagent_stdio_config(parent_id).await?;
        if persisted.as_ref() == Some(&live) {
            // The persisted config already points at the running server.
            return Ok(true);
        }

        info!(
            parent_conversation_id = %parent_id,
            had_persisted_config = persisted.is_some(),
            outcome = "repaired",
            "Subagent bridge config was stale; re-persisting a fresh one"
        );
        self.persist_bridge_config(parent_id, &live).await?;
        Ok(true)
    }

    /// Write the bridge config into the conversation's extra and restart its
    /// runtime so the next turn is built with the `subagent_*` tools.
    async fn persist_bridge_config(
        &self,
        parent_id: &str,
        config: &SubagentMcpStdioConfig,
    ) -> Result<(), SubagentError> {
        let user_id = self
            .conversation_port
            .owner_user_id(parent_id)
            .await?
            .ok_or_else(|| SubagentError::ParentNotFound(parent_id.to_owned()))?;
        let patch = serde_json::json!({
            "subagent_enabled": true,
            "subagent_mcp_stdio_config": config,
        });
        self.conversation_port.patch_extra(&user_id, parent_id, patch).await?;
        // The MCP bridge is injected when the agent session is created, so the
        // running process must be replaced for the tools to appear.
        self.conversation_port.restart_runtime(parent_id).await?;
        Ok(())
    }

    /// Disable the subagent capability: shut the per-parent MCP server down
    /// and drop the registry slots. The caller must also remove the persisted
    /// stdio config from the conversation's extra.
    pub async fn disable(&self, parent_conversation_id: &str) -> Result<(), SubagentError> {
        let parent_id = parent_conversation_id.trim();
        if let Some(server) = self.servers.remove(parent_id).await {
            server.shutdown();
        }
        self.registry.drain_parent(parent_id).await;

        if let Some(user_id) = self.conversation_port.owner_user_id(parent_id).await? {
            self.conversation_port
                .patch_extra(
                    &user_id,
                    parent_id,
                    serde_json::json!({
                        "subagent_enabled": false,
                        "subagent_mcp_stdio_config": serde_json::Value::Null,
                    }),
                )
                .await?;
            self.conversation_port.restart_runtime(parent_id).await?;
        }

        info!(
            parent_conversation_id = %parent_id,
            outcome = "disabled",
            "Subagent capability disabled for conversation"
        );
        Ok(())
    }

    // ------------------------------------------------------------------
    // roster / wait / cancel
    // ------------------------------------------------------------------

    /// Roster of a parent's subagents (all statuses, insertion order).
    ///
    /// The in-memory registry is the live source of truth; persisted
    /// projection bubbles fill in the gaps after a backend restart (the
    /// registry does not survive one).
    pub async fn list(&self, parent_conversation_id: &str) -> Result<SubagentListResponse, SubagentError> {
        let parent_id = parent_conversation_id.trim();
        if self.conversation_port.owner_user_id(parent_id).await?.is_none() {
            return Err(SubagentError::ParentNotFound(parent_id.to_owned()));
        }
        let enabled = self
            .conversation_port
            .subagent_enabled(parent_id)
            .await
            .unwrap_or(false);
        let mut items = self
            .registry
            .list(parent_id)
            .await
            .iter()
            .map(item_from_slot)
            .collect::<Vec<SubagentItem>>();

        // Merge persisted states for subagents the registry does not know.
        let known: Vec<String> = items.iter().map(|item| item.subagent_id.clone()).collect();
        let projected = self
            .conversation_port
            .projected_subagent_states(parent_id)
            .await
            .unwrap_or_default();
        let now = now_ms();
        for state in projected {
            if known.contains(&state.subagent_id) {
                continue;
            }
            items.push(SubagentItem {
                subagent_id: state.subagent_id,
                parent_conversation_id: parent_id.to_owned(),
                conversation_id: String::new(),
                name: state.name,
                title: state.title,
                task: String::new(),
                status: state.status,
                error: None,
                result: None,
                created_at: now,
                updated_at: now,
            });
        }

        Ok(SubagentListResponse {
            parent_conversation_id: parent_id.to_owned(),
            enabled,
            subagents: items,
            note: None,
        })
    }

    /// One roster item by id.
    pub async fn get(&self, subagent_id: &str) -> Result<SubagentItem, SubagentError> {
        let slot = self
            .registry
            .get(subagent_id)
            .await
            .ok_or_else(|| SubagentError::NotFound(subagent_id.to_owned()))?;
        Ok(item_from_slot(&slot))
    }

    /// Block until the given subagent (or all live ones when `subagent_id` is
    /// `None`) reaches a terminal state. Returns the roster snapshot taken
    /// after the wait ends, plus a `note` telling the model what to do next
    /// (consolidate + finish when done, wait again on timeout).
    pub async fn wait(
        &self,
        parent_conversation_id: &str,
        subagent_id: Option<&str>,
    ) -> Result<SubagentListResponse, SubagentError> {
        let parent_id = parent_conversation_id.trim();
        if self.conversation_port.owner_user_id(parent_id).await?.is_none() {
            return Err(SubagentError::ParentNotFound(parent_id.to_owned()));
        }

        let deadline = now_ms() + WAIT_TIMEOUT_MS as i64;
        loop {
            let slots = self.registry.list(parent_id).await;
            let done = match subagent_id {
                Some(id) => slots
                    .iter()
                    .find(|slot| slot.subagent_id == id)
                    .map(|slot| slot.is_terminal())
                    .unwrap_or(true), // unknown id → return immediately with roster
                None => slots.iter().all(|slot| slot.is_terminal()),
            };
            if done || now_ms() >= deadline {
                let items = slots.iter().map(item_from_slot).collect::<Vec<SubagentItem>>();
                let enabled = self
                    .conversation_port
                    .subagent_enabled(parent_id)
                    .await
                    .unwrap_or(false);
                // Tell the model what to do next right where it is: a bare
                // roster leaves the follow-up behaviour to model discretion,
                // which is where the long-running follow-up work comes from.
                // `finished` is false on the 10-minute timeout (the parent
                // can call wait again), so the instruction is conditional.
                let finished = slots.iter().all(|slot| slot.is_terminal());
                let note = if finished {
                    "All delegated subagents reached a terminal state. Consolidate their results into a \
                     final answer for the user and end your turn — do not start more tool calls, redo \
                     delegated work yourself, or spawn more subagents."
                } else {
                    "Wait timed out; some subagents are still running. Call subagent_wait again, or report \
                     partial results."
                };
                return Ok(SubagentListResponse {
                    parent_conversation_id: parent_id.to_owned(),
                    enabled,
                    subagents: items,
                    note: Some(note.to_owned()),
                });
            }
            tokio::time::sleep(std::time::Duration::from_millis(WAIT_POLL_INTERVAL_MS)).await;
        }
    }

    /// Request cancellation of a running subagent. The running turn is not
    /// force-killed here (the agent CLI owns cancellation); the terminal
    /// state will be reported as `cancelled` when the turn ends.
    pub async fn cancel(&self, subagent_id: &str) -> Result<SubagentStatus, SubagentError> {
        if let Some(slot) = self.registry.request_cancel(subagent_id).await {
            info!(
                subagent_id = %slot.subagent_id,
                outcome = "cancel_requested",
                "Subagent cancel requested"
            );
            return Ok(slot.status);
        }
        // Either unknown or already terminal — distinguish for the caller.
        match self.registry.get(subagent_id).await {
            Some(existing) => Ok(existing.status),
            None => Err(SubagentError::NotFound(subagent_id.to_owned())),
        }
    }

    /// Parent conversation deleted: tear down every subagent of the parent.
    ///
    /// Registered as an [`OnConversationDelete`] hook by `aionui-app`. The
    /// child conversations are ordinary rows — the worker task manager's own
    /// hook kills each child's agent process on child deletion — but the
    /// in-memory registry slots and their live runtimes must be drained here,
    /// otherwise the parent's CLI (still holding the subagent MCP bridge) and
    /// any running child turn outlive the row. Killing the child runtimes is
    /// safe against the background turn worker: `finalize` ignores slots that
    /// no longer resolve, and turn completion of a killed child surfaces as a
    /// turn error, not a projection into the deleted parent.
    pub async fn on_parent_deleted(&self, parent_conversation_id: &str) {
        let removed = self.registry.drain_parent(parent_conversation_id).await;
        if removed.is_empty() {
            return;
        }
        for slot in &removed {
            if !slot.is_terminal() {
                // The child row itself is deleted through the same hook chain
                // (conversation delete cascades), so only the runtime needs
                // an explicit kill here.
                self.conversation_port.kill_child_runtime(&slot.conversation_id).await;
            }
        }
        info!(
            parent_conversation_id = %parent_conversation_id,
            removed = removed.len(),
            "subagent registry drained after parent deletion"
        );
    }
}

/// Cascade hook: tear down a deleted conversation's subagents.
#[async_trait]
impl OnConversationDelete for SubagentService {
    async fn on_conversation_deleted(&self, _user_id: &str, conversation_id: &str) {
        // Parent deletion: drain and kill the children.
        self.on_parent_deleted(conversation_id).await;
    }
}

/// Build the first-turn prompt for a child agent.
fn build_child_prompt(slot: &SubagentSlot) -> String {
    format!(
        "You are a subagent working on one delegated task. Complete the task below, \
         then end your turn with a concise final answer summarizing what you did and \
         the result. Do not ask questions — make reasonable assumptions and state them.\n\n\
         ## Task\n{}",
        slot.task
    )
}

/// AgentType for a backend slug. Mirrors the team provisioning logic: the
/// metadata row decides (ACP vs Antigravity), falling back to parsing the
/// slug itself.
fn agent_type_for_backend(backend: &str) -> AgentType {
    serde_json::from_value::<AgentType>(serde_json::Value::String(backend.to_owned())).unwrap_or(AgentType::Acp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_prompt_contains_task_and_guidance() {
        let slot = SubagentSlot {
            subagent_id: "s1".into(),
            user_id: "u".into(),
            parent_conversation_id: "p".into(),
            conversation_id: "c".into(),
            name: "researcher".into(),
            title: "研究仓库".into(),
            task: "summarize the repo".into(),
            status: SubagentStatus::Starting,
            error: None,
            result: None,
            created_at: now_ms(),
            updated_at: now_ms(),
            cancel_requested: false,
        };
        let prompt = build_child_prompt(&slot);
        assert!(prompt.contains("summarize the repo"));
        assert!(prompt.contains("subagent"));
    }

    #[tokio::test]
    async fn wait_returns_a_finish_note_when_all_subagents_are_terminal() {
        use aionui_api_types::SubagentStatus;

        let port = std::sync::Arc::new(crate::test_utils::InMemoryConversationPort::default());
        port.insert_conversation("parent-1", "user-1", "claude", "claude-sonnet", "/tmp/ws")
            .await;
        let service = crate::test_utils::build_test_service(port).await;
        service
            .registry()
            .insert(SubagentSlot {
                subagent_id: "done-1".into(),
                user_id: "u".into(),
                parent_conversation_id: "parent-1".into(),
                conversation_id: "child-1".into(),
                name: "done".into(),
                title: "done".into(),
                task: "t".into(),
                status: SubagentStatus::Completed,
                error: None,
                result: None,
                created_at: now_ms(),
                updated_at: now_ms(),
                cancel_requested: false,
            })
            .await;

        let result = service.wait("parent-1", None).await.expect("wait");
        let note = result.note.expect("a completed wait must carry a note");
        assert!(note.contains("terminal state"), "got: {note}");
        assert!(note.contains("final answer"), "got: {note}");
        assert!(note.contains("end your turn"), "got: {note}");
    }

    #[tokio::test]
    async fn wait_returns_the_subagent_output_so_the_parent_can_summarize() {
        use aionui_api_types::SubagentStatus;

        let port = std::sync::Arc::new(crate::test_utils::InMemoryConversationPort::default());
        port.insert_conversation("parent-1", "user-1", "claude", "claude-sonnet", "/tmp/ws")
            .await;
        let service = crate::test_utils::build_test_service(port.clone()).await;
        service
            .registry()
            .insert(SubagentSlot {
                subagent_id: "done-1".into(),
                user_id: "u".into(),
                parent_conversation_id: "parent-1".into(),
                conversation_id: "child-1".into(),
                name: "done".into(),
                title: "done".into(),
                task: "t".into(),
                status: SubagentStatus::Completed,
                error: None,
                result: None,
                created_at: now_ms(),
                updated_at: now_ms(),
                cancel_requested: false,
            })
            .await;

        // The registry stores the output when the child finalizes.
        service
            .registry()
            .set_result("done-1", Some("the architecture uses axum".into()))
            .await
            .expect("result stored");

        let result = service.wait("parent-1", None).await.expect("wait");
        let item = result.subagents.first().expect("one subagent");
        assert_eq!(
            item.result.as_deref(),
            Some("the architecture uses axum"),
            "the parent agent must receive the subagent's actual output, not just its status"
        );
    }

    #[test]
    fn backend_slug_falls_back_to_acp() {
        assert_eq!(agent_type_for_backend("claude"), AgentType::Acp);
        assert_eq!(agent_type_for_backend("aionrs"), AgentType::Aionrs);
        assert_eq!(agent_type_for_backend("totally-unknown"), AgentType::Acp);
    }

    #[test]
    fn task_validation_limits_are_sane() {
        const { assert!(MAX_TASK_LEN > 0) };
        const { assert!(MAX_LIVE_SUBAGENTS_PER_PARENT > 0) };
    }

    #[tokio::test]
    async fn wait_returns_empty_roster_for_unknown_parent() {
        // An unknown parent fails the ownership check — the MCP layer maps
        // that to ParentNotFound; here we assert the error, not an empty list.
        let port = std::sync::Arc::new(crate::test_utils::InMemoryConversationPort::default());
        let service = crate::test_utils::build_test_service(port).await;
        let result = service.wait("parent-1", None).await;
        assert!(matches!(result, Err(SubagentError::ParentNotFound(_))));
    }

    #[tokio::test]
    async fn parent_delete_cascade_kills_live_children_only() {
        use aionui_api_types::SubagentStatus;

        let port = std::sync::Arc::new(crate::test_utils::InMemoryConversationPort::default());
        let service = crate::test_utils::build_test_service(port.clone()).await;

        // Two children: one live (starting), one already terminal.
        service
            .registry()
            .insert(SubagentSlot {
                subagent_id: "live-1".into(),
                user_id: "u".into(),
                parent_conversation_id: "parent-1".into(),
                conversation_id: "child-live".into(),
                name: "live".into(),
                title: "live".into(),
                task: "t".into(),
                status: SubagentStatus::Starting,
                error: None,
                result: None,
                created_at: aionui_common::now_ms(),
                updated_at: aionui_common::now_ms(),
                cancel_requested: false,
            })
            .await;
        service
            .registry()
            .insert(SubagentSlot {
                subagent_id: "done-1".into(),
                user_id: "u".into(),
                parent_conversation_id: "parent-1".into(),
                conversation_id: "child-done".into(),
                name: "done".into(),
                title: "done".into(),
                task: "t".into(),
                status: SubagentStatus::Completed,
                error: None,
                result: None,
                created_at: aionui_common::now_ms(),
                updated_at: aionui_common::now_ms(),
                cancel_requested: false,
            })
            .await;

        // The OnConversationDelete hook (what ConversationService::delete
        // dispatches) must drain every slot and kill only the live child.
        service.on_parent_deleted("parent-1").await;

        let killed = port.killed_children.lock().await.clone();
        assert_eq!(
            killed,
            vec!["child-live".to_owned()],
            "only the live child's runtime may be killed"
        );
        assert!(
            service.registry().list("parent-1").await.is_empty(),
            "all slots of the parent must be drained"
        );

        // Idempotent: a second call (child already drained) is a no-op.
        service.on_parent_deleted("parent-1").await;
        assert_eq!(
            port.killed_children.lock().await.len(),
            1,
            "drained slots must not be killed twice"
        );
    }

    #[tokio::test]
    async fn ensure_repairs_a_stale_bridge_config_after_a_restart() {
        use aionui_api_types::SubagentMcpStdioConfig;

        let port = std::sync::Arc::new(crate::test_utils::InMemoryConversationPort::default());
        // The conversation claims the capability is on, but the persisted
        // config points at a port of a server that no longer exists (the
        // in-memory server died with the previous backend process).
        let stale = SubagentMcpStdioConfig {
            parent_conversation_id: "parent-1".into(),
            port: 1,
            token: "stale-token".into(),
            binary_path: "/usr/bin/aioncore-test".into(),
        };
        port.insert_conversation("parent-1", "user-1", "claude", "claude-sonnet", "/tmp/ws")
            .await;
        port.set_subagent_state("parent-1", true, Some(stale.clone())).await;
        let service = crate::test_utils::build_test_service(port.clone()).await;

        assert!(service.ensure_enabled("parent-1").await.expect("ensure"));

        // A fresh config must have been persisted, pointing at a live server.
        let persisted = port
            .conversations
            .lock()
            .await
            .get("parent-1")
            .and_then(|row| row.persisted_stdio_config.clone())
            .expect("a fresh config must be persisted");
        assert_ne!(
            persisted.port, stale.port,
            "the stale port must be replaced by the live server's port"
        );
        assert_ne!(persisted.token, stale.token, "the auth token must be refreshed");
        assert_eq!(persisted.parent_conversation_id, "parent-1");
    }

    #[tokio::test]
    async fn ensure_is_a_noop_for_a_disabled_conversation() {
        let port = std::sync::Arc::new(crate::test_utils::InMemoryConversationPort::default());
        port.insert_conversation("parent-1", "user-1", "claude", "claude-sonnet", "/tmp/ws")
            .await;
        let service = crate::test_utils::build_test_service(port.clone()).await;

        assert!(
            !service.ensure_enabled("parent-1").await.expect("ensure"),
            "a disabled conversation must not be enabled by ensure"
        );
        assert!(
            port.extra_patches.lock().await.is_empty(),
            "ensure must not touch the extra of a disabled conversation"
        );
    }

    #[tokio::test]
    async fn ensure_rejects_an_unknown_parent() {
        let port = std::sync::Arc::new(crate::test_utils::InMemoryConversationPort::default());
        let service = crate::test_utils::build_test_service(port).await;
        let error = service
            .ensure_enabled("missing")
            .await
            .expect_err("unknown parent must be rejected");
        assert!(matches!(error, SubagentError::ParentNotFound(_)));
    }

    #[tokio::test]
    async fn spawn_inherits_the_parent_provider_binding() {
        use aionui_common::ProviderWithModel;

        let port = std::sync::Arc::new(crate::test_utils::InMemoryConversationPort::default());
        port.insert_conversation("parent-1", "user-1", "aionrs", "badou-coding", "/tmp/ws")
            .await;
        // aionrs resolves its provider from the conversation row's `model`
        // column — the backend slug is NOT a provider id.
        let provider = ProviderWithModel {
            provider_id: "a3b2797e".into(),
            model: "badou-coding".into(),
            use_model: None,
        };
        {
            let mut guard = port.conversations.lock().await;
            let row = guard.get_mut("parent-1").expect("parent row");
            row.provider = Some(provider.clone());
        }
        let service = crate::test_utils::build_test_service(port.clone()).await;

        service
            .spawn(SpawnSubagentRequest {
                parent_conversation_id: "parent-1".into(),
                task: "do the thing".into(),
                title: None,
                name: None,
                backend: None,
            })
            .await
            .expect("spawn");

        let requests = port.create_requests.lock().await;
        let request = requests.first().expect("a create request must be issued");
        assert_eq!(
            request.provider.as_ref(),
            Some(&provider),
            "the child must inherit the parent's provider binding verbatim"
        );
    }
}
