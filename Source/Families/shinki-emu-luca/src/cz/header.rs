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

/// Canvas placement fields carried by a 36-byte header (`tasks/LUCA-SPEC.md`
/// §3.1). The image art sits at `(left, top)` inside a padded canvas of
/// `width x height`, and the anchor point `(anchor_x, anchor_y)` is the point
/// of the canvas a layer position refers to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CzPlacement {
    pub left: u16,
    pub top: u16,
    pub width: u16,
    pub height: u16,
    pub anchor_x: u16,
    pub anchor_y: u16,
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
    /// Cropped 28-byte sprites use a top-left origin. The 36-byte form
    /// carries an additional explicit anchor.
    pub placement: Option<CzPlacement>,
}

/// Bounded header lengths accepted from the length word at offset 4. The
/// recorded versions use 18, 28, 36 and 64, and one container variant uses
/// 512; the payload starts at the recorded length in every case.
const MIN_HEADER_LEN: u32 = 16;
const MAX_HEADER_LEN: u32 = 4096;
/// Longest header prefix the parser needs to read; longer headers are skipped
/// to their recorded length.
const HEADER_PREFIX: usize = 64;

impl CzHeader {
    pub fn parse(bytes: &[u8]) -> Result<Self, LucaError> {
        let version = CzVersion::from_magic(bytes).ok_or_else(|| {
            LucaError::Invalid("not an image container: unknown magic".to_string())
        })?;

        let len_bytes = bytes
            .get(4..8)
            .ok_or_else(|| LucaError::Invalid("image header needs 8 bytes".to_string()))?;
        let header_len = u32::from_le_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]]);
        if !(MIN_HEADER_LEN..=MAX_HEADER_LEN).contains(&header_len) {
            return Err(LucaError::Invalid(format!(
                "CZ{} header length {header_len} is outside {MIN_HEADER_LEN}..={MAX_HEADER_LEN}",
                version.code()
            )));
        }
        let required = (header_len as usize).min(HEADER_PREFIX);
        if bytes.len() < required {
            return Err(LucaError::Invalid(format!(
                "CZ{} needs {required} header bytes, got {}",
                version.code(),
                bytes.len()
            )));
        }

        let placement = if header_len == 28 && version != CzVersion::Cz2 {
            let left = word(bytes, 16)?;
            let top = word(bytes, 18)?;
            let width = word(bytes, 20)?;
            let height = word(bytes, 22)?;
            let canvas_w = word(bytes, 24)?;
            let canvas_h = word(bytes, 26)?;
            let stored_w = word(bytes, 8)?;
            let stored_h = word(bytes, 10)?;
            // Trimming may keep up to seven padding pixels in the encoded
            // rectangle. Require positive dimensions inside the full canvas.
            (width != 0 && height != 0
                && stored_w.checked_sub(width).is_some_and(|pad| pad < 8)
                && stored_h.checked_sub(height).is_some_and(|pad| pad < 8)
                && left.checked_add(width).is_some_and(|r| r <= canvas_w)
                && top.checked_add(height).is_some_and(|b| b <= canvas_h))
                .then_some(CzPlacement { left, top, width: canvas_w, height: canvas_h,
                    anchor_x: 0, anchor_y: 0 })
        } else if header_len == 36 {
            let placement = CzPlacement {
                left: word(bytes, 16)?,
                top: word(bytes, 18)?,
                width: word(bytes, 24)?,
                height: word(bytes, 26)?,
                anchor_x: word(bytes, 28)?,
                anchor_y: word(bytes, 30)?,
            };
            // The canvas fields are only trusted when they describe a real
            // canvas that contains the anchor; otherwise the image is placed
            // by its top-left corner like a short-header image.
            (placement.width > 0
                && placement.height > 0
                && placement.anchor_x <= placement.width
                && placement.anchor_y <= placement.height)
                .then_some(placement)
        } else {
            None
        };

        Ok(Self {
            version,
            header_len,
            width: word(bytes, 8)?,
            height: word(bytes, 10)?,
            depth: word(bytes, 12)?,
            flags: word(bytes, 14)?,
            placement,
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

    /// The 36-byte header places the art inside a padded canvas and names the
    /// anchor point; shorter headers have no such block.
    #[test]
    fn cropped_short_header_validates_padding_and_bounds() {
        let mut raw = cz_header(CzKind::Cz3, 104, 120);
        for (at, value) in [(16, 34u16), (18, 42), (20, 101), (22, 120), (24, 500), (26, 200)] {
            raw[at..at + 2].copy_from_slice(&value.to_le_bytes());
        }
        let info = parse_header(&raw).unwrap().placement.unwrap();
        assert_eq!((info.left, info.top, info.width, info.height), (34, 42, 500, 200));
        assert_eq!((info.anchor_x, info.anchor_y), (0, 0));
        raw[18..20].copy_from_slice(&100u16.to_le_bytes());
        assert!(parse_header(&raw).unwrap().placement.is_none());
    }

    #[test]
    fn long_headers_carry_canvas_placement() {
        let mut bytes = cz_header(CzKind::Cz4, 672, 1060);
        for (at, value) in [(16, 48u16), (18, 40), (24, 798), (26, 1100), (28, 394), (30, 110)] {
            bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
        }
        let header = parse_header(&bytes).expect("36-byte header parses");
        let placement = header.placement.expect("long header carries placement");
        assert_eq!(
            placement,
            CzPlacement {
                left: 48,
                top: 40,
                width: 798,
                height: 1100,
                anchor_x: 394,
                anchor_y: 110,
            }
        );

        let short = cz_header(CzKind::Cz3, 1920, 1080);
        assert_eq!(
            parse_header(&short).expect("28-byte header parses").placement,
            None
        );

        // An anchor outside the declared canvas is not trusted.
        let mut broken = bytes.clone();
        broken[28..30].copy_from_slice(&900u16.to_le_bytes());
        assert_eq!(
            parse_header(&broken).expect("header still parses").placement,
            None
        );
    }

    #[test]
    fn unrecorded_header_length_is_rejected() {
        for bad in [MIN_HEADER_LEN - 1, MAX_HEADER_LEN + 1, 20_000] {
            let mut bytes = cz_header(CzKind::Cz1, 64, 32);
            bytes[4..8].copy_from_slice(&bad.to_le_bytes());

            let error = parse_header(&bytes).expect_err("an out-of-bound length must fail");
            assert!(matches!(error, LucaError::Invalid(_)), "length {bad}");
        }
    }

    /// The length word bounds the header and determines where the payload
    /// begins. Two lengths — the recorded 64-byte CZ0 header and the longer
    /// 512-byte variant — must drop exactly `length` bytes and otherwise decode
    /// identically; the long layout is not interpreted as placement fields.
    #[test]
    fn bounded_header_lengths_move_only_the_payload_start() {
        use crate::fixtures::cz_header_with_len;

        for header_len in [64u32, 512] {
            let mut bytes = cz_header_with_len(CzKind::Cz0, header_len, 3, 2);
            bytes[12..14].copy_from_slice(&32u16.to_le_bytes());
            bytes[14..16].copy_from_slice(&3u16.to_le_bytes());
            for byte in &mut bytes[16..] {
                *byte = 0xAB;
            }
            bytes.extend_from_slice(&[0x11, 0x22, 0x33, 0x44].repeat(6));

            let header = parse_header(&bytes).expect("bounded header parses");
            assert_eq!(header.header_len, header_len);
            assert_eq!((header.width, header.height), (3, 2));
            assert_eq!(header.depth, 32);
            assert_eq!(header.flags, 3);
            assert_eq!(header.placement, None, "long layouts are not interpreted");

            let image = crate::cz::decode(&bytes).expect("body starts at the length word");
            assert_eq!((image.width, image.height), (3, 2));
            assert_eq!(image.pixels.len(), 3 * 2 * 4);
            assert_eq!(image.anchor, [0, 0]);
            assert_eq!(image.canvas, None);
        }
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
