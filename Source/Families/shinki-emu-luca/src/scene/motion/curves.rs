//! Sparse scalar keyframes read from the matched executable. Stream order is
//! a storage detail. Only a separate per-build binding can assign a semantic
//! component or connect a script selector to a stream.

use crate::exe::ExeImage;
use crate::scene::tween::Easing;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const MAX_COUNT: usize = 1024;
const MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Span {
    begin: u32,
    end: u32,
    value: i32,
    shape: u8,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Curve {
    initial: i32,
    spans: Vec<Span>,
}

fn take_word(data: &mut &[u8]) -> Option<i32> {
    let (head, tail) = data.split_first_chunk::<4>()?;
    *data = tail;
    Some(i32::from_le_bytes(*head))
}

impl Curve {
    fn read(data: &mut &[u8]) -> Option<Self> {
        if take_word(data)? != 0 {
            return None;
        }
        Self::read_segments(data, 60_000)
    }

    fn read_segments(data: &mut &[u8], max_time: u32) -> Option<Self> {
        let mut curve = Self {
            initial: take_word(data)?,
            spans: Vec::new(),
        };
        loop {
            let begin = u32::try_from(take_word(data)?).ok()?;
            let end = u32::try_from(take_word(data)?).ok()?;
            if begin == i32::MAX as u32 {
                return (end == 0 && !curve.spans.is_empty()).then_some(curve);
            }
            if begin >= end
                || end > max_time
                || curve.spans.len() >= 512
                || curve
                    .spans
                    .last()
                    .map_or(begin != 0, |s| s.begin > begin || s.end > end)
            {
                return None;
            }
            let value = take_word(data)?;
            let shape = u8::try_from(take_word(data)?).ok()?;
            if shape > 2 {
                return None;
            }
            curve.spans.push(Span {
                begin,
                end,
                value,
                shape,
            });
        }
    }

    fn duration(&self) -> u64 {
        self.spans.last().map_or(0, |s| u64::from(s.end))
    }

    fn sample(&self, time: f64) -> f32 {
        let mut from = self.initial as f32;
        // Gaps hold the last target. For an overlap, retain the first
        // active interval and consume all completed targets in file order.
        // The interval policy and shapes are candidates pending code evidence.
        for s in &self.spans {
            if time < f64::from(s.begin) {
                break;
            }
            if time < f64::from(s.end) && s.end > s.begin {
                let u = (time - f64::from(s.begin)) / f64::from(s.end - s.begin);
                let ease = match s.shape {
                    1 => Easing::EaseIn,
                    2 => Easing::EaseOut,
                    _ => Easing::Linear,
                };
                return from + (s.value as f32 - from) * ease.apply(u as f32);
            }
            from = s.value as f32;
        }
        from
    }
}

/// Independent scalar streams next to task descriptors can start later
/// than the task itself. The header offset is separate from local key times.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Timeline {
    pub rva: u32,
    pub bytes: u32,
    #[serde(default)]
    repeat: bool,
    #[serde(skip)]
    delay: u32,
    #[serde(skip)]
    curve: Curve,
}

impl Timeline {
    pub(crate) fn valid(&self) -> bool {
        self.rva > 0 && (32..=8208).contains(&self.bytes) && self.bytes.is_multiple_of(16)
    }
    pub(crate) fn bind(&mut self, image: &ExeImage) -> Option<()> {
        if !self.valid() {
            return None;
        }
        self.decode(image.section_bytes(".rdata", self.rva, self.bytes as usize)?)
    }
    fn decode(&mut self, mut data: &[u8]) -> Option<()> {
        if data.len() != self.bytes as usize {
            return None;
        }
        let delay = u32::try_from(take_word(&mut data)?).ok()?;
        let curve = Curve::read_segments(&mut data, 600_000)?;
        if !data.is_empty() || delay > 600_000 {
            return None;
        }
        self.delay = delay;
        self.curve = curve;
        Some(())
    }
    pub(crate) fn at(&self, elapsed_us: u64) -> f32 {
        let elapsed = elapsed_us.saturating_sub(u64::from(self.delay) * 1000);
        let duration = self.curve.duration() * 1000;
        let local = if self.repeat {
            elapsed % duration.max(1)
        } else {
            elapsed.min(duration)
        };
        self.curve.sample(local as f64 / 1000.)
    }
}
pub(crate) type Tracks = BTreeMap<String, Timeline>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Component {
    X,
    Y,
    Dx,
    Dy,
    RotationTenths,
    Gain128,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum End {
    #[default]
    Release,
    Hold,
    Repeat,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Program {
    #[serde(default)]
    end: End,
    unit_us: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    frame_hz: Option<u16>,
    elapsed: u64,
    channels: BTreeMap<Component, Curve>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Transform {
    pub offset: [f32; 2],
    pub rotation: f32,
    pub gain: f32,
}
impl Default for Transform {
    fn default() -> Self {
        Self {
            offset: [0.; 2],
            rotation: 0.,
            gain: 1.,
        }
    }
}

impl Program {
    /// Independent channels can be authored back-to-back on the same
    /// layer. A new directive replaces only channels it explicitly owns.
    pub(super) fn remove_replaced(&mut self, newer: &Self) -> bool {
        self.channels
            .retain(|key, _| !newer.channels.contains_key(key));
        !self.channels.is_empty()
    }

    fn duration(&self) -> u64 {
        let length = self
            .channels
            .values()
            .map(Curve::duration)
            .max()
            .unwrap_or(0);
        match self.frame_hz {
            Some(rate) => length.saturating_mul(1_000_000) / u64::from(rate.max(1)),
            None => length.saturating_mul(u64::from(self.unit_us)),
        }
    }
    pub(super) fn remaining(&self) -> u64 {
        if self.end == End::Repeat {
            return 0;
        }
        self.duration().saturating_sub(self.elapsed)
    }
    pub(super) fn finish(&mut self) -> bool {
        if self.end == End::Repeat {
            return true;
        }
        self.elapsed = self.duration();
        self.end == End::Hold
    }
    pub(super) fn advance(&mut self, dt: u64) -> bool {
        let length = self.duration();
        if length == 0 {
            return false;
        }
        self.elapsed = self.elapsed.saturating_add(dt);
        if self.end == End::Repeat {
            self.elapsed %= length;
        } else if self.elapsed >= length {
            self.elapsed = length;
            return self.end == End::Hold;
        }
        true
    }
    pub(super) fn sample(&self, base: [f32; 2]) -> Transform {
        let mut value = Transform::default();
        // Frame-authored sequences hold their target for a complete
        // tick. Invert floor(tick * 1_000_000 / rate) without a rounded
        // per-frame duration accumulating drift.
        let time = match self.frame_hz {
            Some(rate) => {
                (((u128::from(self.elapsed) + 1) * u128::from(rate.max(1)) - 1) / 1_000_000) as f64
            }
            None => self.elapsed as f64 / f64::from(self.unit_us.max(1)),
        };
        for (component, c) in &self.channels {
            let v = c.sample(time);
            match component {
                Component::X => value.offset[0] += v - base[0],
                Component::Y => value.offset[1] += v - base[1],
                Component::Dx => value.offset[0] += v,
                Component::Dy => value.offset[1] += v,
                Component::RotationTenths => value.rotation += v * 0.1,
                Component::Gain128 => value.gain = (v / 128.).clamp(0., 2.),
            }
        }
        value
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
struct Binding {
    channels: BTreeMap<Component, usize>,
    /// Used only for a stream whose local times are frame numbers.
    #[serde(default)]
    frame_hz: Option<u16>,
    #[serde(default)]
    end: End,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Library {
    rva: u32,
    bytes: u32,
    count: usize,
    unit_us: u32,
    #[serde(default)]
    candidates: BTreeMap<u16, Binding>,
    #[serde(skip)]
    pub(crate) bound: BTreeMap<u16, Program>,
}

impl Library {
    pub(crate) fn relocate(&mut self, rva: u32, indices: &[usize]) -> Option<()> {
        if indices.len() != self.count || !self.valid() {
            return None;
        }
        let mut used = vec![false; self.count];
        for &index in indices {
            if std::mem::replace(used.get_mut(index)?, true) {
                return None;
            }
        }
        for binding in self.candidates.values_mut() {
            for source in binding.channels.values_mut() {
                *source = *indices.get(*source)?;
            }
        }
        self.rva = rva;
        self.bound.clear();
        Some(())
    }

    pub(crate) fn valid(&self) -> bool {
        self.count > 0
            && self.count <= MAX_COUNT
            && self.rva != 0
            && self.rva.is_multiple_of(4)
            && self.bytes as usize <= MAX_BYTES
            && self.bytes as usize >= self.count * 32
            && self.bytes.is_multiple_of(16)
            && (1..=1_000_000).contains(&self.unit_us)
            && self.candidates.iter().all(|(&selector, b)| {
                selector > 0
                    && b.frame_hz.is_none_or(|rate| (1..=240).contains(&rate))
                    && !b.channels.is_empty()
                    && b.channels.values().all(|&i| i < self.count)
            })
    }

    pub(crate) fn bind(&mut self, image: &ExeImage) -> Option<()> {
        if !self.valid() {
            return None;
        }
        let data = image.section_bytes(".rdata", self.rva, self.bytes as usize)?;
        self.decode(data)
    }

    fn decode(&mut self, mut bytes: &[u8]) -> Option<()> {
        if !self.valid() || bytes.len() != self.bytes as usize {
            return None;
        }
        let mut curves = Vec::with_capacity(self.count);
        for _ in 0..self.count {
            curves.push(Curve::read(&mut bytes)?);
        }
        if !bytes.is_empty() {
            return None;
        }
        let mut ready = BTreeMap::new();
        for (&selector, b) in &self.candidates {
            let channels = b
                .channels
                .iter()
                .map(|(&c, &i)| (c, curves[i].clone()))
                .collect();
            ready.insert(
                selector,
                Program {
                    channels,
                    end: b.end,
                    unit_us: self.unit_us,
                    frame_hz: b.frame_hz,
                    elapsed: 0,
                },
            );
        }
        self.bound = ready;
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_stream_keeps_delay_and_accepts_long_translations() {
        let make = |d| {
            [d, 0, 0, 145_000, 145, 0, i32::MAX, 0]
                .into_iter()
                .flat_map(i32::to_le_bytes)
                .collect::<Vec<_>>()
        };
        let mut c: Timeline =
            serde_json::from_str(r#"{"rva":32,"bytes":32,"repeat":true}"#).unwrap();
        c.decode(&make(5000)).unwrap();
        assert_eq!(c.at(4_999_999), 0.);
        assert_eq!(c.at(55_000_000), 50.);
        assert_eq!(c.at(150_000_000), 0.);
        assert!(c.decode(&make(-1)).is_none());
        assert_eq!(c.at(55_000_000), 50.);
    }
    fn configuration() -> Library {
        serde_json::from_str(
            r#"{
          "rva":4096,"bytes":80,"count":2,"unit_us":1000,
          "candidates":{"9":{"channels":{"x":1,"dy":0},"end":"hold"}}
        }"#,
        )
        .unwrap()
    }
    fn data() -> Vec<u8> {
        [
            0,
            0,
            0,
            20,
            -40,
            0,
            40,
            60,
            0,
            0,
            i32::MAX,
            0,
            0,
            10,
            0,
            50,
            110,
            0,
            i32::MAX,
            0,
        ]
        .into_iter()
        .flat_map(i32::to_le_bytes)
        .collect()
    }
    #[test]
    fn binding_can_select_frame_units_without_changing_its_neighbors() {
        let mut lib = configuration();
        let mut b = lib.candidates[&9].clone();
        b.frame_hz = Some(0);
        lib.candidates.insert(10, b);
        assert!(!lib.valid());
        lib.candidates.get_mut(&10).unwrap().frame_hz = Some(60);
        lib.decode(&data()).unwrap();
        let mut frames = lib.bound[&10].clone();
        assert_eq!(frames.remaining(), 1_000_000);
        assert_eq!(lib.bound[&9].remaining(), 60_000);
        frames.advance(16_665);
        assert_eq!(frames.sample([10., 0.]).offset, [0., 0.]);
        frames.advance(1);
        assert_eq!(frames.sample([10., 0.]).offset, [2., -2.]);
        let mut again: Program =
            serde_json::from_slice(&serde_json::to_vec(&frames).unwrap()).unwrap();
        again.advance(983_334);
        assert_eq!(again.remaining(), 0);
        assert_eq!(again.sample([10., 0.]).offset, [100., 0.]);
    }

    #[test]
    fn sparse_intervals_are_sampled_in_independent_channels() {
        let mut lib = configuration();
        lib.decode(&data()).unwrap();
        assert!(!lib.bound.contains_key(&1));
        let mut track = lib.bound[&9].clone();
        assert_eq!(track.remaining(), 60_000);
        track.advance(30_000);
        assert_eq!(track.sample([20., 30.]).offset, [50., -40.]);
        let bytes = serde_json::to_vec(&track).unwrap();
        let mut restored: Program = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(restored, track);
        assert!(restored.advance(30_000));
        assert_eq!(restored.remaining(), 0);
        assert_eq!(restored.sample([20., 30.]).offset, [90., 0.]);
    }
    #[test]
    fn partial_or_reversed_ranges_never_bind() {
        let mut lib = configuration();
        let mut b = data();
        assert!(lib.decode(&b[..b.len() - 1]).is_none());
        b[12..16].copy_from_slice(&0i32.to_le_bytes());
        assert!(lib.decode(&b).is_none());
        assert!(lib.bound.is_empty());
        lib.count = 1;
        assert!(!lib.valid());
    }
    #[test]
    fn loop_and_hold_have_different_wait_rules() {
        let mut lib = configuration();
        lib.decode(&data()).unwrap();
        let mut p = lib.bound[&9].clone();
        p.end = End::Repeat;
        assert_eq!(p.remaining(), 0);
        assert!(p.advance(70_000));
        assert_eq!(p.sample([0., 0.]).offset, [30., -20.]);
        p.end = End::Release;
        assert!(!p.finish());
    }
}
