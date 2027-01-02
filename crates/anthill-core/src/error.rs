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

    #[error("sandbox error: {0}")]
    Sandbox(String),

    #[error("command timed out after {0}s")]
    Timeout(u64),

    #[error("runner error: {0}")]
    Runner(String),

    #[error("provider error: {0}")]
    Provider(String),

    #[error("mcp error: {0}")]
    Mcp(String),
}

pub type Result<T> = std::result::Result<T, AnthillError>;
