//! Conversation-level subagent runtime: parent conversations spawn child
//! agent conversations through the `subagent_*` MCP tool surface.

mod error;
mod events;
mod mcp;
mod ports;
mod projection;
mod registry;
mod routes;
mod service;
mod state;
#[cfg(test)]
mod test_utils;

pub use error::SubagentError;
pub use events::{SPAWNED_EVENT, STATUS_CHANGED_EVENT, SubagentEventEmitter};
pub use mcp::SubagentMcpServer;
pub use ports::{
    ParentRuntimeProfile, ProjectedSubagentState, SubagentConversationCreateRequest, SubagentConversationCreateResult,
    SubagentConversationPort,
};
pub use projection::{projection_marker, status_from_projection_content};
pub use routes::subagent_routes;
pub use service::{SpawnSubagentAck, SpawnSubagentRequest, SubagentService, WAIT_TIMEOUT_MS};
pub use state::SubagentRouterState;

#[cfg(test)]
pub use test_utils::{InMemoryConversationPort, build_test_service};
