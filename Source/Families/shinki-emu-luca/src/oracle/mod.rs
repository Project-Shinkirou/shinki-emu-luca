//! Oracle evidence parsers and parity helpers.
//!
//! Oracle inputs are external, read-only observations; parsed records keep
//! normalized logical names and deterministic digests rather than host paths.

pub mod behavior_trace;
pub mod frame_diff;
pub mod save_diff;
pub mod startup_log;
