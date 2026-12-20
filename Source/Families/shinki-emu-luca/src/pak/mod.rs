//! `*.PAK` header, index, entry names and random reads.

pub mod entry;
pub mod format;
pub mod header;
pub mod index;

pub use entry::{EntryReader, Pak};
pub use format::EntryFormat;
pub use header::{
    FLAG_NAME_TABLE, FLAG_UNKNOWN_BLOCK, HEADER_LEN, INDEX_STRIDE, PakHeader, UNKNOWN_STRIDE,
    pre_count,
};
pub use index::{PakEntryMeta, PakIndex, PakMetaField};
