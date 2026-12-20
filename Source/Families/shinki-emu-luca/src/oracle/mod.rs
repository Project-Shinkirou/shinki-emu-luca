//! Oracle evidence parsers and parity helpers.
//!
//! Oracle inputs are external, read-only observations; parsed records keep
//! normalized logical names and deterministic digests rather than host paths.

pub mod diff;
pub mod frame_diff;
pub mod io_trace;
pub mod parity;
pub mod save_diff;
pub mod startup_log;
pub mod trace;

#[cfg(test)]
pub(crate) static GLOBAL_ORACLE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
