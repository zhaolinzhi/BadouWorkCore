use std::collections::HashMap;

use aionui_api_types::SubagentStatus;
use aionui_common::TimestampMs;

/// Cap on concurrently live (non-terminal) subagents per parent conversation.
pub const MAX_LIVE_SUBAGENTS_PER_PARENT: usize = 4;

/// Hard cap on the spawn task description length (chars).
pub const MAX_TASK_LEN: usize = 8_000;

/// Lifecycle state of one subagent slot.
///
/// Memory-only lifecycle tracking; the persisted source of truth is the child
/// conversation row (`extra` marker + messages). Status is re-derived on
/// process restart via [`SubagentStatus::from_runtime_projection`] when the
/// roster endpoint is queried after a restart.
#[derive(Debug, Clone)]
pub struct SubagentSlot {
    pub subagent_id: String,
    pub user_id: String,
    pub parent_conversation_id: String,
    pub conversation_id: String,
    pub name: String,
    /// Short display title for the task (the parent agent may supply one;
    /// falls back to the task text).
    pub title: String,
    pub task: String,
    pub status: SubagentStatus,
    pub error: Option<String>,
    /// The subagent's final output, captured when it reaches a terminal
    /// state. Without it the parent agent learns only THAT the task finished,
    /// never WHAT it found — so it has nothing to summarize and tends to
    /// redo the delegated work itself.
    pub result: Option<String>,
    pub created_at: TimestampMs,
    pub updated_at: TimestampMs,
    /// Set once a cancel was requested for this slot.
    pub cancel_requested: bool,
}

impl SubagentSlot {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.status,
            SubagentStatus::Completed | SubagentStatus::Failed | SubagentStatus::Cancelled
        )
    }
}

/// In-memory roster of subagent slots, keyed by parent conversation id.
///
/// One mutex-guarded map is sufficient at expected scale (a handful of
/// parents × a handful of live subagents each); the hot paths are spawn /
/// status / terminal transitions only.
#[derive(Debug, Default)]
pub struct SubagentRegistry {
    inner: tokio::sync::Mutex<HashMap<String, Vec<SubagentSlot>>>,
}

impl SubagentRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    async fn lock(&self) -> tokio::sync::MutexGuard<'_, HashMap<String, Vec<SubagentSlot>>> {
        self.inner.lock().await
    }

    /// Insert a new slot; returns the slot. Caller guarantees the live cap.
    pub async fn insert(&self, slot: SubagentSlot) {
        let mut guard = self.lock().await;
        guard.entry(slot.parent_conversation_id.clone()).or_default().push(slot);
    }

    /// Live (non-terminal) slots of a parent, in insertion order.
    pub async fn list(&self, parent_conversation_id: &str) -> Vec<SubagentSlot> {
        let guard = self.lock().await;
        guard.get(parent_conversation_id).cloned().unwrap_or_default()
    }

    /// Find one slot by id.
    pub async fn get(&self, subagent_id: &str) -> Option<SubagentSlot> {
        let guard = self.lock().await;
        guard
            .values()
            .flatten()
            .find(|slot| slot.subagent_id == subagent_id)
            .cloned()
    }

    /// Update the status of a slot; returns the updated slot or `None`.
    pub async fn set_status(
        &self,
        subagent_id: &str,
        status: SubagentStatus,
        error: Option<String>,
    ) -> Option<SubagentSlot> {
        let mut guard = self.lock().await;
        for slots in guard.values_mut() {
            for slot in slots.iter_mut() {
                if slot.subagent_id == subagent_id {
                    slot.status = status;
                    slot.error = error;
                    slot.updated_at = aionui_common::now_ms();
                    return Some(slot.clone());
                }
            }
        }
        None
    }

    /// Store a subagent's final output on its slot; returns the updated slot
    /// or `None` when the slot is unknown.
    ///
    /// Written before the terminal status transition so a waiter that wakes
    /// up on the terminal status always sees the result attached.
    pub async fn set_result(&self, subagent_id: &str, result: Option<String>) -> Option<SubagentSlot> {
        let mut guard = self.lock().await;
        for slots in guard.values_mut() {
            for slot in slots.iter_mut() {
                if slot.subagent_id == subagent_id {
                    slot.result = result;
                    slot.updated_at = aionui_common::now_ms();
                    return Some(slot.clone());
                }
            }
        }
        None
    }

    /// Mark a cancel request on a slot that is still running. Returns the
    /// slot when the request landed, `None` when the slot is unknown or
    /// already terminal.
    pub async fn request_cancel(&self, subagent_id: &str) -> Option<SubagentSlot> {
        let mut guard = self.lock().await;
        for slots in guard.values_mut() {
            for slot in slots.iter_mut() {
                if slot.subagent_id == subagent_id && !slot.is_terminal() {
                    slot.cancel_requested = true;
                    slot.updated_at = aionui_common::now_ms();
                    return Some(slot.clone());
                }
            }
        }
        None
    }

    /// Whether a cancel was requested for this slot.
    pub async fn cancel_requested(&self, subagent_id: &str) -> bool {
        self.get(subagent_id)
            .await
            .map(|slot| slot.cancel_requested)
            .unwrap_or(false)
    }

    /// Remove every slot of a parent (parent conversation deleted). Returns
    /// the removed slots so the caller can clean their runtimes.
    pub async fn drain_parent(&self, parent_conversation_id: &str) -> Vec<SubagentSlot> {
        let mut guard = self.lock().await;
        guard.remove(parent_conversation_id).unwrap_or_default()
    }

    /// Number of live (non-terminal) slots of a parent.
    pub async fn live_count(&self, parent_conversation_id: &str) -> usize {
        self.list(parent_conversation_id)
            .await
            .iter()
            .filter(|slot| !slot.is_terminal())
            .count()
    }
}

/// Registry of per-parent MCP servers, keyed by parent conversation id.
///
/// Mirrors the team domain's per-team MCP server: one loopback server per
/// parent conversation, so the stdio bridge in the agent CLI authenticates
/// against exactly one parent's roster.
#[derive(Default)]
pub struct SubagentServerRegistry {
    inner: tokio::sync::Mutex<HashMap<String, crate::mcp::SubagentMcpServer>>,
}

impl SubagentServerRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    async fn lock(&self) -> tokio::sync::MutexGuard<'_, HashMap<String, crate::mcp::SubagentMcpServer>> {
        self.inner.lock().await
    }

    pub async fn get(&self, parent_conversation_id: &str) -> Option<crate::mcp::SubagentMcpServer> {
        self.lock().await.get(parent_conversation_id).cloned()
    }

    pub async fn insert(&self, parent_conversation_id: String, server: crate::mcp::SubagentMcpServer) {
        self.lock().await.insert(parent_conversation_id, server);
    }

    pub async fn remove(&self, parent_conversation_id: &str) -> Option<crate::mcp::SubagentMcpServer> {
        self.lock().await.remove(parent_conversation_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(id: &str, parent: &str) -> SubagentSlot {
        let now = aionui_common::now_ms();
        SubagentSlot {
            subagent_id: id.into(),
            user_id: "user-1".into(),
            parent_conversation_id: parent.into(),
            conversation_id: format!("conv-{id}"),
            name: format!("agent-{id}"),
            title: format!("agent-{id}"),
            task: "do the thing".into(),
            status: SubagentStatus::Starting,
            error: None,
            result: None,
            created_at: now,
            updated_at: now,
            cancel_requested: false,
        }
    }

    #[tokio::test]
    async fn insert_and_list_preserves_order() {
        let registry = SubagentRegistry::new();
        registry.insert(slot("a", "p1")).await;
        registry.insert(slot("b", "p1")).await;
        registry.insert(slot("c", "p2")).await;

        let p1 = registry.list("p1").await;
        assert_eq!(p1.len(), 2);
        assert_eq!(p1[0].subagent_id, "a");
        assert_eq!(p1[1].subagent_id, "b");
        assert_eq!(registry.list("p2").await.len(), 1);
        assert!(registry.list("missing").await.is_empty());
    }

    #[tokio::test]
    async fn set_status_updates_and_persists_terminal() {
        let registry = SubagentRegistry::new();
        registry.insert(slot("a", "p1")).await;

        let updated = registry.set_status("a", SubagentStatus::Completed, None).await.unwrap();
        assert_eq!(updated.status, SubagentStatus::Completed);
        assert!(updated.is_terminal());

        assert!(
            registry
                .set_status("nope", SubagentStatus::Failed, None)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn cancel_request_only_lands_on_live_slots() {
        let registry = SubagentRegistry::new();
        registry.insert(slot("a", "p1")).await;
        registry.insert(slot("b", "p1")).await;
        registry.set_status("b", SubagentStatus::Completed, None).await.unwrap();

        assert!(registry.request_cancel("a").await.is_some());
        assert!(registry.cancel_requested("a").await);
        assert!(registry.request_cancel("b").await.is_none());
        assert!(!registry.cancel_requested("b").await);
    }

    #[tokio::test]
    async fn drain_parent_removes_all_slots() {
        let registry = SubagentRegistry::new();
        registry.insert(slot("a", "p1")).await;
        registry.insert(slot("b", "p1")).await;
        registry.insert(slot("c", "p2")).await;

        let removed = registry.drain_parent("p1").await;
        assert_eq!(removed.len(), 2);
        assert!(registry.list("p1").await.is_empty());
        assert_eq!(registry.list("p2").await.len(), 1);
    }

    #[tokio::test]
    async fn live_count_ignores_terminal_slots() {
        let registry = SubagentRegistry::new();
        registry.insert(slot("a", "p1")).await;
        registry.insert(slot("b", "p1")).await;
        registry
            .set_status("b", SubagentStatus::Failed, Some("boom".into()))
            .await
            .unwrap();
        assert_eq!(registry.live_count("p1").await, 1);
    }
}
