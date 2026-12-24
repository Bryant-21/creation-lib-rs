//! Messages are stable user-facing text.

pub type Result<T, E = Error> = std::result::Result<T, E>;

pub use crate::mo2_migration::MigrationResult;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CommittedRecord {
    pub mod_id: String,
    pub kind: String,
}

impl CommittedRecord {
    /// The recovery deletions word their own cleanup-pending notice.
    pub fn message(&self) -> &'static str {
        match self.kind.as_str() {
            "prune" => {
                "Recovery deletion committed, but cleanup is pending. Reopen this library; changed or unexpected content will be preserved for manual review."
            }
            "backup-prune" => {
                "Retained-backup deletion committed; cleanup is pending. Reopen the library. Changed or unexpected content will be preserved."
            }
            _ => {
                "The change committed, but finalization was interrupted. Reopen the library to complete recovery; backups were retained."
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Shown verbatim in the UI and CLI.
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Cancelled(String),
    /// The change is durable; finalization was interrupted.
    #[error("{}", .0.message())]
    Committed(CommittedRecord),
    #[error("Download paused.")]
    DownloadPaused,
    #[error("{0}")]
    DownloadFailed(String),
    #[error("{message}")]
    Nexus {
        message: String,
        retry_after: f64,
        http_status: Option<u16>,
    },
    #[error("{message}")]
    MigrationCancelled {
        message: String,
        completed: Vec<String>,
    },
    #[error("{message}")]
    MigrationInterrupted {
        message: String,
        completed: Vec<String>,
    },
    #[error("{message}")]
    Mo2MigrationStopped {
        message: String,
        result: Box<MigrationResult>,
    },
    #[error("{message}")]
    Mo2MigrationFailed {
        message: String,
        result: Box<MigrationResult>,
    },
    #[error(transparent)]
    Database(#[from] rusqlite::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub const CANCELLED_TEXT: &str = "Operation cancelled; no changes committed.";

impl Error {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }

    pub fn cancelled() -> Self {
        Self::Cancelled(CANCELLED_TEXT.into())
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(
            self,
            Self::Cancelled(_)
                | Self::DownloadPaused
                | Self::MigrationCancelled { .. }
                | Self::Mo2MigrationStopped { .. }
        )
    }

    /// Backoff hint for the update scheduler.
    pub fn retry_after(&self) -> Option<f64> {
        match self {
            Self::Nexus { retry_after, .. } => Some(*retry_after),
            Self::DownloadFailed(_) => Some(3600.0),
            _ => None,
        }
    }
}
