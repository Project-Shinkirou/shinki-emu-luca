//! Colour palette stored ahead of an indexed bitmap.
//!
//! Each entry is four bytes in R, G, B, A order, the same order the direct
//! colour bodies store whole pixels in. Only the depths recorded for indexed
//! images carry a palette; CZ1 at depth 32 stores pixels directly.

use crate::error::LucaError;

/// Bytes the palette occupies in front of the block table, or `None` when the
/// depth is not an indexed depth.
///
/// 248 is the variant CZ1 uses for the white-on-transparent text overlays; its
/// palette is the same 256-entry table as depth 8.
pub(super) fn len(depth: u16) -> Option<usize> {
    match depth {
        4 => Some(16 * 4),
        8 | 248 => Some(256 * 4),
        _ => None,
    }
}

/// Read the palette of an indexed image.
pub(super) fn parse(bytes: &[u8], depth: u16) -> Result<Vec<[u8; 4]>, LucaError> {
    let len = len(depth).ok_or_else(|| {
        LucaError::Invalid(format!("colour depth {depth} carries no palette"))
    })?;
    let bytes = bytes.get(..len).ok_or_else(|| {
        LucaError::Invalid(format!("palette needs {len} bytes, got {}", bytes.len()))
    })?;
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|entry| [entry[0], entry[1], entry[2], entry[3]])
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Swapping R and B would tint every indexed image without changing any
    /// size, so the stored order is asserted on a value where the channels
    /// differ.
    #[test]
    fn palette_entries_are_stored_rgba() {
        let mut bytes = vec![0u8; 256 * 4];
        bytes[0..4].copy_from_slice(&[0x10, 0x20, 0x30, 0x40]);

        let entries = parse(&bytes, 8).expect("palette parses");
        assert_eq!(entries.len(), 256);
        assert_eq!(entries[0], [0x10, 0x20, 0x30, 0x40]);
    }

    #[test]
    fn palette_length_follows_the_depth() {
        assert_eq!(len(4), Some(64));
        assert_eq!(len(8), Some(1024));
        assert_eq!(len(32), None);

        let error = parse(&[0u8; 8], 8).expect_err("short palette must fail");
        assert!(matches!(error, LucaError::Invalid(_)));
    }
}
