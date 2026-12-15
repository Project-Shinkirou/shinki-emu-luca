//! Image container header shared by the five recorded versions.

use crate::error::LucaError;

/// The container versions recorded in `tasks/LUCA-SPEC.md` §3.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CzVersion {
    Cz0,
    Cz1,
    Cz2,
    Cz3,
    Cz4,
}

impl CzVersion {
    pub fn from_magic(bytes: &[u8]) -> Option<Self> {
        Some(match bytes.get(..4)? {
            b"CZ0\0" => Self::Cz0,
            b"CZ1\0" => Self::Cz1,
            b"CZ2\0" => Self::Cz2,
            b"CZ3\0" => Self::Cz3,
            b"CZ4\0" => Self::Cz4,
            _ => return None,
        })
    }

    pub fn magic(self) -> &'static [u8; 4] {
        match self {
            Self::Cz0 => b"CZ0\0",
            Self::Cz1 => b"CZ1\0",
            Self::Cz2 => b"CZ2\0",
            Self::Cz3 => b"CZ3\0",
            Self::Cz4 => b"CZ4\0",
        }
    }

    /// Header length recorded for this version.
    ///
    /// CZ3 and CZ4 each also occur with 36 and 28 bytes respectively, so this
    /// is the common length rather than a requirement; the length word inside
    /// the image is what the parsers follow.
    pub fn header_len(self) -> u32 {
        match self {
            Self::Cz0 => 64,
            Self::Cz1 | Self::Cz3 => 28,
            Self::Cz2 => 18,
            Self::Cz4 => 36,
        }
    }

    pub fn code(self) -> u8 {
        match self {
            Self::Cz0 => 0,
            Self::Cz1 => 1,
            Self::Cz2 => 2,
            Self::Cz3 => 3,
            Self::Cz4 => 4,
        }
    }
}

/// The header fields a decoder needs.
///
/// `width` and `height` sit at offsets 8 and 10 in every version. For CZ0, CZ1,
/// CZ3 and CZ4 they are the image size; CZ2 is a glyph atlas whose words at
/// those offsets are not mapped yet, so they are carried raw until T1.9.
/// `depth` and `flags` are the words at 12 and 14: their meaning is not
/// established, and recorded values are 8, 32 or 248 for `depth` and 4 for
/// `flags`, so they are exposed without interpretation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CzHeader {
    pub version: CzVersion,
    /// Value of the length word at offset 4, which is where the body starts.
    pub header_len: u32,
    pub width: u16,
    pub height: u16,
    pub depth: u16,
    pub flags: u16,
}

/// Header lengths that have been observed in the reference packages.
const RECORDED_HEADER_LENS: [u32; 4] = [18, 28, 36, 64];

impl CzHeader {
    pub fn parse(bytes: &[u8]) -> Result<Self, LucaError> {
        let version = CzVersion::from_magic(bytes).ok_or_else(|| {
            LucaError::Invalid("not an image container: unknown magic".to_string())
        })?;

        let len_bytes = bytes
            .get(4..8)
            .ok_or_else(|| LucaError::Invalid("image header needs 8 bytes".to_string()))?;
        let header_len = u32::from_le_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]]);
        if !RECORDED_HEADER_LENS.contains(&header_len) {
            return Err(LucaError::Invalid(format!(
                "CZ{} header length {header_len} is not a recorded length",
                version.code()
            )));
        }
        if bytes.len() < header_len as usize {
            return Err(LucaError::Invalid(format!(
                "CZ{} needs {header_len} header bytes, got {}",
                version.code(),
                bytes.len()
            )));
        }

        Ok(Self {
            version,
            header_len,
            width: word(bytes, 8)?,
            height: word(bytes, 10)?,
            depth: word(bytes, 12)?,
            flags: word(bytes, 14)?,
        })
    }
}

/// Parse the header at the start of an image entry.
pub fn parse_header(bytes: &[u8]) -> Result<CzHeader, LucaError> {
    CzHeader::parse(bytes)
}

fn word(bytes: &[u8], at: usize) -> Result<u16, LucaError> {
    let slice = bytes
        .get(at..at + 2)
        .ok_or_else(|| LucaError::Invalid(format!("image header misses u16 at {at}")))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{CzKind, cz_header};

    fn kinds() -> [(CzKind, CzVersion); 5] {
        [
            (CzKind::Cz0, CzVersion::Cz0),
            (CzKind::Cz1, CzVersion::Cz1),
            (CzKind::Cz2, CzVersion::Cz2),
            (CzKind::Cz3, CzVersion::Cz3),
            (CzKind::Cz4, CzVersion::Cz4),
        ]
    }

    /// A version mapped to the wrong sizes would shift every following field
    /// and every palette or bitmap read.
    #[test]
    fn cz_header_versions_map_to_known_sizes() {
        for (kind, version) in kinds() {
            let bytes = cz_header(kind, 1920, 1080);
            let header = parse_header(&bytes).expect("fixture header parses");

            assert_eq!(header.version, version);
            assert_eq!(header.header_len, kind.header_len());
            assert_eq!(header.width, 1920);
            assert_eq!(header.height, 1080);
            assert_eq!(header.depth, 0, "fixture leaves depth unset");
            assert_eq!(header.flags, 0, "fixture leaves flags unset");
            assert_eq!(&bytes[..4], version.magic());
        }
    }

    /// A 28-byte header on a CZ3 entry is recorded, so the length word must be
    /// accepted when it is one of the observed values, and a 36-byte CZ4
    /// header parses just as well.
    #[test]
    fn second_recorded_header_lengths_parse() {
        let mut cz3 = cz_header(CzKind::Cz3, 120, 128);
        cz3[4..8].copy_from_slice(&36u32.to_le_bytes());
        cz3.resize(36, 0);
        let header = parse_header(&cz3).expect("36-byte CZ3 header parses");
        assert_eq!(header.header_len, 36);
        assert_eq!((header.width, header.height), (120, 128));

        let mut cz4 = cz_header(CzKind::Cz4, 1920, 1920);
        cz4[4..8].copy_from_slice(&28u32.to_le_bytes());
        cz4.truncate(28);
        let header = parse_header(&cz4).expect("28-byte CZ4 header parses");
        assert_eq!(header.header_len, 28);
        assert_eq!((header.width, header.height), (1920, 1920));
    }

    #[test]
    fn unrecorded_header_length_is_rejected() {
        let mut bytes = cz_header(CzKind::Cz1, 64, 32);
        bytes[4..8].copy_from_slice(&20u32.to_le_bytes());

        let error = parse_header(&bytes).expect_err("an unrecorded length must fail");
        assert!(matches!(error, LucaError::Invalid(_)));
    }

    #[test]
    fn unknown_magic_and_truncation_are_rejected() {
        assert!(matches!(
            parse_header(b"CZ9\0\0\0\0\0"),
            Err(LucaError::Invalid(_))
        ));

        let bytes = cz_header(CzKind::Cz0, 8, 8);
        assert!(matches!(
            parse_header(&bytes[..32]),
            Err(LucaError::Invalid(_))
        ));
    }
}
