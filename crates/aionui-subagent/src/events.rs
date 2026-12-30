//! WebSocket event names and payload builders for the subagent domain.
//!
//! Naming follows the workspace convention `domain.camelCaseAction`.

use std::sync::Arc;

use aionui_api_types::{SubagentSpawnedPayload, SubagentStatusChangedPayload, WebSocketMessage};
use aionui_realtime::EventBroadcaster;

pub const SPAWNED_EVENT: &str = "subagent.spawned";
pub const STATUS_CHANGED_EVENT: &str = "subagent.statusChanged";

/// Thin event emitter wrapping the app-wide broadcaster with subagent
/// payload construction.
#[derive(Clone)]
pub struct SubagentEventEmitter {
    broadcaster: Arc<dyn EventBroadcaster>,
}

impl SubagentEventEmitter {
    pub fn new(broadcaster: Arc<dyn EventBroadcaster>) -> Self {
        Self { broadcaster }
    }

    pub fn spawned(&self, payload: SubagentSpawnedPayload) {
        self.broadcast(SPAWNED_EVENT, &payload);
    }

    pub fn status_changed(&self, payload: SubagentStatusChangedPayload) {
        self.broadcast(STATUS_CHANGED_EVENT, &payload);
    }

    fn broadcast<T: serde::Serialize>(&self, name: &str, payload: &T) {
        match serde_json::to_value(payload) {
            Ok(value) => self.broadcaster.broadcast(WebSocketMessage::new(name, value)),
            Err(err) => tracing::error!(event_name = name, error = %err, "subagent event payload serialization failed"),
        }
    }
}

/// Convenience constructor for a status-changed payload.
#[allow(clippy::too_many_arguments)]
pub fn status_changed_payload(
    user_id: impl Into<String>,
    parent_conversation_id: impl Into<String>,
    subagent_id: impl Into<String>,
    conversation_id: impl Into<String>,
    name: impl Into<String>,
    title: impl Into<String>,
    status: aionui_api_types::SubagentStatus,
    error: Option<String>,
) -> SubagentStatusChangedPayload {
    SubagentStatusChangedPayload {
        user_id: user_id.into(),
        parent_conversation_id: parent_conversation_id.into(),
        subagent_id: subagent_id.into(),
        conversation_id: conversation_id.into(),
        name: name.into(),
        title: title.into(),
        status,
        error,
    }
}
