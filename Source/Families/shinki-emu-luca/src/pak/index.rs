//! Entry index and name table.

use std::io::{ErrorKind, Read, Seek, SeekFrom};

use crate::error::LucaError;

use super::header::{HEADER_LEN, INDEX_STRIDE, PakHeader, UNKNOWN_STRIDE};

/// Names longer than this are treated as a corrupt table instead of being read
/// to the end of the file.
const MAX_NAME_LEN: usize = 1024;

/// One entry as recorded by the index, before any payload is touched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PakEntryMeta {
    pub index: u32,
    pub id: u32,
    /// Decoded name, or `None` when the table is absent or the bytes are not
    /// UTF-8. Names are never replaced with substitute characters.
    pub name: Option<String>,
    /// Absolute byte offset, already multiplied by `block_size`.
    pub offset: u64,
    pub length: u32,
}

/// One metadata field descriptor embedded in the header pre-data area.
///
/// A descriptor names a field number, the byte width of each element, and the
/// absolute package offset where the per-entry array begins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PakMetaField {
    pub field: u8,
    pub width: u8,
    pub offset: u32,
}

/// Header plus the per-entry metadata read from the index and name table.
#[derive(Clone, Debug)]
pub struct PakIndex {
    pub header: PakHeader,
    pub entries: Vec<PakEntryMeta>,
    /// The `flags & 7` words between the header and the entry index.
    ///
    /// Only the first word has a recorded meaning: for the sampled packages it
    /// equals the byte after the last name. The rest stay raw because nothing
    /// verifies a use for them.
    pub pre: Vec<u32>,
    /// Metadata field descriptors carried at the end of the header and into
    /// the pre-data words.
    pub metadata: Vec<PakMetaField>,
    /// Directory name stored when `subdir_offset` is set.
    pub subdir: Option<String>,
    /// Byte after the last name, or the index end when the table is absent.
    pub names_end: u64,
    /// The twelve unknown bytes of every entry, present only when their
    /// position follows from the layout without a guess: directly after the
    /// name table and ending exactly at `data_offset`, or directly after the
    /// index and ending exactly where the name table starts.
    pub unknown: Option<Vec<u8>>,
}

/// Parse the metadata field descriptors that begin at byte 34 of the header.
///
/// The low header byte carries the descriptor count. Each descriptor is a
/// field number, an element width, and an absolute array offset. A malformed
/// or out-of-bounds descriptor table is ignored as a whole so a package that
/// merely reuses the header bytes for other purposes stays readable.
fn parse_metadata_fields(header: &PakHeader, pre_words: &[u32]) -> Vec<PakMetaField> {
    let count = usize::from((header.flags & 0xff) as u8);
    if count == 0 || count > 16 {
        return Vec::new();
    }
    let mut bytes = Vec::with_capacity(2 + pre_words.len() * 4);
    let header_bytes = ((header.flags >> 16) & 0xffff) as u16;
    bytes.extend_from_slice(&header_bytes.to_le_bytes());
    for word in pre_words {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    if count * 6 > bytes.len() {
        return Vec::new();
    }
    let entries = u64::from(header.entry_count);
    let data_offset = u64::from(header.data_offset);
    let mut fields = Vec::with_capacity(count);
    for index in 0..count {
        let at = index * 6;
        let field = bytes[at];
        let width = bytes[at + 1];
        let offset = u32::from_le_bytes([
            bytes[at + 2],
            bytes[at + 3],
            bytes[at + 4],
            bytes[at + 5],
        ]);
        if field >= 16 || !matches!(width, 1 | 2 | 4 | 8) {
            return Vec::new();
        }
        let start = u64::from(offset);
        let Some(end) = start.checked_add(u64::from(width) * entries) else {
            return Vec::new();
        };
        if start < HEADER_LEN as u64 || end > data_offset {
            return Vec::new();
        }
        fields.push(PakMetaField {
            field,
            width,
            offset,
        });
    }
    fields
}

impl PakIndex {
    /// Read the index and the name table without touching entry payloads.
    ///
    /// The name table starts at `subdir_offset` when that field is set. Without
    /// a subdirectory name its start is the last pre-data word, which records
    /// the first entry name in the sampled packages; the layout-derived
    /// position is kept as a fallback for malformed words.
    ///
    /// Names are read one byte at a time so the reader stops exactly at the
    /// terminating NUL: a buffered read could pull payload bytes past the table
    /// and make "opening touches only the header" unverifiable.
    pub fn read<R: Read + Seek>(reader: &mut R, header: PakHeader) -> Result<Self, LucaError> {
        let pre = header.pre_count().ok_or_else(|| {
            LucaError::Invalid(format!(
                "flags {:#010x} select an unrecorded pre-data count",
                header.flags
            ))
        })?;

        let count = header.entry_count as usize;
        let index_at = HEADER_LEN + pre as usize * 4;
        if count > (header.data_offset as usize).saturating_sub(index_at) / INDEX_STRIDE {
            return Err(LucaError::Invalid("entry index exceeds data offset".into()));
        }
        reader.seek(SeekFrom::Start(HEADER_LEN as u64))?;

        let mut pre_words = Vec::with_capacity(pre as usize);
        let mut word = [0u8; 4];
        for _ in 0..pre {
            reader.read_exact(&mut word)?;
            pre_words.push(u32::from_le_bytes(word));
        }

        let metadata = parse_metadata_fields(&header, &pre_words);
        reader.seek(SeekFrom::Start(index_at as u64))?;

        let mut offsets = Vec::with_capacity(count);
        let mut lengths = Vec::with_capacity(count);
        let mut pair = [0u8; INDEX_STRIDE];
        for _ in 0..count {
            reader.read_exact(&mut pair)?;
            offsets.push(u32::from_le_bytes([pair[0], pair[1], pair[2], pair[3]]));
            lengths.push(u32::from_le_bytes([pair[4], pair[5], pair[6], pair[7]]));
        }

        let index_end = (index_at + count * INDEX_STRIDE) as u64;
        let unknown_len = if header.has_unknown_block() {
            (count * UNKNOWN_STRIDE) as u64
        } else {
            0
        };
        let pre_names_at = pre_words
            .last()
            .copied()
            .map(u64::from)
            .filter(|at| *at >= index_end && *at <= u64::from(header.data_offset));
        let default_names_at = if header.subdir_offset != 0 {
            u64::from(header.subdir_offset)
        } else if header.has_name_table() {
            pre_names_at.unwrap_or(index_end)
        } else {
            index_end
        };
        let mut names_at = default_names_at;
        let (subdir, names, names_end) = if header.has_name_table() {
            let mut table = read_name_table(reader, &header, count, names_at)?;
            // Some containers place the shared 12-byte entry block between
            // the index and the name table; accept that layout when the
            // default position yields no usable names.
            if header.subdir_offset == 0 && unknown_len > 0 {
                let usable = table.as_ref().map_or(0, |(_, names, _)| usable_names(names));
                if usable * 4 < count.max(1) {
                    let alternate_at = index_end + unknown_len;
                    if alternate_at < u64::from(header.data_offset)
                        && let Some(alternate) =
                            read_name_table(reader, &header, count, alternate_at)?
                    {
                        let alternate_usable = usable_names(&alternate.1);
                        if alternate_usable > usable {
                            table = Some(alternate);
                            names_at = alternate_at;
                        }
                    }
                }
            }
            table.ok_or_else(|| {
                LucaError::Invalid("package name table starts past the data area".to_string())
            })?
        } else {
            (None, vec![None; count], names_at)
        };

        // The block is not at a fixed place across packages, so its bytes are
        // only kept when a layout position explains them exactly.
        let unknown_at = if unknown_len == 0 {
            None
        } else if names_at == index_end + unknown_len {
            Some(index_end)
        } else if names_end + unknown_len == u64::from(header.data_offset) {
            Some(names_end)
        } else if index_end + unknown_len == names_at {
            Some(index_end)
        } else {
            None
        };
        let unknown = match unknown_at {
            Some(at) => {
                let mut bytes = vec![0u8; unknown_len as usize];
                reader.seek(SeekFrom::Start(at))?;
                reader.read_exact(&mut bytes)?;
                Some(bytes)
            }
            None => None,
        };

        let block = header.block_size as u64;
        let entries = offsets
            .into_iter()
            .zip(lengths)
            .zip(names)
            .enumerate()
            .map(|(i, ((offset, length), name))| PakEntryMeta {
                index: i as u32,
                id: header.id_start.wrapping_add(i as u32),
                name,
                offset: u64::from(offset) * block,
                length,
            })
            .collect();

        Ok(Self {
            header,
            entries,
            pre: pre_words,
            metadata,
            subdir,
            names_end,
            unknown,
        })
    }
}

fn read_name<R: Read>(reader: &mut R) -> Result<Option<String>, LucaError> {
    let mut bytes = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match reader.read_exact(&mut byte) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => {
                return Err(LucaError::Invalid(
                    "name table ends before the last name".to_string(),
                ));
            }
            Err(error) => return Err(error.into()),
        }
        if byte[0] == 0 {
            break;
        }
        if bytes.len() == MAX_NAME_LEN {
            return Err(LucaError::Invalid(format!(
                "name exceeds {MAX_NAME_LEN} bytes"
            )));
        }
        bytes.push(byte[0]);
    }
    Ok(String::from_utf8(bytes).ok())
}

/// Optional subdirectory name, entry names and the byte after the last name.
type NameTable = (Option<String>, Vec<Option<String>>, u64);

/// Read one name table at `at`, returning its optional subdirectory name,
/// entries and the byte after the last name.
fn read_name_table<R: Read + Seek>(
    reader: &mut R,
    header: &PakHeader,
    count: usize,
    at: u64,
) -> Result<Option<NameTable>, LucaError> {
    if at > u64::from(header.data_offset) {
        return Ok(None);
    }
    reader.seek(SeekFrom::Start(at))?;
    let subdir = if header.subdir_offset != 0 {
        read_name(reader)?
    } else {
        None
    };
    let mut names = Vec::with_capacity(count);
    for _ in 0..count {
        names.push(read_name(reader)?);
    }
    let end = if count == 0 {
        at + subdir.as_ref().map_or(0, |name| name.len() as u64 + 1)
    } else {
        reader.stream_position()?
    };
    Ok(Some((subdir, names, end)))
}

fn usable_names(names: &[Option<String>]) -> usize {
    names
        .iter()
        .filter(|name| name.as_ref().is_some_and(|name| !name.is_empty()))
        .count()
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read};

    use super::*;
    use crate::fixtures::{PakEntry, PakPlan, build_pak};

    fn index_of(plan: &PakPlan) -> PakIndex {
        index_bytes(&build_pak(plan))
    }

    fn index_bytes(bytes: &[u8]) -> PakIndex {
        let mut reader = Cursor::new(bytes);
        let mut header_bytes = [0u8; HEADER_LEN];
        reader.read_exact(&mut header_bytes).expect("header");
        let header = PakHeader::parse(&header_bytes).expect("parses");
        PakIndex::read(&mut reader, header).expect("index")
    }

    #[test]
    fn names_are_utf8_and_offsets_align() {
        let plan = PakPlan {
            flags: 0x080b_0601,
            block_size: 1,
            id_start: 0,
            subdir: Some("シナリオ".to_string()),
            entries: vec![
                PakEntry::new("背景_01", b"CZ4\0".to_vec()),
                PakEntry::new("音声_02", b"OggS".to_vec()),
            ],
        };
        let index = index_of(&plan);

        assert_eq!(index.subdir.as_deref(), Some("シナリオ"));
        assert_eq!(index.pre.len(), 2);
        let names: Vec<_> = index.entries.iter().map(|entry| entry.name.as_deref()).collect();
        assert_eq!(names, [Some("背景_01"), Some("音声_02")]);

        let index_end = HEADER_LEN + 2 * 4 + 2 * INDEX_STRIDE;
        let names_len = "シナリオ".len() + 1 + "背景_01".len() + 1 + "音声_02".len() + 1;
        assert_eq!(index.names_end as usize, index_end + names_len);

        let unknown = index.unknown.as_deref().expect("block directly after the names");
        assert_eq!(unknown.len(), 2 * UNKNOWN_STRIDE);

        let data_offset = index.names_end as usize + unknown.len();
        let mut expected = data_offset;
        for (entry, plan_entry) in index.entries.iter().zip(&plan.entries) {
            assert_eq!(entry.offset as usize, expected);
            expected += plan_entry.data.len();
        }
    }

    #[test]
    fn index_entries_land_on_block_offsets() {
        let plan = PakPlan {
            flags: 0x080b_0401,
            block_size: 512,
            id_start: 10,
            subdir: Some("scene".to_string()),
            entries: vec![
                PakEntry::new("alpha", vec![1u8; 600]),
                PakEntry::new("beta", vec![2u8; 10]),
                PakEntry::new("empty", Vec::new()),
            ],
        };
        let index = index_of(&plan);

        assert_eq!(index.entries.len(), 3);
        for (i, entry) in index.entries.iter().enumerate() {
            assert_eq!(entry.index, i as u32);
            assert_eq!(entry.id, 10 + i as u32);
            assert_eq!(entry.name.as_deref(), Some(plan.entries[i].name.as_str()));
            assert_eq!(entry.length as usize, plan.entries[i].data.len());
            assert_eq!(entry.offset % 512, 0);
        }
        assert!(index.entries[1].offset > index.entries[0].offset);
    }

    #[test]
    fn invalid_utf8_name_stays_none() {
        let plan = PakPlan {
            flags: 0x080b_0401,
            block_size: 512,
            id_start: 0,
            subdir: None,
            entries: vec![PakEntry::new("valid", b"CZ4\0".to_vec())],
        };
        let mut bytes = build_pak(&plan);

        let header = PakHeader::parse(&bytes).expect("header");
        let name_at = HEADER_LEN + 2 * 4 + 8;
        bytes[name_at] = 0xff;

        let mut reader = Cursor::new(bytes);
        let index = PakIndex::read(&mut reader, header).expect("index");
        assert_eq!(index.entries[0].name, None);
    }

    /// Name-table bounds come from the pre-data words, and the optional block
    /// may sit before or after the names. Both placements must resolve the
    /// same entries while reporting the layout that the bytes actually hold.
    #[test]
    fn pre_words_locate_the_name_table_under_both_block_placements() {
        use crate::fixtures::{PAK_VARIANTS_UNSEEN, UnknownBlockPlacement, build_pak_with};

        for flags in PAK_VARIANTS_UNSEEN {
            for subdir in [None, Some("sub".to_string())] {
                let plan = PakPlan {
                    flags,
                    block_size: 1,
                    id_start: 3,
                    subdir: subdir.clone(),
                    entries: vec![
                        PakEntry::new("alpha", b"CZ1\0".to_vec()),
                        PakEntry::new("beta", vec![1u8; 16]),
                        PakEntry::new("gamma", b"OggS".to_vec()),
                    ],
                };
                let after = index_bytes(&build_pak_with(&plan, UnknownBlockPlacement::AfterNames));
                let before =
                    index_bytes(&build_pak_with(&plan, UnknownBlockPlacement::BeforeNames));

                let names_len: usize = subdir.as_ref().map_or(0, |name| name.len() + 1)
                    + plan.entries.iter().map(|entry| entry.name.len() + 1).sum::<usize>();
                let subdir_len = subdir.as_ref().map_or(0, |name| name.len() + 1);
                let unknown_len = plan.entries.len() * UNKNOWN_STRIDE;

                for index in [&after, &before] {
                    let names: Vec<_> = index
                        .entries
                        .iter()
                        .map(|entry| entry.name.as_deref())
                        .collect();
                    assert_eq!(
                        names,
                        [Some("alpha"), Some("beta"), Some("gamma")],
                        "flags {flags:#010x}"
                    );
                    assert_eq!(index.entries[0].id, 3);
                    assert_eq!(index.subdir, subdir);
                    assert_eq!(
                        index.pre.len(),
                        crate::pak::pre_count(flags).expect("recorded flags") as usize
                    );

                    let names_at = index.names_end - names_len as u64;
                    if index.pre.len() == 1 {
                        assert_eq!(u64::from(index.pre[0]), names_at);
                    } else {
                        assert_eq!(u64::from(index.pre[0]), index.names_end);
                        assert_eq!(
                            u64::from(index.pre[index.pre.len() - 1]),
                            names_at + subdir_len as u64
                        );
                    }
                }

                assert_eq!(before.names_end, after.names_end + unknown_len as u64);
                assert_eq!(after.unknown.as_ref().map(Vec::len), Some(unknown_len));
                assert_eq!(before.unknown.as_ref().map(Vec::len), Some(unknown_len));
            }
        }
    }

    /// Header facts for unseen flag words must be read from the bytes: a
    /// hardcoded expectation would miss the pre-word count, block size, id
    /// base or subdirectory carried by each package.
    #[test]
    fn new_reference_facts_are_measured_not_assumed() {
        let variants: [(u32, usize); 4] = [
            (0x0000_0600, 1),
            (0x0103_0702, 4),
            (0x0201_0701, 2),
            (0x0400_0603, 5),
        ];
        for (flags, pre_count) in variants {
            for (entries, subdir, block_size, id_start) in [
                (1usize, None, 2048u32, 0u32),
                (2, Some("sub"), 4096, 7),
            ] {
                let plan = PakPlan {
                    flags,
                    block_size,
                    id_start,
                    subdir: subdir.map(str::to_string),
                    entries: (0..entries)
                        .map(|i| PakEntry::new(format!("name{i}"), vec![i as u8 + 1; 4 + i]))
                        .collect(),
                };
                let bytes = build_pak(&plan);
                let mut reader = Cursor::new(bytes.as_slice());
                let header = PakHeader::parse(&bytes[..HEADER_LEN]).expect("header parses");
                let index = PakIndex::read(&mut reader, header).expect("index reads");

                assert_eq!(header.flags, flags);
                assert_eq!(header.pre_count(), Some(pre_count as u32));
                assert_eq!(index.pre.len(), pre_count);
                assert_eq!(header.block_size, block_size);
                assert_eq!(header.id_start, id_start);
                assert_eq!(index.entries.len(), entries);
                assert_eq!(index.subdir, subdir.map(str::to_string));
                for (entry, plan_entry) in index.entries.iter().zip(&plan.entries) {
                    assert_eq!(entry.name.as_deref(), Some(plan_entry.name.as_str()));
                    assert_eq!(entry.length as usize, plan_entry.data.len());
                    assert_eq!(entry.offset % u64::from(block_size), 0);
                }
                assert_eq!(index.entries[0].offset, u64::from(header.data_offset));
                assert_eq!(index.entries[0].id, id_start);
            }
        }
    }
}
