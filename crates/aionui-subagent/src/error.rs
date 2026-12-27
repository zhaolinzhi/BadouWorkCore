use thiserror::Error;

#[derive(Debug, Error)]
pub enum SubagentError {
    #[error("subagent {0} not found")]
    NotFound(String),

    #[error("parent conversation {0} not found")]
    ParentNotFound(String),

    #[error("bad request: {0}")]
    BadRequest(String),

    #[error("operation not allowed: {0}")]
    Forbidden(String),

    #[error("busy: {0}")]
    Busy(String),

    #[error("internal error: {0}")]
    Internal(String),
}

impl SubagentError {
    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal(message.into())
    }

    /// Stable error code for API mapping (mirrors the team tool error style).
    pub fn error_code(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "SUBAGENT_NOT_FOUND",
            Self::ParentNotFound(_) => "SUBAGENT_PARENT_NOT_FOUND",
            Self::BadRequest(_) => "SUBAGENT_BAD_REQUEST",
            Self::Forbidden(_) => "SUBAGENT_FORBIDDEN",
            Self::Busy(_) => "SUBAGENT_BUSY",
            Self::Internal(_) => "SUBAGENT_INTERNAL",
        }
    }
}
