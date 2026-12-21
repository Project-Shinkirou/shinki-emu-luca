//! Timed scene effects.
//!
//! A [`Tween`] stores the start and target value of one animated property and
//! evaluates it at a host-supplied timestamp. Sampling is a pure function of
//! the timestamp: nothing here reads a wall clock or sleeps, so the same input
//! always produces the same output. The recorded script forms and the fields
//! that are still open are listed in `tasks/LUCA-SPEC.md` §4.13.

use crate::scene::layer::LayerId;
use crate::vm::exec::WAIT_TICKS_PER_SECOND;

/// Interpolation curve applied to the normalised time of a [`Tween`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Easing {
    /// Identity: `t`.
    #[default]
    Linear,
    /// Quadratic ease in: `t²`.
    EaseIn,
    /// Quadratic ease out: `1 - (1 - t)²`.
    EaseOut,
    /// Quadratic ease in/out, symmetric around `t = 0.5`.
    EaseInOut,
}

impl Easing {
    /// Evaluate the curve at normalised time `t`; values outside `0..=1` are
    /// clamped.
    pub fn apply(self, t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        match self {
            Easing::Linear => t,
            Easing::EaseIn => t * t,
            Easing::EaseOut => 1.0 - (1.0 - t) * (1.0 - t),
            Easing::EaseInOut => {
                if t < 0.5 {
                    2.0 * t * t
                } else {
                    1.0 - 2.0 * (1.0 - t) * (1.0 - t)
                }
            }
        }
    }
}

/// The kind of value a tween changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Property {
    Position,
    Opacity,
    Scale,
    Rotation,
    ScreenOffset,
    Scroll,
    CustomMove,
}

/// The animation carried by one [`Tween`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TweenKind {
    Move {
        from: [f32; 2],
        to: [f32; 2],
    },
    Fade {
        from: f32,
        to: f32,
    },
    Scale {
        from: [f32; 2],
        to: [f32; 2],
    },
    Rotate {
        from: f32,
        to: f32,
    },
    Shake {
        amplitude: f32,
    },
    Quake {
        amplitude: [f32; 2],
    },
    Scroll {
        from: f32,
        to: f32,
    },
    CustomMove {
        id: u16,
    },
}

/// Value produced by sampling a tween at a timestamp.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TweenValue {
    Position([f32; 2]),
    Opacity(f32),
    Scale([f32; 2]),
    Rotation(f32),
    Displacement([f32; 2]),
    Scroll(f32),
    CustomMove(u16),
}

/// One timed property change.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tween {
    /// Layer acted on, or `None` for scene-wide effects.
    pub layer: Option<LayerId>,
    pub kind: TweenKind,
    /// Host timestamp at which the tween starts, in microseconds.
    pub start_micros: u64,
    /// Total duration in microseconds. Zero applies the final value at once.
    pub duration_micros: u64,
    pub easing: Easing,
}

impl Tween {
    /// Convert a recorded duration in 60 Hz ticks to microseconds.
    ///
    /// The same tick rate as `WAIT` is assumed; the unit is a hypothesis in
    /// `tasks/LUCA-SPEC.md` §4.13.
    pub fn ticks_to_micros(ticks: u16) -> u64 {
        u64::from(ticks) * 1_000_000 / WAIT_TICKS_PER_SECOND
    }

    pub fn new(
        layer: Option<LayerId>,
        kind: TweenKind,
        start_micros: u64,
        duration_micros: u64,
        easing: Easing,
    ) -> Self {
        Self {
            layer,
            kind,
            start_micros,
            duration_micros,
            easing,
        }
    }

    pub fn end_micros(&self) -> u64 {
        self.start_micros.saturating_add(self.duration_micros)
    }

    /// Property changed by this tween; used to replace an older animation of
    /// the same property on the same layer.
    pub fn property(&self) -> Property {
        match self.kind {
            TweenKind::Move { .. } => Property::Position,
            TweenKind::Fade { .. } => Property::Opacity,
            TweenKind::Scale { .. } => Property::Scale,
            TweenKind::Rotate { .. } => Property::Rotation,
            TweenKind::Shake { .. } | TweenKind::Quake { .. } => Property::ScreenOffset,
            TweenKind::Scroll { .. } => Property::Scroll,
            TweenKind::CustomMove { .. } => Property::CustomMove,
        }
    }

    /// Unclamped normalised time, clamped into `0..=1`. A zero duration is
    /// complete at every timestamp.
    pub fn raw_progress(&self, now_micros: u64) -> f32 {
        if self.duration_micros == 0 {
            return 1.0;
        }
        let end = self.end_micros();
        if now_micros >= end {
            return 1.0;
        }
        if now_micros <= self.start_micros {
            return 0.0;
        }
        (now_micros - self.start_micros) as f32 / self.duration_micros as f32
    }

    /// Eased progress at `now_micros`.
    pub fn progress(&self, now_micros: u64) -> f32 {
        self.easing.apply(self.raw_progress(now_micros))
    }

    pub fn finished(&self, now_micros: u64) -> bool {
        self.duration_micros == 0 || now_micros >= self.end_micros()
    }

    /// Evaluate the tween at `now_micros`. Before the start it returns the
    /// initial value, after the end the final value.
    pub fn sample(&self, now_micros: u64) -> TweenValue {
        let p = self.progress(now_micros);
        match self.kind {
            TweenKind::Move { from, to } => {
                TweenValue::Position([lerp(from[0], to[0], p), lerp(from[1], to[1], p)])
            }
            TweenKind::Fade { from, to } => TweenValue::Opacity(lerp(from, to, p)),
            TweenKind::Scale { from, to } => {
                TweenValue::Scale([lerp(from[0], to[0], p), lerp(from[1], to[1], p)])
            }
            TweenKind::Rotate { from, to } => TweenValue::Rotation(lerp(from, to, p)),
            TweenKind::Shake { amplitude } => {
                let remaining = amplitude * (1.0 - p);
                TweenValue::Displacement([remaining, remaining])
            }
            TweenKind::Quake { amplitude } => {
                let remaining = 1.0 - p;
                TweenValue::Displacement([
                    amplitude[0] * remaining,
                    amplitude[1] * remaining,
                ])
            }
            TweenKind::Scroll { from, to } => TweenValue::Scroll(lerp(from, to, p)),
            TweenKind::CustomMove { id } => TweenValue::CustomMove(id),
        }
    }
}

fn lerp(from: f32, to: f32, p: f32) -> f32 {
    from + (to - from) * p
}



