//! Record numbers, ordered presentation and the localized string pool are
//! three distinct mappings. The executable supplies all visible strings.
use crate::exe::ExeImage;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct StringPool {
    pub rva: u32,
    pub bytes: u32,
    pub fields: usize,
    /// Change of source index at a logical string ordinal.
    pub shifts: BTreeMap<usize, usize>,
    pub lanes: Vec<usize>,
    #[serde(default)]
    pub missing: BTreeSet<usize>,
    #[serde(default)]
    pub direct: BTreeMap<usize, usize>,
}

impl StringPool {
    fn physical(&self, logical: usize) -> Option<usize> {
        if let Some(&index) = self.direct.get(&logical) {
            return Some(index);
        }
        let pos = logical.checked_add(*self.shifts.range(..=logical).next_back()?.1)?;
        let n = self.lanes.len();
        let start = pos.checked_div(n)?.checked_mul(n)?;
        start.checked_add(*self.lanes.get(pos % n)?)?.checked_sub(1)
    }

    fn read<'a>(&self, image: &'a ExeImage) -> Option<Vec<&'a str>> {
        if self.bytes > 1024 * 1024 || self.fields > 4096 {
            return None;
        }
        let bytes = range(image, self.rva, self.bytes as usize)?;
        let list: Vec<_> = bytes
            .split(|c| *c == 0)
            .filter_map(|s| std::str::from_utf8(s).ok())
            .filter(|s| s.len() >= 2 && !s.chars().any(char::is_control))
            .collect();
        (list.len() == self.fields).then_some(list)
    }
}

fn range(image: &ExeImage, rva: u32, len: usize) -> Option<&[u8]> {
    image.section_bytes(".rdata", rva, len)
}

fn label(image: &ExeImage, rva: u32) -> Option<String> {
    let bytes = range(image, rva, 512)?;
    let n = bytes.iter().position(|c| *c == 0)?;
    if n == 0 {
        return None;
    }
    Some(std::str::from_utf8(&bytes[..n]).ok()?.to_owned())
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Layout {
    pub order_rva: u32,
    pub count: usize,
    pub pool: StringPool,
    pub locked_rva: u32,
    pub notification_rvas: [u32; 3],
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Records {
    pub task: String,
    pub rows: usize,
    pub layout: Layout,
    pub banks: Vec<(String, u16)>,
    pub menu_index: usize,
    pub background: u16,
    pub bars: [u16; 2],
    pub digits: [u16; 2],
    pub notification: u16,
    pub duration_ms: u32,
    #[serde(skip)]
    pub(crate) order: Vec<u8>,
    #[serde(skip)]
    lines: Vec<[String; 3]>,
    #[serde(skip)]
    locked: String,
    #[serde(skip)]
    notification_text: [String; 3],
}

impl Records {
    pub(crate) fn valid(&self) -> bool {
        let l = &self.layout;
        let lanes = l.pool.lanes.iter().copied().collect::<BTreeSet<_>>();
        if self.task.is_empty()
            || !(1..=11).contains(&self.rows)
            || l.count == 0
            || l.count > 256
            || lanes.len() != l.pool.lanes.len()
            || !(1..=16).contains(&lanes.len())
            || !lanes.iter().copied().eq(0..lanes.len())
            || self
                .banks
                .iter()
                .any(|(name, n)| name.is_empty() || *n == 0)
            || self.banks.iter().map(|b| usize::from(b.1)).sum::<usize>() < l.count
            || self.duration_ms == 0
            || self.duration_ms > 60_000
        {
            return false;
        }
        let mut indices = BTreeSet::new();
        (0..l.count * 3).all(|i| {
            l.pool.missing.contains(&i)
                || l.pool
                    .physical(i)
                    .is_some_and(|j| j < l.pool.fields && indices.insert(j))
        })
    }
    pub(super) fn bind(&mut self, image: &ExeImage) -> Option<()> {
        if !self.valid() {
            return None;
        }
        let l = &self.layout;
        let bytes = range(image, l.order_rva, l.count)?;
        let order: BTreeSet<_> = bytes.iter().copied().collect();
        if !order.iter().map(|&n| usize::from(n)).eq(0..l.count) {
            return None;
        }
        let fields = l.pool.read(image)?;
        let mut lines = Vec::with_capacity(l.count);
        for id in 0..l.count {
            let mut row: [String; 3] = Default::default();
            for (col, out) in row.iter_mut().enumerate() {
                let ordinal = id * 3 + col;
                if l.pool.missing.contains(&ordinal) {
                    continue;
                }
                *out = fields.get(l.pool.physical(ordinal)?)?.to_string();
            }
            lines.push(row);
        }
        self.order = bytes.to_vec();
        self.lines = lines;
        self.locked = label(image, l.locked_rva)?;
        for (out, &rva) in self.notification_text.iter_mut().zip(&l.notification_rvas) {
            *out = label(image, rva)?;
        }
        Some(())
    }

    pub(crate) fn variable(&self, id: usize) -> Option<String> {
        if id >= self.layout.count {
            return None;
        }
        let mut left = id;
        for (name, n) in &self.banks {
            if left < usize::from(*n) {
                return Some(format!("{name}[{left}]"));
            }
            left -= usize::from(*n);
        }
        None
    }

    pub(crate) fn line(&self, id: u8, lang: &str, unlocked: bool) -> &str {
        if !unlocked {
            return &self.locked;
        }
        let Some(row) = self.lines.get(usize::from(id)) else {
            return &self.locked;
        };
        let text = &row[slot(lang)];
        if text.is_empty() { &row[1] } else { text }
    }
    pub(crate) fn heading(&self, lang: &str) -> &str {
        &self.notification_text[slot(lang)]
    }
}
fn slot(lang: &str) -> usize {
    match crate::config::language_tag(lang).as_str() {
        "en" => 1,
        "zc" => 2,
        _ => 0,
    }
}
