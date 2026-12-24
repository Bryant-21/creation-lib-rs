use thiserror::Error;

#[derive(Debug, Error)]
pub enum WorldRendererError {
    #[error("buffer not found: {0}")]
    MissingBuffer(String),
    #[error("{0}")]
    Message(String),
}

pub type Result<T> = std::result::Result<T, WorldRendererError>;
