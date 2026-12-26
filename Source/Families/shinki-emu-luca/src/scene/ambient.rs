//! Independent, named effect instances. An effect has its own clock and
//! never consumes the scenario's random-number sequence. Geometry and
//! provisional response parameters are supplied by the matched profile.
use super::Canvas;
use crate::{profile::ResourceIndex, ui::draw_image_blended};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, f32::consts::TAU};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Emitter {
    pub word: u16,
    pub grid: [u8; 2],
    pub cells: u8,
    pub count: u8,
    pub period_ms: u32,
    pub size: [u16; 2],
    pub opacity: u8,
    #[serde(default)]
    pub blend: u8,
}
impl Emitter {
    pub(crate) fn valid(&self) -> bool {
        let [nx, ny] = self.grid;
        self.word != 0
            && self.cells > 0
            && u16::from(self.cells) <= u16::from(nx) * u16::from(ny)
            && (1..=96).contains(&self.count)
            && self.period_ms != 0
            && self.blend <= 4
            && self.size[0] > 0
            && self.size[0] <= self.size[1]
            && self.size[1] <= 2048
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Field {
    shape: Emitter,
    offset: [i16; 2],
    elapsed: u64,
    duration: Option<u64>,
}

/// Deterministic unit samples for visual placement only.
fn jitter(seed: u32) -> f32 {
    let mut x = seed.wrapping_mul(747796405).wrapping_add(2891336453);
    x = ((x >> ((x >> 28) + 4)) ^ x).wrapping_mul(277803737);
    ((x >> 22) ^ x) as f32 / u32::MAX as f32
}

impl Field {
    fn draw(&self, canvas: &mut Canvas, index: &ResourceIndex) {
        let m = &self.shape;
        if !m.valid() {
            return;
        }
        let Some(image) = index.image_by_id(m.word) else {
            return;
        };
        let [nx, ny] = m.grid.map(u32::from);
        let [cw, ch] = image.canvas.unwrap_or([image.width, image.height]);
        let sw = cw / nx;
        let sh = ch / ny;
        if sw == 0 || sh == 0 {
            return;
        }
        let (w, h) = (canvas.width as f32, canvas.height as f32);
        let scale = h / 1080.;
        let off = self.offset.map(|n| f32::from(n) * scale);
        let time = self.elapsed as f64 / (f64::from(m.period_ms) * 1000.);
        for i in 0..u32::from(m.count) {
            let seed = i * 9 + u32::from(m.word);
            let t = (time * (0.8 + 0.4 * f64::from(jitter(seed))) + f64::from(jitter(seed + 1)))
                .fract() as f32;
            let angle = TAU * (t + jitter(seed + 2));
            let opacity = (t * std::f32::consts::PI).sin().max(0.) * f32::from(m.opacity) / 255.;
            let x = (jitter(seed + 3) + angle.sin() * 0.05) * w + off[0];
            let y = (1. - t) * h + off[1];
            let [lo, hi] = m.size.map(f32::from);
            let size = (lo + (hi - lo) * jitter(seed + 4)) * scale;
            let cell = i % u32::from(m.cells);
            let dx = (cell % nx) * sw;
            let dy = (cell / nx) * sh;
            let dw = sw.min(image.width.saturating_sub(dx));
            let dh = sh.min(image.height.saturating_sub(dy));
            draw_image_blended(
                canvas,
                &image,
                [dx, dy, dw, dh],
                [
                    (x - size / 2.).round() as i32,
                    (y - size / 2.).round() as i32,
                ],
                [size.round().max(1.) as u32; 2],
                opacity,
                m.blend,
            );
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Style {
    Pulse,
    Sway,
    Shake,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Camera {
    pub style: Style,
    pub period_ms: u16,
    pub travel: [i16; 2],
    pub zoom_per_mille: u16,
}
impl Camera {
    pub(crate) fn valid(&self) -> bool {
        self.period_ms > 0
            && self.zoom_per_mille <= 500
            && self.travel.iter().all(|v| v.unsigned_abs() <= 2048)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Signal {
    shape: Camera,
    mode: i16,
    elapsed: u64,
    duration: Option<u64>,
    fade: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct View {
    pub delta: [f32; 2],
    pub zoom: f32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Ambient {
    fields: BTreeMap<u16, Field>,
    signals: BTreeMap<u16, Signal>,
}

impl Ambient {
    pub(crate) fn emitter(&mut self, id: u16, model: &Emitter, b: &[u8]) -> bool {
        if b == [0, 0] {
            self.fields.remove(&id);
            return true;
        }
        let [1, 0, x0, x1, y0, y1, t0, t1, t2, t3] = b else {
            return false;
        };
        let x = i16::from_le_bytes([*x0, *x1]);
        let y = i16::from_le_bytes([*y0, *y1]);
        let t = i32::from_le_bytes([*t0, *t1, *t2, *t3]);
        if t < -1 || !model.valid() {
            return false;
        }
        let duration = (t >= 0).then(|| t as u64 * 1000);
        self.fields.insert(
            id,
            Field {
                shape: model.clone(),
                offset: [x, y],
                elapsed: 0,
                duration,
            },
        );
        true
    }

    pub(crate) fn camera(&mut self, id: u16, mut model: Camera, b: &[u8]) -> bool {
        if b == [0, 0] {
            self.signals.remove(&id);
            return true;
        }
        let (raw, tail) = b.as_chunks::<2>();
        if !tail.is_empty() || !model.valid() {
            return false;
        }
        let words = raw
            .iter()
            .copied()
            .map(i16::from_le_bytes)
            .collect::<Vec<_>>();
        let (mode, duration, fade) = match (model.style, words.as_slice()) {
            (Style::Pulse, [lo, hi, cycles, _, ..]) if *cycles > 0 => {
                let ms = (*lo as u16 as u32) | ((*hi as u16 as u32) << 16);
                let Ok(period) = u16::try_from(ms / u32::from(*cycles as u16)) else {
                    return false;
                };
                if period == 0 {
                    return false;
                }
                model.period_ms = period;
                (1, Some(u64::from(ms) * 1000), false)
            }
            (Style::Sway, [1, period, mode, rest @ ..]) if matches!(rest, [] | [1]) => {
                if *period > 0 {
                    model.period_ms = *period as u16;
                } else if *period != -1 {
                    return false;
                }
                (*mode, None, !rest.is_empty())
            }
            (Style::Shake, [kind] | [kind, 0, 0]) if (1..=2).contains(kind) => (*kind, None, false),
            _ => return false,
        };
        self.signals.insert(
            id,
            Signal {
                shape: model,
                elapsed: 0,
                mode,
                duration,
                fade,
            },
        );
        true
    }

    pub(crate) fn advance(&mut self, dt: u64) {
        if dt == 0 {
            return;
        }
        self.fields.retain(|_, f| {
            f.elapsed = f.elapsed.saturating_add(dt);
            f.duration.is_none_or(|d| f.elapsed < d)
        });
        self.signals.retain(|_, s| {
            s.elapsed = s.elapsed.saturating_add(dt);
            s.duration.is_none_or(|d| s.elapsed < d)
        });
    }
    pub(super) fn view(&self) -> View {
        let mut out = View::default();
        for s in self.signals.values() {
            let m = s.shape;
            if !m.valid() {
                continue;
            }
            let period = u64::from(m.period_ms) * 1000;
            let t = (s.elapsed % period) as f32 / period as f32;
            let mut weight = if s.fade {
                (s.elapsed as f32 / period as f32).min(1.)
            } else {
                1.
            };
            let (dx, dy, zoom) = match m.style {
                Style::Pulse => (0., 0., 0.5 - 0.5 * (TAU * t).cos()),
                Style::Sway => ((TAU * t).sin(), (2. * TAU * t).sin(), 1.),
                Style::Shake => {
                    let tick = (s.elapsed / period) as u32;
                    weight *= s.mode.clamp(1, 2) as f32;
                    (
                        (jitter(tick) * 2. - 1.),
                        (jitter(tick.wrapping_add(149)) * 2. - 1.),
                        1.,
                    )
                }
            };
            out.delta[0] += dx * weight * f32::from(m.travel[0]);
            out.delta[1] += dy * weight * f32::from(m.travel[1]);
            out.zoom += zoom * weight * f32::from(m.zoom_per_mille) / 1000.;
        }
        out
    }
    pub(crate) fn draw(&self, canvas: &mut Canvas, index: &ResourceIndex) {
        for f in self.fields.values() {
            f.draw(canvas, index);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn field() -> Emitter {
        Emitter {
            word: 65,
            grid: [2, 3],
            cells: 5,
            count: 11,
            period_ms: 2000,
            size: [2, 4],
            opacity: 120,
            blend: 2,
        }
    }
    #[test]
    fn indefinite_and_expiring_fields_do_not_share_elapsed_time() {
        let mut a = Ambient::default();
        let mut b = [1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        b[6..].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(a.emitter(1, &field(), &b));
        b[6..].copy_from_slice(&1000u32.to_le_bytes());
        assert!(a.emitter(2, &field(), &b));
        a.advance(999999);
        assert_eq!(a.fields.len(), 2);
        let mut saved: Ambient = serde_json::from_slice(&serde_json::to_vec(&a).unwrap()).unwrap();
        saved.advance(1);
        assert_eq!(saved.fields.len(), 1);
        assert!(saved.emitter(1, &field(), &[0, 0]));
        assert!(saved.fields.is_empty());
    }
    #[test]
    fn pulse_uses_duration_and_drops_its_transform_at_end() {
        let mut a = Ambient::default();
        let model = Camera {
            style: Style::Pulse,
            travel: [0, 0],
            zoom_per_mille: 40,
            period_ms: 300,
        };
        assert!(!a.camera(8, model, &[1]));
        assert!(a.camera(8, model, &[0xe8, 3, 0, 0, 2, 0, 1, 0]));
        a.advance(250_000);
        assert!((a.view().zoom - 0.04).abs() < 1e-6);
        a.advance(750_000);
        assert_eq!(a.view(), View::default());
    }
}
