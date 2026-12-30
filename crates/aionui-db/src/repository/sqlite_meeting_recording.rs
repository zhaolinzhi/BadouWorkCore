use aionui_common::now_ms;
use sqlx::SqlitePool;

use crate::error::DbError;
use crate::models::{MeetingRecordingRow, RecordingChunkRow};
use crate::repository::meeting_recording::IMeetingRecordingRepository;

/// SQLite-backed implementation of [`IMeetingRecordingRepository`].
#[derive(Clone, Debug)]
pub struct SqliteMeetingRecordingRepository {
    pool: SqlitePool,
}

impl SqliteMeetingRecordingRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

#[async_trait::async_trait]
impl IMeetingRecordingRepository for SqliteMeetingRecordingRepository {
    async fn insert_recording(&self, row: &MeetingRecordingRow) -> Result<(), DbError> {
        sqlx::query(
            "INSERT INTO meeting_recordings (id, name, mime_type, duration_ms, user_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&row.id)
        .bind(&row.name)
        .bind(&row.mime_type)
        .bind(row.duration_ms)
        .bind(&row.user_id)
        .bind(row.created_at)
        .bind(row.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn insert_chunk(&self, row: &RecordingChunkRow) -> Result<(), DbError> {
        sqlx::query(
            "INSERT INTO recording_chunks (id, recording_id, chunk_index, file_path, duration_ms, \
             transcription, raw, status, error, user_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&row.id)
        .bind(&row.recording_id)
        .bind(row.chunk_index)
        .bind(&row.file_path)
        .bind(row.duration_ms)
        .bind(&row.transcription)
        .bind(&row.raw)
        .bind(&row.status)
        .bind(&row.error)
        .bind(&row.user_id)
        .bind(row.created_at)
        .bind(row.updated_at)
        .execute(&self.pool)
        .await
        .map_err(|e| match &e {
            // `UNIQUE(recording_id, chunk_index)` guards against a slice
            // being uploaded twice; the service maps this to HTTP 409.
            sqlx::Error::Database(db_err) if is_unique_violation(db_err.as_ref()) => DbError::Conflict(format!(
                "recording '{}' already has a chunk at index {}",
                row.recording_id, row.chunk_index
            )),
            _ => DbError::Query(e),
        })?;
        Ok(())
    }

    async fn get_recording(&self, id: &str, user_id: &str) -> Result<Option<MeetingRecordingRow>, DbError> {
        let row =
            sqlx::query_as::<_, MeetingRecordingRow>("SELECT * FROM meeting_recordings WHERE id = ? AND user_id = ?")
                .bind(id)
                .bind(user_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row)
    }

    async fn list_recordings(&self, user_id: &str) -> Result<Vec<MeetingRecordingRow>, DbError> {
        let rows = sqlx::query_as::<_, MeetingRecordingRow>(
            "SELECT * FROM meeting_recordings WHERE user_id = ? ORDER BY created_at DESC",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    async fn list_chunks(&self, recording_id: &str, user_id: &str) -> Result<Vec<RecordingChunkRow>, DbError> {
        let rows = sqlx::query_as::<_, RecordingChunkRow>(
            "SELECT * FROM recording_chunks WHERE recording_id = ? AND user_id = ? ORDER BY chunk_index ASC",
        )
        .bind(recording_id)
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    async fn list_rows_missing_text(&self, limit: u32) -> Result<Vec<MeetingRecordingRow>, DbError> {
        // 跨用户是刻意的：启动回填一次性修复所有账号的存量行，行级写入仍按
        // user_id 过滤（update_recording_polish）。
        //
        // 命中条件是「还没有文本，但已经有结论」：有可用转写（能补合并原文）
        // 或有转写失败的分片（该把状态标成 failed 并写明原因）。全空转写、
        // 全 pending 的行没有可写的内容，交由正常流程处理。
        let rows = sqlx::query_as::<_, MeetingRecordingRow>(
            "SELECT r.* FROM meeting_recordings r \
             WHERE r.polished_text IS NULL \
               AND EXISTS (SELECT 1 FROM recording_chunks c \
                           WHERE c.recording_id = r.id \
                             AND ((c.status = 'transcribed' \
                                   AND c.transcription IS NOT NULL \
                                   AND TRIM(c.transcription) <> '') \
                                  OR c.status = 'failed')) \
             ORDER BY r.created_at ASC \
             LIMIT ?",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    async fn update_chunk_transcribed(
        &self,
        chunk_id: &str,
        user_id: &str,
        transcription: &str,
        raw: Option<&str>,
    ) -> Result<(), DbError> {
        let result = sqlx::query(
            "UPDATE recording_chunks \
             SET transcription = ?, raw = ?, status = 'transcribed', error = NULL, updated_at = ? \
             WHERE id = ? AND user_id = ?",
        )
        .bind(transcription)
        .bind(raw)
        .bind(now_ms())
        .bind(chunk_id)
        .bind(user_id)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Err(DbError::NotFound(format!("recording chunk '{chunk_id}'")));
        }
        Ok(())
    }

    async fn update_chunk_failed(&self, chunk_id: &str, user_id: &str, error: &str) -> Result<(), DbError> {
        let result = sqlx::query(
            "UPDATE recording_chunks \
             SET status = 'failed', error = ?, transcription = NULL, updated_at = ? \
             WHERE id = ? AND user_id = ?",
        )
        .bind(error)
        .bind(now_ms())
        .bind(chunk_id)
        .bind(user_id)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Err(DbError::NotFound(format!("recording chunk '{chunk_id}'")));
        }
        Ok(())
    }

    async fn update_recording_polish(
        &self,
        id: &str,
        user_id: &str,
        polished_text: Option<&str>,
        polish_status: &str,
        polish_error: Option<&str>,
    ) -> Result<(), DbError> {
        let result = sqlx::query(
            "UPDATE meeting_recordings \
             SET polished_text = ?, polish_status = ?, polish_error = ?, updated_at = ? \
             WHERE id = ? AND user_id = ?",
        )
        .bind(polished_text)
        .bind(polish_status)
        .bind(polish_error)
        .bind(now_ms())
        .bind(id)
        .bind(user_id)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Err(DbError::NotFound(format!("meeting recording '{id}'")));
        }
        Ok(())
    }

    async fn delete_recording(&self, id: &str, user_id: &str) -> Result<(), DbError> {
        let result = sqlx::query("DELETE FROM meeting_recordings WHERE id = ? AND user_id = ?")
            .bind(id)
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        if result.rows_affected() == 0 {
            return Err(DbError::NotFound(format!("meeting recording '{id}'")));
        }
        // Chunks are removed explicitly rather than via a foreign key — the
        // schema intentionally has no FK so that a chunk row can outlive its
        // recording during compensation paths.
        sqlx::query("DELETE FROM recording_chunks WHERE recording_id = ? AND user_id = ?")
            .bind(id)
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn delete_chunks(&self, recording_id: &str, user_id: &str) -> Result<(), DbError> {
        sqlx::query("DELETE FROM recording_chunks WHERE recording_id = ? AND user_id = ?")
            .bind(recording_id)
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

/// SQLite's extended error code for a UNIQUE constraint violation.
fn is_unique_violation(err: &dyn sqlx::error::DatabaseError) -> bool {
    err.code().is_some_and(|code| code == "2067")
}
