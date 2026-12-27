//! 本地 ASR 模块统一错误类型。
//!
//! 在 `routes.rs` 通过 `From<LocalAsrError> for ApiError` 映射为 HTTP 层错误，
//! 与 `aionui-meeting-recording` 的做法同构。

use aionui_db::DbError;

#[derive(Debug, thiserror::Error)]
pub enum LocalAsrError {
    /// 清单里找不到该 id。
    #[error("Unknown catalog entry: {0}")]
    UnknownEntry(String),

    /// 模型或运行时尚未安装。
    #[error("Not installed: {0}")]
    NotInstalled(String),

    /// 下载失败（网络层或 HTTP 状态）。
    #[error("Download failed: {0}")]
    Download(String),

    /// LLM 整理调用失败（网络层、HTTP 状态或响应不合规）。
    /// 独立成变体是因为 `Download failed:` 的措辞对整理请求有误导性。
    #[error("Polish failed: {0}")]
    Polish(String),

    /// 校验失败（sha256 不符）。
    #[error("Checksum mismatch for '{path}': expected {expected}, got {actual}")]
    ChecksumMismatch {
        path: String,
        expected: String,
        actual: String,
    },

    /// 磁盘空间不足。
    #[error("Insufficient disk space for '{path}': need {required} bytes, have {available} bytes")]
    InsufficientSpace {
        path: String,
        required: u64,
        available: u64,
    },

    /// 归档解压失败。
    #[error("Failed to extract '{path}': {reason}")]
    ExtractFailed { path: String, reason: String },

    /// 文件 IO 失败。
    #[error("File IO error at '{path}': {source}")]
    FileIo {
        path: String,
        #[source]
        source: std::io::Error,
    },

    /// 文件不存在。
    #[error("File not found: {0}")]
    FileNotFound(String),

    /// 请求不合法。
    #[error("Invalid request: {0}")]
    InvalidRequest(String),

    /// 该条目正在被使用，不能删除。
    #[error("In use, cannot remove: {0}")]
    InUse(String),

    #[error("Database error: {0}")]
    Database(#[from] DbError),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}
