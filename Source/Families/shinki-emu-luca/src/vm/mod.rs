//! Script bytecode state and the execution loop.
//!
//! `state` owns the variable stores and the arithmetic and string instructions;
//! control flow and waits land in `exec`, incremental output in `stream`.

pub mod audio;
mod dispatch;
pub mod exec;
pub mod flag;
pub mod message;
pub mod movie;
pub mod state;
pub(crate) mod tables;
