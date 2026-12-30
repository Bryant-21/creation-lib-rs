//! The regen stage graph and the asset job core: `jobs` on the one pool, admitted by the one `budget`, writing through
//! the one `sink`, with one `gpu` service thread.

pub mod budget;
pub mod cache;
pub mod gpu;
pub mod jobs;
pub mod sink;

mod error;
mod event;
mod graph;
mod id;
mod wine;

pub use error::{BoxError, GraphError, StageError, StageErrorKind};
pub use event::{StageEvent, StageStatus};
pub use graph::{Access, Graph, Hooks, NoHooks, Outcome, Resource, RunReport, Stage, StageCx, StageSpec};
pub use id::StageId;

pub use budget::MemoryBudget;
pub use cache::{Cache, CacheMode};
pub use jobs::{AssetJob, ItemFailure, JobCx, JobKey, JobKind, JobRef, Jobs, Priority};
pub use sink::{ArchiveSink, DataPath, Placement, Receipt, Sink, SinkError, SinkIo};

#[cfg(test)]
mod tests;
