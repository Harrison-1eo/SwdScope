use thiserror::Error;

#[derive(Debug, Error)]
pub enum SwdScopeError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("YAML serialization error: {0}")]
    Yaml(#[from] serde_yaml::Error),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("ELF parse error: {0}")]
    ElfParse(String),

    #[error("Symbol not found: {0}")]
    SymbolNotFound(String),

    #[error("Invalid buffer length: expected at least {expected} bytes, got {actual}")]
    InvalidBufferLength { expected: usize, actual: usize },

    #[error("Invalid bitfield specification: {0}")]
    InvalidBitfield(String),

    #[error("Invalid value: {0}")]
    InvalidValue(String),

    #[error("Variable '{0}' is read-only and cannot be written")]
    ReadOnlyVariable(String),

    #[error("Transport error: {0}")]
    Transport(String),

    #[error("Protocol error: {0}")]
    Protocol(String),

    #[error("Trace export error: {0}")]
    Trace(String),
}

pub type Result<T> = std::result::Result<T, SwdScopeError>;
