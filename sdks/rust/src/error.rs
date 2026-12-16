use std::io;

/// Errors returned by the native library.
#[derive(Debug, thiserror::Error)]
pub enum YtdlmError {
    #[error("invalid input: {0}")]
    Input(String),
    #[error("network request failed: {0}")]
    Network(#[from] reqwest::Error),
    #[error("authentication failed: {0}")]
    Authentication(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("player decipher failed: {0}")]
    Decipher(String),
    #[error("media processing failed: {0}")]
    Media(String),
    #[error("filesystem operation failed: {0}")]
    Filesystem(#[from] io::Error),
    #[error("JSON data is invalid: {0}")]
    Json(#[from] serde_json::Error),
    #[error("URL is invalid: {0}")]
    Url(#[from] url::ParseError),
    #[error("HTTP gateway failed: {0}")]
    Server(String),
}

pub type Result<T> = std::result::Result<T, YtdlmError>;
