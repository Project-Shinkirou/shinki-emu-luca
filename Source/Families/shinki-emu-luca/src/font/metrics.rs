//! Per-size glyph metrics from a `FONT__INFO` entry.
//!
//! One entry describes one em size. Its layout, re-derived from all 43 tables
//! of the three recorded `*_INFO.PAK` packages:
//!
//! | offset | width | content |
//! |---:|---:|---|
//! | 0 | 2 | em size in pixels |
//! | 2 | 2 | line pitch; equals the em size plus one in every recorded table |
//! | 4 | 2 | `100` in every recorded table |
//! | 6 | 2 | glyph record count `n` |
//! | 8 | 3n | glyph records, see [`GlyphRecord`] |
//! | 8+3n | 131072 | `u16` per BMP codepoint: record id, `0` means record 0 |
//! | 8+3n+131072 | 131072 | `u16` per BMP codepoint: advance in 1/256 px, `0` = use the record |
//!
//! The entry length is therefore always `8 + 3n + 262144`; a buffer of any
//! other length is rejected instead of being decoded on a guess.

use crate::error::LucaError;

/// Header words before the glyph records.
pub const HEADER_LEN: usize = 8;
/// Bytes per glyph record.
pub const RECORD_LEN: usize = 3;
/// Number of codepoint slots in each of the two tables (the BMP).
pub const CODEPOINT_SLOTS: usize = 0x1_0000;
/// Bytes of one codepoint table.
pub const CODEPOINT_TABLE_BYTES: usize = CODEPOINT_SLOTS * 2;
/// Bytes after the records: the codepoint map and the advance map.
pub const TAIL_BYTES: usize = CODEPOINT_TABLE_BYTES * 2;

/// A three-byte glyph record.
///
/// Only the middle byte is established: it is the advance of a full-width
/// glyph in pixels and scales with the em size. The other two bytes differ
/// between proportional and accented glyphs and are kept raw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlyphRecord {
    raw: [u8; RECORD_LEN],
}

impl GlyphRecord {
    /// Width in whole pixels at the table's em size.
    pub fn width(self) -> u8 {
        self.raw[1]
    }

    /// The record as stored, for fields whose meaning is not established.
    pub fn raw(self) -> [u8; RECORD_LEN] {
        self.raw
    }
}

/// The metrics table of one em size.
pub struct MetricsTable {
    size: u16,
    line_height: u16,
    base: u16,
    records: Vec<GlyphRecord>,
    codes: Box<[u16]>,
    advances: Box<[u16]>,
}

impl std::fmt::Debug for MetricsTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetricsTable")
            .field("size", &self.size)
            .field("line_height", &self.line_height)
            .field("base", &self.base)
            .field("glyph_count", &self.records.len())
            .finish_non_exhaustive()
    }
}

impl MetricsTable {
    /// Parse one `FONT__INFO` entry.
    ///
    /// Every codepoint slot is checked against the record count here, so the
    /// lookups below cannot index past the records.
    pub fn parse(bytes: &[u8]) -> Result<Self, LucaError> {
        if bytes.len() < HEADER_LEN {
            return Err(LucaError::Invalid(format!(
                "metrics header needs {HEADER_LEN} bytes, got {}",
                bytes.len()
            )));
        }

        let size = word(bytes, 0);
        let line_height = word(bytes, 2);
        let base = word(bytes, 4);
        let count = usize::from(word(bytes, 6));

        if size == 0 {
            return Err(LucaError::Invalid("metrics table declares em size 0".into()));
        }

        let expected = HEADER_LEN + RECORD_LEN * count + TAIL_BYTES;
        if bytes.len() != expected {
            return Err(LucaError::Invalid(format!(
                "metrics table with {count} records needs {expected} bytes, got {}",
                bytes.len()
            )));
        }

        let records_at = HEADER_LEN;
        let records = bytes[records_at..records_at + RECORD_LEN * count]
            .as_chunks::<RECORD_LEN>()
            .0
            .iter()
            .map(|raw| GlyphRecord { raw: *raw })
            .collect();

        let map_at = records_at + RECORD_LEN * count;
        let codes = decode_table(&bytes[map_at..map_at + CODEPOINT_TABLE_BYTES]);
        let advances = decode_table(&bytes[map_at + CODEPOINT_TABLE_BYTES..]);

        if let Some((codepoint, id)) = codes
            .iter()
            .enumerate()
            .find(|(_, id)| usize::from(**id) >= count)
        {
            return Err(LucaError::Invalid(format!(
                "codepoint {codepoint:#06x} maps to record {id} but the table holds {count}"
            )));
        }

        Ok(Self {
            size,
            line_height,
            base,
            records,
            codes,
            advances,
        })
    }

    /// Em size of this table in pixels.
    pub fn size(&self) -> u16 {
        self.size
    }

    /// Line pitch in pixels at [`Self::size`].
    ///
    /// The second header word. All 43 recorded tables equal the em size plus
    /// one, which is why it is exposed as the line pitch; the field itself is
    /// not independently established.
    pub fn line_height(&self) -> u16 {
        self.line_height
    }

    /// The third header word, `100` in every recorded table. Kept raw.
    pub fn base(&self) -> u16 {
        self.base
    }

    /// Number of glyph records.
    pub fn glyph_count(&self) -> usize {
        self.records.len()
    }

    /// Append another same-size grid. Its local ids remain valid after
    /// subtracting the returned base. Record zero means no glyph in that grid.
    pub(crate) fn join(&mut self, other:&Self, replace:bool)->Option<u16>{
        if (self.size,self.line_height)!=(other.size,other.line_height)
            || self.records.len().checked_add(other.records.len())?>CODEPOINT_SLOTS
        {return None}
        let first=u16::try_from(self.records.len()).ok()?;
        let mut found=false;
        for (index,&new) in other.codes.iter().enumerate() {
            if new==0 || (!replace && self.codes[index]!=0){continue}
            self.codes[index]=first+new;
            self.advances[index]=other.advances[index];
            found=true;
        }
        if !found{return None}
        self.records.extend_from_slice(&other.records);
        Some(first)
    }

    /// Record id of a codepoint, or `None` for codepoints outside the BMP.
    ///
    /// `0` is the fallback record, so a mapped codepoint always has a record.
    pub fn glyph_id(&self, codepoint: u32) -> Option<u16> {
        let slot = slot(codepoint)?;
        Some(self.codes[slot])
    }

    /// The glyph record of a codepoint.
    ///
    /// `None` only for codepoints outside the BMP, or for an empty table;
    /// otherwise the fallback record serves unmapped codepoints.
    pub fn glyph(&self, codepoint: u32) -> Option<GlyphRecord> {
        let id = self.glyph_id(codepoint)?;
        self.records.get(usize::from(id)).copied()
    }

    /// Advance of a codepoint in 1/256 px at [`Self::size`].
    ///
    /// The advance table wins where it is set, because it carries the
    /// fractional widths of proportional glyphs; elsewhere the record width is
    /// used, and a zero record width falls back to the em size, matching the
    /// recorded width formula `(record_width or em) * px / em`.
    pub fn advance_units(&self, codepoint: u32) -> Option<u16> {
        let slot = slot(codepoint)?;
        let scaled = self.advances[slot];
        if scaled != 0 {
            return Some(scaled);
        }
        let width = self.glyph(codepoint)?.width();
        let width = if width == 0 { self.size } else { u16::from(width) };
        Some(width.saturating_mul(256))
    }

    /// Advance of a codepoint in whole pixels at [`Self::size`], rounded up.
    pub fn width(&self, codepoint: u32) -> Option<u16> {
        self.width_at_with_style(codepoint, self.size, DEFAULT_WIDTH_STYLE)
    }

    /// Advance of a codepoint in whole pixels at an arbitrary em size.
    ///
    /// The table's advance is scaled linearly from [`Self::size`] to `size`;
    /// the recorded sizes cover 16 to 60 px, so other sizes are extrapolated
    /// rather than read from a table. Spaces and NBSP use the engine's
    /// style-dependent special width (`0x14018A090`/`0x140093720`), not the
    /// glyph record.
    pub fn width_at(&self, codepoint: u32, size: u16) -> Option<u16> {
        self.width_at_with_style(codepoint, size, DEFAULT_WIDTH_STYLE)
    }

    /// Advance at an arbitrary em size with the engine style code.
    ///
    /// Style `0` (the recorded default) and `2` give a space/NBSP advance of
    /// `(15 * em / 35) * size / em`; other style codes give
    /// `(9 * em / 33) * size / em` (`0x14018A090`, `0x14018AEF0`,
    /// `0x140093720`). The base width is truncated in the table's em before
    /// scaling, matching the decompiled integer multiply/shift sequence.
    pub fn width_at_with_style(&self, codepoint: u32, size: u16, style: i32) -> Option<u16> {
        slot(codepoint)?;
        let px = if size == 0 { self.size } else { size };
        if codepoint == 0x20 || codepoint == 0xA0 {
            let style = if style < 0 { DEFAULT_WIDTH_STYLE } else { style };
            let (numerator, denominator) = if style == 0 || style == 2 {
                (15u32, 35u32)
            } else {
                (9u32, 33u32)
            };
            let em = u32::from(self.size);
            let base = (numerator * em) / denominator;
            let scaled = (base * u32::from(px)) / em;
            return Some(saturate(u64::from(scaled)));
        }
        let units = self.advance_units(codepoint)?;
        Some(pixels(units, self.size, px))
    }

    /// Advance after the first/last punctuation compression recorded at
    /// `0x14018A090`: opening punctuation class 6 at the first character and
    /// closing/comma classes 7/11 at the last character each subtract
    /// `(int)(0.5 * px)`.
    pub fn compressed_width_at(
        &self,
        codepoint: u32,
        size: u16,
        style: i32,
        first: bool,
        last: bool,
    ) -> Option<u16> {
        let mut width = self.width_at_with_style(codepoint, size, style)?;
        let px = if size == 0 { self.size } else { size };
        let half = px / 2;
        let class = punctuation_class(codepoint);
        if first && class == 6 {
            width = width.saturating_sub(half);
        }
        if last && (class == 7 || class == 11) {
            width = width.saturating_sub(half);
        }
        Some(width)
    }

    /// Width of a complete run at `size`, applying first/last punctuation
    /// compression once per run. Missing BMP slots fall back to `size`.
    pub fn run_width_at(&self, text: &str, size: u16, style: i32) -> u16 {
        let chars: Vec<char> = text.chars().collect();
        let px = if size == 0 { self.size } else { size };
        let mut total = 0u16;
        for (index, ch) in chars.iter().enumerate() {
            let width = self
                .compressed_width_at(
                    *ch as u32,
                    px,
                    style,
                    index == 0,
                    index + 1 == chars.len(),
                )
                .unwrap_or(px);
            total = total.saturating_add(width);
        }
        total
    }

    /// Line pitch in whole pixels at an arbitrary em size.
    ///
    /// Every recorded metrics table carries a line pitch of `em + 1`, so a
    /// scaled size keeps that exact relationship. A synthetic table whose
    /// pitch differs from `em + 1` keeps the linear scaling rule instead of
    /// overwriting its recorded header.
    pub fn line_height_at(&self, size: u16) -> u16 {
        if size == self.size {
            return self.line_height;
        }
        if self.line_height == self.size.saturating_add(1) {
            size.saturating_add(1)
        } else {
            scale(self.line_height, self.size, size)
        }
    }
}

/// Default style code passed by the engine's text routines (`n2_14`/`i_1` = 0).
pub const DEFAULT_WIDTH_STYLE: i32 = 0;

/// Punctuation character class: 6 opens a span, 7 closes it, 11 is trailing
/// punctuation. The table at A `0x1412F4380` / B `0x140AF3F60` is initialized
/// from the executable's codepoint lists; the listed codepoints also have a
/// zero entry in the adjacent special-flag table, so compression applies.
pub fn punctuation_class(codepoint: u32) -> u8 {
    match codepoint {
        0x3010 | 0x300C | 0x300E | 0xFF08 | 0x3008 | 0x300A | 0x3014 | 0xFF3B
        | 0xFF5B | 0x0028 | 0x2018 | 0x201C => 6,
        0x3011 | 0x300D | 0x300F | 0xFF09 | 0x3009 | 0x300B | 0x3015 | 0xFF3D
        | 0xFF5D | 0x0029 | 0x2019 | 0x201D => 7,
        0x3001 | 0x3002 | 0xFF0E | 0xFF0C => 11,
        0x3000 | 0x0020 | 0x00A0 => 1,
        0x0021 | 0x003F | 0xFF01 | 0xFF1F | 0x061F | 0x266A => 3,
        0x0024 => 5,
        _ => 0,
    }
}

/// Screen a codepoint against the BMP table size, so a lookup stays in bounds.
fn slot(codepoint: u32) -> Option<usize> {
    let slot = usize::try_from(codepoint).ok()?;
    (slot < CODEPOINT_SLOTS).then_some(slot)
}

fn word(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn decode_table(bytes: &[u8]) -> Box<[u16]> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect()
}

/// Scale a 1/256 px advance from one em size to another, rounding to nearest.
fn pixels(units: u16, from: u16, to: u16) -> u16 {
    // `units * to` never exceeds 65535 * 65535, so the widened arithmetic is
    // about staying exact rather than about the multiplication itself.
    let numerator = u64::from(units) * u64::from(to) + u64::from(from) * 128;
    let denominator = u64::from(from) * 256;
    saturate(numerator / denominator)
}

fn scale(value: u16, from: u16, to: u16) -> u16 {
    let numerator = u64::from(value) * u64::from(to) + u64::from(from) / 2;
    saturate(numerator / u64::from(from))
}

fn saturate(value: u64) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::metrics_table;

    /// A table whose only proportional codepoint is `'A'`: record width 8 px,
    /// advance 8.5 px through the fractional table.
    fn sample(size: u16) -> MetricsTable {
        let bytes = metrics_table(
            size,
            &[[0, 8, 0], [0, size as u8, 0]],
            &[(0x41, 1)],
            &[(0x41, 8 * 256 + 128)],
        );
        MetricsTable::parse(&bytes).expect("fixture follows the recorded layout")
    }

    #[test]
    fn metrics_are_monotonic_in_size() {
        let table = sample(16);
        let widths: Vec<u16> = [16, 20, 24, 32, 48, 60]
            .into_iter()
            .map(|size| table.width_at(0x41, size).expect("'A' is in the BMP"))
            .collect();

        assert!(
            widths.windows(2).all(|pair| pair[0] < pair[1]),
            "widths must grow with the em size: {widths:?}"
        );
    }

    #[test]
    fn advance_table_overrides_the_record_width() {
        let table = sample(16);
        let record = table.glyph(0x41).expect("mapped codepoint");
        assert_eq!(record.width(), 16, "the record keeps the full-width advance");
        assert_eq!(table.advance_units(0x41), Some(8 * 256 + 128));
        assert_eq!(table.width(0x41), Some(9), "8.5 px rounds up");
    }

    #[test]
    fn unmapped_codepoints_fall_back_to_record_zero() {
        let table = sample(16);
        assert_eq!(table.glyph_id(0x4e00), Some(0));
        let fallback = table.glyph(0x4e00).expect("record zero serves unmapped codepoints");
        assert_eq!(fallback.width(), 8);
        assert_eq!(table.width(0x4e00), Some(8));
    }

    #[test]
    fn zero_record_width_falls_back_to_the_em_size() {
        let bytes = metrics_table(16, &[[0, 0, 0]], &[], &[]);
        let table = MetricsTable::parse(&bytes).expect("fixture follows the recorded layout");
        assert_eq!(table.advance_units(0x41), Some(16 * 256));
        assert_eq!(table.width_at(0x41, 16), Some(16));
        assert_eq!(table.width_at(0x41, 30), Some(30));
    }

    #[test]
    fn line_pitch_keeps_the_recorded_em_plus_one_at_scaled_sizes() {
        let table = sample(16);
        assert_eq!(table.line_height_at(16), 17);
        assert_eq!(table.line_height_at(30), 31);
        assert_eq!(table.line_height_at(60), 61);

        let mut custom = metrics_table(16, &[[0, 8, 0]], &[], &[]);
        custom[2..4].copy_from_slice(&20u16.to_le_bytes());
        let table = MetricsTable::parse(&custom).expect("custom pitch table parses");
        assert_eq!(table.line_height_at(32), 40);
    }

    #[test]
    fn codepoints_outside_the_bmp_have_no_metrics() {
        let table = sample(16);
        assert_eq!(table.glyph_id(CODEPOINT_SLOTS as u32), None);
        assert_eq!(table.width(0x1_0000), None);
        assert_eq!(table.glyph(0x1_0000), None);
        assert_eq!(table.advance_units(0x1_0000), None);
    }

    #[test]
    fn space_and_nbsp_use_style_dependent_widths() {
        let table = sample(16);
        // 15 * 16 / 35 = 6 at the table em; 9 * 16 / 33 = 4.
        assert_eq!(table.width_at_with_style(0x20, 16, 0), Some(6));
        assert_eq!(table.width_at_with_style(0xA0, 16, 2), Some(6));
        assert_eq!(table.width_at_with_style(0x20, 16, 1), Some(4));
        assert_eq!(table.width_at_with_style(0xA0, 30, 0), Some(11));
        assert_eq!(table.width_at_with_style(0xA0, 30, 1), Some(7));
    }

    #[test]
    fn punctuation_compression_uses_first_and_last_classes() {
        let table = sample(16);
        assert_eq!(punctuation_class(0x300C), 6);
        assert_eq!(punctuation_class(0x300D), 7);
        assert_eq!(punctuation_class(0x3001), 11);
        assert_eq!(table.compressed_width_at(0x300C, 16, 0, true, false), Some(0));
        assert_eq!(table.compressed_width_at(0x300C, 16, 0, false, false), Some(8));
        assert_eq!(table.compressed_width_at(0x300D, 16, 0, false, true), Some(0));
        assert_eq!(table.compressed_width_at(0x300D, 16, 0, false, false), Some(8));
        assert_eq!(table.compressed_width_at(0x3001, 16, 0, false, true), Some(0));
        assert_eq!(table.run_width_at("「A」", 16, 0), 9);
    }

    #[test]
    fn truncated_table_is_rejected() {
        let mut bytes = metrics_table(16, &[[0, 8, 0]], &[], &[]);
        bytes.truncate(bytes.len() - 1);
        assert!(matches!(MetricsTable::parse(&bytes), Err(LucaError::Invalid(_))));
    }

    #[test]
    fn record_id_beyond_the_table_is_rejected() {
        let bytes = metrics_table(16, &[[0, 8, 0]], &[(0x41, 1)], &[]);
        let error = MetricsTable::parse(&bytes).expect_err("record 1 does not exist");
        assert!(matches!(error, LucaError::Invalid(_)));
    }
}
