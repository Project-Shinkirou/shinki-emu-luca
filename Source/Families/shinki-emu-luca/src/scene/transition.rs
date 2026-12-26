//! Screen transitions (`tasks/LUCA-SPEC.md` §4.15).
//!
//! `WIPE` is the only transition instruction with records in the reference
//! work. Its operand body is six bytes read as three little-endian words:
//! style, pattern and duration in 60 Hz ticks. Other transition instructions
//! (`FADE`, `DELAY`, `WAIT_BSKIP`) reuse the same clock units or are recorded as
//! open in the spec. Unknown operands degrade to an immediate switch with a
//! diagnostic instead of failing or guessing a duration.

use crate::vm::exec::WAIT_TICKS_PER_SECOND;
use serde::{Deserialize, Serialize};

/// What kind of screen transition is running.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransitionKind {
    /// Crossfade between the last presented scene and the next draw.
    Draw,
    /// `WIPE` with its style and pattern words.
    Wipe { style: u16, pattern: u16 },
    /// `DELAY` hold form; the layout is a synthetic working hypothesis because
    /// the reference work has no records of it.
    Delay,
    /// Unknown operands degraded to an immediate switch.
    Instant,
}

/// One timed screen transition sampled against the injected host clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transition {
    pub kind: TransitionKind,
    /// Host timestamp at which the transition starts, in microseconds.
    pub start_micros: u64,
    /// Total duration in microseconds. Zero means an immediate switch.
    pub duration_micros: u64,
    #[serde(default)]
    elapsed_at_start: u64,
    /// The operands were outside the recorded shapes and were degraded.
    pub degraded: bool,
}

impl Transition {
    pub fn new(
        kind: TransitionKind,
        start_micros: u64,
        duration_micros: u64,
        degraded: bool,
    ) -> Self {
        Self {
            kind,
            start_micros,
            duration_micros,
            elapsed_at_start: 0,
            degraded,
        }
    }

    /// Convert a recorded duration in 60 Hz ticks to microseconds.
    pub fn ticks_to_micros(ticks: u16) -> u64 {
        u64::from(ticks) * 1_000_000 / WAIT_TICKS_PER_SECOND
    }

    pub fn end_micros(&self) -> u64 {
        self.start_micros.saturating_add(self.duration_micros.saturating_sub(self.elapsed_at_start))
    }

    pub(crate) fn rebase(&mut self, old:u64, new:u64) {
        let consumed=old.saturating_sub(self.start_micros);
        let delay=self.start_micros.saturating_sub(old);
        self.elapsed_at_start=self.elapsed_at_start.saturating_add(consumed).min(self.duration_micros);
        self.start_micros=new.saturating_add(delay);
    }

    /// Linear progress in `0..=1`; an immediate switch is complete at every
    /// timestamp.
    pub fn progress(&self, now_micros: u64) -> f32 {
        if self.duration_micros == 0 {
            return 1.0;
        }
        if now_micros >= self.end_micros() {
            return 1.0;
        }
        self.elapsed_at_start.saturating_add(now_micros.saturating_sub(self.start_micros))
            as f32 / self.duration_micros as f32
    }

    pub fn finished(&self, now_micros: u64) -> bool {
        self.duration_micros == 0 || now_micros >= self.end_micros()
    }
}



