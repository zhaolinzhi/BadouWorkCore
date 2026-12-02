use std::sync::Arc;

use crate::assets::AssetStore;
use crate::file_store::MdFileStore;
use crate::service::NotebookService;
use crate::workspace::WorkspaceConfig;

#[derive(Clone)]
pub struct NotebookRouterState {
    pub service: Arc<NotebookService>,
    pub workspace: Arc<WorkspaceConfig>,
    pub file_store: Arc<MdFileStore>,
    /// 笔记图片的落盘存储(`<用户笔记目录>/assets/<note_id>/`)。
    pub asset_store: Arc<AssetStore>,
}
