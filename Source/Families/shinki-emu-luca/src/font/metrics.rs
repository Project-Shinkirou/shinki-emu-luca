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
    /// used.
    pub fn advance_units(&self, codepoint: u32) -> Option<u16> {
        let slot = slot(codepoint)?;
        let scaled = self.advances[slot];
        if scaled != 0 {
            return Some(scaled);
        }
        let width = self.glyph(codepoint)?.width();
        Some(u16::from(width).saturating_mul(256))
    }

    /// Advance of a codepoint in whole pixels at [`Self::size`], rounded up.
    pub fn width(&self, codepoint: u32) -> Option<u16> {
        let units = self.advance_units(codepoint)?;
        Some(pixels(units, self.size, self.size))
    }

    /// Advance of a codepoint in whole pixels at an arbitrary em size.
    ///
    /// The table's advance is scaled linearly from [`Self::size`] to `size`;
    /// the recorded sizes cover 16 to 60 px, so other sizes are extrapolated
    /// rather than read from a table.
    pub fn width_at(&self, codepoint: u32, size: u16) -> Option<u16> {
        let units = self.advance_units(codepoint)?;
        Some(pixels(units, self.size, size))
    }

    /// Line pitch in whole pixels at an arbitrary em size, scaled like
    /// [`Self::width_at`].
    pub fn line_height_at(&self, size: u16) -> u16 {
        scale(self.line_height, self.size, size)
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
    fn codepoints_outside_the_bmp_have_no_metrics() {
        let table = sample(16);
        assert_eq!(table.glyph_id(CODEPOINT_SLOTS as u32), None);
        assert_eq!(table.width(0x1_0000), None);
        assert_eq!(table.glyph(0x1_0000), None);
        assert_eq!(table.advance_units(0x1_0000), None);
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
