use crate::error::DbError;
use crate::models::NoteRow;

/// Parameters for updating a note. All fields are optional; `None`
/// means "keep the current value".
///
/// `notebook_id` is tri-state: `None` preserves the existing value;
/// `Some(None)` clears the notebook reference; `Some(Some(id))` sets
/// it (the service layer validates that the id exists).
#[derive(Debug, Clone, Default)]
pub struct UpdateNoteParams {
    pub title: Option<String>,
    pub file_path: Option<String>,
    pub notebook_id: Option<Option<String>>,
    pub summary: Option<Option<String>>,
    pub star: Option<i64>,
}

/// Filter for `list_filtered`. Every field is optional; absent means
/// "no filter on this column". `tag` requires a join against `note_tags`.
#[derive(Debug, Clone, Default)]
pub struct ListNotesFilter {
    pub notebook_id: Option<String>,
    pub tag: Option<String>,
    pub starred: Option<bool>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

/// Data access abstraction for the `notes` table.
///
/// Every method that touches an existing row is scoped by the owning
/// `user_id`: a row belonging to another account is invisible, and
/// `update`/`delete` report `DbError::NotFound` for it.
#[async_trait::async_trait]
pub trait INoteRepository: Send + Sync {
    async fn insert(&self, row: &NoteRow) -> Result<(), DbError>;

    /// Update a note by ID. Touches `updated_at` automatically.
    /// Returns `DbError::NotFound` if absent or owned by another user.
    async fn update(&self, id: &str, user_id: &str, params: &UpdateNoteParams) -> Result<(), DbError>;

    /// Delete a note by ID. Returns `DbError::NotFound` if absent
    /// or owned by another user.
    async fn delete(&self, id: &str, user_id: &str) -> Result<(), DbError>;

    /// Returns a single note by ID, or `None` if not found or owned by
    /// another user.
    async fn get_by_id(&self, id: &str, user_id: &str) -> Result<Option<NoteRow>, DbError>;

    /// Filtered list of one account's notes, ordered by `updated_at` DESC.
    /// When `tag` is set, results are additionally restricted to notes
    /// that have that tag attached.
    async fn list_filtered(&self, filter: &ListNotesFilter, user_id: &str) -> Result<Vec<NoteRow>, DbError>;

    /// Notes whose title or summary contain `keyword`, ordered by
    /// `updated_at` DESC and capped at `limit`.
    ///
    /// Only the indexed metadata is searched here — the note body lives in a
    /// Markdown file and is scanned by the service layer, which knows the
    /// workspace layout.
    async fn search_by_keyword(&self, keyword: &str, user_id: &str, limit: i64) -> Result<Vec<NoteRow>, DbError>;

    /// List notes whose `file_path` matches exactly. Used by sync.
    /// `file_path` is only unique within one account's note set.
    async fn get_by_file_path(&self, file_path: &str, user_id: &str) -> Result<Option<NoteRow>, DbError>;

    /// All notes for a given notebook id, ordered by `updated_at` DESC.
    /// Used by the `GET /api/notebooks/{id}/notes` endpoint.
    async fn list_by_notebook(&self, notebook_id: &str, user_id: &str) -> Result<Vec<NoteRow>, DbError>;

    /// All notes of one account with their file paths, used by sync to
    /// build the `notes_on_disk` set.
    async fn list_all_paths(&self, user_id: &str) -> Result<Vec<(String, String, i64)>, DbError>;
    // (id, file_path, updated_at)

    /// All notes of one account whose `summary` is still NULL, as
    /// `(id, file_path)` pairs. Used by sync to backfill previews for
    /// notes created before the preview column was populated.
    async fn list_missing_summary(&self, user_id: &str) -> Result<Vec<(String, String)>, DbError>;

    /// Set `summary` on one note WITHOUT touching `updated_at`.
    ///
    /// Used by the sync backfill. The note list is ordered by `updated_at`
    /// DESC, so bumping it here would silently reshuffle the user's list.
    /// Returns `DbError::NotFound` if absent or owned by another user.
    async fn set_summary(&self, id: &str, user_id: &str, summary: Option<String>) -> Result<(), DbError>;

    /// Upsert by `file_path`. Used by sync when ingesting a new file.
    /// Returns the resulting `NoteRow` after insert.
    async fn upsert_by_file_path(&self, row: &NoteRow) -> Result<NoteRow, DbError>;
}
