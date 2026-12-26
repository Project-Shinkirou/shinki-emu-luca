//! Consecutive still images in an animation package. A group begins with
//! either an unnumbered frame or a _0001 entry. The numeric suffix alone
//! must never turn a character sheet or a gallery into an animation.
use super::LayerId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Strip {
    pub first: u16,
    count: u16,
    hz: u16,
}

fn suffix(name: &str) -> Option<(&str, usize, u32)> {
    let (stem, n) = name.rsplit_once('_')?;
    if stem.is_empty() || !(4..=8).contains(&n.len()) || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((stem, n.len(), n.parse().ok()?))
}

pub(crate) fn discover<'a>(
    rows: impl Iterator<Item = (u16, &'a str)>,
    hz: u16,
) -> BTreeMap<u16, Strip> {
    let mut groups = BTreeMap::new();
    if !(1..=120).contains(&hz) {
        return groups;
    }
    let rows: Vec<_> = rows.collect();
    let mut i = 0;
    while i + 1 < rows.len() {
        let (first, base) = rows[i];
        let Some((stem, digits, next)) = suffix(rows[i + 1].1) else {
            i += 1;
            continue;
        };
        let origin = if base == stem && next == 1 {
            0
        } else if matches!(suffix(base),Some((s,w,1)) if (s,w)==(stem,digits)) && next == 2 {
            1
        } else {
            i += 1;
            continue;
        };
        let mut j = i + 1;
        while let Some(&(id, name)) = rows.get(j) {
            if usize::from(id) != usize::from(first) + j - i
                || suffix(name) != Some((stem, digits, origin + (j - i) as u32))
            {
                break;
            }
            j += 1;
        }
        if j > i + 1
            && let Ok(count) = u16::try_from(j - i)
        {
            groups.insert(first, Strip { first, count, hz });
        }
        i = j;
    }
    groups
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Phase {
    strip: Strip,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    frames: Vec<u16>,
    // Keep fractional frames so moving the clock in small steps does not
    // accumulate truncation error at rates that do not divide a second.
    phase: u64,
}

impl Phase {
    fn word(&self) -> u16 {
        let index = self.phase / 1_000_000 % u64::from(self.strip.count.max(1));
        self.frames
            .get(index as usize)
            .copied()
            .unwrap_or_else(|| self.strip.first.saturating_add(index as u16))
    }
    fn advance(&mut self, us: u64) {
        let width = u64::from(self.strip.count.max(1)) * 1_000_000;
        self.phase = (self.phase % width + (us % width) * u64::from(self.strip.hz)) % width;
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Cycles(BTreeMap<LayerId, Phase>);

impl Cycles {
    pub(crate) fn start(&mut self, id: LayerId, strip: Strip) {
        self.0.insert(
            id,
            Phase {
                strip,
                phase: 0,
                frames: Vec::new(),
            },
        );
    }
    /// Change only matching references in a multi-texture sprite. Other
    /// references (expressions, masks) and the layer transform remain live.
    pub(crate) fn replace_part(
        &mut self,
        id: LayerId,
        source: u16,
        sequence: &[u16],
        hz: u16,
    ) -> bool {
        if !(1..=256).contains(&sequence.len()) || !(1..=120).contains(&hz) {
            return false;
        }
        let strip = Strip {
            first: source,
            count: sequence.len() as u16,
            hz,
        };
        self.0.insert(
            id,
            Phase {
                strip,
                frames: sequence.to_vec(),
                phase: 0,
            },
        );
        true
    }
    pub(crate) fn stop_part(&mut self, id: LayerId, source: u16) {
        if self
            .0
            .get(&id)
            .is_some_and(|phase| !phase.frames.is_empty() && phase.strip.first == source)
        {
            self.0.remove(&id);
        }
    }
    pub(crate) fn stop(&mut self, id: LayerId) {
        self.0.remove(&id);
    }
    pub(crate) fn swap(&mut self, a: LayerId, b: LayerId) {
        let first = self.0.remove(&a);
        if let Some(p) = self.0.remove(&b) {
            self.0.insert(a, p);
        }
        if let Some(p) = first {
            self.0.insert(b, p);
        }
    }
    pub(crate) fn advance(&mut self, t: u64) {
        if t > 0 {
            for p in self.0.values_mut() {
                p.advance(t);
            }
        }
    }
    pub(crate) fn visible_word(&self, id: LayerId, word: u16) -> u16 {
        self.0
            .get(&id)
            .filter(|p| p.strip.first == word)
            .map_or(word, Phase::word)
    }
    pub(crate) fn same_frames(&self, other: &Self) -> bool {
        let keys = |(&id, p): (&LayerId, &Phase)| (id, p.strip.first, p.word());
        self.0.iter().map(keys).eq(other.0.iter().map(keys))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn part_changes_preserve_the_other_layers_and_the_saved_phase() {
        let id = LayerId::new(8);
        let mut c = Cycles::default();
        assert!(c.replace_part(id, 53, &[53, 27, 55, 31], 10));
        c.advance(205_000);
        assert_eq!(c.visible_word(id, 53), 55);
        assert_eq!(c.visible_word(id, 12), 12);
        let mut restored: Cycles =
            serde_json::from_slice(&serde_json::to_vec(&c).unwrap()).unwrap();
        restored.advance(95_000);
        assert_eq!(restored.visible_word(id, 53), 31);
        restored.stop_part(id, 27);
        assert_eq!(restored.visible_word(id, 53), 31);
        restored.stop_part(id, 53);
        assert_eq!(restored.visible_word(id, 53), 53);
    }
    #[test]
    fn names_cannot_jump_over_a_gap_or_change_width() {
        let rows = [
            (1, "fx"),
            (2, "fx_0001"),
            (3, "fx_0002"),
            (4, "fx_0004"),
            (9, "pop_000001"),
            (10, "pop_000002"),
            (11, "pop_0003"),
            (13, "pop_0004"),
        ];
        let strips = discover(rows.into_iter(), 24);
        assert_eq!(strips.len(), 2);
        assert_eq!(strips[&1].count, 3);
        assert_eq!(strips[&9].count, 2);
    }
    #[test]
    fn one_strip_can_run_on_two_layers_with_independent_phases() {
        let mut clock = Cycles::default();
        let (one, two) = (LayerId::new(2), LayerId::new(3));
        let s = Strip {
            first: 35,
            count: 3,
            hz: 30,
        };
        clock.start(one, s);
        clock.advance(33_333);
        assert_eq!(clock.visible_word(one, 35), 35);
        clock.advance(1);
        clock.start(two, s);
        assert_eq!(clock.visible_word(one, 35), 36);
        assert_eq!(clock.visible_word(two, 35), 35);
        assert_eq!(clock.visible_word(one, 75), 75);
        clock.swap(one, two);
        let mut saved: Cycles =
            serde_json::from_slice(&serde_json::to_vec(&clock).unwrap()).unwrap();
        saved.advance(66_666);
        assert_eq!(saved.visible_word(two, 35), 35);
        saved.stop(one);
        assert!(!saved.same_frames(&clock));
    }
}
