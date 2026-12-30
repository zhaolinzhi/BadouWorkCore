use aionui_api_types::SubagentStatus;

use crate::registry::SubagentSlot;

/// Derive a roster item from a memory slot.
pub fn item_from_slot(slot: &SubagentSlot) -> aionui_api_types::SubagentItem {
    aionui_api_types::SubagentItem {
        subagent_id: slot.subagent_id.clone(),
        parent_conversation_id: slot.parent_conversation_id.clone(),
        conversation_id: slot.conversation_id.clone(),
        name: slot.name.clone(),
        title: slot.title.clone(),
        task: slot.task.clone(),
        status: slot.status,
        error: slot.error.clone(),
        result: slot.result.clone(),
        created_at: slot.created_at,
        updated_at: slot.updated_at,
    }
}

/// Status string carried by the persisted projection message.
///
/// The projection message is the durable fallback for roster status: when a
/// backend restart drops the memory registry, the roster endpoint re-derives
/// each child's status from its projected bubble in the parent conversation
/// (`subagent_projection: true`, content carries `[subagent:STATUS] ...`).
/// Render the projection marker prefix for a status.
pub fn projection_marker(status: SubagentStatus) -> &'static str {
    match status {
        SubagentStatus::Starting => "subagent:starting",
        SubagentStatus::Running => "subagent:running",
        SubagentStatus::Completed => "subagent:completed",
        SubagentStatus::Failed => "subagent:failed",
        SubagentStatus::Cancelled => "subagent:cancelled",
    }
}

/// Extract a subagent status from a persisted message's parsed content JSON,
/// when it carries the projection marker. Returns `None` for regular messages.
pub fn status_from_projection_content(content: &serde_json::Value) -> Option<SubagentStatus> {
    let marker = content.get("subagent_projection")?.as_str()?;
    let status = marker.split(':').nth(1)?;
    match status {
        "starting" => Some(SubagentStatus::Starting),
        "running" => Some(SubagentStatus::Running),
        "completed" => Some(SubagentStatus::Completed),
        "failed" => Some(SubagentStatus::Failed),
        "cancelled" => Some(SubagentStatus::Cancelled),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projection_marker_roundtrips_every_status() {
        for status in [
            SubagentStatus::Starting,
            SubagentStatus::Running,
            SubagentStatus::Completed,
            SubagentStatus::Failed,
            SubagentStatus::Cancelled,
        ] {
            let marker = projection_marker(status);
            let content = serde_json::json!({ "subagent_projection": marker });
            assert_eq!(status_from_projection_content(&content), Some(status));
        }
    }

    #[test]
    fn regular_messages_are_not_projections() {
        assert_eq!(
            status_from_projection_content(&serde_json::json!({ "content": "hi" })),
            None
        );
        assert_eq!(
            status_from_projection_content(&serde_json::json!({ "subagent_projection": "bogus:x" })),
            None
        );
    }
}
