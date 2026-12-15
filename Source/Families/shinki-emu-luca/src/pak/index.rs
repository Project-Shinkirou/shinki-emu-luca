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

impl PakIndex {
    /// Read the index and the name table without touching entry payloads.
    ///
    /// The name table starts at `subdir_offset` when that field is set, and
    /// directly after the index otherwise; the recorded packages agree on both
    /// cases.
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
        reader.seek(SeekFrom::Start(HEADER_LEN as u64))?;

        let mut pre_words = Vec::with_capacity(pre as usize);
        let mut word = [0u8; 4];
        for _ in 0..pre {
            reader.read_exact(&mut word)?;
            pre_words.push(u32::from_le_bytes(word));
        }

        reader.seek(SeekFrom::Start(index_at as u64))?;

        let mut offsets = Vec::with_capacity(count);
        let mut lengths = Vec::with_capacity(count);
        let mut pair = [0u8; INDEX_STRIDE];
        for _ in 0..count {
            reader.read_exact(&mut pair)?;
            offsets.push(u32::from_le_bytes([pair[0], pair[1], pair[2], pair[3]]));
            lengths.push(u32::from_le_bytes([pair[4], pair[5], pair[6], pair[7]]));
        }

        let names_at = if header.subdir_offset != 0 {
            header.subdir_offset as u64
        } else {
            (index_at + count * INDEX_STRIDE) as u64
        };

        let (subdir, names, names_end) = if header.has_name_table() {
            reader.seek(SeekFrom::Start(names_at))?;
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
                names_at + subdir.as_ref().map_or(0, |name| name.len() as u64 + 1)
            } else {
                reader.stream_position()?
            };
            (subdir, names, end)
        } else {
            (None, vec![None; count], names_at)
        };

        // The block is not at a fixed place across packages, so its bytes are
        // only kept when a layout position explains them exactly.
        let unknown_len = if header.has_unknown_block() {
            (count * UNKNOWN_STRIDE) as u64
        } else {
            0
        };
        let index_end = (index_at + count * INDEX_STRIDE) as u64;
        let unknown_at = if unknown_len == 0 {
            None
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

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read};

    use super::*;
    use crate::fixtures::{PakEntry, PakPlan, build_pak};

    fn index_of(plan: &PakPlan) -> PakIndex {
        let bytes = build_pak(plan);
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
}
