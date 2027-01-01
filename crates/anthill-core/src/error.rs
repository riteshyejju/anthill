use thiserror::Error;

#[derive(Debug, Error)]
pub enum AnthillError {
    #[error("configuration error: {0}")]
    Config(String),

    #[error("invalid message kind: {0}")]
    InvalidMessageKind(String),

    #[error("broker I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("trail integrity error at line {line}: {reason}")]
    TrailIntegrity { line: usize, reason: String },
}

pub type Result<T> = std::result::Result<T, AnthillError>;
