//! Version dispatch and the pixel codecs for all five recorded versions.
//!
//! CZ1 and CZ2 are indexed: a palette (indexed depths only), a block table and
//! one LZW stream per block. CZ1 stores codes as little-endian `u16` words;
//! CZ2 packs every code behind a flag bit. Both dictionaries start numbering
//! at 257 because the reference encoder reserves code 256, and a decoder that
//! hands the first added string number 256 decodes the recorded streams into
//! different strings.
//!
//! CZ0 stores pixels without compression, CZ3 one interleaved RGBA plane and
//! CZ4 an RGB plane followed by an alpha plane. CZ3 and CZ4 share the row
//! delta described on [`undelta_lines`].

use crate::error::LucaError;

use super::header::{CzHeader, CzVersion, parse_header};
use super::palette;

/// A decoded image: `pixels` is RGBA8, top row first, `width * height * 4`
/// bytes.
///
/// `anchor` is the offset from a layer's anchor position to the image's
/// top-left pixel. Headers that carry a 36-byte placement block
/// (`tasks/LUCA-SPEC.md` §3.1) define the anchor inside a padded canvas, so
/// the image hangs at `(left - anchor_x, top - anchor_y)` from the position.
/// The cropped 28-byte variant uses the same calculation with a zero anchor.
/// Images without that block use `[0, 0]`: their position is their top-left
/// corner. The offset is an integer pixel delta; the canvas converts it to its
/// float geometry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub anchor: [i32; 2],
    /// Canvas block of a sprite header as `[canvas_w, canvas_h]`. Character
    /// sprites and their expression parts share one canvas; the part is
    /// smaller than the canvas while the body fills most of its height.
    pub canvas: Option<[u32; 2]>,
}

impl Image {
    /// Whether this image is a full figure/base sprite instead of a patch.
    ///
    /// A part that covers less than half of its canvas height is an expression
    /// overlay; images without a canvas block (backgrounds, CGs) are always
    /// full images.
    pub fn is_sprite_base(&self) -> bool {
        match self.canvas {
            Some([_, height]) if height > 0 => u64::from(self.height) * 2 >= u64::from(height),
            _ => true,
        }
    }
}

/// Canvas size from a validated placement block, if present.
fn canvas_size(header: &CzHeader) -> Option<[u32; 2]> {
    header
        .placement
        .map(|placement| [u32::from(placement.width), u32::from(placement.height)])
}

/// Offset from the layer anchor position to the image's top-left corner.
fn anchor_offset(header: &CzHeader) -> [i32; 2] {
    match header.placement {
        Some(placement) => [
            i32::from(placement.left) - i32::from(placement.anchor_x),
            i32::from(placement.top) - i32::from(placement.anchor_y),
        ],
        None => [0, 0],
    }
}

/// Largest pixel count a single image may declare.
///
/// Dimensions come from untrusted bytes; without a bound a corrupt
/// 65535x65535 header would reserve 17 GB before decoding starts. The largest
/// recorded entry is a 6144x7680 atlas, about 47 million pixels, so 64 million
/// covers the reference work while still bounding the RGBA buffer at 256 MB.
const MAX_PIXELS: usize = 1 << 26;

/// Highest dictionary index a stream may grow to: bit-coded streams carry 18
/// bits, word-coded streams cannot exceed the 16-bit code space.
const MAX_ENTRIES: usize = 1 << 18;

/// Parse the header of an entry and hand the body to the version's codec.
pub fn decode(bytes: &[u8]) -> Result<Image, LucaError> {
    let header = parse_header(bytes)?;
    let body = bytes
        .get(header.header_len as usize..)
        .ok_or_else(|| LucaError::Invalid("image body is missing".to_string()))?;

    match header.version {
        CzVersion::Cz0 => decode_cz0(&header, body),
        CzVersion::Cz1 => decode_indexed(&header, body, Codec::Words),
        CzVersion::Cz2 => decode_indexed(&header, body, Codec::Bits),
        CzVersion::Cz3 => decode_cz3(&header, body),
        CzVersion::Cz4 => decode_cz4(&header, body),
    }
}

/// How compressed sizes and codes are written.
#[derive(Clone, Copy)]
enum Codec {
    /// CZ1: compressed sizes count `u16` words and every code is one word.
    Words,
    /// CZ2: compressed sizes count bytes and every code is flag + 15 or 18 bits.
    Bits,
}

impl Codec {
    fn unit(self) -> usize {
        match self {
            Self::Words => 2,
            Self::Bits => 1,
        }
    }
}

/// Pixel storage of an indexed or direct-colour body.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pixels {
    Indexed4,
    Indexed8,
    Rgba32,
}

impl Pixels {
    fn for_depth(depth: u16) -> Option<Self> {
        match depth {
            4 => Some(Self::Indexed4),
            // 248 is a recorded variant of an eight-bit palette image: PARTS
            // stores its white-on-transparent text overlays with that word,
            // and their palette, block table and bitmap match depth 8.
            8 | 248 => Some(Self::Indexed8),
            32 => Some(Self::Rgba32),
            _ => None,
        }
    }

    fn raw_len(self, pixels: usize) -> usize {
        match self {
            Self::Indexed4 => pixels.div_ceil(2),
            Self::Indexed8 => pixels,
            Self::Rgba32 => pixels * 4,
        }
    }

    /// Turn the decompressed bytes into RGBA8 rows.
    fn expand(
        self,
        raw: &[u8],
        palette: Option<&[[u8; 4]]>,
        pixels: usize,
    ) -> Result<Vec<u8>, LucaError> {
        let mut out = Vec::with_capacity(pixels * 4);
        match self {
            Self::Indexed4 | Self::Indexed8 => {
                let palette = palette
                    .ok_or_else(|| LucaError::Invalid("indexed image has no palette".to_string()))?;
                for i in 0..pixels {
                    let index = match self {
                        Self::Indexed4 => {
                            let byte = raw[i / 2];
                            if i % 2 == 0 { byte >> 4 } else { byte & 0x0F }
                        }
                        _ => raw[i],
                    };
                    let entry = palette.get(usize::from(index)).ok_or_else(|| {
                        LucaError::Invalid(format!("palette index {index} is out of range"))
                    })?;
                    out.extend_from_slice(entry);
                }
            }
            Self::Rgba32 => out.extend_from_slice(raw),
        }
        Ok(out)
    }
}

fn decode_indexed(header: &CzHeader, body: &[u8], codec: Codec) -> Result<Image, LucaError> {
    let layout = Pixels::for_depth(header.depth).ok_or_else(|| unrecorded_depth(header))?;
    let pixels = pixel_count(header)?;
    let raw_len = layout.raw_len(pixels);

    let palette = match layout {
        Pixels::Indexed4 | Pixels::Indexed8 => Some(palette::parse(body, header.depth)?),
        Pixels::Rgba32 => None,
    };
    let palette_span = palette.as_ref().map_or(0, |entries| entries.len() * 4);

    let raw = decompress_blocks(body, palette_span, codec, raw_len)?;
    let pixels = layout.expand(&raw, palette.as_deref(), pixels)?;
    Ok(Image {
        width: u32::from(header.width),
        height: u32::from(header.height),
        pixels,
        anchor: anchor_offset(header),
        canvas: canvas_size(header),
    })
}

/// CZ0 stores no compressed stream: an indexed body is a palette followed by
/// one byte per pixel, a 32-bit body is RGBA pixels directly. All 345 recorded
/// entries match one of those two lengths exactly, so there is no block table.
fn decode_cz0(header: &CzHeader, body: &[u8]) -> Result<Image, LucaError> {
    let layout = Pixels::for_depth(header.depth).ok_or_else(|| unrecorded_depth(header))?;
    let pixels = pixel_count(header)?;

    let palette = match layout {
        Pixels::Indexed4 | Pixels::Indexed8 => Some(palette::parse(body, header.depth)?),
        Pixels::Rgba32 => None,
    };
    let palette_span = palette.as_ref().map_or(0, |entries| entries.len() * 4);
    let raw = body.get(palette_span..).ok_or_else(|| {
        LucaError::Invalid("palette runs past the entry".to_string())
    })?;

    let raw_len = layout.raw_len(pixels);
    if raw.len() != raw_len {
        return Err(LucaError::Invalid(format!(
            "entry holds {} pixel bytes, the header implies {raw_len}",
            raw.len()
        )));
    }

    let pixels = layout.expand(raw, palette.as_deref(), pixels)?;
    Ok(Image {
        width: u32::from(header.width),
        height: u32::from(header.height),
        pixels,
        anchor: anchor_offset(header),
        canvas: canvas_size(header),
    })
}

/// CZ3 stores one interleaved RGBA plane whose rows are line-delta coded in
/// three bands.
fn decode_cz3(header: &CzHeader, body: &[u8]) -> Result<Image, LucaError> {
    if header.depth != 32 {
        return Err(unrecorded_depth(header));
    }
    let pixels = pixel_count(header)?;
    let raw_len = pixels.checked_mul(4).ok_or_else(overflow)?;
    let mut raw = decompress_blocks(body, 0, Codec::Words, raw_len)?;

    undelta_lines(
        &mut raw,
        usize::from(header.width),
        usize::from(header.height),
        4,
    );
    Ok(Image {
        width: u32::from(header.width),
        height: u32::from(header.height),
        pixels: raw,
        anchor: anchor_offset(header),
        canvas: canvas_size(header),
    })
}

/// CZ4 keeps RGB and alpha in two planes, each line-delta coded on its own,
/// and interleaves them after reconstruction.
fn decode_cz4(header: &CzHeader, body: &[u8]) -> Result<Image, LucaError> {
    if header.depth != 32 {
        return Err(unrecorded_depth(header));
    }
    let pixels = pixel_count(header)?;
    let raw_len = pixels.checked_mul(4).ok_or_else(overflow)?;
    let mut raw = decompress_blocks(body, 0, Codec::Words, raw_len)?;

    let width = usize::from(header.width);
    let height = usize::from(header.height);
    let rgb_len = pixels.checked_mul(3).ok_or_else(overflow)?;
    let (rgb, alpha) = raw.split_at_mut(rgb_len);
    undelta_lines(rgb, width, height, 3);
    undelta_lines(alpha, width, height, 1);

    let mut out = Vec::with_capacity(raw_len);
    for i in 0..pixels {
        out.extend_from_slice(&[rgb[i * 3], rgb[i * 3 + 1], rgb[i * 3 + 2], alpha[i]]);
    }
    Ok(Image {
        width: u32::from(header.width),
        height: u32::from(header.height),
        pixels: out,
        anchor: anchor_offset(header),
        canvas: canvas_size(header),
    })
}

/// Undo the per-row delta. Rows whose index is a multiple of the band height
/// are stored as absolute values; every other row adds the row above it.
///
/// The encoder cuts the image into bands of `(height + 2) / 3` rows. Bands are
/// therefore 360 rows on a 1080-line image and 56 on a 167-line one; the word
/// at offset 14 is 4 on every recorded entry and is not that height.
fn undelta_lines(plane: &mut [u8], width: usize, height: usize, stride: usize) {
    let line = width * stride;
    if line == 0 {
        return;
    }
    let band = height.div_ceil(3).max(1);
    for y in 1..height {
        if y.is_multiple_of(band) {
            continue;
        }
        let (head, tail) = plane.split_at_mut(y * line);
        let previous = &head[(y - 1) * line..];
        let current = &mut tail[..line];
        for (byte, delta) in current.iter_mut().zip(previous) {
            *byte = byte.wrapping_add(*delta);
        }
    }
}

fn pixel_count(header: &CzHeader) -> Result<usize, LucaError> {
    let pixels = usize::from(header.width)
        .checked_mul(usize::from(header.height))
        .ok_or_else(overflow)?;
    if pixels > MAX_PIXELS {
        return Err(LucaError::Invalid(format!(
            "image declares {pixels} pixels, above the {MAX_PIXELS} limit"
        )));
    }
    Ok(pixels)
}

fn unrecorded_depth(header: &CzHeader) -> LucaError {
    LucaError::Unsupported(format!(
        "CZ{} colour depth {} is not recorded",
        header.version.code(),
        header.depth
    ))
}

/// Read the block table and concatenate the decompressed blocks.
fn decompress_blocks(
    body: &[u8],
    at: usize,
    codec: Codec,
    raw_len: usize,
) -> Result<Vec<u8>, LucaError> {
    let (blocks, mut at) = block_table(body, at)?;
    let declared = blocks.iter().try_fold(0usize, |sum, &(_, raw)| {
        sum.checked_add(raw as usize).ok_or_else(overflow)
    })?;
    if declared != raw_len {
        return Err(LucaError::Invalid(format!(
            "block table declares {declared} raw bytes, the header implies {raw_len}"
        )));
    }

    let mut raw = Vec::with_capacity(raw_len);
    for (compressed, raw_size) in blocks {
        let span = (compressed as usize)
            .checked_mul(codec.unit())
            .ok_or_else(overflow)?;
        let end = at
            .checked_add(span)
            .filter(|end| *end <= body.len())
            .ok_or_else(|| {
                LucaError::Invalid(format!(
                    "compressed block of {span} bytes runs past the entry"
                ))
            })?;
        let chunk = &body[at..end];
        at = end;
        let expected = raw_size as usize;
        let decoded = match codec {
            Codec::Words => decode_word_codes(chunk, expected)?,
            Codec::Bits => decode_bit_codes(chunk, expected)?,
        };
        raw.extend_from_slice(&decoded);
    }
    if at != body.len() {
        return Err(LucaError::Invalid(format!(
            "{} bytes follow the last compressed block",
            body.len() - at
        )));
    }
    raw.truncate(raw_len);
    Ok(raw)
}

/// Read the `u32` block count and the `(compressed, raw)` pairs that follow it.
fn block_table(body: &[u8], at: usize) -> Result<(Vec<(u32, u32)>, usize), LucaError> {
    let head = body
        .get(at..at + 4)
        .ok_or_else(|| LucaError::Invalid("block count is missing".to_string()))?;
    let count = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize;
    let table_end = at
        .checked_add(4)
        .and_then(|start| start.checked_add(count.checked_mul(8)?))
        .filter(|end| *end <= body.len())
        .ok_or_else(|| {
            LucaError::Invalid(format!("block table of {count} entries runs past the entry"))
        })?;

    let mut blocks = Vec::with_capacity(count);
    for i in 0..count {
        let at = at + 4 + i * 8;
        blocks.push((read_u32(body, at), read_u32(body, at + 4)));
    }
    Ok((blocks, table_end))
}

/// CZ1: every code is one little-endian `u16`.
fn decode_word_codes(bytes: &[u8], expected: usize) -> Result<Vec<u8>, LucaError> {
    let (words, _) = bytes.as_chunks::<2>();
    let mut codes = words
        .iter()
        .map(|word| u32::from(u16::from_le_bytes(*word)));
    decode_codes(expected, || codes.next())
}

/// CZ2: a flag bit selects a 15-bit or an 18-bit code.
fn decode_bit_codes(bytes: &[u8], expected: usize) -> Result<Vec<u8>, LucaError> {
    let mut reader = BitReader::new(bytes);
    decode_codes(expected, || {
        let flag = reader.read(1)?;
        reader.read(if flag == 0 { 15 } else { 18 })
    })
}

/// Expand an LZW code stream into exactly `expected` bytes.
fn decode_codes(
    expected: usize,
    mut next_code: impl FnMut() -> Option<u32>,
) -> Result<Vec<u8>, LucaError> {
    let Some(first) = next_code() else {
        return if expected == 0 {
            Ok(Vec::new())
        } else {
            Err(LucaError::Invalid("compressed block is empty".to_string()))
        };
    };
    if first >= 256 {
        return Err(LucaError::Invalid(format!(
            "LZW stream starts with dictionary code {first}"
        )));
    }

    let mut dictionary = Dictionary::new();
    let mut out = Vec::with_capacity(expected);
    out.push(first as u8);
    let mut previous = first as usize;

    while out.len() < expected {
        let Some(code) = next_code() else {
            break;
        };
        let code = code as usize;
        let mut repeat = None;
        let first_byte = if code == 256 {
            return Err(LucaError::Invalid(
                "LZW stream references the reserved code 256".to_string(),
            ));
        } else if code < dictionary.next {
            dictionary.expand(code)?
        } else if code == dictionary.next {
            // The encoder emitted a string it had just added: it is the
            // previous entry followed by that entry's first byte.
            let byte = dictionary.expand(previous)?;
            repeat = Some(byte);
            byte
        } else {
            return Err(LucaError::Invalid(format!(
                "LZW stream references code {code}, dictionary holds {}",
                dictionary.next
            )));
        };

        dictionary.flush(&mut out, repeat, expected);
        dictionary.push(previous, first_byte);
        previous = code;
    }

    if out.len() < expected {
        return Err(LucaError::Invalid(format!(
            "LZW block produced {} bytes, the block table declares {expected}",
            out.len()
        )));
    }
    out.truncate(expected);
    Ok(out)
}

struct Dictionary {
    /// Entry `n` is `prefix[n]` followed by one byte, `suffix[n]`.
    prefix: Vec<u32>,
    suffix: Vec<u8>,
    /// Next free index. The reference encoder starts at 257 and leaves 256
    /// unused, so a decoder that started at 256 would shift every string.
    next: usize,
    stack: Vec<u8>,
}

impl Dictionary {
    fn new() -> Self {
        // Entries 0..=255 are the literal bytes; 256 stays reserved.
        let mut suffix: Vec<u8> = (0..=255).collect();
        suffix.push(0);
        Self {
            prefix: vec![0; 257],
            suffix,
            next: 257,
            stack: Vec::new(),
        }
    }

    /// Push the bytes of `code` onto the stack in reverse and return its first
    /// byte.
    fn expand(&mut self, mut code: usize) -> Result<u8, LucaError> {
        self.stack.clear();
        while code >= 256 {
            if code == 256 || code >= self.next {
                return Err(LucaError::Invalid(format!(
                    "LZW dictionary has no entry {code}"
                )));
            }
            self.stack.push(self.suffix[code]);
            code = self.prefix[code] as usize;
        }
        self.stack.push(code as u8);
        Ok(code as u8)
    }

    fn flush(&mut self, out: &mut Vec<u8>, repeat: Option<u8>, limit: usize) {
        while let Some(byte) = self.stack.pop() {
            if out.len() == limit {
                return;
            }
            out.push(byte);
        }
        if let Some(byte) = repeat.filter(|_| out.len() < limit) {
            out.push(byte);
        }
    }

    fn push(&mut self, previous: usize, first_byte: u8) {
        if self.next < MAX_ENTRIES {
            self.prefix.push(previous as u32);
            self.suffix.push(first_byte);
            self.next += 1;
        }
    }
}

/// LSB-first bit reader for CZ2 streams.
struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    /// Read `count` bits, least significant bit of the value first.
    fn read(&mut self, count: u32) -> Option<u32> {
        let mut value = 0u32;
        for shift in 0..count {
            let byte = *self.data.get(self.bit / 8)?;
            let offset = self.bit % 8;
            value |= u32::from((byte >> offset) & 1) << shift;
            self.bit += 1;
        }
        Some(value)
    }
}

fn read_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn overflow() -> LucaError {
    LucaError::Invalid("image size is not representable".to_string())
}

#[cfg(test)]
mod tests {
    /// An independent packed/raw fixture pair. No game files are embedded.
    #[test]
    #[ignore = "set SHINKI_LUCA_CZ2_PAIR to a directory with a .lzw and matching .bin"]
    fn external_cz2_block_matches_original_bytes() {
        let root = std::env::var_os("SHINKI_LUCA_CZ2_PAIR").expect("fixture directory");
        let mut checked = 0;
        for file in std::fs::read_dir(root).unwrap() {
            let path = file.unwrap().path();
            if path.extension().is_none_or(|ext| ext != "lzw") {
                continue;
            }
            let packed = std::fs::read(&path).unwrap();
            let raw = std::fs::read(path.with_extension("bin")).unwrap();
            let decoded = super::decode_bit_codes(&packed, raw.len()).unwrap();
            assert!(decoded == raw, "decompressed fixture differs");
            checked += 1;
        }
        assert!(checked > 0);
    }
    use super::*;
    use crate::fixtures::{CzKind, cz_header};

    fn header(kind: CzKind, width: u16, height: u16, depth: u16) -> Vec<u8> {
        let mut header = cz_header(kind, width, height);
        header[12..14].copy_from_slice(&depth.to_le_bytes());
        header
    }

    /// Palette that makes every index distinguishable.
    fn palette(entries: usize) -> Vec<[u8; 4]> {
        (0..entries)
            .map(|i| [i as u8, (i * 3) as u8, (i * 7) as u8, 0xFF])
            .collect()
    }

    fn palette_bytes(entries: &[[u8; 4]]) -> Vec<u8> {
        let mut out = Vec::new();
        for entry in entries {
            out.extend_from_slice(entry);
        }
        out
    }

    fn blocks(out: &mut Vec<u8>, blocks: &[(u32, u32)]) {
        out.extend_from_slice(&(blocks.len() as u32).to_le_bytes());
        for &(compressed, raw) in blocks {
            out.extend_from_slice(&compressed.to_le_bytes());
            out.extend_from_slice(&raw.to_le_bytes());
        }
    }

    /// Literal codes decode to themselves, which keeps the fixture free of a
    /// second LZW encoder.
    fn literal_words(indices: &[u8]) -> Vec<u8> {
        indices
            .iter()
            .flat_map(|&i| u16::from(i).to_le_bytes())
            .collect()
    }

    struct BitWriter {
        out: Vec<u8>,
        bit: usize,
    }

    impl BitWriter {
        fn new() -> Self {
            Self {
                out: Vec::new(),
                bit: 0,
            }
        }

        /// Write `count` bits, least significant bit of the value first.
        fn write(&mut self, value: u32, count: u32) {
            for shift in 0..count {
                if self.bit.is_multiple_of(8) {
                    self.out.push(0);
                }
                let byte = self.bit / 8;
                let bit = ((value >> shift) & 1) as u8;
                self.out[byte] |= bit << (self.bit % 8);
                self.bit += 1;
            }
        }
    }

    fn literal_bits(indices: &[u8]) -> Vec<u8> {
        let mut writer = BitWriter::new();
        for &index in indices {
            writer.write(0, 1);
            writer.write(u32::from(index), 15);
        }
        writer.out
    }

    fn cz1(width: u16, height: u16, indices: &[u8], palette: &[[u8; 4]]) -> Vec<u8> {
        cz1_at_depth(width, height, 8, indices, palette)
    }

    fn cz1_at_depth(
        width: u16,
        height: u16,
        depth: u16,
        indices: &[u8],
        palette: &[[u8; 4]],
    ) -> Vec<u8> {
        let mut bytes = header(CzKind::Cz1, width, height, depth);
        bytes.extend_from_slice(&palette_bytes(palette));
        let codes = literal_words(indices);
        blocks(
            &mut bytes,
            &[((codes.len() / 2) as u32, indices.len() as u32)],
        );
        bytes.extend_from_slice(&codes);
        bytes
    }

    fn cz2(width: u16, height: u16, indices: &[u8], palette: &[[u8; 4]]) -> Vec<u8> {
        let mut bytes = header(CzKind::Cz2, width, height, 8);
        bytes.extend_from_slice(&palette_bytes(palette));
        let codes = literal_bits(indices);
        blocks(&mut bytes, &[(codes.len() as u32, indices.len() as u32)]);
        bytes.extend_from_slice(&codes);
        bytes
    }

    /// A wrong dispatch of palette bytes or block offsets changes no size, so
    /// the decoded pixels are compared against the palette.
    #[test]
    fn indexed_roundtrip_dimensions() {
        let palette = palette(256);
        let indices = [0u8, 1, 2, 3, 4, 5];
        let image = decode(&cz1(3, 2, &indices, &palette)).expect("CZ1 decodes");
        assert_eq!((image.width, image.height), (3, 2));
        assert_eq!(image.pixels.len(), 3 * 2 * 4);
        for (i, index) in indices.iter().enumerate() {
            assert_eq!(
                &image.pixels[i * 4..i * 4 + 4],
                &palette[*index as usize],
                "pixel {i}"
            );
        }
        assert!(image
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[..3] != [0, 0, 0]));
    }

    #[test]
    fn cz2_atlas_reads_bit_codes() {
        let palette = palette(256);
        let indices = [7u8, 6, 5, 4];
        let image = decode(&cz2(2, 2, &indices, &palette)).expect("CZ2 decodes");
        assert_eq!((image.width, image.height), (2, 2));
        for (i, index) in indices.iter().enumerate() {
            assert_eq!(&image.pixels[i * 4..i * 4 + 4], &palette[*index as usize]);
        }
    }

    /// The text overlays in PARTS store 248 where other CZ1 entries store 8;
    /// rejecting that word would drop them from the resource index.
    #[test]
    fn depth_248_is_indexed_eight() {
        let palette = palette(256);
        let indices = [0u8, 3, 200, 255];
        let image = decode(&cz1_at_depth(2, 2, 248, &indices, &palette)).expect("248 decodes");
        assert_eq!((image.width, image.height), (2, 2));
        for (i, index) in indices.iter().enumerate() {
            assert_eq!(&image.pixels[i * 4..i * 4 + 4], &palette[*index as usize]);
        }
    }

    /// Both codecs must keep the reference numbering: a stream that uses the
    /// first added string (257) only decodes when 256 is skipped.
    #[test]
    fn first_dictionary_entry_is_257() {
        let words: Vec<u8> = [0x41u16, 0x101]
            .iter()
            .flat_map(|code| code.to_le_bytes())
            .collect();
        let decoded = decode_word_codes(&words, 3).expect("repeat code decodes");
        assert_eq!(decoded, b"AAA");

        let mut writer = BitWriter::new();
        writer.write(0, 1);
        writer.write(0x41, 15);
        writer.write(0, 1);
        writer.write(0x101, 15);
        let decoded = decode_bit_codes(&writer.out, 3).expect("bit repeat code decodes");
        assert_eq!(decoded, b"AAA");
    }

    #[test]
    fn block_table_mismatch_is_rejected() {
        let palette = palette(256);
        let mut bytes = header(CzKind::Cz1, 2, 2, 8);
        bytes.extend_from_slice(&palette_bytes(&palette));
        blocks(&mut bytes, &[(2, 3)]);
        bytes.extend_from_slice(&literal_words(&[0, 1]));

        let error = decode(&bytes).expect_err("raw size disagrees with the header");
        assert!(matches!(error, LucaError::Invalid(_)));
    }

    #[test]
    fn truncated_payload_is_rejected() {
        let palette = palette(256);
        let mut bytes = cz1(2, 2, &[0, 1, 2, 3], &palette);
        bytes.truncate(bytes.len() - 1);

        let error = decode(&bytes).expect_err("short stream must fail");
        assert!(matches!(error, LucaError::Invalid(_)));
    }

    #[test]
    fn unrecorded_depth_is_unsupported() {
        let mut bytes = header(CzKind::Cz1, 2, 2, 24);
        bytes.extend_from_slice(&[0u8; 32]);
        let error = decode(&bytes).expect_err("24-bit is not recorded");
        assert!(matches!(error, LucaError::Unsupported(_)));
    }

    #[test]
    fn oversized_image_is_rejected() {
        let mut bytes = header(CzKind::Cz1, 65535, 65535, 8);
        bytes.extend_from_slice(&[0u8; 8]);
        let error = decode(&bytes).expect_err("bomb header must fail");
        assert!(matches!(error, LucaError::Invalid(_)));
    }

    #[test]
    fn cz0_stores_rgba_without_compression() {
        let pixels: Vec<u8> = (0..2 * 2 * 4).map(|i| (i * 5) as u8).collect();
        let mut bytes = header(CzKind::Cz0, 2, 2, 32);
        bytes.extend_from_slice(&pixels);

        let image = decode(&bytes).expect("CZ0 decodes");
        assert_eq!((image.width, image.height), (2, 2));
        assert_eq!(image.pixels, pixels);
    }

    #[test]
    fn cz0_248_is_an_uncompressed_palette_image() {
        let palette = palette(256);
        let indices = [0u8, 9, 8, 7];
        let mut bytes = header(CzKind::Cz0, 2, 2, 248);
        bytes.extend_from_slice(&palette_bytes(&palette));
        bytes.extend_from_slice(&indices);

        let image = decode(&bytes).expect("palette CZ0 decodes");
        for (i, index) in indices.iter().enumerate() {
            assert_eq!(&image.pixels[i * 4..i * 4 + 4], &palette[*index as usize]);
        }
    }

    fn compressed_image(kind: CzKind, width: u16, height: u16, raw: &[u8]) -> Vec<u8> {
        let mut bytes = header(kind, width, height, 32);
        let codes = literal_words(raw);
        blocks(&mut bytes, &[((codes.len() / 2) as u32, raw.len() as u32)]);
        bytes.extend_from_slice(&codes);
        bytes
    }

    /// Forward variant of the line delta the CZ3 and CZ4 codecs undo.
    fn line_delta(pixels: &[u8], width: usize, height: usize, stride: usize) -> Vec<u8> {
        let line = width * stride;
        let band = height.div_ceil(3).max(1);
        let mut out = pixels.to_vec();
        for y in 1..height {
            if y.is_multiple_of(band) {
                continue;
            }
            for x in 0..line {
                out[y * line + x] = pixels[y * line + x].wrapping_sub(pixels[(y - 1) * line + x]);
            }
        }
        out
    }

    /// A wrong band height or a skipped addition leaves the first rows right
    /// and the rest wrong, so the whole plane is compared.
    #[test]
    fn truecolor_sample_decodes_to_expected_size() {
        let width = 3usize;
        let height = 6usize;
        let pixels: Vec<u8> = (0..width * height * 4).map(|i| (i * 7) as u8).collect();
        let raw = line_delta(&pixels, width, height, 4);
        let bytes = compressed_image(CzKind::Cz3, width as u16, height as u16, &raw);

        let image = decode(&bytes).expect("CZ3 decodes");
        assert_eq!((image.width as usize, image.height as usize), (width, height));
        assert_eq!(image.pixels, pixels);
    }

    #[test]
    fn delta_resets_every_rounded_up_third() {
        // Seven rows make the band height 3, while cutting the image in place
        // would reset rows 2 and 4. The stored rows below are only consistent
        // with resets at 0, 3 and 6.
        let width = 1usize;
        let height = 7usize;
        let mut raw = Vec::new();
        for y in 0..height {
            let stored = if y % 3 == 0 { y as u8 + 1 } else { 1 };
            raw.extend_from_slice(&[stored; 4]);
        }
        let bytes = compressed_image(CzKind::Cz3, width as u16, height as u16, &raw);

        let image = decode(&bytes).expect("CZ3 decodes");
        for y in 0..height {
            assert_eq!(image.pixels[y * 4], y as u8 + 1, "row {y}");
        }
    }

    #[test]
    fn cz4_interleaves_separate_rgb_and_alpha_planes() {
        let width = 3usize;
        let height = 6usize;
        let pixels = width * height;
        let rgb: Vec<u8> = (0..pixels * 3).map(|i| (i * 3) as u8).collect();
        let alpha: Vec<u8> = (0..pixels).map(|i| (i * 11) as u8).collect();

        let mut raw = line_delta(&rgb, width, height, 3);
        raw.extend_from_slice(&line_delta(&alpha, width, height, 1));
        let bytes = compressed_image(CzKind::Cz4, width as u16, height as u16, &raw);

        let image = decode(&bytes).expect("CZ4 decodes");
        let mut expected = Vec::new();
        for i in 0..pixels {
            expected.extend_from_slice(&[
                rgb[i * 3],
                rgb[i * 3 + 1],
                rgb[i * 3 + 2],
                alpha[i],
            ]);
        }
        assert_eq!(image.pixels, expected);
    }

    #[test]
    fn cz4_requires_the_recorded_depth() {
        let mut bytes = header(CzKind::Cz4, 2, 2, 8);
        bytes.extend_from_slice(&[0u8; 32]);
        let error = decode(&bytes).expect_err("CZ4 is recorded only at depth 32");
        assert!(matches!(error, LucaError::Unsupported(_)));
        assert!(error.to_string().contains("CZ4"));
    }

    #[test]
    fn decode_dispatches_by_version() {
        let mut bytes = header(CzKind::Cz4, 4, 2, 32);
        bytes.extend_from_slice(&[0u8; 32]);
        let error = decode(&bytes).expect_err("the body is too short");
        assert!(matches!(error, LucaError::Invalid(_)));
    }
}
