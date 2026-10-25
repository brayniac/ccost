//! Estimate Claude Code spend from local session transcripts and split it by
//! who incurred it: the main session, review subagents, and other
//! subagents.

mod analyze;
pub mod classify;
mod error;
pub mod price;
pub mod repo;
pub mod report;
pub mod scan;
pub mod transcript;

pub use analyze::{Options, analyze};
pub use error::Error;
