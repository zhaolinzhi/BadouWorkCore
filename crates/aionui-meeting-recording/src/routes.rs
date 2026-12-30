#![allow(clippy::disallowed_types)]

use axum::Json;
use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Multipart, Path, State};
use axum::http::StatusCode;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use tower_http::limit::RequestBodyLimitLayer;

use aionui_api_types::{
    ApiResponse, CreateRecordingRequest, CreateRecordingResponse, MeetingRecordingResponse, RecordingChunkResponse,
    TranscribeRecordingResponse,
};
use aionui_auth::CurrentUser;
use aionui_common::ApiError;
use aionui_common::constants::UPLOAD_MAX_SIZE;
use aionui_db::DbError;

use crate::error::MeetingRecordingError;
use crate::state::MeetingRecordingRouterState;

/// 将数据库层错误映射为 API 层错误。
fn db_error_to_api_error(err: DbError) -> ApiError {
    match err {
        DbError::NotFound(msg) => ApiError::NotFound(msg),
        DbError::Conflict(msg) => ApiError::Conflict(msg),
        DbError::Query(e) => ApiError::Internal(format!("Database error: {e}")),
        DbError::Migration(e) => ApiError::Internal(format!("Migration error: {e}")),
        DbError::Init(msg) => ApiError::Internal(format!("Database init error: {msg}")),
    }
}

/// 将业务层错误统一映射为 HTTP 层错误。
impl From<MeetingRecordingError> for ApiError {
    fn from(err: MeetingRecordingError) -> Self {
        match err {
            MeetingRecordingError::RecordingNotFound(msg) => ApiError::NotFound(msg),
            MeetingRecordingError::ChunkNotFound(msg) => ApiError::NotFound(msg),
            MeetingRecordingError::DuplicateChunk(msg) => ApiError::Conflict(msg),
            MeetingRecordingError::InvalidRequest(msg) => ApiError::BadRequest(msg),
            MeetingRecordingError::WorkspaceInit(msg) => ApiError::Internal(format!("Workspace error: {msg}")),
            MeetingRecordingError::TranscriptionFailed(msg) => ApiError::Internal(msg),
            MeetingRecordingError::Database(db_err) => db_error_to_api_error(db_err),
            MeetingRecordingError::Json(e) => ApiError::Internal(format!("JSON error: {e}")),
            MeetingRecordingError::FileIo { path, source } => {
                ApiError::Internal(format!("File I/O error at '{path}': {source}"))
            }
            MeetingRecordingError::FileNotFound(msg) => ApiError::NotFound(msg),
        }
    }
}

/// 构建会议录音路由，挂在 Axum Router 上。
///
/// 路由前缀均为 `/api/meeting-recordings`。
pub fn meeting_recording_routes(state: MeetingRecordingRouterState) -> Router {
    // 上传路由自带 body 上限（30MB）：先关掉全局的 DefaultBodyLimit
    // （否则 Multipart 会被全局的 10MB 掐断），再压上 RequestBodyLimitLayer。
    let upload_router = Router::new()
        .route("/api/meeting-recordings/{id}/chunks/{index}", put(upload_chunk))
        .layer(DefaultBodyLimit::disable())
        .layer(RequestBodyLimitLayer::new(UPLOAD_MAX_SIZE))
        .with_state(state.clone());

    Router::new()
        .route("/api/meeting-recordings", get(list_recordings).post(create_recording))
        .route(
            "/api/meeting-recordings/{id}",
            get(get_recording).delete(delete_recording),
        )
        .route("/api/meeting-recordings/{id}/chunks/{index}", get(read_chunk))
        .route("/api/meeting-recordings/{id}/transcribe", post(transcribe_recording))
        .route(
            "/api/meeting-recordings/{id}/cancel-transcribe",
            post(cancel_transcribe),
        )
        .route("/api/meeting-recordings/{id}/polish", post(polish_recording))
        .with_state(state)
        .merge(upload_router)
}

// ── 路由处理器 ────────────────────────────────────────────────────

/// `GET /api/meeting-recordings` — 列出全部录音（含每片转写）。
async fn list_recordings(
    State(state): State<MeetingRecordingRouterState>,
    Extension(user): Extension<CurrentUser>,
) -> Result<Json<ApiResponse<Vec<MeetingRecordingResponse>>>, ApiError> {
    let recordings = state.service.list_recordings(&user.id).await?;
    Ok(Json(ApiResponse::ok(recordings)))
}

/// `POST /api/meeting-recordings` — 建记录，返回 `{ id }`。
async fn create_recording(
    State(state): State<MeetingRecordingRouterState>,
    Extension(user): Extension<CurrentUser>,
    body: Result<Json<CreateRecordingRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ApiResponse<CreateRecordingResponse>>), ApiError> {
    let Json(req) = body.map_err(ApiError::from)?;
    let created = state.service.create_recording(req, &user.id).await?;
    Ok((StatusCode::CREATED, Json(ApiResponse::ok(created))))
}

/// `GET /api/meeting-recordings/{id}` — 取单条录音（含每片转写）。前端轮询用。
async fn get_recording(
    State(state): State<MeetingRecordingRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<MeetingRecordingResponse>>, ApiError> {
    let recording = state.service.get_recording(&id, &user.id).await?;
    Ok(Json(ApiResponse::ok(recording)))
}

/// `DELETE /api/meeting-recordings/{id}` — 删记录 + 删磁盘目录。
async fn delete_recording(
    State(state): State<MeetingRecordingRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    state.service.delete_recording(&id, &user.id).await?;
    Ok(Json(ApiResponse::ok(())))
}

/// `PUT /api/meeting-recordings/{id}/chunks/{index}` — 上传一片音频。
///
/// multipart 里可带两个字段：
/// - `file` —— 原始录音分片（webm/opus），**必需**；
/// - `pcm`  —— 同一片的 WAV（16kHz 单声道 PCM），可选。
///   本地转写引擎吃 WAV，而 webm 里的 Opus 没有纯 Rust 解码器 ——
///   所以本地引擎模式下前端会同时上传 PCM，远程引擎模式不需要它。
async fn upload_chunk(
    State(state): State<MeetingRecordingRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path((id, index)): Path<(String, i64)>,
    mut multipart: Multipart,
) -> Result<(StatusCode, Json<ApiResponse<RecordingChunkResponse>>), ApiError> {
    let mut file_data: Option<Vec<u8>> = None;
    let mut pcm_data: Option<Vec<u8>> = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::BadRequest(format!("multipart error: {e}")))?
    {
        let name = field.name().unwrap_or_default().to_owned();
        if name != "file" && name != "pcm" {
            continue;
        }
        let bytes = field
            .bytes()
            .await
            .map_err(|e| ApiError::BadRequest(format!("multipart read error: {e}")))?
            .to_vec();
        if name == "file" {
            file_data = Some(bytes);
        } else {
            pcm_data = Some(bytes);
        }
    }

    let bytes = file_data.ok_or_else(|| ApiError::BadRequest("missing 'file' field".into()))?;
    let chunk = state.service.upload_chunk(&id, index, &user.id, bytes).await?;
    if let Some(pcm) = pcm_data {
        state.service.save_chunk_pcm(&id, index, &user.id, pcm).await?;
    }
    Ok((StatusCode::CREATED, Json(ApiResponse::ok(chunk))))
}

/// `GET /api/meeting-recordings/{id}/chunks/{index}` — 取一片音频的字节。
async fn read_chunk(
    State(state): State<MeetingRecordingRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path((id, index)): Path<(String, i64)>,
) -> Result<impl IntoResponse, ApiError> {
    let (bytes, mime_type) = state.service.read_chunk(&id, index, &user.id).await?;
    let content_type = mime_type.split(';').next().unwrap_or(&mime_type).trim().to_owned();
    let mut response = bytes.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_str(&content_type)
            .unwrap_or_else(|_| header::HeaderValue::from_static("application/octet-stream")),
    );
    Ok(response)
}

/// `POST /api/meeting-recordings/{id}/transcribe` — 起后台转写，立即返回。
async fn transcribe_recording(
    State(state): State<MeetingRecordingRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<TranscribeRecordingResponse>>, ApiError> {
    let result = state.service.start_transcription(&id, &user.id).await?;
    Ok(Json(ApiResponse::ok(result)))
}

/// `POST /api/meeting-recordings/{id}/cancel-transcribe` — 协作式取消。
async fn cancel_transcribe(
    State(state): State<MeetingRecordingRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    state.service.cancel_transcription(&id, &user.id).await?;
    Ok(Json(ApiResponse::ok(())))
}

/// `POST /api/meeting-recordings/{id}/polish` — 显式触发一次 LLM 整理。
async fn polish_recording(
    State(state): State<MeetingRecordingRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    state.service.polish_recording_now(&id, &user.id).await?;
    Ok(Json(ApiResponse::ok(())))
}
