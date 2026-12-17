use aionui_common::TimestampMs;
use serde::{Deserialize, Serialize};

/// Row mapping for the `meeting_recordings` table.
///
/// A recording owns an ordered list of audio chunks (see [`RecordingChunkRow`]).
/// The audio bytes themselves live on disk; `recording_chunks.file_path` holds
/// a path relative to the owner's recording directory.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct MeetingRecordingRow {
    /// `mr_<uuid-v7>`.
    pub id: String,
    pub name: String,
    /// e.g. `audio/webm;codecs=opus`.
    pub mime_type: String,
    pub duration_ms: i64,
    /// Owning account. Every read and write is scoped by this column.
    pub user_id: String,
    pub created_at: TimestampMs,
    pub updated_at: TimestampMs,
    /// LLM 整理后的标准书面中文；`None` 表示尚未整理。
    pub polished_text: Option<String>,
    /// `pending` | `running` | `done` | `failed`。
    pub polish_status: String,
    /// 整理失败原因；`polish_status` 为 `failed` 时有值。
    pub polish_error: Option<String>,
}

/// Row mapping for the `recording_chunks` table.
///
/// One row per ≤50 s MediaRecorder slice. `status` is one of
/// `pending` / `transcribed` / `failed`.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct RecordingChunkRow {
    /// `rc_<uuid-v7>`.
    pub id: String,
    /// Owning `meeting_recordings.id`.
    pub recording_id: String,
    /// Zero-based slice index within the recording.
    pub chunk_index: i64,
    /// Path relative to the recording's directory, e.g. `chunks/000.webm`.
    pub file_path: String,
    pub duration_ms: i64,
    /// Transcribed text. `None` until the slice is transcribed.
    pub transcription: Option<String>,
    /// Full STT response JSON, stored verbatim for downstream consumers.
    pub raw: Option<String>,
    /// `pending` | `transcribed` | `failed`.
    pub status: String,
    /// Failure reason; populated only when `status` is `failed`.
    pub error: Option<String>,
    pub user_id: String,
    pub created_at: TimestampMs,
    pub updated_at: TimestampMs,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_row_roundtrips_through_json() {
        let row = RecordingChunkRow {
            id: "rc_abc".into(),
            recording_id: "mr_abc".into(),
            chunk_index: 3,
            file_path: "chunks/003.webm".into(),
            duration_ms: 50_000,
            transcription: Some("你好".into()),
            raw: Some(r#"{"text":"你好"}"#.into()),
            status: "transcribed".into(),
            error: None,
            user_id: "user_alice".into(),
            created_at: 1000,
            updated_at: 2000,
        };
        let json = serde_json::to_string(&row).expect("serialize");
        let restored: RecordingChunkRow = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(restored.chunk_index, 3);
        assert_eq!(restored.transcription.as_deref(), Some("你好"));
        assert_eq!(restored.status, "transcribed");
        assert_eq!(restored.user_id, "user_alice");
    }

    #[test]
    fn pending_chunk_has_no_transcription() {
        let row = RecordingChunkRow {
            id: "rc_min".into(),
            recording_id: "mr_min".into(),
            chunk_index: 0,
            file_path: "chunks/000.webm".into(),
            duration_ms: 0,
            transcription: None,
            raw: None,
            status: "pending".into(),
            error: None,
            user_id: "user_alice".into(),
            created_at: 100,
            updated_at: 100,
        };
        assert!(row.transcription.is_none());
        assert!(row.error.is_none());
        assert_eq!(row.status, "pending");
    }
}
