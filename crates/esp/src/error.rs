use std::fmt;

/// Error for ESP code. `Display` renders `"<ExceptionName>: <message>"`, the text callers have
/// always seen from `to_string()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EspError {
    Value(String),
    Io(String),
    Key(String),
    Runtime(String),
}

pub type EspResult<T> = Result<T, EspError>;

impl EspError {
    pub fn value(message: impl Into<String>) -> Self {
        Self::Value(message.into())
    }

    pub fn io(message: impl Into<String>) -> Self {
        Self::Io(message.into())
    }

    pub fn key(message: impl Into<String>) -> Self {
        Self::Key(message.into())
    }

    pub fn runtime(message: impl Into<String>) -> Self {
        Self::Runtime(message.into())
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Value(message) | Self::Io(message) | Self::Key(message) | Self::Runtime(message) => {
                message
            }
        }
    }
}

impl fmt::Display for EspError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Value(message) => write!(f, "ValueError: {message}"),
            Self::Io(message) => write!(f, "OSError: {message}"),
            Self::Key(message) => write!(f, "KeyError: '{message}'"),
            Self::Runtime(message) => write!(f, "RuntimeError: {message}"),
        }
    }
}

impl std::error::Error for EspError {}
