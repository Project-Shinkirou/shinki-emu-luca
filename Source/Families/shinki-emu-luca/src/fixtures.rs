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

/// The second recorded set of flag words, whose low three bits include the
/// zero-pre variant and whose bits combine differently from [`PAK_VARIANTS`].
pub const PAK_VARIANTS_UNSEEN: [u32; 9] = [
    0x0000_0600,
    0x0103_0601,
    0x0103_0701,
    0x0201_0701,
    0x0201_0601,
    0x0103_0702,
    0x0103_0603,
    0x0201_0602,
    0x0400_0603,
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

/// Where the optional twelve-byte per-entry block sits relative to the names.
///
/// Recorded packages place it either directly after the names or directly
/// after the entry index, so both layouts are built by the fixture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UnknownBlockPlacement {
    /// Directly after the name table, before the payload padding.
    #[default]
    AfterNames,
    /// Directly after the entry index, before the name table.
    BeforeNames,
}

/// Build a package whose header, index, unknown block, name table and payload
/// positions follow the recorded read order.
///
/// Panics on inputs a real package cannot carry: a zero `block_size`, or flags
/// whose pre-data count has never been recorded.
pub fn build_pak(plan: &PakPlan) -> Vec<u8> {
    build_pak_with(plan, UnknownBlockPlacement::AfterNames)
}

/// Build a package with an explicit placement for the per-entry unknown block.
pub fn build_pak_with(plan: &PakPlan, placement: UnknownBlockPlacement) -> Vec<u8> {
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

    let index_at = PAK_HEADER_LEN + pre as usize * 4;
    let index_end = index_at + entry_count * PAK_INDEX_STRIDE;
    let unknown_len = if has_unknown {
        entry_count * PAK_UNKNOWN_STRIDE
    } else {
        0
    };
    let names_at = match placement {
        UnknownBlockPlacement::AfterNames => index_end,
        UnknownBlockPlacement::BeforeNames => index_end + unknown_len,
    };

    let mut names = Vec::new();
    let subdir_len = if has_names {
        if let Some(subdir) = &plan.subdir {
            names.extend_from_slice(subdir.as_bytes());
            names.push(0);
            subdir.len() + 1
        } else {
            0
        }
    } else {
        0
    };
    let first_entry_name = names_at + subdir_len;
    if has_names {
        for entry in &plan.entries {
            names.extend_from_slice(entry.name.as_bytes());
            names.push(0);
        }
    }
    let names_end = names_at + names.len();
    let unknown_at = match placement {
        UnknownBlockPlacement::AfterNames => names_end,
        UnknownBlockPlacement::BeforeNames => index_end,
    };
    let unknown_end = unknown_at + unknown_len;
    // Payloads start on a block boundary so `offset * block_size` stays exact.
    let data_offset = unknown_end.max(names_end).div_ceil(block) * block;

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

    // Pre words carry the name-table bounds: one word holds the table start
    // when there are no extra words, otherwise the first word is the byte after
    // the last name and the last word is the first entry name.
    let mut pre_words = vec![0u32; pre as usize];
    if has_names {
        if pre == 1 {
            pre_words[0] = names_at as u32;
        } else if pre >= 2 {
            pre_words[0] = names_end as u32;
            pre_words[pre as usize - 1] = first_entry_name as u32;
        }
    }
    for (i, word) in pre_words.iter().enumerate() {
        let at = PAK_HEADER_LEN + i * 4;
        out[at..at + 4].copy_from_slice(&word.to_le_bytes());
    }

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

/// Build a package carrying embedded metadata field descriptors and arrays.
///
/// `fields` lists `(field_id, element_width, array_bytes)` in descriptor
/// order; each array must hold one element per entry. The first descriptor's
/// field and width are encoded in the header flag bytes, matching the
/// reference layout. The descriptor table and arrays stay inside the header
/// region before the payload block.
pub fn build_pak_with_metadata(
    plan: &PakPlan,
    fields: &[(u8, u8, Vec<u8>)],
) -> Vec<u8> {
    assert!(!fields.is_empty(), "metadata package needs at least one field");
    assert!(
        fields.len() <= 4,
        "metadata fixture supports at most four descriptors"
    );
    let (first_field, first_width, _) = &fields[0];
    for (_, width, bytes) in fields {
        assert_eq!(
            bytes.len(),
            plan.entries.len() * usize::from(*width),
            "metadata array length must equal entries * width"
        );
    }
    let descriptor_count = fields.len() as u32;
    let bits = plan.flags & 0x0000_ff00;
    let flags = descriptor_count
        | bits
        | (u32::from(*first_field) << 16)
        | (u32::from(*first_width) << 24);
    let adjusted = PakPlan {
        flags,
        ..plan.clone()
    };
    let Some(pre) = pre_count(flags) else {
        panic!("metadata flags {flags:#010x} select an unrecorded pre count");
    };

    let block = plan.block_size as usize;
    let entry_count = plan.entries.len();
    let has_unknown = flags & FLAG_UNKNOWN_BLOCK != 0;
    let has_names = flags & FLAG_NAME_TABLE != 0;

    let index_at = PAK_HEADER_LEN + pre as usize * 4;
    let index_end = index_at + entry_count * PAK_INDEX_STRIDE;
    let unknown_len = if has_unknown {
        entry_count * PAK_UNKNOWN_STRIDE
    } else {
        0
    };
    let names_at = index_end;
    let mut names = Vec::new();
    if has_names {
        for entry in &plan.entries {
            names.extend_from_slice(entry.name.as_bytes());
            names.push(0);
        }
    }
    let names_end = names_at + names.len();
    let unknown_at = names_end;
    let unknown_end = unknown_at + unknown_len;

    let mut arrays_at = unknown_end.max(names_end);
    let mut offsets = Vec::with_capacity(fields.len());
    for (_, _, bytes) in fields {
        offsets.push(arrays_at as u32);
        arrays_at += bytes.len();
    }
    let data_offset = arrays_at.div_ceil(block) * block;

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
    out[8..12].copy_from_slice(&adjusted.id_start.to_le_bytes());
    out[12..16].copy_from_slice(&adjusted.block_size.to_le_bytes());
    out[16..20].copy_from_slice(&0u32.to_le_bytes());
    out[32..36].copy_from_slice(&flags.to_le_bytes());

    let mut pre_words = vec![0u32; pre as usize];
    if has_names {
        pre_words[pre as usize - 1] = names_at as u32;
    }
    for (i, word) in pre_words.iter().enumerate() {
        let at = PAK_HEADER_LEN + i * 4;
        out[at..at + 4].copy_from_slice(&word.to_le_bytes());
    }
    let mut descriptors = Vec::with_capacity(fields.len() * 6);
    for ((field, width, _), offset) in fields.iter().zip(&offsets) {
        descriptors.push(*field);
        descriptors.push(*width);
        descriptors.extend_from_slice(&offset.to_le_bytes());
    }
    assert!(
        34 + descriptors.len() <= PAK_HEADER_LEN + (pre as usize - 1) * 4,
        "descriptor table overlaps the name pointer word"
    );
    out[34..34 + descriptors.len()].copy_from_slice(&descriptors);

    for (i, (offset, length)) in layout.iter().enumerate() {
        let at = index_at + i * PAK_INDEX_STRIDE;
        out[at..at + 4].copy_from_slice(&(*offset as u32).to_le_bytes());
        out[at + 4..at + 8].copy_from_slice(&(*length as u32).to_le_bytes());
    }
    if has_names {
        out[names_at..names_end].copy_from_slice(&names);
    }
    let mut at = unknown_end.max(names_end);
    for (_, _, bytes) in fields {
        out[at..at + bytes.len()].copy_from_slice(bytes);
        at += bytes.len();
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

/// Wrap an Ogg payload in the recorded 15-byte container: seven magic bytes,
/// two raw words and then the Ogg stream.
pub fn oggpak(rate_word: u32, opaque: u32, ogg: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(15 + ogg.len());
    out.extend_from_slice(b"OGGPAK\0");
    out.extend_from_slice(&rate_word.to_le_bytes());
    out.extend_from_slice(&opaque.to_le_bytes());
    out.extend_from_slice(ogg);
    out
}

/// Build an `MVT` entry from the recorded 34-byte header layout.
///
/// Field meanings outside the layout are supplied by the caller so two
/// fixtures can differ in dimensions, display size, frame rate and raw
/// variant bytes.
pub fn mvt(
    width: u16,
    height: u16,
    display_width: u16,
    display_height: u16,
    fps: u16,
    flags: [u8; 4],
    payload: &[u8],
) -> Vec<u8> {
    let payload_len = u32::try_from(payload.len()).expect("fixture payload fits u32");
    let mut out = Vec::with_capacity(34 + payload.len());
    out.extend_from_slice(b"MVT\0");
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.extend_from_slice(&display_width.to_le_bytes());
    out.extend_from_slice(&display_height.to_le_bytes());
    out.extend_from_slice(&[0u8; 8]);
    out.extend_from_slice(&fps.to_le_bytes());
    out.extend_from_slice(&flags);
    out.extend_from_slice(&[0u8; 4]);
    out.extend_from_slice(&payload_len.to_le_bytes());
    out.extend_from_slice(payload);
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
    cz_header_with_len(kind, kind.header_len(), width, height)
}

/// Build an image header with an explicit length word and zeroed body prefix.
pub fn cz_header_with_len(kind: CzKind, header_len: u32, width: u16, height: u16) -> Vec<u8> {
    let mut header = vec![0u8; header_len as usize];
    header[0..4].copy_from_slice(kind.magic());
    header[4..8].copy_from_slice(&header_len.to_le_bytes());
    header[8..10].copy_from_slice(&width.to_le_bytes());
    header[10..12].copy_from_slice(&height.to_le_bytes());
    header
}

/// Build an uncompressed 32-bit `CZ0` image whose pixels come from `pixel`.
pub fn cz0_pixels(
    width: u16,
    height: u16,
    pixel: impl Fn(u16, u16) -> [u8; 4],
) -> Vec<u8> {
    let mut bytes = cz_header_with_len(CzKind::Cz0, 64, width, height);
    bytes[12..14].copy_from_slice(&32u16.to_le_bytes());
    for y in 0..height {
        for x in 0..width {
            bytes.extend_from_slice(&pixel(x, y));
        }
    }
    bytes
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

/// One resource leaf for [`build_pe`]: type → name/id → language and payload.
#[derive(Clone, Debug)]
pub struct PeResource {
    pub kind: crate::exe::ResourceId,
    pub name: crate::exe::ResourceId,
    pub language: u16,
    pub data: Vec<u8>,
}

/// Description of a synthetic executable with two sections: `.rdata` holding
/// caller-supplied bytes and `.rsrc` holding a three-level resource tree.
#[derive(Clone, Debug)]
pub struct PePlan {
    pub pe32_plus: bool,
    pub machine: u16,
    pub image_base: u64,
    pub rdata: Vec<u8>,
    pub resources: Vec<PeResource>,
}

/// Build a PE image following one of the two optional header layouts.
///
/// Section alignment is 0x1000 and file alignment 0x200 so both PE32 and PE32+
/// images derive identical relative addresses; only the optional header layout,
/// the machine word and the image base differ between the two.
pub fn build_pe(plan: &PePlan) -> Vec<u8> {
    build_pe_with_text(plan, &[])
}

/// Build the same synthetic executable with an optional `.text` payload ahead
/// of `.rdata`, so executable code immediates can be exercised by fixtures.
pub fn build_pe_with_text(plan: &PePlan, text: &[u8]) -> Vec<u8> {
    const FILE_ALIGN: usize = 0x200;
    const SECTION_ALIGN: usize = 0x1000;
    const HEADERS_SIZE: usize = 0x400;
    const PE_OFFSET: usize = 0x80;

    let optional_size = if plan.pe32_plus { 240 } else { 224 };
    let has_text = !text.is_empty();
    let text_rva = 0x1000u32;
    let text_raw = align_up(text.len(), FILE_ALIGN);
    let rdata_rva = if has_text {
        align_up((text_rva as usize) + text.len().max(1), SECTION_ALIGN) as u32
    } else {
        text_rva
    };
    let rdata_raw = align_up(plan.rdata.len(), FILE_ALIGN);
    let rsrc_rva = align_up((rdata_rva as usize) + plan.rdata.len().max(1), SECTION_ALIGN);
    let resources = build_resource_section(&plan.resources, rsrc_rva as u32);
    let rsrc_raw = align_up(resources.len(), FILE_ALIGN);
    let text_ptr = HEADERS_SIZE;
    let rdata_ptr = text_ptr + if has_text { text_raw } else { 0 };
    let rsrc_ptr = rdata_ptr + rdata_raw;
    let total = rsrc_ptr + rsrc_raw;
    let image_size = align_up(rsrc_rva + resources.len().max(1), SECTION_ALIGN) as u32;
    let section_count = if has_text { 3 } else { 2 };

    let mut out = vec![0u8; total];
    out[0..2].copy_from_slice(b"MZ");
    put_u32(&mut out, 0x3c, PE_OFFSET as u32);
    out[PE_OFFSET..PE_OFFSET + 4].copy_from_slice(b"PE\0\0");
    put_u16(&mut out, PE_OFFSET + 4, plan.machine);
    put_u16(&mut out, PE_OFFSET + 6, section_count);
    put_u16(&mut out, PE_OFFSET + 20, optional_size as u16);
    put_u16(&mut out, PE_OFFSET + 22, 0x0022);

    let optional = PE_OFFSET + 24;
    if plan.pe32_plus {
        put_u16(&mut out, optional, 0x020b);
        put_u64(&mut out, optional + 24, plan.image_base);
        put_u32(&mut out, optional + 108, 16);
        put_u32(&mut out, optional + 112 + 2 * 8, rsrc_rva as u32);
        put_u32(&mut out, optional + 112 + 2 * 8 + 4, resources.len() as u32);
    } else {
        put_u16(&mut out, optional, 0x010b);
        put_u32(&mut out, optional + 28, plan.image_base as u32);
        put_u32(&mut out, optional + 92, 16);
        put_u32(&mut out, optional + 96 + 2 * 8, rsrc_rva as u32);
        put_u32(&mut out, optional + 96 + 2 * 8 + 4, resources.len() as u32);
    }
    put_u32(&mut out, optional + 16, rdata_rva);
    put_u32(&mut out, optional + 20, rdata_rva);
    put_u32(&mut out, optional + 32, SECTION_ALIGN as u32);
    put_u32(&mut out, optional + 36, FILE_ALIGN as u32);
    put_u32(&mut out, optional + 56, image_size);
    put_u32(&mut out, optional + 60, HEADERS_SIZE as u32);
    put_u16(&mut out, optional + 68, 3);

    let mut table = optional + optional_size;
    if has_text {
        write_section(
            &mut out,
            table,
            ".text",
            text.len(),
            text_rva,
            text_raw,
            text_ptr,
        );
        table += 40;
    }
    write_section(
        &mut out,
        table,
        ".rdata",
        plan.rdata.len(),
        rdata_rva,
        rdata_raw,
        rdata_ptr,
    );
    write_section(
        &mut out,
        table + 40,
        ".rsrc",
        resources.len(),
        rsrc_rva as u32,
        rsrc_raw,
        rsrc_ptr,
    );
    if has_text {
        out[text_ptr..text_ptr + text.len()].copy_from_slice(text);
    }
    out[rdata_ptr..rdata_ptr + plan.rdata.len()].copy_from_slice(&plan.rdata);
    out[rsrc_ptr..rsrc_ptr + resources.len()].copy_from_slice(&resources);
    out
}

fn write_section(
    out: &mut [u8],
    at: usize,
    name: &str,
    virtual_size: usize,
    virtual_address: u32,
    raw_size: usize,
    raw_pointer: usize,
) {
    out[at..at + name.len()].copy_from_slice(name.as_bytes());
    put_u32(out, at + 8, virtual_size as u32);
    put_u32(out, at + 12, virtual_address);
    put_u32(out, at + 16, raw_size as u32);
    put_u32(out, at + 20, raw_pointer as u32);
    put_u32(out, at + 36, 0x4000_0040);
}

enum ResTarget {
    Dir(usize),
    Data(usize),
}

struct ResNode {
    children: Vec<(crate::exe::ResourceId, ResTarget)>,
    offset: usize,
}

fn ensure_dir(nodes: &mut Vec<ResNode>, parent: usize, key: &crate::exe::ResourceId) -> usize {
    if let Some((_, ResTarget::Dir(child))) = nodes[parent]
        .children
        .iter()
        .find(|(existing, _)| existing == key)
    {
        return *child;
    }
    let child = nodes.len();
    nodes.push(ResNode {
        children: Vec::new(),
        offset: 0,
    });
    nodes[parent]
        .children
        .push((key.clone(), ResTarget::Dir(child)));
    child
}

/// Build the `.rsrc` payload: type → name → language directories, name
/// strings, data entries and payloads, all relative to the section start.
fn build_resource_section(resources: &[PeResource], rsrc_rva: u32) -> Vec<u8> {
    let mut nodes = vec![ResNode {
        children: Vec::new(),
        offset: 0,
    }];
    for (index, resource) in resources.iter().enumerate() {
        let kind = ensure_dir(&mut nodes, 0, &resource.kind);
        let name = ensure_dir(&mut nodes, kind, &resource.name);
        let language = crate::exe::ResourceId::Id(u32::from(resource.language));
        assert!(
            !nodes[name].children.iter().any(|(key, _)| *key == language),
            "duplicate resource language entry"
        );
        nodes[name]
            .children
            .push((language, ResTarget::Data(index)));
    }

    let mut cursor = 0usize;
    for node in &mut nodes {
        node.offset = cursor;
        cursor += 16 + node.children.len() * 8;
    }

    let mut name_offsets: Vec<Vec<Option<usize>>> = nodes
        .iter()
        .map(|node| vec![None; node.children.len()])
        .collect();
    let mut strings: Vec<(usize, Vec<u16>)> = Vec::new();
    let mut named_at = align_up(cursor, 2);
    for (node_index, node) in nodes.iter().enumerate() {
        for (child_index, (key, _)) in node.children.iter().enumerate() {
            if let crate::exe::ResourceId::Name(name) = key {
                let units: Vec<u16> = name.encode_utf16().collect();
                let at = named_at;
                named_at = at + 2 + units.len() * 2;
                name_offsets[node_index][child_index] = Some(at);
                strings.push((at, units));
            }
        }
    }

    let data_entry_base = align_up(named_at, 4);
    let mut payload_at = data_entry_base + resources.len() * 16;
    let mut payload_offsets = Vec::with_capacity(resources.len());
    let mut payload_rvas = Vec::with_capacity(resources.len());
    for resource in resources {
        payload_at = align_up(payload_at, 4);
        payload_offsets.push(payload_at);
        payload_rvas.push(rsrc_rva + payload_at as u32);
        payload_at += resource.data.len();
    }
    let mut out = vec![0u8; align_up(payload_at, 4)];

    for (node_index, node) in nodes.iter().enumerate() {
        let at = node.offset;
        let named = node
            .children
            .iter()
            .filter(|(key, _)| matches!(key, crate::exe::ResourceId::Name(_)))
            .count();
        let ids = node.children.len() - named;
        put_u16(&mut out, at + 12, named as u16);
        put_u16(&mut out, at + 14, ids as u16);
        for (child_index, (key, target)) in node.children.iter().enumerate() {
            let entry = at + 16 + child_index * 8;
            let name_field = match key {
                crate::exe::ResourceId::Name(_) => {
                    0x8000_0000 | name_offsets[node_index][child_index].expect("named key") as u32
                }
                crate::exe::ResourceId::Id(id) => *id,
            };
            let data_field = match target {
                ResTarget::Dir(child) => 0x8000_0000 | nodes[*child].offset as u32,
                ResTarget::Data(index) => (data_entry_base + index * 16) as u32,
            };
            put_u32(&mut out, entry, name_field);
            put_u32(&mut out, entry + 4, data_field);
        }
    }
    for (at, units) in &strings {
        put_u16(&mut out, *at, units.len() as u16);
        for (index, unit) in units.iter().enumerate() {
            put_u16(&mut out, at + 2 + index * 2, *unit);
        }
    }
    for (index, resource) in resources.iter().enumerate() {
        let at = data_entry_base + index * 16;
        put_u32(&mut out, at, payload_rvas[index]);
        put_u32(&mut out, at + 4, resource.data.len() as u32);
    }
    for (index, resource) in resources.iter().enumerate() {
        let at = payload_offsets[index];
        out[at..at + resource.data.len()].copy_from_slice(&resource.data);
    }
    out
}

/// One language/code-page table of a synthetic version resource:
/// `(language, code page, string pairs)`.
pub type VersionTablePlan<'a> = (u16, u16, &'a [(&'a str, &'a str)]);

/// Build a `VS_VERSIONINFO` resource with a fixed part, one string table per
/// `(language, code page, strings)` entry and a matching `Translation` list.
pub fn version_info_resource(
    file_version: [u16; 4],
    product_version: [u16; 4],
    tables: &[VersionTablePlan<'_>],
) -> Vec<u8> {
    let mut fixed = Vec::with_capacity(52);
    fixed.extend_from_slice(&0xFEEF_04BDu32.to_le_bytes());
    fixed.extend_from_slice(&0x0001_0000u32.to_le_bytes());
    fixed.extend_from_slice(&pack_version(file_version[0], file_version[1]).to_le_bytes());
    fixed.extend_from_slice(&pack_version(file_version[2], file_version[3]).to_le_bytes());
    fixed.extend_from_slice(&pack_version(product_version[0], product_version[1]).to_le_bytes());
    fixed.extend_from_slice(&pack_version(product_version[2], product_version[3]).to_le_bytes());
    fixed.extend_from_slice(&0x3fu32.to_le_bytes());
    fixed.extend_from_slice(&0u32.to_le_bytes());
    fixed.extend_from_slice(&0x0001_0004u32.to_le_bytes());
    fixed.extend_from_slice(&1u32.to_le_bytes());
    fixed.extend_from_slice(&0u32.to_le_bytes());
    fixed.extend_from_slice(&0u32.to_le_bytes());
    fixed.extend_from_slice(&0u32.to_le_bytes());

    let mut table_blocks = Vec::new();
    let mut translation = Vec::new();
    for (language, code_page, strings) in tables {
        let mut entries = Vec::new();
        for (name, value) in *strings {
            let raw = utf16z(value);
            let units = value.encode_utf16().count() + 1;
            entries.push(version_block(name, &raw, units, 1, &[]));
        }
        let key = format!("{language:04x}{code_page:04x}");
        table_blocks.push(version_block(&key, &[], 0, 1, &entries));
        translation.extend_from_slice(&language.to_le_bytes());
        translation.extend_from_slice(&code_page.to_le_bytes());
    }
    let string_file_info = version_block("StringFileInfo", &[], 0, 1, &table_blocks);
    let translation_block = version_block("Translation", &translation, translation.len(), 0, &[]);
    let var_file_info = version_block("VarFileInfo", &[], 0, 1, &[translation_block]);
    version_block(
        "VS_VERSION_INFO",
        &fixed,
        fixed.len(),
        0,
        &[string_file_info, var_file_info],
    )
}

fn pack_version(high: u16, low: u16) -> u32 {
    (u32::from(high) << 16) | u32::from(low)
}

fn utf16z(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn version_block(key: &str, value: &[u8], value_len: usize, value_type: u16, children: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&[0u8; 6]);
    out.extend_from_slice(&utf16z(key));
    while out.len() % 4 != 0 {
        out.push(0);
    }
    out.extend_from_slice(value);
    for child in children {
        out.extend_from_slice(child);
    }
    while out.len() % 4 != 0 {
        out.push(0);
    }
    let len = u16::try_from(out.len()).expect("version block fits in u16");
    out[0..2].copy_from_slice(&len.to_le_bytes());
    out[2..4].copy_from_slice(&(value_len as u16).to_le_bytes());
    out[4..6].copy_from_slice(&value_type.to_le_bytes());
    out
}

fn align_up(value: usize, alignment: usize) -> usize {
    value.div_ceil(alignment) * alignment
}

fn put_u16(out: &mut [u8], at: usize, value: u16) {
    out[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(out: &mut [u8], at: usize, value: u32) {
    out[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(out: &mut [u8], at: usize, value: u64) {
    out[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

/// Build an uncompressed `CZ0` sheet from filled rectangles
/// `(x0, x1, y0, y1, rgba)`; pixels outside every rectangle stay transparent.
pub fn rects_cz0(
    width: u16,
    height: u16,
    rects: &[(u16, u16, u16, u16, [u8; 4])],
) -> Vec<u8> {
    let mut pixels = vec![[0u8; 4]; usize::from(width) * usize::from(height)];
    for &(x0, x1, y0, y1, color) in rects {
        let x0 = usize::from(x0.min(width));
        let x1 = usize::from(x1.min(width));
        let y0 = usize::from(y0.min(height));
        let y1 = usize::from(y1.min(height));
        for y in y0..y1 {
            for x in x0..x1 {
                pixels[y * usize::from(width) + x] = color;
            }
        }
    }
    cz0_pixels(width, height, move |x, y| {
        pixels[usize::from(y) * usize::from(width) + usize::from(x)]
    })
}

/// Append one recorded text slot (`u16` unit count, UTF-16LE units and a
/// terminator unit when non-empty).
pub fn text16(body: &mut Vec<u8>, text: &str) {
    let units: Vec<u16> = text.encode_utf16().collect();
    let count = u16::try_from(units.len()).expect("fixture text fits u16");
    body.extend_from_slice(&count.to_le_bytes());
    for unit in units {
        body.extend_from_slice(&unit.to_le_bytes());
    }
    if count != 0 {
        body.extend_from_slice(&0u16.to_le_bytes());
    }
}

/// Build a `MESSAGE` record (opcode 36, flag 3) carrying three localized slots:
/// the first and third use length-prefixed UTF-16 and the middle slot uses an
/// empty slot or the recorded negative-length UTF-8 form.
pub fn message_instruction(texts: [&str; 3], voice_id: u16) -> Instr {
    let mut body = voice_id.to_le_bytes().to_vec();
    text16(&mut body, texts[0]);
    if texts[1].is_empty() {
        body.extend_from_slice(&0u16.to_le_bytes());
    } else {
        let bytes = texts[1].as_bytes();
        let length = i16::try_from(bytes.len()).expect("fixture text fits i16");
        body.extend_from_slice(&(-length).to_le_bytes());
        body.extend_from_slice(bytes);
        body.push(0);
    }
    text16(&mut body, texts[2]);
    body.push(0x0b);
    let mut params = vec![0u8; 4];
    params.extend_from_slice(&body);
    Instr::new(36, 3, params)
}

/// Build a `SELECT` record (opcode 40, flag 1) for `variable` with three
/// localized choice labels and two choices.
pub fn select_instruction(variable: u16, texts: [&str; 3]) -> Instr {
    let mut body = Vec::new();
    for word in [variable, 0, 0, 0] {
        body.extend_from_slice(&word.to_le_bytes());
    }
    for text in texts {
        text16(&mut body, text);
    }
    for word in [0u16, 2] {
        body.extend_from_slice(&word.to_le_bytes());
    }
    let mut params = vec![0u8; 2];
    params.extend_from_slice(&body);
    Instr::new(40, 1, params)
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
