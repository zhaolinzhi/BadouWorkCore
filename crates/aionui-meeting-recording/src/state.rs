use std::sync::Arc;

use crate::chunk_store::ChunkStore;
use crate::service::MeetingRecordingService;
use crate::workspace::WorkspaceConfig;

/// 会议录音路由的状态。
#[derive(Clone)]
pub struct MeetingRecordingRouterState {
    pub service: Arc<MeetingRecordingService>,
    pub workspace: Arc<WorkspaceConfig>,
    pub chunk_store: Arc<ChunkStore>,
}
