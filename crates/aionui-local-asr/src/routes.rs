#![allow(clippy::disallowed_types)]

//! 本地 ASR 路由。
//!
//! 路由前缀均为 `/api/local-asr`。service 不 import axum —— 本文件只做
//! 请求响应转换。

use axum::Json;
use axum::Router;
use axum::extract::Path;
use axum::extract::State;
use axum::routing::{get, post};

use aionui_api_types::{
    ApiResponse, LocalAsrCatalogResponse, LocalAsrDownloadProgress, LocalAsrInstallResponse,
    LocalAsrRuntimeInstallResponse,
};
use aionui_common::ApiError;

use crate::error::LocalAsrError;
use crate::service::LocalAsrService;

/// 将业务层错误统一映射为 HTTP 层错误。
impl From<LocalAsrError> for ApiError {
    fn from(err: LocalAsrError) -> Self {
        match err {
            LocalAsrError::UnknownEntry(msg) => ApiError::NotFound(msg),
            LocalAsrError::NotInstalled(msg) => ApiError::NotFound(msg),
            LocalAsrError::FileNotFound(msg) => ApiError::NotFound(msg),
            LocalAsrError::InUse(msg) => ApiError::Conflict(msg),
            LocalAsrError::InvalidRequest(msg) => ApiError::BadRequest(msg),
            other => ApiError::Internal(other.to_string()),
        }
    }
}

/// 本地 ASR 路由的状态。
#[derive(Clone)]
pub struct LocalAsrRouterState {
    pub service: std::sync::Arc<LocalAsrService>,
}

/// 构建本地 ASR 路由。
pub fn local_asr_routes(state: LocalAsrRouterState) -> Router {
    Router::new()
        .route("/api/local-asr/catalog", get(get_catalog))
        .route("/api/local-asr/models/{id}/install", post(install_model))
        .route("/api/local-asr/runtimes/{id}/install", post(install_runtime))
        .route("/api/local-asr/tasks/{task_id}", get(get_task))
        .with_state(state)
}

/// `GET /api/local-asr/catalog` —— 清单 + 已安装状态。
async fn get_catalog(
    State(state): State<LocalAsrRouterState>,
) -> Result<Json<ApiResponse<LocalAsrCatalogResponse>>, ApiError> {
    Ok(Json(ApiResponse::ok(state.service.catalog_response())))
}

/// `POST /api/local-asr/models/{id}/install` —— 起后台下载任务。
async fn install_model(
    State(state): State<LocalAsrRouterState>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<LocalAsrInstallResponse>>, ApiError> {
    let result = state.service.start_install(&id)?;
    Ok(Json(ApiResponse::ok(result)))
}

/// `POST /api/local-asr/runtimes/{id}/install` —— 起后台运行时下载任务。
async fn install_runtime(
    State(state): State<LocalAsrRouterState>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<LocalAsrRuntimeInstallResponse>>, ApiError> {
    let result = state.service.start_runtime_install(&id)?;
    Ok(Json(ApiResponse::ok(result)))
}

/// `GET /api/local-asr/tasks/{task_id}` —— 下载进度。
async fn get_task(
    State(state): State<LocalAsrRouterState>,
    Path(task_id): Path<String>,
) -> Result<Json<ApiResponse<LocalAsrDownloadProgress>>, ApiError> {
    let progress = state.service.task_progress(&task_id)?;
    Ok(Json(ApiResponse::ok(progress)))
}
