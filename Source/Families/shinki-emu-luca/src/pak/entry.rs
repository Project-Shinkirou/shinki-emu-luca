//! Package handle: the index stays in memory, entry payloads are read on
//! demand.

use std::borrow::Cow;
use std::cell::RefCell;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use crate::error::LucaError;

use super::header::{HEADER_LEN, PakHeader};
use super::index::{PakEntryMeta, PakIndex, PakMetaField};

/// An opened package.
///
/// Opening reads the header, the index and the name table and nothing else, so
/// a package whose entries total gigabytes costs the same as an empty one.
/// `R` stays behind a [`RefCell`] because reading an entry needs `&mut` for
/// seeking while the public API hands out `&self` shares.
pub struct Pak<R> {
    reader: RefCell<R>,
    index: PakIndex,
    len: u64,
}

impl Pak<File> {
    /// Open a package from disk.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, LucaError> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Self::from_reader(file, len)
    }
}

impl<R: Read + Seek> Pak<R> {
    /// Open a package from any seekable reader of known length.
    pub fn from_reader(mut reader: R, len: u64) -> Result<Self, LucaError> {
        reader.seek(SeekFrom::Start(0))?;

        let mut header_bytes = [0u8; HEADER_LEN];
        reader.read_exact(&mut header_bytes)?;
        let header = PakHeader::parse(&header_bytes)?;
        let end = u64::from(header.data_offset);
        if end < HEADER_LEN as u64 || (len != 0 && end > len) {
            return Err(LucaError::Invalid("package index exceeds file".into()));
        }
        // A name table can contain hundreds of thousands of bytes. Buffer
        // exactly the pre-payload area, keeping the original reader for
        // random access. Large indexes can still use the streaming parser.
        let index = if end <= 16 * 1024 * 1024 {
            let mut bytes = vec![0; end as usize];
            bytes[..HEADER_LEN].copy_from_slice(&header_bytes);
            reader.read_exact(&mut bytes[HEADER_LEN..])?;
            PakIndex::read(&mut io::Cursor::new(bytes), header)?
        } else {
            PakIndex::read(&mut reader, header)?
        };

        Ok(Self {
            reader: RefCell::new(reader),
            index,
            len,
        })
    }

    pub fn header(&self) -> &PakHeader {
        &self.index.header
    }

    pub fn index(&self) -> &PakIndex {
        &self.index
    }

    pub fn entry_count(&self) -> usize {
        self.index.entries.len()
    }

    pub fn entry_meta(&self, index: usize) -> Option<&PakEntryMeta> {
        self.index.entries.get(index)
    }

    /// Name of one entry, or `None` when the table is absent or the bytes are
    /// not UTF-8.
    pub fn entry_name(&self, index: usize) -> Option<&str> {
        self.entry_meta(index)?.name.as_deref()
    }

    /// Directory name stored at `subdir_offset`.
    pub fn subdir(&self) -> Option<&str> {
        self.index.subdir.as_deref()
    }

    /// The `flags & 7` words between the header and the entry index.
    pub fn pre(&self) -> &[u32] {
        &self.index.pre
    }

    /// Metadata field descriptors parsed from the header pre-data area.
    pub fn metadata_fields(&self) -> &[PakMetaField] {
        &self.index.metadata
    }

    /// Read a metadata array from the pre-payload region.
    ///
    /// The range must stay inside both the package and the header's data
    /// offset; anything else is a corrupt descriptor and returns
    /// [`LucaError::Invalid`].
    pub fn read_metadata_bytes(&self, offset: u32, buffer: &mut [u8]) -> Result<(), LucaError> {
        let start = u64::from(offset);
        let end = start
            .checked_add(buffer.len() as u64)
            .ok_or_else(|| LucaError::Invalid("metadata range overflows".to_string()))?;
        let data_offset = u64::from(self.index.header.data_offset);
        if start < HEADER_LEN as u64 || end > self.len || end > data_offset {
            return Err(LucaError::Invalid(format!(
                "metadata range {start}..{end} is outside the header region"
            )));
        }
        let mut reader = self.reader.borrow_mut();
        reader.seek(SeekFrom::Start(start))?;
        reader.read_exact(buffer)?;
        Ok(())
    }

    /// Byte after the last name.
    pub fn names_end(&self) -> u64 {
        self.index.names_end
    }

    /// The per-entry unknown bytes, when their position follows exactly.
    pub fn unknown(&self) -> Option<&[u8]> {
        self.index.unknown.as_deref()
    }

    /// Read one entry's bytes.
    ///
    /// The result is always owned: no payload is retained between calls, so a
    /// caller decides how long decoded data lives. A zero-length entry is not
    /// readable; it keeps its index slot so later entries do not shift.
    pub fn entry_bytes(&self, index: usize) -> Result<Cow<'_, [u8]>, LucaError> {
        let entry = self.entry_meta(index).ok_or(LucaError::NotFound)?;
        if entry.length == 0 {
            return Err(LucaError::EmptyEntry);
        }
        let mut body = Vec::with_capacity(entry.length as usize);
        self.entry_reader(index)?.read_to_end(&mut body)?;
        Ok(Cow::Owned(body))
    }

    /// A reader scoped to one entry, positioned at its first byte.
    ///
    /// An entry that extends past the end of the package is rejected instead of
    /// returning short data, so a truncated file cannot masquerade as a valid
    /// entry. A zero-length entry has no readable range and reports
    /// [`LucaError::EmptyEntry`].
    pub fn entry_reader(&self, index: usize) -> Result<EntryReader<'_, R>, LucaError> {
        let entry = self.entry_meta(index).ok_or(LucaError::NotFound)?;
        if entry.length == 0 {
            return Err(LucaError::EmptyEntry);
        }
        let len = u64::from(entry.length);
        let end = entry.offset.checked_add(len).ok_or_else(|| {
            LucaError::Invalid(format!("entry {index} offset {} overflows", entry.offset))
        })?;
        if end > self.len {
            return Err(LucaError::Invalid(format!(
                "entry {index} needs {end} bytes but the package holds {}",
                self.len
            )));
        }
        Ok(EntryReader {
            reader: &self.reader,
            base: entry.offset,
            pos: 0,
            len,
        })
    }
}

/// A `Read + Seek` view of one entry, with positions relative to its start.
pub struct EntryReader<'a, R> {
    reader: &'a RefCell<R>,
    base: u64,
    pos: u64,
    len: u64,
}

impl<R: Read + Seek> EntryReader<'_, R> {
    fn absolute(&mut self, at: u64) -> io::Result<u64> {
        let mut reader = self.reader.borrow_mut();
        reader.seek(SeekFrom::Start(self.base + at))
    }
}

impl<R: Read + Seek> Read for EntryReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let remaining = self.len - self.pos;
        if remaining == 0 || buf.is_empty() {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(remaining) as usize;
        self.absolute(self.pos)?;
        let read = self.reader.borrow_mut().read(&mut buf[..want])?;
        self.pos += read as u64;
        Ok(read)
    }
}

impl<R: Read + Seek> Seek for EntryReader<'_, R> {
    /// Seeks past the entry are clamped to its end, so a decoder that overshoots
    /// reads EOF instead of bytes belonging to the next entry.
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let target = match pos {
            SeekFrom::Start(at) => i128::from(at),
            SeekFrom::Current(delta) => i128::from(self.pos) + i128::from(delta),
            SeekFrom::End(delta) => i128::from(self.len) + i128::from(delta),
        };
        if target < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "entry reader cannot seek before its start",
            ));
        }
        self.pos = u64::try_from(target)
            .unwrap_or(u64::MAX)
            .min(self.len);
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io::Cursor;
    use std::rc::Rc;

    use super::*;
    use crate::fixtures::{PakEntry, PakPlan, build_pak};

    fn plan() -> PakPlan {
        PakPlan {
            flags: 0x080b_0401,
            block_size: 512,
            id_start: 7,
            subdir: Some("scene".to_string()),
            entries: vec![
                PakEntry::new("alpha", b"CZ4\0head".to_vec()),
                PakEntry::new("beta", b"abcdef".to_vec()),
                PakEntry::new("empty", Vec::new()),
            ],
        }
    }

    /// Cursor that reports how much it was asked to read and how far it got.
    struct CountingReader {
        inner: Cursor<Vec<u8>>,
        read: Rc<Cell<u64>>,
        end: Rc<Cell<u64>>,
    }

    impl Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let read = self.inner.read(buf)?;
            self.read.set(self.read.get() + read as u64);
            let end = self.inner.position();
            if end > self.end.get() {
                self.end.set(end);
            }
            Ok(read)
        }
    }

    impl Seek for CountingReader {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    #[test]
    fn open_does_not_read_entry_data() {
        let mut plan = plan();
        plan.entries[2].data = vec![0xABu8; 4 * 1024 * 1024];
        let bytes = build_pak(&plan);
        let data_offset = PakHeader::parse(&bytes).expect("header").data_offset as u64;

        let read = Rc::new(Cell::new(0u64));
        let end = Rc::new(Cell::new(0u64));
        let reader = CountingReader {
            inner: Cursor::new(bytes.clone()),
            read: Rc::clone(&read),
            end: Rc::clone(&end),
        };
        let pak = Pak::from_reader(reader, bytes.len() as u64).expect("opens");

        assert_eq!(pak.entry_count(), plan.entries.len());
        assert!(
            end.get() <= data_offset,
            "opening read up to {} but payload starts at {data_offset}",
            end.get()
        );
        assert!(
            read.get() <= data_offset,
            "opening read {} bytes, payload starts at {data_offset}",
            read.get()
        );
    }

    #[test]
    fn entry_reads_match_the_index() {
        let bytes = build_pak(&plan());
        let pak = Pak::from_reader(Cursor::new(bytes), 0).expect("index only");

        // The reader above had no length, so entries are rejected; reopen with
        // the real length for the payload assertions.
        assert!(pak.entry_bytes(0).is_err());

        let bytes_len = build_pak(&plan()).len() as u64;
        let pak = Pak::from_reader(Cursor::new(build_pak(&plan())), bytes_len).expect("opens");

        assert_eq!(&*pak.entry_bytes(0).expect("alpha"), b"CZ4\0head");
        assert_eq!(&*pak.entry_bytes(1).expect("beta"), b"abcdef");
        assert!(matches!(pak.entry_bytes(2), Err(LucaError::EmptyEntry)));

        let mut reader = pak.entry_reader(1).expect("beta reader");
        reader.seek(SeekFrom::Start(2)).expect("seek");
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).expect("read");
        assert_eq!(rest, b"cdef");

        reader.seek(SeekFrom::End(-2)).expect("from end");
        let mut tail = Vec::new();
        reader.read_to_end(&mut tail).expect("read");
        assert_eq!(tail, b"ef");

        // Seeking past the end clamps and reads EOF rather than the next entry.
        assert_eq!(reader.seek(SeekFrom::Start(99)).expect("clamped"), 6);
        let mut none = Vec::new();
        reader.read_to_end(&mut none).expect("read");
        assert!(none.is_empty());
    }

    #[test]
    fn missing_index_is_not_found() {
        let bytes = build_pak(&plan());
        let len = bytes.len() as u64;
        let pak = Pak::from_reader(Cursor::new(bytes), len).expect("opens");

        assert!(matches!(pak.entry_bytes(3), Err(LucaError::NotFound)));
        assert!(matches!(pak.entry_reader(3).map(|_| ()), Err(LucaError::NotFound)));
        assert!(pak.entry_meta(3).is_none());
    }

    #[test]
    fn zero_length_entries_do_not_shift_offsets() {
        let plan = PakPlan {
            flags: 0x080b_0601,
            block_size: 256,
            id_start: 0,
            subdir: None,
            entries: vec![
                PakEntry::new("first", Vec::new()),
                PakEntry::new("second", b"CZ4\0body".to_vec()),
                PakEntry::new("third", Vec::new()),
                PakEntry::new("fourth", b"OggS".to_vec()),
            ],
        };
        let bytes = build_pak(&plan);
        let len = bytes.len() as u64;
        let pak = Pak::from_reader(Cursor::new(bytes), len).expect("zero-length entries never block opening");

        assert_eq!(pak.entry_count(), 4);
        assert_eq!(&*pak.entry_bytes(1).expect("second"), b"CZ4\0body");
        assert_eq!(&*pak.entry_bytes(3).expect("fourth"), b"OggS");
        assert!(matches!(pak.entry_bytes(0), Err(LucaError::EmptyEntry)));
        assert!(matches!(pak.entry_reader(2).map(|_| ()), Err(LucaError::EmptyEntry)));

        // The index keeps a slot for every entry, including the empty ones. An
        // empty entry does not advance the payload cursor, so it shares the
        // offset of the entry that follows it.
        let first = pak.entry_meta(0).expect("slot kept");
        let second = pak.entry_meta(1).expect("second");
        let fourth = pak.entry_meta(3).expect("fourth");
        assert_eq!(first.offset, second.offset);
        assert!(second.offset < fourth.offset);
    }

    #[test]
    fn truncated_entry_is_rejected() {
        let plan = PakPlan {
            flags: 0x080b_0401,
            block_size: 512,
            id_start: 0,
            subdir: None,
            entries: vec![
                PakEntry::new("head", b"CZ4\0".to_vec()),
                PakEntry::new("tail", vec![0x5Au8; 1024]),
            ],
        };
        let mut bytes = build_pak(&plan);
        bytes.truncate(bytes.len() - 200);
        let len = bytes.len() as u64;
        let pak = Pak::from_reader(Cursor::new(bytes), len).expect("opens");

        assert!(pak.entry_bytes(0).is_ok());
        let error = pak.entry_bytes(1).expect_err("entry past the end must fail");
        assert!(matches!(error, LucaError::Invalid(_)));
    }
}
