//! Screen transitions (`tasks/LUCA-SPEC.md` §4.15).
//!
//! `WIPE` is the only transition instruction with records in the reference
//! work. Its operand body is six bytes read as three little-endian words:
//! style, pattern and duration in 60 Hz ticks. Other transition instructions
//! (`FADE`, `DELAY`, `WAIT_BSKIP`) reuse the same clock units or are recorded as
//! open in the spec. Unknown operands degrade to an immediate switch with a
//! diagnostic instead of failing or guessing a duration.

use crate::vm::exec::WAIT_TICKS_PER_SECOND;

/// What kind of screen transition is running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransitionKind {
    /// `WIPE` with its style and pattern words.
    Wipe { style: u16, pattern: u16 },
    /// `DELAY` hold form; the layout is a synthetic working hypothesis because
    /// the reference work has no records of it.
    Delay,
    /// Unknown operands degraded to an immediate switch.
    Instant,
}

/// One timed screen transition sampled against the injected host clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transition {
    pub kind: TransitionKind,
    /// Host timestamp at which the transition starts, in microseconds.
    pub start_micros: u64,
    /// Total duration in microseconds. Zero means an immediate switch.
    pub duration_micros: u64,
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
            degraded,
        }
    }

    /// Convert a recorded duration in 60 Hz ticks to microseconds.
    pub fn ticks_to_micros(ticks: u16) -> u64 {
        u64::from(ticks) * 1_000_000 / WAIT_TICKS_PER_SECOND
    }

    pub fn end_micros(&self) -> u64 {
        self.start_micros.saturating_add(self.duration_micros)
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
        if now_micros <= self.start_micros {
            return 0.0;
        }
        (now_micros - self.start_micros) as f32 / self.duration_micros as f32
    }

    pub fn finished(&self, now_micros: u64) -> bool {
        self.duration_micros == 0 || now_micros >= self.end_micros()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transition_progress_is_linear_and_clamped() {
        let transition = Transition::new(TransitionKind::Delay, 100, 1_000, false);
        assert_eq!(transition.progress(0), 0.0);
        assert_eq!(transition.progress(100), 0.0);
        assert_eq!(transition.progress(600), 0.5);
        assert_eq!(transition.progress(1_100), 1.0);
        assert_eq!(transition.progress(u64::MAX), 1.0);
        assert!(!transition.finished(1_099));
        assert!(transition.finished(1_100));
    }

    #[test]
    fn immediate_transition_is_complete() {
        let transition = Transition::new(TransitionKind::Instant, 42, 0, true);
        assert_eq!(transition.progress(42), 1.0);
        assert_eq!(transition.progress(41), 1.0);
        assert!(transition.finished(42));
        assert!(transition.degraded);
    }
}
