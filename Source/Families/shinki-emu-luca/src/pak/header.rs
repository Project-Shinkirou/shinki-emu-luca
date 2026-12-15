//! The 36-byte package header and the words that follow it.

use crate::error::LucaError;

/// Nine little-endian `u32` values, `data_offset` first.
pub const HEADER_LEN: usize = 36;
/// One `(offset, length)` pair per entry, both `u32`.
pub const INDEX_STRIDE: usize = 8;
/// Twelve unexplained bytes per entry when [`FLAG_UNKNOWN_BLOCK`] is set.
pub const UNKNOWN_STRIDE: usize = 12;
/// Bit 9: every entry is followed by twelve unknown bytes.
pub const FLAG_UNKNOWN_BLOCK: u32 = 0x0000_0200;
/// Bit 10: the package carries a subdirectory name and per-entry names.
pub const FLAG_NAME_TABLE: u32 = 0x0000_0400;

/// Number of leading `u32` words between the header and the entry index.
///
/// `flags & 7` selects the count. The mapping is recorded for 0 to 4 only, so
/// wider values report `None` instead of inventing a layout.
pub fn pre_count(flags: u32) -> Option<u32> {
    Some(match flags & 7 {
        0 => 1,
        1 => 2,
        2 => 4,
        3 => 5,
        4 => 7,
        _ => return None,
    })
}

/// The header fields the index and payload layout depend on.
///
/// The three words at offsets 20, 24 and 28 are skipped: nothing recorded uses
/// them, so exposing them would invite guesses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PakHeader {
    pub data_offset: u32,
    pub entry_count: u32,
    pub id_start: u32,
    pub block_size: u32,
    pub subdir_offset: u32,
    pub flags: u32,
}

impl PakHeader {
    /// Parse the first [`HEADER_LEN`] bytes of a package.
    pub fn parse(bytes: &[u8]) -> Result<Self, LucaError> {
        if bytes.len() < HEADER_LEN {
            return Err(LucaError::Invalid(format!(
                "pak header needs {HEADER_LEN} bytes, got {}",
                bytes.len()
            )));
        }
        Ok(Self {
            data_offset: word(bytes, 0)?,
            entry_count: word(bytes, 4)?,
            id_start: word(bytes, 8)?,
            block_size: word(bytes, 12)?,
            subdir_offset: word(bytes, 16)?,
            flags: word(bytes, 32)?,
        })
    }

    pub fn pre_count(&self) -> Option<u32> {
        pre_count(self.flags)
    }

    pub fn has_unknown_block(&self) -> bool {
        self.flags & FLAG_UNKNOWN_BLOCK != 0
    }

    pub fn has_name_table(&self) -> bool {
        self.flags & FLAG_NAME_TABLE != 0
    }

    /// Offset of the first `(offset, length)` pair, or `None` when the
    /// pre-data count is unrecorded.
    pub fn index_offset(&self) -> Option<usize> {
        Some(HEADER_LEN + self.pre_count()? as usize * 4)
    }
}

fn word(bytes: &[u8], at: usize) -> Result<u32, LucaError> {
    let slice = bytes
        .get(at..at + 4)
        .ok_or_else(|| LucaError::Invalid(format!("missing u32 at offset {at}")))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{PAK_VARIANTS, PakEntry, PakPlan, build_pak};

    #[test]
    fn pre_counts_follow_flag_low_three_bits() {
        let recorded = [(0, 1), (1, 2), (2, 4), (3, 5), (4, 7)];
        for (low, count) in recorded {
            assert_eq!(pre_count(low), Some(count));
        }
        for low in 5..=7 {
            assert_eq!(pre_count(low), None);
        }
    }

    #[test]
    fn probe_header_matches_recorded_variants() {
        for flags in PAK_VARIANTS {
            for (block_size, id_start, entry_count) in [(2048u32, 0u32, 1usize), (4, 9, 3)] {
                let entries = (0..entry_count)
                    .map(|i| PakEntry::new(format!("entry{i}"), vec![0u8; i]))
                    .collect();
                let plan = PakPlan {
                    flags,
                    block_size,
                    id_start,
                    subdir: Some("scene".to_string()),
                    entries,
                };
                let pak = build_pak(&plan);
                let header = PakHeader::parse(&pak).expect("fixture header parses");

                assert_eq!(header.flags, flags);
                assert_eq!(header.block_size, block_size);
                assert_eq!(header.id_start, id_start);
                assert_eq!(header.entry_count, entry_count as u32);
                assert_eq!(header.pre_count(), pre_count(flags));
                assert_eq!(
                    header.has_unknown_block(),
                    flags & FLAG_UNKNOWN_BLOCK != 0
                );
                assert_eq!(header.has_name_table(), flags & FLAG_NAME_TABLE != 0);
                assert_eq!(
                    header.data_offset as usize % block_size as usize,
                    0,
                    "payloads start on a block"
                );

                let index_offset = header.index_offset().expect("recorded flags");
                assert_eq!(index_offset, HEADER_LEN + header.pre_count().unwrap() as usize * 4);

                assert_eq!(
                    header.subdir_offset as usize,
                    index_offset + entry_count * INDEX_STRIDE,
                    "subdir_offset follows the index and the unknown block"
                );
            }
        }
    }

    #[test]
    fn probe_header_rejects_short_input() {
        let error = PakHeader::parse(&[0u8; HEADER_LEN - 1]).expect_err("short input must fail");
        assert!(matches!(error, LucaError::Invalid(_)));
    }
}
