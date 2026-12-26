//! Authored secondary motion. It is additive to MOVE. The preset number
//! is a lookup key, never a displacement, and a missing curve is reported.
pub mod curves;
use super::LayerId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preset {
    pub ticks: u32,
    #[serde(default)]
    pub repeat: bool,
    pub points: Vec<[i16; 2]>,
}

impl Preset {
    pub fn valid(&self) -> bool {
        self.ticks > 0 && !self.points.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Track {
    elapsed: u64,
    duration: u64,
    repeat: bool,
    points: Vec<[f32; 2]>,
}

impl Track {
    fn sample(&self) -> [f32; 2] {
        if self.duration == 0 || self.points.is_empty() {
            return [0.; 2];
        }
        let elapsed = if self.repeat {
            self.elapsed % self.duration
        } else {
            self.elapsed.min(self.duration)
        };
        let progress = elapsed as f64 / self.duration as f64 * self.points.len() as f64;
        let index = progress.floor() as usize;
        let Some(from) = self.points.get(index) else {
            return [0.; 2];
        };
        let end = if self.repeat { self.points[0] } else { [0.; 2] };
        let to = self.points.get(index + 1).copied().unwrap_or(end);
        std::array::from_fn(|i| from[i] + (to[i] - from[i]) * (progress.fract() as f32))
    }

    fn advance(&mut self, dt: u64) -> bool {
        self.elapsed = self.elapsed.saturating_add(dt);
        if self.repeat && self.duration != 0 {
            self.elapsed %= self.duration;
            true
        } else {
            self.elapsed < self.duration
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Motion {
    programs: BTreeMap<LayerId, Vec<curves::Program>>,
    poses: BTreeMap<LayerId, Track>,
    shakes: BTreeMap<LayerId, Track>,
    requests: BTreeMap<LayerId, u16>,
    pub mc_parameters: BTreeMap<LayerId, [i16; 5]>,
}

impl Motion {
    pub fn pose(&mut self, id: LayerId, selector: u16, curve: Option<&Preset>) -> bool {
        self.programs.remove(&id);
        self.poses.remove(&id);
        if selector == 0 {
            self.requests.remove(&id);
            return true;
        }
        self.requests.insert(id, selector);
        let Some(curve) = curve.filter(|v| v.valid()) else {
            return false;
        };
        self.poses.insert(
            id,
            Track {
                elapsed: 0,
                duration: u64::from(curve.ticks) * 1_000_000 / 60,
                repeat: curve.repeat,
                points: curve.points.iter().map(|p| p.map(f32::from)).collect(),
            },
        );
        true
    }

    pub fn shake(&mut self, id: LayerId, table: &[i16], ticks: u16) -> bool {
        if ticks == 0 {
            self.shakes.remove(&id);
            return true;
        }
        let Some((&heading, values)) = table.split_first() else {
            return false;
        };
        if values.is_empty() {
            return false;
        }
        // The observed entry contains a heading and signed magnitudes.
        // Linear interpolation is a working model for the space between samples.
        let angle = f32::from(heading).to_radians();
        let (s, c) = angle.sin_cos();
        let points = values
            .iter()
            .map(|&v| [c * f32::from(v), s * f32::from(v)])
            .collect();
        self.shakes.insert(
            id,
            Track {
                elapsed: 0,
                duration: u64::from(ticks) * 1_000_000 / 60,
                repeat: false,
                points,
            },
        );
        true
    }

    pub fn start(&mut self, id: LayerId, selector: u16, program: &curves::Program) {
        self.poses.remove(&id);
        self.requests.insert(id, selector);
        let tracks = self.programs.entry(id).or_default();
        tracks.retain_mut(|p| p.remove_replaced(program));
        tracks.push(program.clone());
    }

    pub fn transform(&self, id: LayerId, base: [f32; 2]) -> curves::Transform {
        let mut value = curves::Transform {
            offset: self.offset(id),
            ..Default::default()
        };
        for track in self.programs.get(&id).into_iter().flatten() {
            let next = track.sample(base);
            for (v, delta) in value.offset.iter_mut().zip(next.offset) {
                *v += delta;
            }
            value.rotation += next.rotation;
            value.gain *= next.gain;
        }
        value
    }

    pub fn offset(&self, id: LayerId) -> [f32; 2] {
        let pose = self.poses.get(&id).map_or([0.; 2], Track::sample);
        let shake = self.shakes.get(&id).map_or([0.; 2], Track::sample);
        [pose[0] + shake[0], pose[1] + shake[1]]
    }

    pub fn stop(&mut self, id: LayerId) {
        self.programs.remove(&id);
        self.requests.remove(&id);
        self.shakes.remove(&id);
        self.poses.remove(&id);
        self.mc_parameters.remove(&id);
    }

    pub fn swap(&mut self, a: LayerId, b: LayerId) {
        fn exchange<T>(values: &mut BTreeMap<LayerId, T>, a: LayerId, b: LayerId) {
            let first = values.remove(&a);
            if let Some(v) = values.remove(&b) {
                values.insert(a, v);
            }
            if let Some(v) = first {
                values.insert(b, v);
            }
        }
        exchange(&mut self.programs, a, b);
        exchange(&mut self.poses, a, b);
        exchange(&mut self.requests, a, b);
        exchange(&mut self.shakes, a, b);
        exchange(&mut self.mc_parameters, a, b);
    }

    pub fn advance(&mut self, dt: u64) {
        if dt == 0 {
            return;
        }
        self.shakes.retain(|_, t| t.advance(dt));
        self.poses.retain(|_, t| t.advance(dt));
        self.programs.retain(|_, tracks| {
            tracks.retain_mut(|p| p.advance(dt));
            !tracks.is_empty()
        });
    }

    pub fn remaining(&self) -> u64 {
        self.shakes
            .values()
            .chain(self.poses.values())
            .filter(|t| !t.repeat)
            .map(|t| t.duration.saturating_sub(t.elapsed))
            .chain(
                self.programs
                    .values()
                    .flatten()
                    .map(curves::Program::remaining),
            )
            .max()
            .unwrap_or(0)
    }

    pub fn finish(&mut self) {
        self.programs.retain(|_, tracks| {
            tracks.retain_mut(curves::Program::finish);
            !tracks.is_empty()
        });
        self.shakes.clear();
        self.poses.retain(|_, t| t.repeat);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn absent_preset_cannot_fabricate_a_transform() {
        let mut m = Motion::default();
        let id = LayerId::new(11);
        assert!(!m.pose(id, 55, None));
        assert_eq!(m.offset(id), [0.; 2]);
        let preset = Preset {
            ticks: 60,
            repeat: false,
            points: vec![[0, 0], [0, 10]],
        };
        assert!(m.pose(id, 55, Some(&preset)));
        m.advance(250_000);
        assert_eq!(m.offset(id), [0., 5.]);
        let before = serde_json::to_vec(&m).unwrap();
        let mut resumed: Motion = serde_json::from_slice(&before).unwrap();
        resumed.advance(250_000);
        assert_eq!(resumed.offset(id), [0., 10.]);
        resumed.stop(id);
        assert_eq!(resumed.offset(id), [0.; 2]);
    }

    #[test]
    fn separate_channels_sum_instead_of_overwriting_the_image_position() {
        let mut m = Motion::default();
        let id = LayerId::new(5);
        let preset = Preset {
            ticks: 30,
            repeat: true,
            points: vec![[2, 3]],
        };
        m.pose(id, 1, Some(&preset));
        m.shake(id, &[0, 4, -4], 60);
        assert_eq!(m.offset(id), [6., 3.]);
        m.advance(500_000);
        assert_eq!(m.offset(id), [-2., 3.]);
        m.finish();
        assert_eq!(m.offset(id), [2., 3.]);
        assert_eq!(m.remaining(), 0);
    }
}
