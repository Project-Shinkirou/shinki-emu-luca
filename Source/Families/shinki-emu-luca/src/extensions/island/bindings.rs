//! Typed fields selected by the digest-specific layout. The two rosters
//! share some actors but have independent id spaces.
use crate::exe::ExeImage;
use serde::Deserialize;
use std::collections::BTreeSet;

pub(super) type Point = [i32; 2];

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Pairs {
    rva: u32,
    rows: Vec<u8>,
}

impl Pairs {
    fn valid(&self, count: usize) -> bool {
        self.rva != 0
            && self.rows.len() == count
            && self.rows.iter().collect::<BTreeSet<_>>().len() == count
    }

    fn read<const N: usize>(&self, image: &ExeImage) -> Option<[Point; N]> {
        if !self.valid(N) {
            return None;
        }
        let mut points = [[0; 2]; N];
        for (&row, out) in self.rows.iter().zip(&mut points) {
            let addr = self.rva.checked_add(u32::from(row) * 8)?;
            let buf = image.section_bytes(".rdata", addr, 8)?;
            let x = i32::from_le_bytes(buf[..4].try_into().ok()?);
            let y = i32::from_le_bytes(buf[4..].try_into().ok()?);
            if !(0..1920).contains(&x) || !(0..1080).contains(&y) {
                return None;
            }
            *out = [x, y];
        }
        (points.iter().collect::<BTreeSet<_>>().len() == N).then_some(points)
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Layout {
    roster: u32,
    partners: u32,
    name_words: u32,
    map: Pairs,
    free: Pairs,
    partner: Pairs,
}

#[derive(Debug, PartialEq)]
pub(super) struct Data {
    pub roster: Vec<String>,
    pub partners: [u8; 11],
    pub name_words: [u16; 15],
    pub map: [Point; 24],
    pub free: [Point; 22],
    pub partner: [Point; 19],
}

impl Layout {
    pub(super) fn valid(&self) -> bool {
        self.roster != 0
            && self.partners != 0
            && self.name_words != 0
            && self.map.valid(24)
            && self.free.valid(22)
            && self.partner.valid(19)
    }

    pub(super) fn read(&self, image: &ExeImage) -> Option<Data> {
        let mut roster = Vec::with_capacity(38);
        let bytes = image.section_bytes(".rdata", self.roster, 39 * 16)?;
        for (i, row) in bytes.as_chunks::<16>().0.iter().enumerate() {
            if u64::from_le_bytes(row[..8].try_into().ok()?) != i as u64 + 1 {
                return None;
            }
            let ptr = u64::from_le_bytes(row[8..].try_into().ok()?);
            let rva = u32::try_from(ptr.checked_sub(image.image_base())?).ok()?;
            let bytes = image.section_bytes(".rdata", rva, 128)?;
            let end = bytes.iter().position(|&b| b == 0)?;
            let name = std::str::from_utf8(&bytes[..end]).ok()?;
            if (i == 38) != name.is_empty() || name.chars().any(char::is_control) {
                return None;
            }
            if i < 38 {
                roster.push(name.to_owned())
            }
        }
        let mut partners = [0; 11];
        for (out, v) in partners.iter_mut().zip(
            image
                .section_bytes(".rdata", self.partners, 44)?
                .as_chunks::<4>()
                .0,
        ) {
            *out = u8::try_from(u32::from_le_bytes(*v)).ok()?;
        }
        if partners.into_iter().collect::<BTreeSet<_>>() != (2..=13).filter(|&n| n != 9).collect() {
            return None;
        }
        let mut name_words = [0; 15];
        for (out, v) in name_words.iter_mut().zip(
            image
                .section_bytes(".rdata", self.name_words, 60)?
                .as_chunks::<4>()
                .0,
        ) {
            *out = u16::try_from(u32::from_le_bytes(*v)).ok()?;
            if *out == 0 {
                return None;
            }
        }
        Some(Data {
            roster,
            partners,
            name_words,
            map: self.map.read(image)?,
            free: self.free.read(image)?,
            partner: self.partner.read(image)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_physical_row_is_rejected() {
        let mut p = Pairs {
            rva: 1,
            rows: vec![3, 0, 1],
        };
        assert!(p.valid(3));
        assert!(!p.valid(2));
        p.rows[1] = 3;
        assert!(!p.valid(3));
    }
}
