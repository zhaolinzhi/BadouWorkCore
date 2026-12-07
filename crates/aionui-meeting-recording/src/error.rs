use aionui_db::DbError;

/// 会议录音模块统一错误类型。service 层抛出它，
/// 在 `routes.rs` 通过 `From<MeetingRecordingError> for ApiError` 映射为 HTTP 层错误。
#[derive(Debug, thiserror::Error)]
pub enum MeetingRecordingError {
    #[error("Recording not found: {0}")]
    RecordingNotFound(String),

    #[error("Chunk not found: {0}")]
    ChunkNotFound(String),

    #[error("Duplicate chunk: {0}")]
    DuplicateChunk(String),

    #[error("Invalid request: {0}")]
    InvalidRequest(String),

    #[error("Workspace init failed: {0}")]
    WorkspaceInit(String),

    #[error("Transcription failed: {0}")]
    TranscriptionFailed(String),

    #[error("{0}")]
    Database(#[from] DbError),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("File IO error at '{path}': {source}")]
    FileIo {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("File not found: {0}")]
    FileNotFound(String),
}
