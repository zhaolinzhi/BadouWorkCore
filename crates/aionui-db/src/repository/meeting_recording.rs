use crate::error::DbError;
use crate::models::{MeetingRecordingRow, RecordingChunkRow};

/// Data access abstraction for the `meeting_recordings` and
/// `recording_chunks` tables.
///
/// Every method that touches an existing row is scoped by the owning
/// `user_id`: a row belonging to another account is invisible, and
/// update/delete report `DbError::NotFound` for it.
#[async_trait::async_trait]
pub trait IMeetingRecordingRepository: Send + Sync {
    /// Insert a new recording row.
    async fn insert_recording(&self, row: &MeetingRecordingRow) -> Result<(), DbError>;

    /// Insert a new chunk row. Fails with `DbError::Conflict` when
    /// `(recording_id, chunk_index)` already exists.
    async fn insert_chunk(&self, row: &RecordingChunkRow) -> Result<(), DbError>;

    /// Returns a single recording by ID, or `None` if not found or owned by
    /// another user.
    async fn get_recording(&self, id: &str, user_id: &str) -> Result<Option<MeetingRecordingRow>, DbError>;

    /// One account's recordings, ordered by `created_at` DESC.
    async fn list_recordings(&self, user_id: &str) -> Result<Vec<MeetingRecordingRow>, DbError>;

    /// One recording's chunks, ordered by `chunk_index` ASC. Chunks owned by
    /// another user are invisible.
    async fn list_chunks(&self, recording_id: &str, user_id: &str) -> Result<Vec<RecordingChunkRow>, DbError>;

    /// Maintenance query backing the one-shot startup backfill: recordings
    /// whose finished text (`polished_text`) is still missing but which already
    /// have at least one non-empty transcribed chunk. Deliberately NOT scoped
    /// by `user_id` — the repair runs once per process across all accounts,
    /// and the per-row writes it feeds stay user-scoped. Returns at most
    /// `limit` rows, oldest first.
    async fn list_rows_missing_text(&self, limit: u32) -> Result<Vec<MeetingRecordingRow>, DbError>;

    /// Mark a chunk as transcribed. Touches `updated_at`.
    /// Returns `DbError::NotFound` if absent or owned by another user.
    async fn update_chunk_transcribed(
        &self,
        chunk_id: &str,
        user_id: &str,
        transcription: &str,
        raw: Option<&str>,
    ) -> Result<(), DbError>;

    /// Mark a chunk as failed with the given error message. Touches `updated_at`.
    /// Returns `DbError::NotFound` if absent or owned by another user.
    async fn update_chunk_failed(&self, chunk_id: &str, user_id: &str, error: &str) -> Result<(), DbError>;

    /// Update a recording's text-production state (`polished_text`,
    /// `polish_status`, `polish_error`). The column contract lives in
    /// `aionui-meeting-recording`'s `transcript` module; this method writes
    /// exactly what it is given. Returns `DbError::NotFound` when absent or
    /// owned by another user.
    async fn update_recording_polish(
        &self,
        id: &str,
        user_id: &str,
        polished_text: Option<&str>,
        polish_status: &str,
        polish_error: Option<&str>,
    ) -> Result<(), DbError>;

    /// Delete a recording and all of its chunks.
    /// Returns `DbError::NotFound` if absent or owned by another user.
    async fn delete_recording(&self, id: &str, user_id: &str) -> Result<(), DbError>;

    /// Delete a recording's chunks without touching the recording row.
    async fn delete_chunks(&self, recording_id: &str, user_id: &str) -> Result<(), DbError>;
}
