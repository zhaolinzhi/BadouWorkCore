use std::sync::Arc;

use crate::service::SubagentService;

/// Shared state for subagent route handlers.
#[derive(Clone)]
pub struct SubagentRouterState {
    pub service: Arc<SubagentService>,
}
