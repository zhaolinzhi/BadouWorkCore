#![allow(clippy::disallowed_types)]

use axum::Json;
use axum::Router;
use axum::extract::Query;
use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, Extension, Json as ExtJson, Multipart, Path, State};
use axum::http::StatusCode;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use tower_http::limit::RequestBodyLimitLayer;

use aionui_api_types::{
    ApiResponse, CreateNoteRequest, CreateNotebookRequest, ListNotesQuery, NoteContentPageResponse, NoteContentQuery,
    NoteResponse, NotebookResponse, NotesSearchResponse, SearchNotesQuery, StarToggleResponse, TagsListResponse,
    UpdateNoteRequest, UpdateNotebookRequest,
};
use aionui_auth::CurrentUser;
use aionui_common::ApiError;
use aionui_common::constants::UPLOAD_MAX_SIZE;
use aionui_db::DbError;
use serde::Serialize;

use crate::error::NotebookError;
use crate::state::NotebookRouterState;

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

/// 将业务层 `NotebookError` 统一映射为 HTTP 层 `ApiError`。
impl From<NotebookError> for ApiError {
    fn from(err: NotebookError) -> Self {
        match err {
            NotebookError::NotebookNotFound(msg) => ApiError::NotFound(msg),
            NotebookError::NoteNotFound(msg) => ApiError::NotFound(msg),
            NotebookError::InvalidRequest(msg) => ApiError::BadRequest(msg),
            NotebookError::WorkspaceInit(msg) => ApiError::Internal(format!("Workspace error: {msg}")),
            NotebookError::FileIo { path, source } => {
                ApiError::Internal(format!("File I/O error at '{path}': {source}"))
            }
            NotebookError::FileNotFound(_) => ApiError::Internal("File not found (auto-repaired)".into()),
            NotebookError::InvalidMetadata(msg) => ApiError::BadRequest(format!("Invalid metadata: {msg}")),
            NotebookError::DuplicateName(msg) => ApiError::Conflict(msg),
            NotebookError::Database(db_err) => db_error_to_api_error(db_err),
            NotebookError::Json(e) => ApiError::Internal(format!("JSON error: {e}")),
        }
    }
}

#[derive(Serialize)]
struct NotebookWithNotesResponse {
    notebook: NotebookResponse,
    notes: Vec<NoteResponse>,
}

#[derive(Serialize)]
struct NotebookListResponse {
    notebooks: Vec<NotebookResponse>,
}

#[derive(Serialize)]
struct NoteListResponse {
    notes: Vec<NoteResponse>,
}

/// 构建 `notebook` 子路由，挂在 Axum Router 上。
///
/// 路由前缀均为 `/api/...`，具体见 [`notebook_routes`] 中每条 `.route(...)`。
///
/// 正文按账号存放，因此读接口必须在读之前把该账号的工作区与数据库索引对齐；
/// 这一步由 service 的读路径内部完成（`ensure_user_workspace_synced`），
/// 同一个账号只对齐一次，路由本身不需要额外处理。
pub fn notebook_routes(state: NotebookRouterState) -> Router {
    // 上传路由自带 body 上限(30MB):先关掉全局的 DefaultBodyLimit(否则
    // Multipart 会被全局的 10MB 掐断),再压上 RequestBodyLimitLayer。
    let upload_router = Router::new()
        .route("/api/notes/{id}/assets", post(upload_note_asset))
        .layer(DefaultBodyLimit::disable())
        .layer(RequestBodyLimitLayer::new(UPLOAD_MAX_SIZE))
        .with_state(state.clone());

    Router::new()
        // Notebooks
        .route("/api/notebooks", get(list_notebooks).post(create_notebook))
        .route(
            "/api/notebooks/{id}",
            get(get_notebook).put(update_notebook).delete(delete_notebook),
        )
        .route(
            "/api/notebooks/{id}/notes",
            get(list_notes_by_notebook).post(create_note),
        )
        // Notes (top-level)
        .route("/api/notes", get(list_notes).post(create_note_top))
        // 关键词搜索:命中标题/摘要/正文。独立路径而不是 `?q=` —— 搜索的返回
        // 形状(只含 id/标题/摘要)与普通列表不同,分开放免得一个查询参数改形状。
        .route("/api/notes/search", get(search_notes))
        .route("/api/notes/{id}", get(get_note).put(update_note).delete(delete_note))
        .route("/api/notes/{id}/raw", get(get_note_raw))
        // 分页读正文:按字符分页,给模型按需取长笔记用。
        .route("/api/notes/{id}/content", get(get_note_content))
        .route("/api/notes/{id}/star", post(toggle_star))
        // 笔记图片:按正文里的相对路径取回。
        .route("/api/notes/assets/{note_id}/{file_name}", get(get_note_asset))
        // Tags
        .route("/api/tags", get(list_tags))
        .with_state(state)
        .merge(upload_router)
}

// ── Notebook 路由处理器 ──────────────────────────────────────────

/// `GET /api/notebooks` — 列出全部笔记本。
async fn list_notebooks(
    State(state): State<NotebookRouterState>,
    Extension(user): Extension<CurrentUser>,
) -> Result<Json<ApiResponse<NotebookListResponse>>, ApiError> {
    let notebooks = state.service.list_notebooks(&user.id).await?;
    Ok(Json(ApiResponse::ok(NotebookListResponse { notebooks })))
}

/// `POST /api/notebooks` — 创建笔记本。
async fn create_notebook(
    State(state): State<NotebookRouterState>,
    Extension(user): Extension<CurrentUser>,
    body: Result<ExtJson<CreateNotebookRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ApiResponse<NotebookResponse>>), ApiError> {
    let ExtJson(req) = body.map_err(ApiError::from)?;
    let notebook = state.service.create_notebook(req, &user.id).await?;
    Ok((StatusCode::CREATED, Json(ApiResponse::ok(notebook))))
}

/// `GET /api/notebooks/{id}` — 获取笔记本详情（含其下全部笔记）。
async fn get_notebook(
    State(state): State<NotebookRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<NotebookWithNotesResponse>>, ApiError> {
    let (notebook, notes) = state.service.get_notebook_with_notes(&id, &user.id).await?;
    Ok(Json(ApiResponse::ok(NotebookWithNotesResponse { notebook, notes })))
}

/// `PUT /api/notebooks/{id}` — 更新笔记本元数据。
async fn update_notebook(
    State(state): State<NotebookRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    body: Result<ExtJson<UpdateNotebookRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<NotebookResponse>>, ApiError> {
    let ExtJson(req) = body.map_err(ApiError::from)?;
    let notebook = state.service.update_notebook(&id, req, &user.id).await?;
    Ok(Json(ApiResponse::ok(notebook)))
}

/// `DELETE /api/notebooks/{id}` — 删除笔记本。
async fn delete_notebook(
    State(state): State<NotebookRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    state.service.delete_notebook(&id, &user.id).await?;
    Ok(Json(ApiResponse::success()))
}

// ── Note 路由处理器 ──────────────────────────────────────────────

/// `GET /api/notebooks/{id}/notes` — 列出指定笔记本下的全部笔记。
async fn list_notes_by_notebook(
    State(state): State<NotebookRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<NoteListResponse>>, ApiError> {
    let notes = state.service.list_notes_by_notebook(&id, &user.id).await?;
    Ok(Json(ApiResponse::ok(NoteListResponse { notes })))
}

/// `POST /api/notebooks/{id}/notes` — 在指定笔记本下创建笔记。
async fn create_note(
    State(state): State<NotebookRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    body: Result<ExtJson<CreateNoteRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ApiResponse<NoteResponse>>), ApiError> {
    let ExtJson(req) = body.map_err(ApiError::from)?;
    let note = state.service.create_note(&id, req, &user.id).await?;
    Ok((StatusCode::CREATED, Json(ApiResponse::ok(note))))
}

/// `GET /api/notes` — 按查询条件（`notebook_id`、`tag`、`starred`、`limit`、`offset`）列出笔记。
async fn list_notes(
    State(state): State<NotebookRouterState>,
    Extension(user): Extension<CurrentUser>,
    Query(query): Query<ListNotesQuery>,
) -> Result<Json<ApiResponse<NoteListResponse>>, ApiError> {
    let notes = state.service.list_notes_filtered(&query, &user.id).await?;
    Ok(Json(ApiResponse::ok(NoteListResponse { notes })))
}

/// `POST /api/notes` — 顶层入口创建笔记。`req.notebook_id` 优先，
/// 路径中的笔记本 id 会传入但被忽略（service 层实际以请求体为准）。
async fn create_note_top(
    State(state): State<NotebookRouterState>,
    Extension(user): Extension<CurrentUser>,
    body: Result<ExtJson<CreateNoteRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ApiResponse<NoteResponse>>), ApiError> {
    let ExtJson(req) = body.map_err(ApiError::from)?;
    // Notebook id path param is irrelevant; req.notebook takes precedence.
    let note = state.service.create_note("", req, &user.id).await?;
    Ok((StatusCode::CREATED, Json(ApiResponse::ok(note))))
}

/// `GET /api/notes/search` — 按关键词搜索当前账号的笔记。
///
/// 命中标题、摘要与正文；返回 `id` / `title` / `summary`，不含本地路径。
async fn search_notes(
    State(state): State<NotebookRouterState>,
    Extension(user): Extension<CurrentUser>,
    Query(query): Query<SearchNotesQuery>,
) -> Result<Json<ApiResponse<NotesSearchResponse>>, ApiError> {
    let hits = state
        .service
        .search_notes(&query.q, &user.id, query.limit.map(|limit| limit as usize))
        .await?;
    Ok(Json(ApiResponse::ok(NotesSearchResponse { hits })))
}

/// `GET /api/notes/{id}` — 获取笔记元数据（含标签）。
async fn get_note(
    State(state): State<NotebookRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<NoteResponse>>, ApiError> {
    let note = state.service.get_note(&id, &user.id).await?;
    Ok(Json(ApiResponse::ok(note)))
}

/// `GET /api/notes/{id}/raw` — 获取笔记的原始 Markdown 正文。
///
/// 响应 `Content-Type: text/plain; charset=utf-8`，直接返回文件正文。
/// 若磁盘文件缺失（自愈后），正文为空字符串。
async fn get_note_raw(
    State(state): State<NotebookRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<axum::response::Response, ApiError> {
    let raw = state.service.get_note_raw(&id, &user.id).await?;
    Ok((
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        raw.content,
    )
        .into_response())
}

/// `GET /api/notes/{id}/content` — 分页读取笔记正文。
///
/// `offset` / `length` 都按字符计。响应带 `total_chars` 与 `has_more`，
/// 调用方据此决定要不要继续翻页。
async fn get_note_content(
    State(state): State<NotebookRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    Query(query): Query<NoteContentQuery>,
) -> Result<Json<ApiResponse<NoteContentPageResponse>>, ApiError> {
    let page = state
        .service
        .get_note_content_page(&id, &user.id, query.offset.unwrap_or(0), query.length)
        .await?;
    Ok(Json(ApiResponse::ok(page)))
}

/// `PUT /api/notes/{id}` — 更新笔记。
async fn update_note(
    State(state): State<NotebookRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    body: Result<ExtJson<UpdateNoteRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<NoteResponse>>, ApiError> {
    let ExtJson(req) = body.map_err(ApiError::from)?;
    let note = state.service.update_note(&id, req, &user.id).await?;
    Ok(Json(ApiResponse::ok(note)))
}

/// `DELETE /api/notes/{id}` — 删除笔记。
async fn delete_note(
    State(state): State<NotebookRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    state.service.delete_note(&id, &user.id).await?;
    Ok(Json(ApiResponse::success()))
}

/// `POST /api/notes/{id}/star` — 切换笔记星标状态。
async fn toggle_star(
    State(state): State<NotebookRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<StarToggleResponse>>, ApiError> {
    let resp = state.service.toggle_star(&id, &user.id).await?;
    Ok(Json(ApiResponse::ok(resp)))
}

/// `GET /api/tags` — 列出全部标签及其被引用次数。
async fn list_tags(
    State(state): State<NotebookRouterState>,
    Extension(user): Extension<CurrentUser>,
) -> Result<Json<ApiResponse<TagsListResponse>>, ApiError> {
    let tags = state.service.list_tags(&user.id).await?;
    Ok(Json(ApiResponse::ok(tags)))
}

// ── 笔记图片 ────────────────────────────────────────────────────

/// 图片扩展名 → Content-Type。
fn image_content_type(file_name: &str) -> &'static str {
    match file_name.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase()) {
        Some(ext) if ext == "png" => "image/png",
        Some(ext) if ext == "jpg" || ext == "jpeg" => "image/jpeg",
        Some(ext) if ext == "gif" => "image/gif",
        Some(ext) if ext == "webp" => "image/webp",
        Some(ext) if ext == "svg" => "image/svg+xml",
        Some(ext) if ext == "bmp" => "image/bmp",
        _ => "application/octet-stream",
    }
}

/// `POST /api/notes/{id}/assets` — 上传一张笔记图片。
///
/// multipart 字段名 `file`(与 Vditor 的 `upload.fieldName` 一致)。图片落盘到
/// `<用户笔记目录>/assets/<note_id>/`,文件名由后端生成,响应里给的是**正文
/// 相对路径** `assets/<note_id>/<file>` —— 正文里存它,渲染时再拼成 URL。
async fn upload_note_asset(
    State(state): State<NotebookRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    mut multipart: Multipart,
) -> Result<(StatusCode, Json<ApiResponse<String>>), ApiError> {
    let mut file_data: Option<Vec<u8>> = None;
    let mut file_name: Option<String> = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::BadRequest(format!("multipart error: {e}")))?
    {
        if field.name().unwrap_or("") != "file" {
            continue;
        }
        // `file_name()` 只在字段元数据上 —— 读 body 之前就要取。
        file_name = field.file_name().map(|name| name.to_owned());
        file_data = Some(
            field
                .bytes()
                .await
                .map_err(|e| ApiError::BadRequest(format!("failed to read file: {e}")))?
                .to_vec(),
        );
    }

    let file_data = file_data.ok_or_else(|| ApiError::BadRequest("missing 'file' field".to_owned()))?;
    let file_name = file_name.ok_or_else(|| ApiError::BadRequest("missing file name".to_owned()))?;

    let rel_path = state
        .service
        .save_note_asset(&user.id, &id, &file_name, file_data)
        .await?;
    Ok((StatusCode::CREATED, Json(ApiResponse::ok(rel_path))))
}

/// `GET /api/notes/assets/{note_id}/{file_name}` — 取回一张笔记图片。
///
/// 路径里的两段都做白名单校验(`assets.rs::AssetStore::validate`),越界的请求
/// 直接 400 —— 不给"猜路径"留口子。
async fn get_note_asset(
    State(state): State<NotebookRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path((note_id, file_name)): Path<(String, String)>,
) -> Result<axum::response::Response, ApiError> {
    let bytes = match state.service.read_note_asset(&user.id, &note_id, &file_name).await {
        Ok(bytes) => bytes,
        Err(NotebookError::FileNotFound(_)) => {
            return Err(ApiError::NotFound("asset not found".into()));
        }
        Err(e) => return Err(e.into()),
    };
    let content_type = image_content_type(&file_name);
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            // 文件名是内容唯一的 uuid,变了就是新图 —— 可以永久缓存。
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        bytes,
    )
        .into_response())
}
