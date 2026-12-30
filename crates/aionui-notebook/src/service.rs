use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use aionui_api_types::{
    CreateNoteRequest, CreateNotebookRequest, ListNotesQuery, NoteContentPageResponse, NoteResponse, NoteSearchHit,
    NotebookResponse, RawNoteResponse, StarToggleResponse, TagResponse, TagsListResponse, UpdateNoteRequest,
    UpdateNotebookRequest,
};
use aionui_common::TimestampMs;
use aionui_db::{
    INoteRepository, INotebookRepository, ITagRepository, ListNotesFilter, NoteRow, NotebookRow,
    SqliteNotebookRepository, SqlitePool, UpdateNoteParams, UpdateNotebookParams,
};

use crate::assets::AssetStore;
use crate::error::NotebookError;
use crate::file_store::MdFileStore;
use crate::sync::WorkspaceSync;
use crate::workspace::{WorkspaceConfig, generate_md_filename};

/// 关键词搜索的默认返回条数。
const DEFAULT_SEARCH_LIMIT: usize = 20;

/// 关键词搜索的返回条数上限。
const MAX_SEARCH_LIMIT: usize = 100;

/// 一次搜索最多扫描多少篇笔记正文。
///
/// 正文在 Markdown 文件里，只能逐个读；扫描量与笔记数成正比，所以要封顶。
/// 只扫「最近更新的」这些笔记（按 `updated_at` 倒序），旧笔记命中不到也不算错。
const MAX_BODY_SCAN_NOTES: usize = 500;

/// 分页读正文的默认页长（字符）。
const DEFAULT_CONTENT_PAGE_LENGTH: u32 = 8000;

#[derive(Clone)]
pub struct NotebookService {
    notebook_repo: Arc<dyn INotebookRepository>,
    note_repo: Arc<dyn INoteRepository>,
    tag_repo: Arc<dyn ITagRepository>,
    file_store: MdFileStore,
    /// 笔记图片的落盘存储(`<用户笔记目录>/assets/<note_id>/`)。
    asset_store: AssetStore,
    /// 保留当前 notebook 模块绑定的工作区配置，便于在 service 层做路径/作用域决策。
    /// 实际写入路径目前由 `file_store` 解析，因此该字段暂未被直接读取。
    #[allow(dead_code)]
    workspace: WorkspaceConfig,
    pool: SqlitePool,
    /// 磁盘与索引的对齐器。reconcile 必须按账号执行，因此由 service 在读路径上按需触发。
    sync: WorkspaceSync,
    /// 已完成首次 reconcile 的账号。同一个账号只对齐一次。
    reconciled_users: Arc<Mutex<HashSet<String>>>,
}

impl NotebookService {
    /// 构造 `NotebookService`。依赖通过 trait 注入，便于测试替换。
    pub fn new(
        notebook_repo: Arc<dyn INotebookRepository>,
        note_repo: Arc<dyn INoteRepository>,
        tag_repo: Arc<dyn ITagRepository>,
        file_store: MdFileStore,
        workspace: WorkspaceConfig,
        pool: SqlitePool,
    ) -> Self {
        let sync = WorkspaceSync::new(
            workspace.clone(),
            file_store.clone(),
            note_repo.clone(),
            notebook_repo.clone(),
            tag_repo.clone(),
        );
        let asset_store = AssetStore::new(workspace.root.clone());
        Self {
            notebook_repo,
            note_repo,
            tag_repo,
            file_store,
            asset_store,
            workspace,
            pool,
            sync,
            reconciled_users: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// 确保该账号的工作区与数据库索引一致。同一账号只执行一次。
    ///
    /// 正文现在按账号落在各自的目录里，reconcile 只能按账号做：一次针对某个账号的
    /// reconcile 不能删掉别的账号的行。因此这里按账号记账，谁的目录第一次被读，
    /// 才为谁跑一次对齐。
    pub async fn ensure_user_workspace_synced(&self, user_id: &str) -> Result<(), NotebookError> {
        let should_run = {
            let mut guard = self.reconciled_users.lock().unwrap();
            guard.insert(user_id.to_owned())
        };
        if !should_run {
            return Ok(());
        }
        self.sync.reconcile_for(user_id).await?;
        Ok(())
    }

    // ── Notebooks ────────────────────────────────────────────────

    /// 创建一个新笔记本。
    ///
    /// - `name` 不能为空（trim 后判定）。
    /// - `name` 不能与该账号已有笔记本重名，否则返回 `DuplicateName`。
    /// - `user_id` 为当前登录账号，新建行归属于该账号。
    pub async fn create_notebook(
        &self,
        req: CreateNotebookRequest,
        user_id: &str,
    ) -> Result<NotebookResponse, NotebookError> {
        let name = req.name.trim().to_owned();
        if name.is_empty() {
            return Err(NotebookError::InvalidRequest("name must not be empty".into()));
        }
        if self.notebook_repo.find_by_name(&name, user_id).await?.is_some() {
            return Err(NotebookError::DuplicateName(name));
        }
        let now = now_ms();
        let row = NotebookRow {
            id: generate_prefixed_id("nb"),
            name,
            description: req.description,
            user_id: user_id.to_owned(),
            created_at: now,
            updated_at: now,
        };
        SqliteNotebookRepository::new(self.pool.clone()).insert(&row).await?;
        Ok(to_notebook_response(&row))
    }

    /// 列出当前账号的所有笔记本（不分页，按仓库默认排序）。
    pub async fn list_notebooks(&self, user_id: &str) -> Result<Vec<NotebookResponse>, NotebookError> {
        self.ensure_user_workspace_synced(user_id).await?;
        let rows = self.notebook_repo.list_all(user_id).await?;
        Ok(rows.iter().map(to_notebook_response).collect())
    }

    /// 获取某个笔记本及其下全部笔记。
    ///
    /// 若 `id` 不存在或不属于 `user_id`，返回 `NotebookNotFound`。
    pub async fn get_notebook_with_notes(
        &self,
        id: &str,
        user_id: &str,
    ) -> Result<(NotebookResponse, Vec<NoteResponse>), NotebookError> {
        let notebook = self
            .notebook_repo
            .get_by_id(id, user_id)
            .await?
            .ok_or_else(|| NotebookError::NotebookNotFound(id.to_owned()))?;
        let notes = self.note_repo.list_by_notebook(&notebook.id, user_id).await?;
        let note_responses = self.rows_to_responses(notes, user_id).await?;
        Ok((to_notebook_response(&notebook), note_responses))
    }

    /// 更新笔记本元数据（名称或描述）。`req` 字段为 tri-state：
    /// - `None` 不修改；
    /// - `Some(value)` 则设置为 `value`。
    ///
    /// 若新名称与该账号已有笔记本重名（且不是自身）则返回 `DuplicateName`。
    pub async fn update_notebook(
        &self,
        id: &str,
        req: UpdateNotebookRequest,
        user_id: &str,
    ) -> Result<NotebookResponse, NotebookError> {
        if let Some(ref name) = req.name
            && name.trim().is_empty()
        {
            return Err(NotebookError::InvalidRequest("name must not be empty".into()));
        }
        if let Some(ref new_name) = req.name
            && let Some(existing) = self.notebook_repo.find_by_name(new_name, user_id).await?
            && existing.id != id
        {
            return Err(NotebookError::DuplicateName(new_name.clone()));
        }
        let params = UpdateNotebookParams {
            name: req.name,
            description: req.description,
        };
        self.notebook_repo.update(id, user_id, &params).await?;
        let row = self
            .notebook_repo
            .get_by_id(id, user_id)
            .await?
            .ok_or_else(|| NotebookError::NotebookNotFound(id.to_owned()))?;
        Ok(to_notebook_response(&row))
    }

    /// 删除笔记本。当前实现不级联删除该笔记本下的笔记。
    pub async fn delete_notebook(&self, id: &str, user_id: &str) -> Result<(), NotebookError> {
        self.notebook_repo.delete(id, user_id).await?;
        Ok(())
    }

    // ── Notes ────────────────────────────────────────────────────

    /// 创建一个新笔记。
    ///
    /// - `title` 不能为空。
    /// - 路径参数 `path_notebook_id` 优先；若为空则回落到 `req.notebook_id`（见规范 §5）。
    /// - 目标笔记本必须属于 `user_id`，否则返回 `NotebookNotFound`。
    /// - 先写 Markdown 文件，再写 SQLite 元数据；若 SQLite 插入失败会自动清理已写入的文件。
    /// - 标签会先做 `insert_ignore_all` 后再 `set_note_tags` 建立关联。
    pub async fn create_note(
        &self,
        path_notebook_id: &str,
        req: CreateNoteRequest,
        user_id: &str,
    ) -> Result<NoteResponse, NotebookError> {
        let title = req.title.trim().to_owned();
        if title.is_empty() {
            return Err(NotebookError::InvalidRequest("title must not be empty".into()));
        }
        // Path id takes precedence over req.notebook_id (per spec §5).
        let effective_notebook_id: Option<String> = if !path_notebook_id.is_empty() {
            Some(path_notebook_id.to_owned())
        } else {
            req.notebook_id.clone()
        };
        if let Some(ref nb_id) = effective_notebook_id
            && self.notebook_repo.get_by_id(nb_id, user_id).await?.is_none()
        {
            return Err(NotebookError::NotebookNotFound(nb_id.clone()));
        }

        let id = generate_prefixed_id("nt");
        let file_name = generate_md_filename();
        let file_path = format!("notes/{file_name}");

        let now = now_ms();

        // Write the raw Markdown body — no metadata block.
        self.file_store.write(&file_path, &req.content, user_id).await?;

        let row = NoteRow {
            id: id.clone(),
            file_path: file_path.clone(),
            title,
            notebook_id: effective_notebook_id,
            summary: resolve_summary_for_create(&req.summary, &req.content),
            star: 0,
            user_id: user_id.to_owned(),
            created_at: now,
            updated_at: now,
        };
        if let Err(e) = self.note_repo.insert(&row).await {
            let _ = self.file_store.delete(&file_path, user_id).await;
            return Err(e.into());
        }

        if !req.tags.is_empty() {
            self.tag_repo.insert_ignore_all(&req.tags, user_id).await?;
            self.tag_repo.set_note_tags(&id, &req.tags, user_id).await?;
        }

        Ok(to_note_response(&row, req.tags))
    }

    /// 列出指定笔记本下的全部笔记。若笔记本不存在或不属于 `user_id`，返回 `NotebookNotFound`。
    pub async fn list_notes_by_notebook(
        &self,
        notebook_id: &str,
        user_id: &str,
    ) -> Result<Vec<NoteResponse>, NotebookError> {
        self.ensure_user_workspace_synced(user_id).await?;
        if self.notebook_repo.get_by_id(notebook_id, user_id).await?.is_none() {
            return Err(NotebookError::NotebookNotFound(notebook_id.to_owned()));
        }
        let rows = self.note_repo.list_by_notebook(notebook_id, user_id).await?;
        self.rows_to_responses(rows, user_id).await
    }

    /// 按查询条件（`notebook_id`、`tag`、`starred`、`limit`、`offset`）列出当前账号的笔记。
    pub async fn list_notes_filtered(
        &self,
        query: &ListNotesQuery,
        user_id: &str,
    ) -> Result<Vec<NoteResponse>, NotebookError> {
        self.ensure_user_workspace_synced(user_id).await?;
        let filter = ListNotesFilter {
            notebook_id: query.notebook_id.clone(),
            tag: query.tag.clone(),
            starred: query.starred,
            limit: query.limit.map(|n| n as i64),
            offset: query.offset.map(|n| n as i64),
        };
        let rows = self.note_repo.list_filtered(&filter, user_id).await?;
        self.rows_to_responses(rows, user_id).await
    }

    /// 按关键词搜索当前账号的笔记。
    ///
    /// 两段命中：
    /// 1. 标题 / 摘要 —— 直接查 SQLite（`search_by_keyword`）；
    /// 2. 正文 —— 正文在 Markdown 文件里，只能逐篇读，最多扫
    ///    [`MAX_BODY_SCAN_NOTES`] 篇（按 `updated_at` 倒序取最近更新的那些）。
    ///
    /// 命中项按 `updated_at` 倒序合并去重，最多返回 `limit` 条。
    /// 关键词为空时返回空列表（不是「全部」）—— 那是另一个语义，别混在一起。
    pub async fn search_notes(
        &self,
        keyword: &str,
        user_id: &str,
        limit: Option<usize>,
    ) -> Result<Vec<NoteSearchHit>, NotebookError> {
        self.ensure_user_workspace_synced(user_id).await?;
        let needle = keyword.trim();
        if needle.is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit.unwrap_or(DEFAULT_SEARCH_LIMIT).clamp(1, MAX_SEARCH_LIMIT);

        let mut rows = self.note_repo.search_by_keyword(needle, user_id, limit as i64).await?;
        let mut seen: HashSet<String> = rows.iter().map(|row| row.id.clone()).collect();

        // 元数据命中就已经够了时，不必再去扫正文。
        if rows.len() < limit {
            let lower_needle = needle.to_lowercase();
            let candidates = self
                .note_repo
                .list_filtered(
                    &ListNotesFilter {
                        limit: Some(MAX_BODY_SCAN_NOTES as i64),
                        ..Default::default()
                    },
                    user_id,
                )
                .await?;
            for row in candidates {
                if seen.contains(&row.id) {
                    continue;
                }
                // 正文读不出来（文件缺失）就跳过这条，不让一次搜索整体失败。
                let Ok(content) = self.file_store.read(&row.file_path, user_id).await else {
                    continue;
                };
                if content.to_lowercase().contains(&lower_needle) {
                    seen.insert(row.id.clone());
                    rows.push(row);
                }
            }
        }

        rows.sort_by_key(|row| std::cmp::Reverse(row.updated_at));
        rows.truncate(limit);
        Ok(rows.iter().map(to_note_search_hit).collect())
    }

    /// 分页读取笔记正文。
    ///
    /// `offset` / `length` 都按**字符**计（不是字节），多字节字符不会被切一半。
    /// 超出正文长度时返回空页且 `has_more = false`。
    pub async fn get_note_content_page(
        &self,
        id: &str,
        user_id: &str,
        offset: u32,
        length: Option<u32>,
    ) -> Result<NoteContentPageResponse, NotebookError> {
        let row = self
            .note_repo
            .get_by_id(id, user_id)
            .await?
            .ok_or_else(|| NotebookError::NoteNotFound(id.to_owned()))?;

        let content = match self.file_store.read(&row.file_path, user_id).await {
            Ok(content) => content,
            Err(NotebookError::FileNotFound(p)) => {
                tracing::warn!(note_id = %row.id, file = %p, "content page auto-repair: deleting orphan row");
                let _ = self.note_repo.delete(&row.id, user_id).await;
                String::new()
            }
            Err(e) => return Err(e),
        };

        let total_chars = content.chars().count() as u32;
        let start = offset.min(total_chars);
        let requested = length.unwrap_or(DEFAULT_CONTENT_PAGE_LENGTH);
        let page: String = content.chars().skip(start as usize).take(requested as usize).collect();
        let page_chars = page.chars().count() as u32;
        let end = start.saturating_add(page_chars);

        Ok(NoteContentPageResponse {
            id: row.id,
            title: row.title,
            offset: start,
            length: page_chars,
            total_chars,
            has_more: end < total_chars,
            content: page,
        })
    }

    /// 按 id 获取笔记元数据（含标签），不读文件正文。
    pub async fn get_note(&self, id: &str, user_id: &str) -> Result<NoteResponse, NotebookError> {
        self.ensure_user_workspace_synced(user_id).await?;
        let row = self
            .note_repo
            .get_by_id(id, user_id)
            .await?
            .ok_or_else(|| NotebookError::NoteNotFound(id.to_owned()))?;
        let tags = self.tag_repo.tags_for_note(&row.id, user_id).await?;
        Ok(to_note_response(&row, tags.into_iter().map(|t| t.name).collect()))
    }

    /// 获取笔记的原始 Markdown 正文。
    ///
    /// 若 SQLite 中存在记录但磁盘文件缺失，会自动删除孤儿行（自愈）并返回空内容。
    pub async fn get_note_raw(&self, id: &str, user_id: &str) -> Result<RawNoteResponse, NotebookError> {
        let row = self
            .note_repo
            .get_by_id(id, user_id)
            .await?
            .ok_or_else(|| NotebookError::NoteNotFound(id.to_owned()))?;
        match self.file_store.read(&row.file_path, user_id).await {
            Ok(content) => Ok(RawNoteResponse { id: row.id, content }),
            Err(NotebookError::FileNotFound(p)) => {
                tracing::warn!(note_id = %row.id, file = %p, "raw fetch auto-repair: deleting orphan row");
                let _ = self.note_repo.delete(&row.id, user_id).await;
                Ok(RawNoteResponse {
                    id: row.id,
                    content: String::new(),
                })
            }
            Err(e) => Err(e),
        }
    }

    /// 更新笔记。`req` 字段均为 tri-state：
    ///
    /// - `tags`: `None` 保持原标签，`Some(vec)` 整体替换为该标签集合。
    /// - `notebook_id`: `None` 保持；`Some(None)` 清除；`Some(Some(id))` 设置（需校验存在）。
    /// - `summary`: 同上。
    /// - `content`: 只有提供时才会重写磁盘文件；纯元数据更新不动文件正文。
    /// - `star`: 提供则覆盖，不提供则保持。
    pub async fn update_note(
        &self,
        id: &str,
        req: UpdateNoteRequest,
        user_id: &str,
    ) -> Result<NoteResponse, NotebookError> {
        if let Some(ref title) = req.title
            && title.trim().is_empty()
        {
            return Err(NotebookError::InvalidRequest("title must not be empty".into()));
        }

        let existing = self
            .note_repo
            .get_by_id(id, user_id)
            .await?
            .ok_or_else(|| NotebookError::NoteNotFound(id.to_owned()))?;

        let resolved_tags: Vec<String> = match &req.tags {
            Some(vec) => vec.clone(),
            None => self
                .tag_repo
                .tags_for_note(id, user_id)
                .await?
                .into_iter()
                .map(|t| t.name)
                .collect(),
        };

        // Tri-state notebook_id:
        //   None                       -> keep existing
        //   Some(None)                 -> clear
        //   Some(Some(id))             -> set (validate exists)
        let resolved_notebook_id: Option<String> = match &req.notebook_id {
            Some(opt) => {
                if let Some(new_id) = opt
                    && self.notebook_repo.get_by_id(new_id, user_id).await?.is_none()
                {
                    return Err(NotebookError::NotebookNotFound(new_id.clone()));
                }
                opt.clone()
            }
            None => existing.notebook_id.clone(),
        };

        let resolved_summary: Option<String> =
            resolve_summary_for_update(&req.summary, req.content.as_deref(), existing.summary.as_deref());

        // Only rewrite the file when content is provided. Metadata-only
        // updates touch SQLite only — the file body is opaque.
        if let Some(new_content) = &req.content {
            self.file_store.write(&existing.file_path, new_content, user_id).await?;
        }

        let star_i64 = req.star.map(|b| if b { 1 } else { 0 });
        let params = UpdateNoteParams {
            title: req.title.clone(),
            file_path: None,
            notebook_id: Some(resolved_notebook_id),
            summary: Some(resolved_summary),
            star: star_i64,
        };
        self.note_repo.update(id, user_id, &params).await?;

        if req.tags.is_some() {
            self.tag_repo.insert_ignore_all(&resolved_tags, user_id).await?;
            self.tag_repo.set_note_tags(id, &resolved_tags, user_id).await?;
        }

        let updated = self
            .note_repo
            .get_by_id(id, user_id)
            .await?
            .ok_or_else(|| NotebookError::NoteNotFound(id.to_owned()))?;
        let final_tags = self.tag_repo.tags_for_note(&updated.id, user_id).await?;
        Ok(to_note_response(
            &updated,
            final_tags.into_iter().map(|t| t.name).collect(),
        ))
    }

    /// 删除笔记：先删 SQLite 行，再尝试删除磁盘文件（失败不返回错误）。
    pub async fn delete_note(&self, id: &str, user_id: &str) -> Result<(), NotebookError> {
        let row = self
            .note_repo
            .get_by_id(id, user_id)
            .await?
            .ok_or_else(|| NotebookError::NoteNotFound(id.to_owned()))?;
        self.note_repo.delete(id, user_id).await?;
        let _ = self.file_store.delete(&row.file_path, user_id).await;
        // 笔记没了,它下面的图片也一并清掉(目录不存在时是 noop)。
        let _ = self.asset_store.remove_note_assets(user_id, id).await;
        Ok(())
    }

    // ── 笔记图片 ──────────────────────────────────────────────────

    /// 保存一张笔记图片,返回正文里该用的相对路径 `assets/<noteId>/<file>`。
    ///
    /// 笔记必须存在且属于当前账号 —— 否则一张图就可能挂到别人的笔记名下。
    pub async fn save_note_asset(
        &self,
        user_id: &str,
        note_id: &str,
        original_name: &str,
        bytes: Vec<u8>,
    ) -> Result<String, NotebookError> {
        self.note_repo
            .get_by_id(note_id, user_id)
            .await?
            .ok_or_else(|| NotebookError::NoteNotFound(note_id.to_owned()))?;
        self.asset_store.save(user_id, note_id, original_name, bytes).await
    }

    /// 读取一张笔记图片的字节。
    pub async fn read_note_asset(
        &self,
        user_id: &str,
        note_id: &str,
        file_name: &str,
    ) -> Result<Vec<u8>, NotebookError> {
        self.asset_store.read(user_id, note_id, file_name).await
    }

    /// 切换笔记星标状态（0 ↔ 1），返回最新状态。
    pub async fn toggle_star(&self, id: &str, user_id: &str) -> Result<StarToggleResponse, NotebookError> {
        let row = self
            .note_repo
            .get_by_id(id, user_id)
            .await?
            .ok_or_else(|| NotebookError::NoteNotFound(id.to_owned()))?;
        let new_star = if row.star == 0 { 1 } else { 0 };
        let params = UpdateNoteParams {
            star: Some(new_star),
            ..Default::default()
        };
        self.note_repo.update(id, user_id, &params).await?;
        Ok(StarToggleResponse {
            id: id.to_string(),
            star: new_star == 1,
        })
    }

    /// 列出当前账号的所有标签及其被引用次数（按 `tag_repo.list_with_counts` 结果）。
    pub async fn list_tags(&self, user_id: &str) -> Result<TagsListResponse, NotebookError> {
        let rows = self.tag_repo.list_with_counts(user_id).await?;
        let tags = rows
            .into_iter()
            .map(|r| TagResponse {
                name: r.name,
                count: r.count,
            })
            .collect();
        Ok(TagsListResponse { tags })
    }

    // ── Helpers ──────────────────────────────────────────────────

    /// 将一批 `NoteRow` 转成 `NoteResponse`，批量预取标签避免 N+1。
    async fn rows_to_responses(&self, rows: Vec<NoteRow>, user_id: &str) -> Result<Vec<NoteResponse>, NotebookError> {
        let ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
        let grouped = self.tag_repo.tags_for_notes(&ids, user_id).await?;
        Ok(rows
            .into_iter()
            .map(|row| {
                let tags = grouped
                    .get(&row.id)
                    .map(|tags| tags.iter().map(|t| t.name.clone()).collect())
                    .unwrap_or_default();
                to_note_response(&row, tags)
            })
            .collect())
    }
}

/// 决定新建笔记时写入的 `summary`。
///
/// `CreateNoteRequest.summary` 是 `Option<String>`：给出了非空值就用它；
/// 没给（或给的是空串）就从正文派生一个预览。
fn resolve_summary_for_create(requested: &Option<String>, content: &str) -> Option<String> {
    match requested {
        Some(s) if !s.trim().is_empty() => Some(s.clone()),
        _ => crate::preview::derive_summary(content),
    }
}

/// 决定更新笔记时写入的 `summary`。
///
/// `UpdateNoteRequest.summary` 是三态的：
/// - `Some(Some(s))`：调用方明确给出的值，直接采用；
/// - `Some(None)`：显式清空；
/// - `None`：请求里没给。这次改了正文就从新正文派生；连正文都没改就保留原值。
fn resolve_summary_for_update(
    requested: &Option<Option<String>>,
    new_content: Option<&str>,
    existing: Option<&str>,
) -> Option<String> {
    match requested {
        Some(explicit) => explicit.clone(),
        None => match new_content {
            Some(content) => crate::preview::derive_summary(content),
            None => existing.map(str::to_owned),
        },
    }
}

// ── Row → response 转换辅助函数 ──────────────────────────────────
/// 将 `NotebookRow` 转换为对外的 `NotebookResponse`。
fn to_notebook_response(row: &NotebookRow) -> NotebookResponse {
    NotebookResponse {
        id: row.id.clone(),
        name: row.name.clone(),
        description: row.description.clone(),
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

/// 将 `NoteRow` 转换为搜索命中项（只保留模型挑笔记需要的三个字段）。
fn to_note_search_hit(row: &NoteRow) -> NoteSearchHit {
    NoteSearchHit {
        id: row.id.clone(),
        title: row.title.clone(),
        summary: row.summary.clone(),
    }
}

/// 将 `NoteRow` 与一组标签名转换为对外的 `NoteResponse`。
fn to_note_response(row: &NoteRow, tags: Vec<String>) -> NoteResponse {
    NoteResponse {
        id: row.id.clone(),
        title: row.title.clone(),
        notebook_id: row.notebook_id.clone(),
        file_path: row.file_path.clone(),
        summary: row.summary.clone(),
        tags,
        star: row.star == 1,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

// ── 通用辅助函数 ──────────────────────────────────────────────

/// 当前时间戳（毫秒）。
fn now_ms() -> TimestampMs {
    aionui_common::now_ms()
}

/// 生成带前缀的 id（如 `"nb-xxx"`、`"nt-xxx"`）。
fn generate_prefixed_id(prefix: &str) -> String {
    aionui_common::generate_prefixed_id(prefix)
}
