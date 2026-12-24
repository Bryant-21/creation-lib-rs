use thiserror::Error;

#[derive(Debug, Error)]
pub enum MaterialError {
    #[error("{0}")]
    InvalidData(String),
    #[error("{0}")]
    Runtime(String),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl MaterialError {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::InvalidData(message.into())
    }

    pub fn runtime(message: impl Into<String>) -> Self {
        Self::Runtime(message.into())
    }
}

pub type Result<T> = std::result::Result<T, MaterialError>;
