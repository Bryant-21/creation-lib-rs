use std::time::Duration;

use crate::StageId;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageStatus {
    Done,
    Skipped,
    Failed,
    /// Never started: an earlier stage failed first.
    NotRun,
}

/// What the scheduler reports to [`crate::Hooks`]. Progress inside a stage stays the stage's own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StageEvent {
    Started { id: StageId },
    Finished { id: StageId, status: StageStatus, elapsed: Duration },
}

impl StageEvent {
    pub fn id(&self) -> StageId {
        match self {
            StageEvent::Started { id } | StageEvent::Finished { id, .. } => *id,
        }
    }
}
