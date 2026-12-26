//! Offline transaction storage, bounded recovery and checkpoint durability.
//! No HTTP listener, CLI runtime or activation is required.
#![forbid(unsafe_code)]
mod journal;
pub use journal::checkpoint::{Checkpoint, Metadata};
pub use journal::checkpoint_writer::CheckpointWriter;
pub use journal::inspection::{inspect, report};
pub use journal::transaction::recovery::{Disposition, Inspection, Reason};
pub use journal::transaction::{Decision, Journal};

pub const MAX_BODY: usize = 1024 * 1024;
