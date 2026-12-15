//! Synthetic containers built from the layout recorded in `tasks/LUCA-SPEC.md`.
//!
//! A fixture never represents a real asset: names are placeholders, payloads
//! are the shortest byte strings that stay distinguishable, and every offset is
//! derived from the rules the parsers are expected to follow. A fixture that
//! drifts from the spec would silently invalidate every downstream probe test,
//! which is why the layout is asserted field by field in `fixture_matches_spec_layout`.

use crate::pak::{
    FLAG_NAME_TABLE, FLAG_UNKNOWN_BLOCK, HEADER_LEN as PAK_HEADER_LEN,
    INDEX_STRIDE as PAK_INDEX_STRIDE, UNKNOWN_STRIDE as PAK_UNKNOWN_STRIDE, pre_count,
};

/// The nine distinct flag words recorded for the reference packages.
///
/// The recorded table lists eleven packages; two of them repeat the first word.
pub const PAK_VARIANTS: [u32; 9] = [
    0x080b_0601,
    0x080b_0602,
    0x080b_0702,
    0x1030_0602,
    0x1030_0604,
    0x1030_0703,
    0x2010_0602,
    0x2010_0603,
    0x4000_0604,
];

/// One entry of a synthetic package.
#[derive(Clone, Debug, Default)]
pub struct PakEntry {
    /// Name written into the name table; ignored when the name table is off.
    pub name: String,
    /// Payload bytes. An empty payload produces a zero-length entry.
    pub data: Vec<u8>,
}

impl PakEntry {
    pub fn new(name: impl Into<String>, data: impl Into<Vec<u8>>) -> Self {
        Self {
            name: name.into(),
            data: data.into(),
        }
    }
}

/// Description of a package to synthesise.
#[derive(Clone, Debug)]
pub struct PakPlan {
    pub flags: u32,
    pub block_size: u32,
    pub id_start: u32,
    /// Subdirectory name stored at `subdir_offset`. `None` writes an empty name.
    pub subdir: Option<String>,
    pub entries: Vec<PakEntry>,
}

impl PakPlan {
    pub fn new(flags: u32, entries: Vec<PakEntry>) -> Self {
        Self {
            flags,
            block_size: 2048,
            id_start: 0,
            subdir: None,
            entries,
        }
    }
}

/// Build a package whose header, index, unknown block, name table and payload
/// positions follow the recorded read order.
///
/// Panics on inputs a real package cannot carry: a zero `block_size`, or flags
/// whose pre-data count has never been recorded.
pub fn build_pak(plan: &PakPlan) -> Vec<u8> {
    assert!(
        plan.block_size > 0,
        "block_size is an offset unit and may not be zero"
    );
    let Some(pre) = pre_count(plan.flags) else {
        panic!(
            "flags {:#010x} select an unrecorded pre-data count",
            plan.flags
        );
    };

    let block = plan.block_size as usize;
    let entry_count = plan.entries.len();
    let has_unknown = plan.flags & FLAG_UNKNOWN_BLOCK != 0;
    let has_names = plan.flags & FLAG_NAME_TABLE != 0;

    let names_at = PAK_HEADER_LEN + pre as usize * 4 + entry_count * PAK_INDEX_STRIDE;

    let mut names = Vec::new();
    if has_names {
        if let Some(subdir) = &plan.subdir {
            names.extend_from_slice(subdir.as_bytes());
            names.push(0);
        }
        for entry in &plan.entries {
            names.extend_from_slice(entry.name.as_bytes());
            names.push(0);
        }
    }
    let names_end = names_at + names.len();
    // Recorded packages keep the name table right after the index and put the
    // twelve-byte block after the names, so the fixture follows that order.
    let unknown_end = names_end
        + if has_unknown {
            entry_count * PAK_UNKNOWN_STRIDE
        } else {
            0
        };
    // Payloads start on a block boundary so `offset * block_size` stays exact.
    let data_offset = unknown_end.div_ceil(block) * block;

    let mut cursor = data_offset / block;
    let mut layout = Vec::with_capacity(entry_count);
    for entry in &plan.entries {
        layout.push((cursor, entry.data.len()));
        if !entry.data.is_empty() {
            cursor += entry.data.len().div_ceil(block);
        }
    }

    let mut out = vec![0u8; cursor * block];

    out[0..4].copy_from_slice(&(data_offset as u32).to_le_bytes());
    out[4..8].copy_from_slice(&(entry_count as u32).to_le_bytes());
    out[8..12].copy_from_slice(&plan.id_start.to_le_bytes());
    out[12..16].copy_from_slice(&plan.block_size.to_le_bytes());
    let subdir_offset = if has_names && plan.subdir.is_some() {
        names_at as u32
    } else {
        0
    };
    out[16..20].copy_from_slice(&subdir_offset.to_le_bytes());
    out[32..36].copy_from_slice(&plan.flags.to_le_bytes());

    let index_at = PAK_HEADER_LEN + pre as usize * 4;
    for (i, (offset, length)) in layout.iter().enumerate() {
        let at = index_at + i * PAK_INDEX_STRIDE;
        out[at..at + 4].copy_from_slice(&(*offset as u32).to_le_bytes());
        out[at + 4..at + 8].copy_from_slice(&(*length as u32).to_le_bytes());
    }

    if has_names {
        out[names_at..names_end].copy_from_slice(&names);
    }

    for (entry, (offset, _)) in plan.entries.iter().zip(&layout) {
        if entry.data.is_empty() {
            continue;
        }
        let at = offset * block;
        out[at..at + entry.data.len()].copy_from_slice(&entry.data);
    }

    out
}

/// The five recorded image container versions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CzKind {
    Cz0,
    Cz1,
    Cz2,
    Cz3,
    Cz4,
}

impl CzKind {
    pub fn magic(self) -> &'static [u8; 4] {
        match self {
            Self::Cz0 => b"CZ0\0",
            Self::Cz1 => b"CZ1\0",
            Self::Cz2 => b"CZ2\0",
            Self::Cz3 => b"CZ3\0",
            Self::Cz4 => b"CZ4\0",
        }
    }

    pub fn header_len(self) -> u32 {
        match self {
            Self::Cz0 => 64,
            Self::Cz1 => 28,
            Self::Cz2 => 18,
            Self::Cz3 => 28,
            Self::Cz4 => 36,
        }
    }
}

/// Build an image header of the recorded length.
///
/// Every version stores the image width at offset 8 and the height at 10; the
/// words at 12 and 14 stay zero because their meaning is not established.
pub fn cz_header(kind: CzKind, width: u16, height: u16) -> Vec<u8> {
    let mut header = vec![0u8; kind.header_len() as usize];
    header[0..4].copy_from_slice(kind.magic());
    header[4..8].copy_from_slice(&kind.header_len().to_le_bytes());
    header[8..10].copy_from_slice(&width.to_le_bytes());
    header[10..12].copy_from_slice(&height.to_le_bytes());
    header
}

/// One script instruction before padding.
#[derive(Clone, Debug)]
pub struct Instr {
    pub opcode: u8,
    pub flag: u8,
    pub params: Vec<u8>,
}

impl Instr {
    pub fn new(opcode: u8, flag: u8, params: impl Into<Vec<u8>>) -> Self {
        Self {
            opcode,
            flag,
            params: params.into(),
        }
    }

    /// Encode the `u16 len` + opcode + flag + params record, padding odd
    /// lengths with one byte so the next instruction stays aligned.
    pub fn encode(&self) -> Vec<u8> {
        let len = 4 + self.params.len();
        let len = u16::try_from(len).expect("an instruction may not exceed u16::MAX bytes");
        let mut out = Vec::with_capacity(((len as usize) + 1) & !1);
        out.extend_from_slice(&len.to_le_bytes());
        out.push(self.opcode);
        out.push(self.flag);
        out.extend_from_slice(&self.params);
        if len % 2 == 1 {
            out.push(0);
        }
        out
    }
}

/// Concatenate encoded instructions into a script body.
pub fn script(instrs: &[Instr]) -> Vec<u8> {
    let mut out = Vec::new();
    for instr in instrs {
        out.extend_from_slice(&instr.encode());
    }
    out
}

/// Build a `FONT__INFO` metrics table with the recorded layout.
///
/// `records` are the three-byte glyph records, `glyphs` maps a BMP codepoint to
/// a record id, and `advances` sets the 1/256 px advance of a codepoint. Both
/// tables outside the mapping stay zero.
pub fn metrics_table(
    size: u16,
    records: &[[u8; 3]],
    glyphs: &[(u16, u16)],
    advances: &[(u16, u16)],
) -> Vec<u8> {
    use crate::font::metrics::{CODEPOINT_TABLE_BYTES, HEADER_LEN, RECORD_LEN};

    let count = u16::try_from(records.len()).expect("a metrics table holds u16::MAX records at most");
    let mut out = Vec::with_capacity(HEADER_LEN + RECORD_LEN * records.len() + 2 * CODEPOINT_TABLE_BYTES);
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&size.saturating_add(1).to_le_bytes());
    out.extend_from_slice(&100u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    for record in records {
        out.extend_from_slice(record);
    }

    let mut codes = vec![0u8; CODEPOINT_TABLE_BYTES];
    for &(codepoint, id) in glyphs {
        let at = usize::from(codepoint) * 2;
        codes[at..at + 2].copy_from_slice(&id.to_le_bytes());
    }
    out.extend_from_slice(&codes);

    let mut units = vec![0u8; CODEPOINT_TABLE_BYTES];
    for &(codepoint, advance) in advances {
        let at = usize::from(codepoint) * 2;
        units[at..at + 2].copy_from_slice(&advance.to_le_bytes());
    }
    out.extend_from_slice(&units);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_u32(bytes: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
    }

    fn read_u16(bytes: &[u8], at: usize) -> u16 {
        u16::from_le_bytes(bytes[at..at + 2].try_into().expect("two bytes"))
    }

    fn read_cstr(bytes: &[u8], at: &mut usize) -> String {
        let start = *at;
        let end = bytes[start..]
            .iter()
            .position(|byte| *byte == 0)
            .map(|offset| start + offset)
            .expect("name is terminated");
        *at = end + 1;
        String::from_utf8(bytes[start..end].to_vec()).expect("names are utf-8")
    }

    #[test]
    fn fixture_matches_spec_layout() {
        let mut plan = PakPlan::new(
            0x080b_0601,
            vec![
                PakEntry::new("alpha", b"CZ4\0".to_vec()),
                PakEntry::new("beta", b"OggS".to_vec()),
                PakEntry::new("empty", Vec::new()),
            ],
        );
        plan.subdir = Some("scene".to_string());
        let pak = build_pak(&plan);

        let data_offset = read_u32(&pak, 0) as usize;
        let entry_count = read_u32(&pak, 4) as usize;
        let block_size = read_u32(&pak, 12) as usize;
        let subdir_offset = read_u32(&pak, 16) as usize;

        assert_eq!(entry_count, plan.entries.len());
        assert_eq!(read_u32(&pak, 8), plan.id_start, "id_start");
        assert_eq!(block_size, plan.block_size as usize, "block_size");
        assert_eq!(read_u32(&pak, 32), plan.flags, "flags");
        assert_eq!(data_offset % block_size, 0, "payloads start on a block");
        assert_eq!(pak.len() % block_size, 0, "file is padded to whole blocks");

        let pre = pre_count(plan.flags).expect("recorded flags") as usize;
        let names_at = PAK_HEADER_LEN + pre * 4 + entry_count * PAK_INDEX_STRIDE;
        assert_eq!(
            subdir_offset, names_at,
            "subdir_offset points at the name table"
        );

        let mut at = names_at;
        assert_eq!(read_cstr(&pak, &mut at), plan.subdir.as_deref().unwrap());
        for entry in &plan.entries {
            assert_eq!(read_cstr(&pak, &mut at), entry.name);
        }

        let index_at = PAK_HEADER_LEN + pre * 4;
        let mut previous_end = data_offset;
        for (i, entry) in plan.entries.iter().enumerate() {
            let offset = read_u32(&pak, index_at + i * PAK_INDEX_STRIDE) as usize * block_size;
            let length = read_u32(&pak, index_at + i * PAK_INDEX_STRIDE + 4) as usize;
            assert_eq!(length, entry.data.len(), "length is the payload size");
            assert!(offset >= previous_end, "entries follow the index order");
            if !entry.data.is_empty() {
                previous_end = offset + entry.data.len();
            }
            assert_eq!(&pak[offset..offset + length], &entry.data[..]);
        }
    }

    #[test]
    fn every_recorded_flag_variant_builds() {
        for flags in PAK_VARIANTS {
            let plan = PakPlan::new(flags, vec![PakEntry::new("only", b"CZ1\0".to_vec())]);
            let pak = build_pak(&plan);
            assert_eq!(read_u32(&pak, 32), flags);
            assert_eq!(read_u32(&pak, 4), 1);
            assert!(read_u32(&pak, 0) as usize <= pak.len());
        }
    }

    #[test]
    fn pak_without_name_table_reports_no_subdir() {
        let plan = PakPlan {
            flags: 0x080b_0600 & !FLAG_NAME_TABLE,
            block_size: 512,
            id_start: 3,
            subdir: Some("ignored".to_string()),
            entries: vec![PakEntry::new("ignored", b"CZ0\0".to_vec())],
        };
        let pak = build_pak(&plan);
        assert_eq!(read_u32(&pak, 16), 0, "no name table means subdir_offset 0");
        assert_eq!(read_u32(&pak, 8), 3);
    }

    #[test]
    fn names_start_at_the_index_end_without_a_subdir_name() {
        let plan = PakPlan::new(0x080b_0601, vec![PakEntry::new("alpha", b"CZ1\0".to_vec())]);
        let pak = build_pak(&plan);
        assert_eq!(read_u32(&pak, 16), 0, "no subdirectory name");

        let names_at = PAK_HEADER_LEN + 2 * 4 + PAK_INDEX_STRIDE;
        let mut at = names_at;
        assert_eq!(read_cstr(&pak, &mut at), "alpha");
    }

    #[test]
    fn cz_headers_match_recorded_lengths() {
        let recorded = [
            (CzKind::Cz0, b"CZ0\0", 64),
            (CzKind::Cz1, b"CZ1\0", 28),
            (CzKind::Cz2, b"CZ2\0", 18),
            (CzKind::Cz3, b"CZ3\0", 28),
            (CzKind::Cz4, b"CZ4\0", 36),
        ];
        for (kind, magic, len) in recorded {
            let header = cz_header(kind, 1920, 1080);
            assert_eq!(header.len(), len);
            assert_eq!(&header[0..4], magic);
            assert_eq!(read_u32(&header, 4) as usize, len);
            assert_eq!(read_u16(&header, 8), 1920, "width at offset 8");
            assert_eq!(read_u16(&header, 10), 1080, "height at offset 10");
        }
    }

    #[test]
    fn script_instructions_keep_odd_length_alignment() {
        let odd = Instr::new(36, 1, vec![0x34, 0x12, 0x99]);
        let even = Instr::new(0, 0, vec![0x00, 0x00, 0x01, 0x00]);
        let body = script(&[odd.clone(), even.clone()]);

        let odd_bytes = odd.encode();
        assert_eq!(read_u16(&odd_bytes, 0) as usize, 7, "len counts header");
        assert_eq!(odd_bytes.len(), 8, "odd len gains one padding byte");
        assert_eq!(odd_bytes[7], 0);

        assert_eq!(&body[..odd_bytes.len()], &odd_bytes[..]);
        let next = odd_bytes.len();
        assert_eq!(
            read_u16(&body, next) as usize,
            8,
            "next instruction starts on the padded offset"
        );
        assert_eq!(body.len(), 8 + even.encode().len());
    }
}
