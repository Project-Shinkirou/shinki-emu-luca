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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::{Layer, Scene};

    fn layer_scene() -> (Scene, LayerId) {
        let id = LayerId::from_bytes(1, 0);
        let mut scene = Scene::new();
        scene.insert(Layer::new(id));
        (scene, id)
    }

    /// The same input and timestamp must always yield the same values, and
    /// the analytic linear solution must hold at arbitrary timestamps.
    #[test]
    fn tween_is_deterministic_at_time_t() {
        let id = LayerId::from_bytes(1, 0);
        let tween = Tween::new(
            Some(id),
            TweenKind::Move {
                from: [0.0, 0.0],
                to: [100.0, 200.0],
            },
            0,
            1024,
            Easing::Linear,
        );

        assert_eq!(tween.sample(0), TweenValue::Position([0.0, 0.0]));
        assert_eq!(tween.sample(256), TweenValue::Position([25.0, 50.0]));
        assert_eq!(tween.sample(512), TweenValue::Position([50.0, 100.0]));
        assert_eq!(tween.sample(768), TweenValue::Position([75.0, 150.0]));
        assert_eq!(tween.sample(1024), TweenValue::Position([100.0, 200.0]));
        assert_eq!(tween.sample(2048), tween.sample(1024));
        assert_eq!(tween.sample(256), tween.sample(256));
        assert!(!tween.finished(1023));
        assert!(tween.finished(1024));
    }

    /// Each easing curve must equal its closed form, not an approximation.
    #[test]
    fn easing_curves_match_closed_form() {
        let id = LayerId::new(1);
        let make = |easing| {
            Tween::new(
                Some(id),
                TweenKind::Fade { from: 0.0, to: 1.0 },
                0,
                16,
                easing,
            )
        };
        assert_eq!(make(Easing::Linear).sample(4), TweenValue::Opacity(0.25));
        assert_eq!(make(Easing::EaseIn).sample(4), TweenValue::Opacity(0.0625));
        assert_eq!(make(Easing::EaseOut).sample(4), TweenValue::Opacity(0.4375));
        assert_eq!(make(Easing::EaseInOut).sample(4), TweenValue::Opacity(0.125));
        assert_eq!(make(Easing::EaseInOut).sample(12), TweenValue::Opacity(0.875));
        assert_eq!(make(Easing::EaseIn).sample(0), TweenValue::Opacity(0.0));
        assert_eq!(make(Easing::EaseIn).sample(16), TweenValue::Opacity(1.0));
    }

    /// A zero duration tween is already at its final value.
    #[test]
    fn zero_duration_lands_on_final_value() {
        let id = LayerId::new(1);
        let tween = Tween::new(
            Some(id),
            TweenKind::Scale {
                from: [1.0, 1.0],
                to: [2.0, 3.0],
            },
            500,
            0,
            Easing::Linear,
        );
        assert_eq!(tween.sample(0), TweenValue::Scale([2.0, 3.0]));
        assert_eq!(tween.sample(500), TweenValue::Scale([2.0, 3.0]));
        assert!(tween.finished(0));
    }

    /// Sampling through a scene updates layers and drops finished tweens; the
    /// fast-forward path used by `FFSTOP` jumps every active tween to its
    /// final value immediately and clears the list.
    #[test]
    fn scene_sample_and_fast_forward() {
        let (mut scene, id) = layer_scene();
        scene.start_tween(Tween::new(
            Some(id),
            TweenKind::Move {
                from: [0.0, 0.0],
                to: [100.0, 200.0],
            },
            0,
            1024,
            Easing::Linear,
        ));
        scene.start_tween(Tween::new(
            Some(id),
            TweenKind::Scale {
                from: [1.0, 1.0],
                to: [2.0, 2.0],
            },
            0,
            1024,
            Easing::Linear,
        ));

        scene.sample(0);
        let layer = scene.layer(id).expect("layer exists");
        assert_eq!(layer.position, [0.0, 0.0]);
        assert_eq!(layer.scale, [1.0, 1.0]);
        assert_eq!(scene.active_tweens(), 2);

        scene.sample(512);
        let layer = scene.layer(id).expect("layer exists");
        assert_eq!(layer.position, [50.0, 100.0]);
        assert_eq!(layer.scale, [1.5, 1.5]);

        scene.finish_tweens();
        let layer = scene.layer(id).expect("layer exists");
        assert_eq!(layer.position, [100.0, 200.0]);
        assert_eq!(layer.scale, [2.0, 2.0]);
        assert_eq!(scene.active_tweens(), 0);
    }

    /// Starting a second tween of the same property replaces the first one.
    #[test]
    fn same_property_replaces_previous_tween() {
        let (mut scene, id) = layer_scene();
        for to in [[10.0, 0.0], [50.0, 0.0]] {
            scene.start_tween(Tween::new(
                Some(id),
                TweenKind::Move {
                    from: [0.0, 0.0],
                    to,
                },
                0,
                1024,
                Easing::Linear,
            ));
        }
        assert_eq!(scene.active_tweens(), 1);
        scene.sample(512);
        assert_eq!(scene.layer(id).expect("layer exists").position, [25.0, 0.0]);
    }
}
