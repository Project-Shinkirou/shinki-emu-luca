//! Read-only forensics for the original save, configuration and system files.
//!
//! Every parser takes a bounded byte slice and reports numeric layout facts
//! without writing to the source or interpreting fields whose meaning is not
//! recorded in `tasks/LUCA-SPEC.md`. The probe discovers files below the given
//! paths in a deterministic order. Directory depth, entry count and file size
//! are bounded so damaged or unexpected trees cannot expand the scan.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use flate2::{Compression, Decompress, FlushDecompress, Status};
use serde::{Deserialize, Serialize};

use crate::error::LucaError;
use crate::profile::ResourceIndex;
use crate::scene::Canvas;
use crate::vm::state::TEXT_SLOTS;

pub const SAVEDATA_MAGIC: &[u8; 9] = b"SAVEDATA\0";
pub const LZW_TAG: &[u8; 4] = b"LZW\0";
pub const RAW_TAG: [u8; 4] = [0, 0, 0, 0];
pub const SAVEDATA_HEADER_LEN: usize = 25;
pub const INFO_FILE_LEN: usize = 1300;
pub const INFO_DECLARED_LEN: u32 = 1296;
pub const INFO_TEXT_FIELD_LENS: [usize; 3] = [128, 128, 1024];
pub const INFO_TRAILER_LEN: usize = 16;
/// Extended (version 2) `.info` record: 8-byte XXH64 digest, u32 declared
/// length, u16 group count, then `1 + 2 * groups` size-prefixed text fields,
/// the 16-byte time tail and a u32 format version.
pub const EXTENDED_INFO_FILE_LEN: usize = 3632;
pub const EXTENDED_INFO_HASH_LEN: usize = 8;
pub const EXTENDED_INFO_HEADER_LEN: usize = 14;
pub const EXTENDED_INFO_TAIL_LEN: usize = 20;
pub const EXTENDED_INFO_VERSION: u32 = 2;
/// KiriKiri-style `.ksd` system data: 5-byte magic, u64 compressed length,
/// u64 decoded length and a zlib stream.
pub const KSD_MAGIC: [u8; 5] = [0xFE, 0xFE, 0x02, 0xFF, 0xFE];
pub const KSD_HEADER_LEN: usize = 21;
pub const MAX_KSD_RAW_BYTES: usize = 32 * 1024 * 1024;
pub const BITMAP_FILE_HEADER_LEN: usize = 14;
pub const BITMAP_INFO_HEADER_LEN: usize = 40;
pub const BITMAP_PIXEL_OFFSET_MIN: usize = BITMAP_FILE_HEADER_LEN + BITMAP_INFO_HEADER_LEN;
pub const BITMAP_BIT_DEPTH: u16 = 24;
pub const MAX_BITMAP_DIMENSION: u32 = 4096;
pub const MAX_NATIVE_FILE_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_DECOMPRESSED_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_LZW_BLOCKS: usize = 1024;
pub const MAX_LZW_DICTIONARY_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_NATIVE_SCAN_DEPTH: usize = 8;
pub const MAX_NATIVE_SCAN_ENTRIES: usize = 512;
pub const NATIVE_THUMBNAIL_WIDTH: u32 = 328;
pub const NATIVE_THUMBNAIL_HEIGHT: u32 = 184;
/// Recorded thumbnail dimensions of the extended (v2) generation.
pub const NATIVE_THUMBNAIL_WIDTH_V2: u32 = 320;
pub const NATIVE_THUMBNAIL_HEIGHT_V2: u32 = 180;
pub const NATIVE_IDAT_CHUNK_BYTES: usize = 8192;
pub const MAX_NATIVE_SLOT: u32 = 999_999;
/// Slot number recorded for the system/Clear data files (`data000.*`).
pub const SYSTEM_SLOT: u32 = 0;
/// First slot number in the auxiliary band that includes auto/quick slots.
pub const AUXILIARY_SLOT_BASE: u32 = 200;
const MAX_LZW_DICTIONARY_CODE: u32 = u16::MAX as u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeIssueKind {
    Truncated,
    BadMagic,
    UnknownCompression,
    BadLength,
    DigestMismatch,
    BadCode,
    InvalidText,
    InvalidPng,
    InvalidBitmap,
    InvalidKsd,
    InvalidConfig,
    Unsupported,
    UnknownFile,
    MissingContainer,
}

impl NativeIssueKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Truncated => "truncated",
            Self::BadMagic => "bad_magic",
            Self::UnknownCompression => "unknown_compression",
            Self::BadLength => "bad_length",
            Self::DigestMismatch => "digest_mismatch",
            Self::BadCode => "bad_code",
            Self::InvalidText => "invalid_text",
            Self::InvalidPng => "invalid_png",
            Self::InvalidBitmap => "invalid_bitmap",
            Self::InvalidKsd => "invalid_ksd",
            Self::InvalidConfig => "invalid_config",
            Self::Unsupported => "unsupported",
            Self::UnknownFile => "unknown_file",
            Self::MissingContainer => "missing_container",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeIssue {
    pub kind: NativeIssueKind,
    pub detail: String,
}

impl NativeIssue {
    fn new(kind: NativeIssueKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for NativeIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind.label(), self.detail)
    }
}

/// Display order and framing constants of the original slot body records.
pub const NATIVE_BODY_SEGMENTS: usize = 10;
/// NUL-terminated UTF-16 slots preceding the script position in the extended
/// (XXH64) main record.
pub const NATIVE_BODY_SCRIPT_STRINGS: usize = 21;
/// Byte offset of those UTF-16 slots from the start of the extended payload.
pub const NATIVE_BODY_SCRIPT_STRINGS_OFFSET: usize = 0x9a2;
/// Marker byte immediately after the verified script fields.
pub const NATIVE_BODY_SCRIPT_MARKER: u8 = 8;
/// Number of verified semantic fields decoded by this layer (script entry and
/// script byte offset).
pub const NATIVE_BODY_VERIFIED_FIELDS: usize = 2;
/// Record layout sizes observed in readable slots of the version-1 variant:
/// main record total length, one initial history record length and its count.
pub const NATIVE_BODY_MD5_MAIN_RECORD_LEN: usize = 607;
pub const NATIVE_BODY_MD5_HISTORY_RECORD_LEN: usize = 332;
pub const NATIVE_BODY_MD5_HISTORY_RECORDS: usize = 1;
/// UTF-16 string table entries present in the version-1 record prefix.
pub const NATIVE_BODY_MD5_SCRIPT_STRINGS: usize = 4;
/// Payload bytes of the verified version-1 main record prefix (counts,
/// strings, script position, packed fields and the first flag byte).
pub const NATIVE_BODY_MD5_MAIN_PREFIX_LEN: usize = 67;
/// Payload bytes of a version-1 history/queue record prefix. The record parser
/// stops before the packed flag block in those embedded state records.
pub const NATIVE_BODY_MD5_HISTORY_PREFIX_LEN: usize = 64;
/// Slot body version text recorded by readable slots of the version-2 variant.
pub const NATIVE_BODY_XXH_VERSION_TEXT: &[u8] = b"2.3.2.1";
/// Zero padding reserved after the script fields inside the version-2 main
/// record, matching the largest recorded main tail after the script fields.
pub const NATIVE_BODY_XXH_MAIN_TAIL_LEN: usize = 1905;
/// Queue records recorded by the version-2 new-game layout.
pub const NATIVE_BODY_XXH_QUEUE_RECORD_LEN: usize = 3924;
pub const NATIVE_BODY_XXH_QUEUE_RECORDS: usize = 2;
/// First string-variable id stored by the extended body string table.
pub const NATIVE_BODY_STRING_VAR_BASE: u16 = 0x65;
/// Recorded size of one extended scene layer slot.
pub const NATIVE_BODY_LAYER_RECORD_LEN: usize = 0x9c;
const NATIVE_BODY_LAYER_ROWS: usize = 8;
const NATIVE_BODY_LAYER_COLUMNS: usize = 10;
const NATIVE_BODY_LAYER_SLOTS: usize = NATIVE_BODY_LAYER_ROWS * NATIVE_BODY_LAYER_COLUMNS;
const NATIVE_BODY_FRAME_LEN: usize = 19;
pub const NATIVE_BODY_FRAME_SLOTS: usize = 8;
const NATIVE_BODY_SCENE_SLOT_LEN: usize = 0x60;
const MAX_NATIVE_BODY_STRING_BYTES: usize = 8192;
/// Verified script location carried by a core snapshot and the native body.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeScriptPosition {
    pub script_slot: u32,
    pub script_offset: u32,
}
const NATIVE_BODY_XXH_VERSION: &[u8] = NATIVE_BODY_XXH_VERSION_TEXT;

/// One active scene layer restored from an extended body. Only the fields
/// whose slot offsets are validated against the reference scripts are decoded;
/// every other layer byte stays untouched in the saved body.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NativeBodyLayer {
    /// Low scene-slot coordinate (the layer handle's low byte).
    pub low: u8,
    /// High scene-slot coordinate (the layer handle's high byte).
    pub high: u8,
    pub image: u16,
    pub position: [f32; 2],
    pub scale: [f32; 2],
    pub opacity: f32,
}

impl Eq for NativeBodyLayer {}

/// A-variant script variable bank sizes read from the package `_varnum`
/// table. The ten body segments are sized from these counts; zero bank counts
/// mean the corresponding segment is omitted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeVarCounts {
    /// Segment 3: signed 8-bit variables (ids 6001..).
    pub byte_vars: u16,
    /// Segment 2: signed 16-bit variables (ids 8001..).
    pub short_vars: u16,
    /// Segment 1: 32-bit variables (ids 10001..).
    pub int_vars: u16,
    /// Segment 6: 1-bit flags (ids 1..).
    pub flag_vars: u16,
    /// Segment 5: 2-bit variables (ids 2001..).
    pub two_bit_vars: u16,
    /// Segment 4: 4-bit variables (ids 4001..).
    pub four_bit_vars: u16,
    /// Segment 7: 32-byte array records (ids 20001..).
    pub array_records: u16,
    /// Segment 8: 1-bit flags (ids 26001..).
    pub high_flag_vars: u16,
    /// Segment 9: 8-bit variables (ids 28001..).
    pub high_byte_vars: u16,
    /// Segment 10: unsigned 16-bit variables (ids 30001..).
    pub high_u16_vars: u16,
}

/// One serialized A/GOSUB-FARCALL return-stack frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeBodyFrame {
    pub slot: u16,
    pub aux: u16,
    pub offset: u32,
    pub build_time: u32,
    pub handle: u64,
}

/// One serialized A local string-reference pair (ordered by variable id).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeBodyPair {
    pub script_slot: u16,
    pub text_id: u16,
}

/// One A after-layer scene-object record. Only the leading u24 script-buffer
/// offset is interpreted by the loader; the remaining six bytes are preserved
/// because their runtime object mapping is still open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AExtendedSceneObject {
    pub script_offset: u32,
    pub trailing: [u8; 6],
}

/// Typed structural view of the A after-layer tail. It exposes the byte
/// boundaries proven by the loader (`0x14021FF70`) while preserving every
/// unmapped record and the post-handle tail verbatim for overwrite.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AExtendedTail {
    pub scene_prefix: [u8; 5],
    pub scene_objects: Vec<AExtendedSceneObject>,
    pub state_726: u8,
    pub state_flags: u8,
    pub state_1794: u8,
    pub entries: Vec<[u8; 5]>,
    pub state_fields: [u8; 7],
    pub build_time: u32,
    pub script_handle: u64,
    pub trailing: Vec<u8>,
}

/// Typed structural view of the A main-record history/queue trailer. Records
/// are validated as length-prefixed self-describing slices; their inner
/// snapshot payloads are not interpreted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AHistoryQueueTrailer {
    pub history_record_lengths: Vec<u16>,
    pub queue_record_lengths: Vec<u16>,
}

/// Optional tables and derived values passed into the native body encoder.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NativeBodyTables {
    pub script_build_count: Option<u16>,
    pub script_build_time: Option<u32>,
    pub var_counts: Option<NativeVarCounts>,
    /// A-specific call depth serialized after the frame block.
    pub script_array_index: Option<u16>,
    /// A-specific tail script handle (`state+0x2458`).
    pub script_handle: Option<u64>,
    /// A-specific eight caller frame slots. Unused slots are zero.
    pub script_frames: Option<[NativeBodyFrame; NATIVE_BODY_FRAME_SLOTS]>,
    /// A-specific local `VARSTR` pair entries in variable-id order.
    pub script_pairs: Option<Vec<NativeBodyPair>>,
    /// A-specific post-layer tail (scene objects, entry table, state fields).
    pub script_tail: Option<Vec<u8>>,
    /// A-specific history/queue trailer after the main record.
    pub script_trailer: Option<Vec<u8>>,
}

/// Verified semantic fields decoded from an original slot body. Unknown bytes
/// stay untouched in the imported body and are counted, never interpreted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeBodyState {
    pub variant: NativeVariant,
    pub verified_fields: usize,
    pub unknown_fields: usize,
    pub unknown_bytes: usize,
    pub history_records: usize,
    pub queue_records: usize,
    pub script_slot: u32,
    pub script_offset: u32,
    /// Serialized version-1 `_build_count` match value (`state+0x1F94`).
    /// Only the Md5 body carries it; A uses the separate `_build_time` table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_build_count: Option<u16>,
    /// A-variant serialized `_build_time` value restored into `state+0x2454`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_build_time: Option<u32>,
    /// Call depth serialized after the frame slots (`state+0x3F40` depth).
    #[serde(default)]
    pub script_array_index: u16,
    /// A-variant tail script handle (`state+0x2458`), when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_handle: Option<u64>,
    /// A-variant return-stack frames in outer-to-inner order.
    #[serde(default)]
    pub script_frames: Vec<NativeBodyFrame>,
    /// A-variant local `VARSTR` pair entries in variable-id order.
    #[serde(default)]
    pub script_pairs: Vec<NativeBodyPair>,
    /// Script variable values recovered from the ten serialized banks,
    /// keyed by their engine variable id.
    #[serde(default)]
    pub script_vars: BTreeMap<u16, i32>,
    #[serde(default)]
    pub string_vars: BTreeMap<u16, [String; TEXT_SLOTS]>,
    #[serde(default)]
    pub scene_layers: Vec<NativeBodyLayer>,
    pub state_hash: u64,
}

impl NativeBodyState {
    pub fn script_position(&self) -> NativeScriptPosition {
        NativeScriptPosition {
            script_slot: self.script_slot,
            script_offset: self.script_offset,
        }
    }

    /// Serialized version-1 build count decoded from the body, when present.
    pub fn script_build_count(&self) -> Option<u16> {
        self.script_build_count
    }

    /// Serialized A-variant `_build_time` match word, when present.
    pub fn script_build_time(&self) -> Option<u32> {
        self.script_build_time
    }

    pub fn summary_line(&self) -> String {
        format!(
            "variant={} verified_fields={} unknown_fields={} unknown_bytes={} history_records={} queue_records={} script_slot={} script_offset={} state_hash={:016x}",
            self.variant.label(),
            self.verified_fields,
            self.unknown_fields,
            self.unknown_bytes,
            self.history_records,
            self.queue_records,
            self.script_slot,
            self.script_offset,
            self.state_hash
        )
    }
}

/// Aggregate decoded-body statistics over a directory import.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NativeBodySummary {
    pub slots: usize,
    pub decoded: usize,
    pub verified_fields: usize,
    pub unknown_fields: usize,
    pub unknown_bytes: usize,
    pub history_records: usize,
    pub queue_records: usize,
    pub digest: u64,
}

impl NativeBodySummary {
    pub fn summary_line(&self) -> String {
        format!(
            "slots={} decoded={} verified_fields={} unknown_fields={} unknown_bytes={} history_records={} queue_records={} digest={:016x}",
            self.slots,
            self.decoded,
            self.verified_fields,
            self.unknown_fields,
            self.unknown_bytes,
            self.history_records,
            self.queue_records,
            self.digest
        )
    }
}

fn body_read_u16(bytes: &[u8], at: usize, what: &str) -> Result<u16, NativeIssue> {
    let end = at
        .checked_add(2)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, what))?;
    let slice = bytes
        .get(at..end)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, what))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn body_read_u24(bytes: &[u8], at: usize, what: &str) -> Result<u32, NativeIssue> {
    let end = at
        .checked_add(3)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, what))?;
    let slice = bytes
        .get(at..end)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, what))?;
    Ok(u32::from(slice[0]) | (u32::from(slice[1]) << 8) | (u32::from(slice[2]) << 16))
}

fn body_read_u32(bytes: &[u8], at: usize, what: &str) -> Result<u32, NativeIssue> {
    let end = at
        .checked_add(4)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, what))?;
    let slice = bytes
        .get(at..end)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, what))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn body_read_u64(bytes: &[u8], at: usize, what: &str) -> Result<u64, NativeIssue> {
    let end = at
        .checked_add(8)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, what))?;
    let slice = bytes
        .get(at..end)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, what))?;
    Ok(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn body_state_hash(
    variant: NativeVariant,
    script_slot: u32,
    script_offset: u32,
    history_records: usize,
    queue_records: usize,
    unknown_fields: usize,
    unknown_bytes: usize,
) -> u64 {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"luca-native-body-state-v1\n");
    bytes.extend_from_slice(variant.label().as_bytes());
    bytes.push(b'\n');
    for value in [
        script_slot as u64,
        script_offset as u64,
        history_records as u64,
        queue_records as u64,
        unknown_fields as u64,
        unknown_bytes as u64,
    ] {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    fnv1a64(&bytes)
}

#[allow(clippy::too_many_arguments)]
fn finish_body_state_with_content(
    variant: NativeVariant,
    raw_len: usize,
    script_slot: u32,
    script_offset: u32,
    script_build_count: Option<u16>,
    script_build_time: Option<u32>,
    script_array_index: u16,
    script_handle: Option<u64>,
    script_frames: Vec<NativeBodyFrame>,
    script_pairs: Vec<NativeBodyPair>,
    script_vars: BTreeMap<u16, i32>,
    history_records: usize,
    queue_records: usize,
    trailing_unknown: usize,
    string_vars: BTreeMap<u16, [String; TEXT_SLOTS]>,
    scene_layers: Vec<NativeBodyLayer>,
) -> NativeBodyState {
    let unknown_fields = 1usize
        .saturating_add(history_records)
        .saturating_add(queue_records)
        .saturating_add(trailing_unknown);
    let unknown_bytes = raw_len.saturating_sub(5);
    let state_hash = body_state_hash(
        variant,
        script_slot,
        script_offset,
        history_records,
        queue_records,
        unknown_fields,
        unknown_bytes,
    );
    NativeBodyState {
        variant,
        verified_fields: NATIVE_BODY_VERIFIED_FIELDS,
        unknown_fields,
        unknown_bytes,
        history_records,
        queue_records,
        script_slot,
        script_offset,
        script_build_count,
        script_build_time,
        script_array_index,
        script_handle,
        script_frames,
        script_pairs,
        script_vars,
        string_vars,
        scene_layers,
        state_hash,
    }
}

pub fn decode_native_body(
    variant: NativeVariant,
    raw: &[u8],
) -> Result<NativeBodyState, NativeIssue> {
    match variant {
        NativeVariant::Md5 => decode_b_body(raw),
        NativeVariant::Xxh64 => decode_a_body(raw),
    }
}

pub fn encode_native_body(
    variant: NativeVariant,
    position: NativeScriptPosition,
) -> Result<Vec<u8>, NativeIssue> {
    let empty_strings = BTreeMap::new();
    encode_native_body_with_state(variant, position, &empty_strings, &[])
}

/// Encode an original slot body from the core state. The field order and
/// header strings follow the IDA-verified layouts for both executable
/// generations; fields with no core state stay deterministic zeros.
pub fn encode_native_body_with_state(
    variant: NativeVariant,
    position: NativeScriptPosition,
    string_vars: &BTreeMap<u16, [String; TEXT_SLOTS]>,
    scene_layers: &[NativeBodyLayer],
) -> Result<Vec<u8>, NativeIssue> {
    encode_native_body_with_tables(
        variant,
        position,
        NativeBodyTables::default(),
        string_vars,
        scene_layers,
        &BTreeMap::new(),
    )
}

/// Encode a native body from core state including the A variable banks and
/// serialized `_build_time` match word.
pub fn encode_native_body_with_tables(
    variant: NativeVariant,
    position: NativeScriptPosition,
    tables: NativeBodyTables,
    string_vars: &BTreeMap<u16, [String; TEXT_SLOTS]>,
    scene_layers: &[NativeBodyLayer],
    script_vars: &BTreeMap<u16, i32>,
) -> Result<Vec<u8>, NativeIssue> {
    validate_native_script_position(position)?;
    match variant {
        NativeVariant::Md5 => encode_b_body(
            position,
            tables.script_build_count,
            string_vars,
            tables.var_counts,
            script_vars,
        ),
        NativeVariant::Xxh64 => {
            encode_a_body(position, tables, string_vars, scene_layers, script_vars)
        }
    }
}

/// Read the `_build_count` table entry expected for a 1-based script package
/// slot. The version-1 loader uses it to verify `state[2021]` before it
/// restores the script instruction pointer.
pub fn script_build_count(resources: &ResourceIndex, script_slot: u32) -> Option<u16> {
    let index = script_slot.checked_sub(1)?;
    let offset = usize::try_from(index).ok()?.checked_mul(2)?;
    let bytes = special_entry_bytes(resources, "_build_count")?;
    build_count_from_bytes(&bytes, offset)
}

/// Read the A `_build_time` u32 table entry for a 1-based script package
/// slot. The table starts with a u16 header and the loader indexes from the
/// first word after it; the value is written into the extended body tail and
/// compared with `state+0x2454` on load.
pub fn script_build_time(resources: &ResourceIndex, script_slot: u32) -> Option<u32> {
    let index = script_slot.checked_sub(1)?;
    // The table starts with a u16 header; the loader points four bytes before
    // its first entry so 1-based slot 1 resolves to byte offset 2.
    let offset = usize::try_from(index)
        .ok()?
        .checked_mul(4)?
        .checked_add(2)?;
    let bytes = special_entry_bytes(resources, "_build_time")?;
    build_time_from_bytes(&bytes, offset)
}

/// Read the A script handle for a 1-based script package slot.
///
/// The original archive lookup `sub_140160420(archive, 0x0B, slot)` returns
/// the 64-bit XXH64 (seed 0) digest of the raw script package entry bytes;
/// the loader compares this value with `state+0x2458` before restoring the
/// script instruction pointer.
pub fn script_script_handle(resources: &ResourceIndex, script_slot: u32) -> Option<u64> {
    resources.script_handle(script_slot)
}

/// Read the A `_varnum` variable-bank sizes from the script package.
pub fn script_var_counts(resources: &ResourceIndex) -> Option<NativeVarCounts> {
    let bytes = special_entry_bytes(resources, "_varnum")?;
    if bytes.len() < 32 {
        return None;
    }
    let read = |index: usize| -> Option<u16> {
        let at = index.checked_mul(2)?;
        let pair = bytes.get(at..at.checked_add(2)?)?;
        Some(u16::from_le_bytes([pair[0], pair[1]]))
    };
    Some(NativeVarCounts {
        byte_vars: read(0)?,
        short_vars: read(1)?,
        int_vars: read(2)?,
        flag_vars: read(3)?,
        two_bit_vars: read(4)?,
        four_bit_vars: read(5)?,
        array_records: read(10)?,
        high_flag_vars: read(13)?,
        high_byte_vars: read(14)?,
        high_u16_vars: read(15)?,
    })
}

fn special_entry_bytes(resources: &ResourceIndex, name: &str) -> Option<Vec<u8>> {
    resources.entry_bytes(name).ok().or_else(|| {
        resources
            .package_entries()
            .into_iter()
            .find(|(_, entry)| entry == name)
            .and_then(|(package, entry)| {
                resources
                    .entry_bytes(&format!("{package}/{entry}"))
                    .ok()
            })
    })
}

fn build_count_from_bytes(bytes: &[u8], offset: usize) -> Option<u16> {
    let pair = bytes.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_le_bytes([pair[0], pair[1]]))
}

fn build_time_from_bytes(bytes: &[u8], offset: usize) -> Option<u32> {
    let word = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([word[0], word[1], word[2], word[3]]))
}

/// Whether a decoded native body satisfies the loader build-count check.
///
/// Only the version-1 (Md5) body carries a serialized `_build_count`; A's
/// Xxh64 body and slots without an expected table entry are left unchanged.
pub fn script_build_count_matches(body: &NativeBodyState, expected: Option<u16>) -> bool {
    if body.variant != NativeVariant::Md5 {
        return true;
    }
    match expected {
        Some(expected) => body.script_build_count == Some(expected),
        None => true,
    }
}

/// Whether a decoded A-variant body satisfies the loader `_build_time` check.
pub fn script_build_time_matches(body: &NativeBodyState, expected: Option<u32>) -> bool {
    if body.variant != NativeVariant::Xxh64 {
        return true;
    }
    match expected {
        Some(expected) => body.script_build_time == Some(expected),
        None => true,
    }
}

/// Whether a decoded A-variant body satisfies the loader script-handle check.
pub fn script_script_handle_matches(body: &NativeBodyState, expected: Option<u64>) -> bool {
    if body.variant != NativeVariant::Xxh64 {
        return true;
    }
    match expected {
        Some(expected) => body.script_handle == Some(expected),
        None => true,
    }
}

pub fn encode_xxh64_body_with_restore(
    position: NativeScriptPosition,
    string_vars: &BTreeMap<u16, [String; TEXT_SLOTS]>,
    scene_layers: &[NativeBodyLayer],
) -> Result<Vec<u8>, NativeIssue> {
    let empty_vars = BTreeMap::new();
    encode_a_body(
        position,
        NativeBodyTables::default(),
        string_vars,
        scene_layers,
        &empty_vars,
    )
}

fn encode_b_body(
    position: NativeScriptPosition,
    script_build_count: Option<u16>,
    string_vars: &BTreeMap<u16, [String; TEXT_SLOTS]>,
    var_counts: Option<NativeVarCounts>,
    script_vars: &BTreeMap<u16, i32>,
) -> Result<Vec<u8>, NativeIssue> {
    // Original version-1 main records are 607 bytes: ten variable prefix
    // segments, the pair count, script fields, eight frame slots, fixed
    // object/layer/scene tables and the state/task tail. The tenth prefix
    // segment carries the 33-entry display configuration table; the original
    // loader reads its first word as the viewport width and the second as the
    // viewport height, so those entries are never left zero.
    const FRAME_COUNT: usize = 8;
    const LAYER_COUNT: usize = 2;
    const OBJECT_LEN: u8 = 0x54;
    const LAYER_LEN: u8 = 0x7c;
    const SCENE_SLOT_COUNT: usize = 2;
    const COUNT1: u16 = 5;
    const COUNT1_ENTRIES: [u16; 4] = [201, 0, 0, 202];
    const DEFAULT_VAR_COUNTS: NativeVarCounts = NativeVarCounts {
        byte_vars: 69,
        short_vars: 2,
        int_vars: 0,
        flag_vars: 0,
        two_bit_vars: 0,
        four_bit_vars: 0,
        array_records: 0,
        high_flag_vars: 34,
        high_byte_vars: 1,
        high_u16_vars: 33,
    };
    // The reference tail observed after the version-1 build count. These are
    // generic frame/timer sentinels; none is a script offset or game string.
    const STATE_TAIL: [u8; 45] = [
        0xff, 0xff, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0xb8, 0xc8, 0xc6, 0x40, 0x14, 0x06,
        0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xfe, 0xcc, 0xfe, 0xff, 0x00,
        0x00, 0x00, 0x00, 0xfe, 0xcc, 0xfe, 0xff, 0x00, 0x00, 0xfe, 0xcc, 0xfe, 0xff, 0x00, 0x00,
    ];

    let mut body = Vec::with_capacity(NATIVE_BODY_MD5_MAIN_RECORD_LEN);
    body.extend_from_slice(&0u16.to_le_bytes());
    let mut bank_vars = script_vars.clone();
    bank_vars
        .entry(30_001)
        .or_insert_with(|| i32::from(u16::try_from(crate::config::ENGINE_FALLBACK_WIDTH).unwrap_or(u16::MAX)));
    bank_vars
        .entry(30_002)
        .or_insert_with(|| i32::from(u16::try_from(crate::config::ENGINE_FALLBACK_HEIGHT).unwrap_or(u16::MAX)));
    bank_vars.entry(30_003).or_insert(7);
    let segments = encode_a_var_segments(
        &bank_vars,
        Some(var_counts.unwrap_or(DEFAULT_VAR_COUNTS)),
        0,
    )?;
    for segment in &segments {
        let length = u16::try_from(segment.len()).map_err(|_| {
            NativeIssue::new(NativeIssueKind::BadLength, "version-1 prefix overflows")
        })?;
        body.extend_from_slice(&length.to_le_bytes());
        body.extend_from_slice(segment);
    }
    body.extend_from_slice(&COUNT1.to_le_bytes());
    for value in COUNT1_ENTRIES {
        body.extend_from_slice(&value.to_le_bytes());
    }
    let b_string_count = string_vars
        .keys()
        .filter(|id| **id >= NATIVE_BODY_STRING_VAR_BASE)
        .map(|id| *id - NATIVE_BODY_STRING_VAR_BASE + 1)
        .max()
        .unwrap_or(0);
    if usize::from(b_string_count) > 512 {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "version-1 string table is too large",
        ));
    }
    body.extend_from_slice(&b_string_count.to_le_bytes());
    for index in 0..usize::from(b_string_count) {
        let id = NATIVE_BODY_STRING_VAR_BASE + index as u16;
        if let Some(text) = string_vars
            .get(&id)
            .and_then(|values| values.first())
        {
            push_utf16_nul(&mut body, text);
        } else {
            body.extend_from_slice(&0u16.to_le_bytes());
        }
    }
    body.extend_from_slice(&(position.script_slot as u16).to_le_bytes());
    body.push((position.script_offset & 0xff) as u8);
    body.push(((position.script_offset >> 8) & 0xff) as u8);
    body.push(((position.script_offset >> 16) & 0xff) as u8);
    body.extend_from_slice(&0u16.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    body.push(0);
    body.push(FRAME_COUNT as u8);
    body.extend_from_slice(&[0u8; FRAME_COUNT * 9]);
    body.extend_from_slice(&0u16.to_le_bytes());
    body.push(0);
    body.push(OBJECT_LEN);
    body.push(LAYER_COUNT as u8);
    body.push(LAYER_LEN);
    let layer_payload = [0u8; LAYER_LEN as usize];
    for row in 0..LAYER_COUNT {
        body.push(row as u8);
        body.push(0);
        body.extend_from_slice(&layer_payload);
    }
    body.extend_from_slice(&0u16.to_le_bytes());
    body.push(2);
    body.extend_from_slice(&0x3c00u16.to_le_bytes());
    body.push(SCENE_SLOT_COUNT as u8);
    body.extend_from_slice(&[0u8; SCENE_SLOT_COUNT * 9]);
    body.extend_from_slice(&[0x00, 0x19, 0x02, 0x01]);
    body.extend_from_slice(&[0u8; 5]);
    body.push(0);
    body.push(0);
    body.push(0);
    body.push(0);
    body.push(0xff);
    body.extend_from_slice(&0u16.to_le_bytes());
    body.extend_from_slice(&script_build_count.unwrap_or(0).to_le_bytes());
    body.extend_from_slice(&STATE_TAIL);
    if b_string_count == 0 && body.len() != NATIVE_BODY_MD5_MAIN_RECORD_LEN {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "version-1 main record length differs from the verified layout",
        ));
    }
    let main_len = u16::try_from(body.len()).map_err(|_| {
        NativeIssue::new(NativeIssueKind::BadLength, "version-1 main record overflows")
    })?;
    body[0..2].copy_from_slice(&main_len.to_le_bytes());
    let mut raw = body;
    raw.extend_from_slice(&(NATIVE_BODY_MD5_HISTORY_RECORDS as u16).to_le_bytes());
    let history_len = u16::try_from(NATIVE_BODY_MD5_HISTORY_RECORD_LEN).map_err(|_| {
        NativeIssue::new(NativeIssueKind::BadLength, "version-1 history record overflows")
    })?;
    raw.extend_from_slice(&history_len.to_le_bytes());
    raw.extend_from_slice(&[0u8; NATIVE_BODY_MD5_HISTORY_RECORD_LEN - 2]);
    raw.extend_from_slice(&0u16.to_le_bytes());
    raw.push(0);
    Ok(raw)
}

const A_VAR_SPAN: usize = 2000;
const A_VAR_ARRAY_SPAN: usize = 32;
const A_VAR_FLAG_BASE: u16 = 1;
const A_VAR_TWO_BIT_BASE: u16 = 2001;
const A_VAR_FOUR_BIT_BASE: u16 = 4001;
const A_VAR_BYTE_BASE: u16 = 6001;
const A_VAR_SHORT_BASE: u16 = 8001;
const A_VAR_INT_BASE: u16 = 10001;
const A_VAR_ARRAY_BASE: u16 = 20001;
const A_VAR_HIGH_FLAG_BASE: u16 = 26001;
const A_VAR_HIGH_BYTE_BASE: u16 = 28001;
const A_VAR_HIGH_U16_BASE: u16 = 30001;

fn var_bank_count(
    vars: &BTreeMap<u16, i32>,
    base: u16,
    span: usize,
    configured: Option<u16>,
) -> usize {
    if let Some(count) = configured {
        return usize::from(count).min(span);
    }
    vars.iter()
        .filter(|(id, value)| **id >= base && **value != 0)
        .filter_map(|(id, _)| {
            let index = usize::from(*id - base);
            (index < span).then_some(index)
        })
        .map(|index| index + 1)
        .max()
        .unwrap_or(0)
}

fn push_packed_bits(out: &mut Vec<u8>, width: u8, values: impl Iterator<Item = u8>) {
    let per_byte = 8 / usize::from(width);
    let mut byte = 0u8;
    let mut used = 0usize;
    for value in values {
        byte |= (value & ((1u8 << width) - 1)) << (used * usize::from(width));
        used += 1;
        if used == per_byte {
            out.push(byte);
            byte = 0;
            used = 0;
        }
    }
    if used != 0 {
        out.push(byte);
    }
}

fn push_packed_flags(out: &mut Vec<u8>, set: impl Iterator<Item = bool>) {
    let mut byte = 0u8;
    let mut used = 0usize;
    for flag in set {
        if flag {
            byte |= 1u8 << used;
        }
        used += 1;
        if used == 8 {
            out.push(byte);
            byte = 0;
            used = 0;
        }
    }
    if used != 0 {
        out.push(byte);
    }
}

fn encode_a_var_segments(
    vars: &BTreeMap<u16, i32>,
    counts: Option<NativeVarCounts>,
    array_index: u16,
) -> Result<Vec<Vec<u8>>, NativeIssue> {
    let mut segments = vec![Vec::new(); NATIVE_BODY_SEGMENTS];

    let count = var_bank_count(vars, A_VAR_INT_BASE, A_VAR_SPAN, counts.map(|c| c.int_vars));
    segments[0].reserve(count.saturating_mul(4));
    for index in 0..count {
        let value = vars
            .get(&(A_VAR_INT_BASE + index as u16))
            .copied()
            .unwrap_or(0);
        segments[0].extend_from_slice(&value.to_le_bytes());
    }

    let count = var_bank_count(vars, A_VAR_SHORT_BASE, A_VAR_SPAN, counts.map(|c| c.short_vars));
    segments[1].reserve(count.saturating_mul(2));
    for index in 0..count {
        let value = vars
            .get(&(A_VAR_SHORT_BASE + index as u16))
            .copied()
            .unwrap_or(0) as i16;
        segments[1].extend_from_slice(&value.to_le_bytes());
    }

    let count = var_bank_count(vars, A_VAR_BYTE_BASE, A_VAR_SPAN, counts.map(|c| c.byte_vars));
    segments[2].reserve(count);
    for index in 0..count {
        let value = vars
            .get(&(A_VAR_BYTE_BASE + index as u16))
            .copied()
            .unwrap_or(0) as u8;
        segments[2].push(value);
    }

    let count = var_bank_count(
        vars,
        A_VAR_FOUR_BIT_BASE,
        A_VAR_SPAN,
        counts.map(|c| c.four_bit_vars),
    );
    push_packed_bits(
        &mut segments[3],
        4,
        (0..count).map(|index| {
            vars.get(&(A_VAR_FOUR_BIT_BASE + index as u16))
                .copied()
                .unwrap_or(0) as u8
        }),
    );

    let count = var_bank_count(
        vars,
        A_VAR_TWO_BIT_BASE,
        A_VAR_SPAN,
        counts.map(|c| c.two_bit_vars),
    );
    push_packed_bits(
        &mut segments[4],
        2,
        (0..count).map(|index| {
            vars.get(&(A_VAR_TWO_BIT_BASE + index as u16))
                .copied()
                .unwrap_or(0) as u8
        }),
    );

    let count = var_bank_count(
        vars,
        A_VAR_FLAG_BASE,
        A_VAR_SPAN,
        counts.map(|c| c.flag_vars),
    );
    push_packed_flags(
        &mut segments[5],
        (0..count).map(|index| {
            vars.get(&(A_VAR_FLAG_BASE + index as u16))
                .copied()
                .unwrap_or(0)
                != 0
        }),
    );

    let count = var_bank_count(
        vars,
        A_VAR_ARRAY_BASE,
        A_VAR_ARRAY_SPAN,
        counts.map(|c| c.array_records),
    );
    segments[6].resize(count.saturating_mul(32), 0);
    if usize::from(array_index) < 8 {
        for record in 0..count {
            let value = vars
                .get(&(A_VAR_ARRAY_BASE + record as u16))
                .copied()
                .unwrap_or(0);
            let at = record * 32 + usize::from(array_index) * 4;
            segments[6][at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
    }

    let count = var_bank_count(
        vars,
        A_VAR_HIGH_FLAG_BASE,
        A_VAR_SPAN,
        counts.map(|c| c.high_flag_vars),
    );
    push_packed_flags(
        &mut segments[7],
        (0..count).map(|index| {
            vars.get(&(A_VAR_HIGH_FLAG_BASE + index as u16))
                .copied()
                .unwrap_or(0)
                != 0
        }),
    );

    let count = var_bank_count(
        vars,
        A_VAR_HIGH_BYTE_BASE,
        A_VAR_SPAN,
        counts.map(|c| c.high_byte_vars),
    );
    for index in 0..count {
        let value = vars
            .get(&(A_VAR_HIGH_BYTE_BASE + index as u16))
            .copied()
            .unwrap_or(0) as u8;
        segments[8].push(value);
    }

    let count = var_bank_count(
        vars,
        A_VAR_HIGH_U16_BASE,
        A_VAR_SPAN,
        counts.map(|c| c.high_u16_vars),
    );
    for index in 0..count {
        let value = vars
            .get(&(A_VAR_HIGH_U16_BASE + index as u16))
            .copied()
            .unwrap_or(0) as u16;
        segments[9].extend_from_slice(&value.to_le_bytes());
    }

    for segment in &segments {
        if segment.len() > usize::from(u16::MAX) {
            return Err(NativeIssue::new(
                NativeIssueKind::BadLength,
                "extended variable segment overflows its length field",
            ));
        }
    }
    Ok(segments)
}

fn decode_a_var_segments(
    segments: &[&[u8]],
    array_index: u16,
    vars: &mut BTreeMap<u16, i32>,
) {
    for (index, chunk) in segments[0].as_chunks::<4>().0.iter().enumerate() {
        let value = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        if value != 0 {
            vars.insert(A_VAR_INT_BASE + index as u16, value);
        }
    }
    for (index, chunk) in segments[1].as_chunks::<2>().0.iter().enumerate() {
        let value = i16::from_le_bytes([chunk[0], chunk[1]]);
        if value != 0 {
            vars.insert(A_VAR_SHORT_BASE + index as u16, i32::from(value));
        }
    }
    for (index, &byte) in segments[2].iter().enumerate() {
        let value = byte as i8;
        if value != 0 {
            vars.insert(A_VAR_BYTE_BASE + index as u16, i32::from(value));
        }
    }
    for (byte_index, &byte) in segments[3].iter().enumerate() {
        for nibble in 0..2usize {
            let value = (byte >> (nibble * 4)) & 0x0f;
            if value != 0 {
                vars.insert(
                    A_VAR_FOUR_BIT_BASE + (byte_index * 2 + nibble) as u16,
                    i32::from(value),
                );
            }
        }
    }
    for (byte_index, &byte) in segments[4].iter().enumerate() {
        for field in 0..4usize {
            let value = (byte >> (field * 2)) & 0x03;
            if value != 0 {
                vars.insert(
                    A_VAR_TWO_BIT_BASE + (byte_index * 4 + field) as u16,
                    i32::from(value),
                );
            }
        }
    }
    for (byte_index, &byte) in segments[5].iter().enumerate() {
        for bit in 0..8usize {
            if byte & (1 << bit) != 0 {
                vars.insert(
                    A_VAR_FLAG_BASE + (byte_index * 8 + bit) as u16,
                    1,
                );
            }
        }
    }
    if usize::from(array_index) < 8 {
        for (record, chunk) in segments[6].as_chunks::<32>().0.iter().enumerate() {
            if record >= A_VAR_ARRAY_SPAN {
                break;
            }
            let at = usize::from(array_index) * 4;
            let value = i32::from_le_bytes([
                chunk[at],
                chunk[at + 1],
                chunk[at + 2],
                chunk[at + 3],
            ]);
            if value != 0 {
                vars.insert(A_VAR_ARRAY_BASE + record as u16, value);
            }
        }
    }
    for (byte_index, &byte) in segments[7].iter().enumerate() {
        for bit in 0..8usize {
            if byte & (1 << bit) != 0 {
                vars.insert(
                    A_VAR_HIGH_FLAG_BASE + (byte_index * 8 + bit) as u16,
                    1,
                );
            }
        }
    }
    for (index, &byte) in segments[8].iter().enumerate() {
        if byte != 0 {
            vars.insert(A_VAR_HIGH_BYTE_BASE + index as u16, i32::from(byte));
        }
    }
    for (index, chunk) in segments[9].as_chunks::<2>().0.iter().enumerate() {
        let value = u16::from_le_bytes([chunk[0], chunk[1]]);
        if value != 0 {
            vars.insert(A_VAR_HIGH_U16_BASE + index as u16, i32::from(value));
        }
    }
}

fn encode_a_body(
    position: NativeScriptPosition,
    tables: NativeBodyTables,
    string_vars: &BTreeMap<u16, [String; TEXT_SLOTS]>,
    scene_layers: &[NativeBodyLayer],
    script_vars: &BTreeMap<u16, i32>,
) -> Result<Vec<u8>, NativeIssue> {
    let mut payload = Vec::new();
    payload.extend_from_slice(NATIVE_BODY_XXH_VERSION);
    payload.push(0);
    payload.push(3);
    let segments = encode_a_var_segments(
        script_vars,
        tables.var_counts,
        tables.script_array_index.unwrap_or(0),
    )?;
    for segment in &segments {
        payload.extend_from_slice(&(segment.len() as u16).to_le_bytes());
        payload.extend_from_slice(segment);
    }
    if let Some(pairs) = tables.script_pairs {
        if pairs.is_empty() {
            payload.extend_from_slice(&0u16.to_le_bytes());
        } else {
            let count = u16::try_from(pairs.len() + 1).map_err(|_| {
                NativeIssue::new(NativeIssueKind::BadLength, "extended pair table overflows")
            })?;
            payload.extend_from_slice(&count.to_le_bytes());
            for pair in pairs {
                payload.extend_from_slice(&pair.script_slot.to_le_bytes());
                payload.extend_from_slice(&pair.text_id.to_le_bytes());
            }
        }
    } else {
        payload.extend_from_slice(&0u16.to_le_bytes());
    }
    let group_count = string_vars
        .keys()
        .filter(|id| **id >= NATIVE_BODY_STRING_VAR_BASE)
        .map(|id| id - NATIVE_BODY_STRING_VAR_BASE + 1)
        .max()
        .unwrap_or(0)
        .min(512);
    payload.extend_from_slice(&group_count.to_le_bytes());
    for index in 0..group_count {
        let id = NATIVE_BODY_STRING_VAR_BASE + index;
        let texts = string_vars.get(&id);
        for slot in 0..3usize {
            if let Some(text) = texts.and_then(|values| values.get(slot)) {
                push_utf16_nul(&mut payload, text);
            } else {
                payload.extend_from_slice(&0u16.to_le_bytes());
            }
        }
    }
    payload.extend_from_slice(&(position.script_slot as u16).to_le_bytes());
    payload.push((position.script_offset & 0xff) as u8);
    payload.push(((position.script_offset >> 8) & 0xff) as u8);
    payload.push(((position.script_offset >> 16) & 0xff) as u8);
    payload.extend_from_slice(&0u16.to_le_bytes());
    payload.extend_from_slice(&0u16.to_le_bytes());
    payload.push(0);
    payload.push(NATIVE_BODY_FRAME_SLOTS as u8);
    let frames = tables.script_frames.unwrap_or_default();
    for frame in frames {
        payload.extend_from_slice(&frame.slot.to_le_bytes());
        payload.extend_from_slice(&frame.aux.to_le_bytes());
        payload.push((frame.offset & 0xff) as u8);
        payload.push(((frame.offset >> 8) & 0xff) as u8);
        payload.push(((frame.offset >> 16) & 0xff) as u8);
        payload.extend_from_slice(&frame.build_time.to_le_bytes());
        payload.extend_from_slice(&frame.handle.to_le_bytes());
    }
    let depth = tables
        .script_array_index
        .unwrap_or_else(|| {
            frames
                .iter()
                .take_while(|frame| frame.slot != 0 || frame.offset != 0)
                .count() as u16
        })
        .min(NATIVE_BODY_FRAME_SLOTS as u16);
    payload.extend_from_slice(&depth.to_le_bytes());
    payload.push(0);
    payload.push(0x60);
    let layers: Vec<&NativeBodyLayer> = scene_layers
        .iter()
        .filter(|layer| {
            layer.image != 0
                && usize::from(layer.low) < NATIVE_BODY_LAYER_ROWS
                && usize::from(layer.high) < NATIVE_BODY_LAYER_COLUMNS
        })
        .take(NATIVE_BODY_LAYER_SLOTS)
        .collect();
    payload.push(layers.len() as u8);
    payload.push(NATIVE_BODY_LAYER_RECORD_LEN as u8);
    for layer in layers {
        payload.push(layer.low);
        payload.push(layer.high);
        let mut record = [0u8; NATIVE_BODY_LAYER_RECORD_LEN];
        record[0x30..0x34].copy_from_slice(&layer.position[0].to_le_bytes());
        record[0x3c..0x40].copy_from_slice(&layer.position[1].to_le_bytes());
        record[0x4c..0x4e].copy_from_slice(&layer.image.to_le_bytes());
        record[0x74..0x78].copy_from_slice(&layer.scale[0].to_le_bytes());
        record[0x78..0x7c].copy_from_slice(&layer.scale[1].to_le_bytes());
        for channel in [0x7c, 0x7e, 0x80] {
            record[channel..channel + 2].copy_from_slice(&0x3c00u16.to_le_bytes());
        }
        record[0x82..0x84].copy_from_slice(&f32_to_half(layer.opacity).to_le_bytes());
        record[0x86..0x88].copy_from_slice(&0x00ffu16.to_le_bytes());
        record[0x97] = 0x0f;
        record[0x98] = 0x18;
        payload.extend_from_slice(&record);
    }
    if let Some(tail) = tables.script_tail {
        let mut tail = tail;
        let build_at = a_tail_build_time_offset(&tail, 0, tail.len())?;
        if build_at + 12 > tail.len() {
            return Err(NativeIssue::new(
                NativeIssueKind::Truncated,
                "preserved extended tail is too short",
            ));
        }
        tail[build_at..build_at + 4]
            .copy_from_slice(&tables.script_build_time.unwrap_or(0).to_le_bytes());
        tail[build_at + 4..build_at + 12]
            .copy_from_slice(&tables.script_handle.unwrap_or(0).to_le_bytes());
        payload.extend_from_slice(&tail);
    } else {
        payload.extend_from_slice(&0u16.to_le_bytes());
        payload.push(0);
        payload.extend_from_slice(&0u16.to_le_bytes());
        payload.push(0);
        payload.push(0);
        payload.push(0);
        payload.push(0);
        payload.push(0);
        payload.push(0);
        payload.push(0);
        payload.extend_from_slice(&0u16.to_le_bytes());
        payload.push(0);
        payload.extend_from_slice(&0u16.to_le_bytes());
        payload.extend_from_slice(&tables.script_build_time.unwrap_or(0).to_le_bytes());
        payload.extend_from_slice(&tables.script_handle.unwrap_or(0).to_le_bytes());
        payload.extend_from_slice(&0u16.to_le_bytes());
        payload.push(0);
        payload.push(0);
        payload.push(0);
        payload.push(0);
        payload.extend_from_slice(&0u16.to_le_bytes());
        payload.extend_from_slice(&0u16.to_le_bytes());
        payload.extend_from_slice(&[0u8; 9]);
        payload.extend_from_slice(&0u16.to_le_bytes());
        payload.push(0);
    }
    let main_len = u16::try_from(payload.len() + 2).map_err(|_| {
        NativeIssue::new(NativeIssueKind::BadLength, "extended main record overflows")
    })?;
    let mut raw = Vec::new();
    raw.extend_from_slice(NATIVE_BODY_XXH_VERSION);
    raw.push(0);
    raw.extend_from_slice(&main_len.to_le_bytes());
    raw.extend_from_slice(&payload);
    if let Some(trailer) = tables.script_trailer {
        raw.extend_from_slice(&trailer);
    } else {
        // history_count=0, two-byte padding, queue_count=0, final zero byte.
        raw.extend_from_slice(&[0u8; 7]);
    }
    Ok(raw)
}

/// Extract the A after-layer tail and post-main history/queue trailer verbatim
/// so an overwrite can preserve scene-object/entry/history structures whose
/// runtime semantics are not yet mapped.
pub fn a_preserved_tail_sections(raw: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let header_end = raw.iter().take(32).position(|&byte| byte == 0)?;
    let header_len = header_end + 1;
    let main_len = usize::from(body_read_u16(raw, header_len, "extended main").ok()?);
    let main_end = header_len.checked_add(main_len)?;
    if main_end > raw.len() {
        return None;
    }
    let mut cursor = header_len.checked_add(2)?;
    let payload_header_end = raw
        .get(cursor..main_end)?
        .iter()
        .position(|&byte| byte == 0)?;
    cursor += payload_header_end + 1;
    let languages = usize::from(*raw.get(cursor)?);
    if languages == 0 || languages > 16 {
        return None;
    }
    cursor += 1;
    for _ in 0..NATIVE_BODY_SEGMENTS {
        let length = usize::from(body_read_u16(raw, cursor, "extended block").ok()?);
        cursor = cursor.checked_add(2 + length)?;
    }
    let pairs = usize::from(body_read_u16(raw, cursor, "extended pairs").ok()?).saturating_sub(1);
    cursor = cursor.checked_add(2 + pairs * 4)?;
    let strings = usize::from(body_read_u16(raw, cursor, "extended strings").ok()?);
    cursor = cursor.checked_add(2)?;
    for _ in 0..strings {
        for _ in 0..languages {
            let _ = read_utf16_nul(raw, &mut cursor, main_end, "extended string").ok()?;
        }
    }
    if cursor + 11 > main_end {
        return None;
    }
    let frames = usize::from(*raw.get(cursor + 10)?);
    cursor = cursor.checked_add(11 + frames * NATIVE_BODY_FRAME_LEN)?;
    cursor = cursor.checked_add(2)?;
    let scene_count = usize::from(*raw.get(cursor)?);
    let scene_len = usize::from(*raw.get(cursor + 1)?);
    cursor = cursor.checked_add(2 + scene_count * (1 + scene_len))?;
    let layer_count = usize::from(*raw.get(cursor)?);
    let layer_len = usize::from(*raw.get(cursor + 1)?);
    cursor = cursor.checked_add(2 + layer_count * (2 + layer_len))?;
    if cursor > main_end {
        return None;
    }
    Some((raw[cursor..main_end].to_vec(), raw[main_end..].to_vec()))
}

fn read_utf16_nul(
    raw: &[u8],
    cursor: &mut usize,
    end: usize,
    what: &str,
) -> Result<String, NativeIssue> {
    let start = *cursor;
    let mut units = Vec::new();
    loop {
        let next = cursor
            .checked_add(2)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, what))?;
        if next > end {
            return Err(NativeIssue::new(NativeIssueKind::Truncated, what));
        }
        let unit = u16::from_le_bytes([raw[*cursor], raw[*cursor + 1]]);
        *cursor = next;
        if unit == 0 {
            return Ok(String::from_utf16_lossy(&units));
        }
        units.push(unit);
        if *cursor - start > MAX_NATIVE_BODY_STRING_BYTES {
            return Err(NativeIssue::new(NativeIssueKind::BadLength, what));
        }
    }
}

fn read_f32_at(bytes: &[u8], at: usize, what: &str) -> Result<f32, NativeIssue> {
    let end = at
        .checked_add(4)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, what))?;
    let slice = bytes
        .get(at..end)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, what))?;
    Ok(f32::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3],
    ]))
}

fn half_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits >> 15) << 31;
    let exponent = i32::from((bits >> 10) & 0x1f);
    let fraction = u32::from(bits & 0x03ff);
    let value = if exponent == 0 {
        if fraction == 0 {
            sign
        } else {
            let mut exp = -14i32;
            let mut mantissa = fraction;
            while mantissa & 0x0400 == 0 {
                mantissa <<= 1;
                exp -= 1;
            }
            mantissa &= 0x03ff;
            sign | (((exp + 127) as u32) << 23) | (mantissa << 13)
        }
    } else if exponent == 31 {
        sign | 0x7f80_0000 | (fraction << 13)
    } else {
        sign | (((exponent - 15 + 127) as u32) << 23) | (fraction << 13)
    };
    f32::from_bits(value)
}

fn f32_to_half(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exponent = ((bits >> 23) & 0xff) as i32;
    let fraction = bits & 0x007f_ffff;
    if exponent == 0xff {
        return sign | if fraction == 0 { 0x7c00 } else { 0x7e00 };
    }
    let mut half_exp = exponent - 127 + 15;
    if half_exp >= 31 {
        return sign | 0x7c00;
    }
    if half_exp <= 0 {
        if half_exp < -10 {
            return sign;
        }
        let mantissa = (fraction | 0x0080_0000) >> (14 - half_exp);
        return sign | mantissa as u16;
    }
    half_exp = half_exp.clamp(1, 30);
    sign | ((half_exp as u16) << 10) | ((fraction >> 13) as u16)
}

fn push_utf16_nul(out: &mut Vec<u8>, text: &str) {
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
}

/// Locate the serialized `_build_time` word in an extended main record tail.
/// The scene object records are 9 bytes each and the entry list has 5-byte
/// records; the five scene booleans occupy one byte before the byte-aligned
/// fields resume.
impl AExtendedTail {
    pub fn parse(raw: &[u8], mut cursor: usize, main_end: usize) -> Result<Self, NativeIssue> {
        let take = |cursor: &mut usize, count: usize, what: &str| -> Result<&[u8], NativeIssue> {
            let end = cursor
                .checked_add(count)
                .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, what))?;
            if end > main_end || end > raw.len() {
                return Err(NativeIssue::new(NativeIssueKind::Truncated, what));
            }
            let slice = &raw[*cursor..end];
            *cursor = end;
            Ok(slice)
        };
        let scene_prefix: [u8; 5] = take(&mut cursor, 5, "extended scene fields")?
            .try_into()
            .map_err(|_| NativeIssue::new(NativeIssueKind::Truncated, "extended scene fields"))?;
        let object_count = usize::from(take(&mut cursor, 1, "extended scene objects")?[0]);
        let mut scene_objects = Vec::with_capacity(object_count);
        for _ in 0..object_count {
            let record = take(&mut cursor, 9, "extended scene object")?;
            let script_offset =
                u32::from(record[0]) | (u32::from(record[1]) << 8) | (u32::from(record[2]) << 16);
            let trailing: [u8; 6] = record[3..9]
                .try_into()
                .map_err(|_| NativeIssue::new(NativeIssueKind::Truncated, "extended scene object"))?;
            scene_objects.push(AExtendedSceneObject {
                script_offset,
                trailing,
            });
        }
        let state_726 = take(&mut cursor, 1, "extended state 726")?[0];
        let state_flags = take(&mut cursor, 1, "extended state flags")?[0];
        let state_1794 = take(&mut cursor, 1, "extended state 1794")?[0];
        let entry_count = usize::from(take(&mut cursor, 1, "extended state entries")?[0]);
        let mut entries = Vec::with_capacity(entry_count);
        for _ in 0..entry_count {
            let record: [u8; 5] = take(&mut cursor, 5, "extended state entry")?
                .try_into()
                .map_err(|_| NativeIssue::new(NativeIssueKind::Truncated, "extended state entry"))?;
            entries.push(record);
        }
        let state_fields: [u8; 7] = take(&mut cursor, 7, "extended state fields")?
            .try_into()
            .map_err(|_| NativeIssue::new(NativeIssueKind::Truncated, "extended state fields"))?;
        let build_time = u32::from_le_bytes(
            take(&mut cursor, 4, "extended build time")?
                .try_into()
                .map_err(|_| NativeIssue::new(NativeIssueKind::Truncated, "extended build time"))?,
        );
        let script_handle = u64::from_le_bytes(
            take(&mut cursor, 8, "extended script handle")?
                .try_into()
                .map_err(|_| NativeIssue::new(NativeIssueKind::Truncated, "extended script handle"))?,
        );
        let trailing = raw[cursor..main_end].to_vec();
        Ok(Self {
            scene_prefix,
            scene_objects,
            state_726,
            state_flags,
            state_1794,
            entries,
            state_fields,
            build_time,
            script_handle,
            trailing,
        })
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, NativeIssue> {
        let object_count = u8::try_from(self.scene_objects.len()).map_err(|_| {
            NativeIssue::new(NativeIssueKind::BadLength, "extended scene-object count overflows")
        })?;
        let entry_count = u8::try_from(self.entries.len()).map_err(|_| {
            NativeIssue::new(NativeIssueKind::BadLength, "extended state-entry count overflows")
        })?;
        let mut out = Vec::new();
        out.extend_from_slice(&self.scene_prefix);
        out.push(object_count);
        for object in &self.scene_objects {
            out.push((object.script_offset & 0xff) as u8);
            out.push(((object.script_offset >> 8) & 0xff) as u8);
            out.push(((object.script_offset >> 16) & 0xff) as u8);
            out.extend_from_slice(&object.trailing);
        }
        out.extend_from_slice(&[self.state_726, self.state_flags, self.state_1794, entry_count]);
        for entry in &self.entries {
            out.extend_from_slice(entry);
        }
        out.extend_from_slice(&self.state_fields);
        out.extend_from_slice(&self.build_time.to_le_bytes());
        out.extend_from_slice(&self.script_handle.to_le_bytes());
        out.extend_from_slice(&self.trailing);
        Ok(out)
    }
}

impl AHistoryQueueTrailer {
    pub fn parse(raw: &[u8], main_end: usize) -> Result<Self, NativeIssue> {
        let read_u16 = |cursor: &mut usize, what: &str| -> Result<u16, NativeIssue> {
            let end = cursor
                .checked_add(2)
                .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, what))?;
            let slice = raw
                .get(*cursor..end)
                .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, what))?;
            *cursor = end;
            Ok(u16::from_le_bytes([slice[0], slice[1]]))
        };
        let read_records =
            |cursor: &mut usize, count: usize, kind: &str| -> Result<Vec<u16>, NativeIssue> {
                if count > 4096 {
                    return Err(NativeIssue::new(
                        NativeIssueKind::BadLength,
                        "extended history/queue count exceeds capacity",
                    ));
                }
                let mut lengths = Vec::with_capacity(count);
                for _ in 0..count {
                    let start = *cursor;
                    let length = read_u16(cursor, kind)?;
                    if length < 2 {
                        return Err(NativeIssue::new(
                            NativeIssueKind::BadLength,
                            "extended history/queue record length is too small",
                        ));
                    }
                    let end = start.checked_add(usize::from(length)).ok_or_else(|| {
                        NativeIssue::new(NativeIssueKind::BadLength, "extended record")
                    })?;
                    if end > raw.len() {
                        return Err(NativeIssue::new(
                            NativeIssueKind::Truncated,
                            "extended history/queue record is truncated",
                        ));
                    }
                    *cursor = end;
                    lengths.push(length);
                }
                Ok(lengths)
            };
        if main_end > raw.len() {
            return Err(NativeIssue::new(
                NativeIssueKind::Truncated,
                "extended history/queue trailer is truncated",
            ));
        }
        let mut cursor = main_end;
        let history_count = usize::from(read_u16(&mut cursor, "extended history count")?);
        if history_count == 0 {
            cursor = cursor
                .checked_add(2)
                .filter(|&end| end <= raw.len())
                .ok_or_else(|| {
                    NativeIssue::new(NativeIssueKind::Truncated, "extended history padding is truncated")
                })?;
        }
        let history_record_lengths = read_records(&mut cursor, history_count, "extended history record")?;
        let queue_count = usize::from(read_u16(&mut cursor, "extended queue count")?);
        let queue_record_lengths = read_records(&mut cursor, queue_count, "extended queue record")?;
        if cursor + 1 != raw.len() {
            return Err(NativeIssue::new(
                NativeIssueKind::BadLength,
                "extended trailer length does not match its records",
            ));
        }
        if raw[cursor] != 0 {
            return Err(NativeIssue::new(
                NativeIssueKind::BadLength,
                "extended trailer final byte is not zero",
            ));
        }
        Ok(Self {
            history_record_lengths,
            queue_record_lengths,
        })
    }

    pub fn history_count(&self) -> usize {
        self.history_record_lengths.len()
    }

    pub fn queue_count(&self) -> usize {
        self.queue_record_lengths.len()
    }
}

fn a_tail_build_time_offset(raw: &[u8], mut cursor: usize, main_end: usize) -> Result<usize, NativeIssue> {
    let advance = |cursor: &mut usize, count: usize, what: &str| -> Result<(), NativeIssue> {
        let next = cursor
            .checked_add(count)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, what))?;
        if next > main_end {
            return Err(NativeIssue::new(NativeIssueKind::Truncated, what));
        }
        *cursor = next;
        Ok(())
    };
    let read_byte = |cursor: &mut usize, what: &str| -> Result<u8, NativeIssue> {
        if *cursor >= main_end {
            return Err(NativeIssue::new(NativeIssueKind::Truncated, what));
        }
        let value = raw[*cursor];
        *cursor += 1;
        Ok(value)
    };
    // scene_field_x (u16), scene_field_y (u8), half float (u16), obj count.
    advance(&mut cursor, 5, "extended scene fields")?;
    let objects = usize::from(read_byte(&mut cursor, "extended scene objects")?);
    advance(
        &mut cursor,
        objects
            .checked_mul(9)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "extended scene objects"))?,
        "extended scene objects",
    )?;
    advance(&mut cursor, 1, "extended state 726")?;
    // Five packed boolean bits fill one byte; the next byte-aligned writer
    // leaves the remaining three bits clear.
    advance(&mut cursor, 1, "extended state flags")?;
    advance(&mut cursor, 1, "extended state 1794")?;
    let entries = usize::from(read_byte(&mut cursor, "extended state entries")?);
    advance(
        &mut cursor,
        entries
            .checked_mul(5)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "extended state entries"))?,
        "extended state entries",
    )?;
    // v1795 (u8), v1797 (u8), v2296 (u16), v2330 (u8), v2298 (u16).
    advance(&mut cursor, 7, "extended state fields")?;
    if cursor + 4 > main_end {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "extended build time is truncated",
        ));
    }
    Ok(cursor)
}

fn a_body_build_time_from_script_offset(
    raw: &[u8],
    script_at: usize,
    main_end: usize,
) -> Result<usize, NativeIssue> {
    if script_at + 11 > main_end {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "extended script fields are truncated",
        ));
    }
    let frame_count = usize::from(raw[script_at + 10]);
    let mut cursor = script_at
        .checked_add(11)
        .and_then(|value| value.checked_add(frame_count.checked_mul(NATIVE_BODY_FRAME_LEN)?))
        .and_then(|value| value.checked_add(2))
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "extended frames"))?;
    if cursor + 2 > main_end {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "extended scene slots are truncated",
        ));
    }
    let scene_count = usize::from(raw[cursor]);
    let scene_len = usize::from(raw[cursor + 1]);
    cursor = cursor
        .checked_add(2)
        .and_then(|value| value.checked_add(scene_count.checked_mul(1 + scene_len)?))
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "extended scene slots"))?;
    if cursor + 2 > main_end {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "extended layers are truncated",
        ));
    }
    let layer_count = usize::from(raw[cursor]);
    let layer_len = usize::from(raw[cursor + 1]);
    cursor = cursor
        .checked_add(2)
        .and_then(|value| value.checked_add(layer_count.checked_mul(2 + layer_len)?))
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "extended layers"))?;
    if cursor > main_end {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "extended layers are truncated",
        ));
    }
    a_tail_build_time_offset(raw, cursor, main_end)
}

fn decode_a_body(raw: &[u8]) -> Result<NativeBodyState, NativeIssue> {
    let header_end = raw[..raw.len().min(32)]
        .iter()
        .position(|&byte| byte == 0)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadMagic, "extended body header"))?;
    let header_len = header_end + 1;
    let main_len = usize::from(body_read_u16(raw, header_len, "extended main record")?);
    if main_len < 2 {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "extended main record is too short",
        ));
    }
    let main_end = header_len
        .checked_add(main_len)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "extended main record"))?;
    if main_end > raw.len() {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "extended main record is truncated",
        ));
    }
    let mut cursor = header_len + 2;
    let payload_header_end = raw[cursor..main_end]
        .iter()
        .position(|&byte| byte == 0)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadMagic, "extended payload header"))?;
    cursor += payload_header_end + 1;
    let read_byte = |cursor: &mut usize, what: &str| -> Result<u8, NativeIssue> {
        if *cursor >= main_end {
            return Err(NativeIssue::new(NativeIssueKind::Truncated, what));
        }
        let value = raw[*cursor];
        *cursor += 1;
        Ok(value)
    };
    let languages = usize::from(read_byte(&mut cursor, "extended language count")?);
    if languages == 0 || languages > 16 {
        return Err(NativeIssue::new(
            NativeIssueKind::Unsupported,
            "extended language count is outside the recorded layout",
        ));
    }
    let mut var_segments: Vec<&[u8]> = Vec::with_capacity(NATIVE_BODY_SEGMENTS);
    for _ in 0..NATIVE_BODY_SEGMENTS {
        let length = body_read_u16(raw, cursor, "extended state block length")? as i16;
        cursor += 2;
        if length < 0 {
            return Err(NativeIssue::new(
                NativeIssueKind::BadLength,
                "extended state block length is negative",
            ));
        }
        let end = cursor
            .checked_add(length as usize)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "extended state block"))?;
        if end > main_end {
            return Err(NativeIssue::new(
                NativeIssueKind::Truncated,
                "extended state block is truncated",
            ));
        }
        var_segments.push(&raw[cursor..end]);
        cursor = end;
    }
    let pair_count = usize::from(body_read_u16(raw, cursor, "extended pair count")?);
    cursor += 2;
    let pairs = pair_count.saturating_sub(1);
    if pairs > 512 {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "extended pair table is too large",
        ));
    }
    let mut script_pairs = Vec::with_capacity(pairs);
    for _ in 0..pairs {
        if cursor + 4 > main_end {
            return Err(NativeIssue::new(
                NativeIssueKind::Truncated,
                "extended pair table is truncated",
            ));
        }
        script_pairs.push(NativeBodyPair {
            script_slot: body_read_u16(raw, cursor, "extended pair slot")?,
            text_id: body_read_u16(raw, cursor + 2, "extended pair text")?,
        });
        cursor += 4;
    }
    let string_count = usize::from(body_read_u16(raw, cursor, "extended string count")?);
    cursor += 2;
    if string_count > 512 {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "extended string table is too large",
        ));
    }
    let mut string_vars = BTreeMap::new();
    for index in 0..string_count {
        let id = u16::try_from(index)
            .ok()
            .and_then(|value| NATIVE_BODY_STRING_VAR_BASE.checked_add(value))
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "extended string id"))?;
        let mut texts: [String; TEXT_SLOTS] = Default::default();
        for slot in texts.iter_mut().take(languages) {
            *slot = read_utf16_nul(raw, &mut cursor, main_end, "extended string")?;
        }
        for _ in TEXT_SLOTS..languages {
            let _ = read_utf16_nul(raw, &mut cursor, main_end, "extended string")?;
        }
        string_vars.insert(id, texts);
    }
    let script_slot = u32::from(body_read_u16(raw, cursor, "extended script entry")?);
    let script_offset = body_read_u24(raw, cursor + 2, "extended script offset")?;
    if cursor + 11 > main_end {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "extended script fields are truncated",
        ));
    }
    let frame_count = usize::from(raw[cursor + 10]);
    if frame_count > NATIVE_BODY_FRAME_SLOTS {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "extended frame count is outside the recorded layout",
        ));
    }
    cursor += 11;
    let frames_len = frame_count
        .checked_mul(NATIVE_BODY_FRAME_LEN)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "extended frames"))?;
    let array_index_at = cursor
        .checked_add(frames_len)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "extended frames"))?;
    if array_index_at + 2 > main_end {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "extended frames are truncated",
        ));
    }
    let mut script_frames = Vec::with_capacity(frame_count);
    for _ in 0..frame_count {
        let frame = &raw[cursor..cursor + NATIVE_BODY_FRAME_LEN];
        script_frames.push(NativeBodyFrame {
            slot: u16::from_le_bytes([frame[0], frame[1]]),
            aux: u16::from_le_bytes([frame[2], frame[3]]),
            offset: u32::from(frame[4]) | (u32::from(frame[5]) << 8) | (u32::from(frame[6]) << 16),
            build_time: body_read_u32(frame, 7, "extended frame build time")?,
            handle: body_read_u64(frame, 11, "extended frame handle")?,
        });
        cursor += NATIVE_BODY_FRAME_LEN;
    }
    let script_array_index =
        body_read_u16(raw, array_index_at, "extended script array index")?;
    cursor = array_index_at + 2;
    let scene_slot_count = usize::from(read_byte(&mut cursor, "extended scene slots")?);
    let scene_slot_len = usize::from(read_byte(&mut cursor, "extended scene slot length")?);
    if scene_slot_count > 32 || scene_slot_len > NATIVE_BODY_SCENE_SLOT_LEN {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "extended scene slots are outside the recorded layout",
        ));
    }
    cursor = cursor
        .checked_add(scene_slot_count * (1 + scene_slot_len))
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "extended scene slots"))?;
    if cursor > main_end {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "extended scene slots are truncated",
        ));
    }
    let layer_count = usize::from(read_byte(&mut cursor, "extended layers")?);
    let layer_len = usize::from(read_byte(&mut cursor, "extended layer length")?);
    if layer_count > NATIVE_BODY_LAYER_SLOTS || layer_len != NATIVE_BODY_LAYER_RECORD_LEN {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "extended layers are outside the recorded layout",
        ));
    }
    let mut scene_layers = Vec::new();
    for _ in 0..layer_count {
        let low = read_byte(&mut cursor, "extended layer row")?;
        let high = read_byte(&mut cursor, "extended layer column")?;
        let record_end = cursor
            .checked_add(layer_len)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "extended layer"))?;
        if record_end > main_end {
            return Err(NativeIssue::new(
                NativeIssueKind::Truncated,
                "extended layer is truncated",
            ));
        }
        let record = &raw[cursor..record_end];
        cursor = record_end;
        if usize::from(low) >= NATIVE_BODY_LAYER_ROWS
            || usize::from(high) >= NATIVE_BODY_LAYER_COLUMNS
        {
            return Err(NativeIssue::new(
                NativeIssueKind::BadLength,
                "extended layer handle is outside the recorded table",
            ));
        }
        let image = body_read_u16(record, 0x4c, "extended layer image")?;
        if image == 0 {
            continue;
        }
        let position = [
            read_f32_at(record, 0x30, "extended layer x")?,
            read_f32_at(record, 0x3c, "extended layer y")?,
        ];
        let scale = [
            read_f32_at(record, 0x74, "extended layer scale x")?,
            read_f32_at(record, 0x78, "extended layer scale y")?,
        ];
        let opacity = half_to_f32(body_read_u16(record, 0x82, "extended layer opacity")?);
        if !position[0].is_finite()
            || !position[1].is_finite()
            || !scale[0].is_finite()
            || !scale[1].is_finite()
            || !opacity.is_finite()
        {
            return Err(NativeIssue::new(
                NativeIssueKind::BadLength,
                "extended layer geometry is not finite",
            ));
        }
        scene_layers.push(NativeBodyLayer {
            low,
            high,
            image,
            position,
            scale,
            opacity: opacity.clamp(0.0, 1.0),
        });
    }
    let a_tail = AExtendedTail::parse(raw, cursor, main_end)?;
    let script_build_time = Some(a_tail.build_time);
    let script_handle = Some(a_tail.script_handle);
    let mut script_vars = BTreeMap::new();
    decode_a_var_segments(&var_segments, script_array_index, &mut script_vars);
    let trailer = AHistoryQueueTrailer::parse(raw, main_end)?;
    let history_records = trailer.history_count();
    let queue_records = trailer.queue_count();
    Ok(finish_body_state_with_content(
        NativeVariant::Xxh64,
        raw.len(),
        script_slot,
        script_offset,
        None,
        script_build_time,
        script_array_index,
        script_handle,
        script_frames,
        script_pairs,
        script_vars,
        history_records,
        queue_records,
        0,
        string_vars,
        scene_layers,
    ))
}

fn decode_b_body(raw: &[u8]) -> Result<NativeBodyState, NativeIssue> {
    let main_len = usize::from(body_read_u16(raw, 0, "version-1 main record")?);
    if main_len < 2 {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "version-1 main record is too short",
        ));
    }
    if main_len > raw.len() {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "version-1 main record is truncated",
        ));
    }
    let main_end = main_len;
    let mut cursor = 2usize;
    let mut var_segments: Vec<&[u8]> = Vec::with_capacity(NATIVE_BODY_SEGMENTS);
    for _ in 0..NATIVE_BODY_SEGMENTS {
        let length = usize::from(body_read_u16(raw, cursor, "version-1 prefix length")?);
        let start = cursor + 2;
        let end = start
            .checked_add(length)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "version-1 prefix"))?;
        if end > main_end {
            return Err(NativeIssue::new(
                NativeIssueKind::Truncated,
                "version-1 prefix is truncated",
            ));
        }
        var_segments.push(&raw[start..end]);
        cursor = end;
    }
    let count1 = usize::from(body_read_u16(raw, cursor, "version-1 count1")?);
    cursor += 2;
    let entries = count1.min(4);
    cursor = cursor
        .checked_add(entries * 2)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "version-1 count1"))?;
    if cursor > main_end {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "version-1 count1 table is truncated",
        ));
    }
    let string_count = usize::from(body_read_u16(raw, cursor, "version-1 string count")?);
    cursor += 2;
    if string_count > 512 {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "version-1 string table is too large",
        ));
    }
    let mut string_vars = BTreeMap::new();
    for index in 0..string_count {
        let text = read_utf16_nul(raw, &mut cursor, main_end, "version-1 string")?;
        if let Ok(id) = u16::try_from(index).map(|value| 101u16.saturating_add(value)) {
            let mut texts: [String; TEXT_SLOTS] = Default::default();
            if let Some(slot) = texts.first_mut() {
                *slot = text;
            }
            string_vars.insert(id, texts);
        }
    }
    if cursor + 11 > main_end {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "version-1 script fields are truncated",
        ));
    }
    let script_slot = u32::from(body_read_u16(raw, cursor, "version-1 script slot")?);
    let script_offset = body_read_u24(raw, cursor + 2, "version-1 script offset")?;
    let frame_count = usize::from(raw[cursor + 10]);
    cursor += 11;
    if frame_count > 0 {
        let frames_len = frame_count
            .checked_mul(9)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "version-1 frames"))?;
        cursor = cursor
            .checked_add(frames_len + 2)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "version-1 frames"))?;
        if cursor > main_end {
            return Err(NativeIssue::new(
                NativeIssueKind::Truncated,
                "version-1 frames are truncated",
            ));
        }
    }
    if cursor + 2 > main_end {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "version-1 object table header is truncated",
        ));
    }
    let object_count = usize::from(raw[cursor]);
    let object_len = usize::from(raw[cursor + 1]);
    cursor += 2;
    if object_len > 0x54 {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "version-1 object length is outside the recorded layout",
        ));
    }
    cursor = cursor
        .checked_add(object_count.saturating_mul(1 + object_len))
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "version-1 objects"))?;
    if cursor > main_end {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "version-1 object table is truncated",
        ));
    }
    if cursor + 2 > main_end {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "version-1 layer table header is truncated",
        ));
    }
    let layer_count = usize::from(raw[cursor]);
    let layer_len = usize::from(raw[cursor + 1]);
    if layer_len > 0x7c {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "version-1 layer length is outside the recorded layout",
        ));
    }
    let _ = (layer_count, layer_len);
    let mut tail = main_end;
    if tail + 2 > raw.len() {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "version-1 history count is truncated",
        ));
    }
    let history_count = usize::from(u16::from_le_bytes([raw[tail], raw[tail + 1]]));
    tail += 2;
    if history_count > 60 {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "version-1 history count exceeds capacity",
        ));
    }
    let history_records = history_count;
    if history_count == 0 {
        if tail + 2 > raw.len() {
            return Err(NativeIssue::new(
                NativeIssueKind::Truncated,
                "version-1 history padding is truncated",
            ));
        }
        tail += 2;
    } else {
        for _ in 0..history_count {
            if tail + 2 > raw.len() {
                return Err(NativeIssue::new(
                    NativeIssueKind::Truncated,
                    "version-1 history record length is truncated",
                ));
            }
            let length = usize::from(u16::from_le_bytes([raw[tail], raw[tail + 1]]));
            if length < 2 {
                return Err(NativeIssue::new(
                    NativeIssueKind::BadLength,
                    "version-1 history record length is too small",
                ));
            }
            tail = tail
                .checked_add(length)
                .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "history record"))?;
            if tail > raw.len() {
                return Err(NativeIssue::new(
                    NativeIssueKind::Truncated,
                    "version-1 history record is truncated",
                ));
            }
        }
    }
    if tail + 2 > raw.len() {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "version-1 queue count is truncated",
        ));
    }
    let queue_count = usize::from(u16::from_le_bytes([raw[tail], raw[tail + 1]]));
    if queue_count > 500 {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "version-1 queue count exceeds capacity",
        ));
    }
    let queue_records = queue_count;
    tail += 2;
    for _ in 0..queue_count {
        if tail + 2 > raw.len() {
            return Err(NativeIssue::new(
                NativeIssueKind::Truncated,
                "version-1 queue record length is truncated",
            ));
        }
        let length = usize::from(u16::from_le_bytes([raw[tail], raw[tail + 1]]));
        if length < 2 {
            return Err(NativeIssue::new(
                NativeIssueKind::BadLength,
                "version-1 queue record length is too small",
            ));
        }
        tail = tail
            .checked_add(length)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "queue record"))?;
        if tail > raw.len() {
            return Err(NativeIssue::new(
                NativeIssueKind::Truncated,
                "version-1 queue record is truncated",
            ));
        }
    }
    if tail + 1 > raw.len() {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "version-1 tail byte is truncated",
        ));
    }
    let build_count_at = md5_b_build_count_offset(raw)?;
    let script_build_count = body_read_u16(raw, build_count_at, "version-1 build count")?;
    let mut script_vars = BTreeMap::new();
    decode_a_var_segments(&var_segments, 0, &mut script_vars);
    Ok(finish_body_state_with_content(
        NativeVariant::Md5,
        raw.len(),
        script_slot,
        script_offset,
        Some(script_build_count),
        None,
        0,
        None,
        Vec::new(),
        Vec::new(),
        script_vars,
        history_records,
        queue_records,
        0,
        string_vars,
        Vec::new(),
    ))
}

fn validate_native_script_position(position: NativeScriptPosition) -> Result<(), NativeIssue> {
    if position.script_slot > u32::from(u16::MAX) {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "native script slot exceeds the recorded field width",
        ));
    }
    if position.script_offset > 0x00ff_ffff {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "native script offset exceeds the recorded field width",
        ));
    }
    Ok(())
}

fn md5_b_script_field_offset(raw: &[u8]) -> Result<usize, NativeIssue> {
    let main_len = usize::from(body_read_u16(raw, 0, "version-1 main record")?);
    if main_len > raw.len() {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "version-1 main record is truncated",
        ));
    }
    let mut cursor = 2usize;
    for _ in 0..NATIVE_BODY_SEGMENTS {
        let length = usize::from(body_read_u16(raw, cursor, "version-1 prefix length")?);
        cursor = cursor
            .checked_add(2 + length)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "version-1 prefix"))?;
        if cursor > main_len {
            return Err(NativeIssue::new(
                NativeIssueKind::Truncated,
                "version-1 prefix is truncated",
            ));
        }
    }
    let count1 = usize::from(body_read_u16(raw, cursor, "version-1 count1")?);
    cursor = cursor
        .checked_add(2 + count1.min(4) * 2)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "version-1 count1"))?;
    if cursor > main_len {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "version-1 count1 table is truncated",
        ));
    }
    let strings = usize::from(body_read_u16(raw, cursor, "version-1 string count")?);
    cursor += 2;
    for _ in 0..strings {
        let _ = read_utf16_nul(raw, &mut cursor, main_len, "version-1 string")?;
    }
    if cursor + 11 > main_len {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "version-1 script fields are truncated",
        ));
    }
    Ok(cursor)
}

fn md5_b_build_count_offset(raw: &[u8]) -> Result<usize, NativeIssue> {
    let main_len = usize::from(body_read_u16(raw, 0, "version-1 main record")?);
    let mut cursor = md5_b_script_field_offset(raw)?;
    let frame_count = usize::from(raw[cursor + 10]);
    cursor += 11;
    if frame_count > 0 {
        let frame_bytes = frame_count
            .checked_mul(9)
            .and_then(|value| value.checked_add(2))
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "version-1 frames"))?;
        cursor = cursor
            .checked_add(frame_bytes)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "version-1 frames"))?;
        if cursor > main_len {
            return Err(NativeIssue::new(
                NativeIssueKind::Truncated,
                "version-1 frames are truncated",
            ));
        }
    }
    if cursor + 2 > main_len {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "version-1 object table header is truncated",
        ));
    }
    let object_count = usize::from(raw[cursor]);
    let object_len = usize::from(raw[cursor + 1]);
    cursor += 2;
    if object_len > 0x54 {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "version-1 object length is outside the recorded layout",
        ));
    }
    cursor = cursor
        .checked_add(object_count.saturating_mul(1 + object_len))
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "version-1 objects"))?;
    if cursor + 2 > main_len {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "version-1 layer table header is truncated",
        ));
    }
    let layer_count = usize::from(raw[cursor]);
    let layer_len = usize::from(raw[cursor + 1]);
    cursor += 2;
    if layer_len > 0x7c {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "version-1 layer length is outside the recorded layout",
        ));
    }
    cursor = cursor
        .checked_add(layer_count.saturating_mul(2 + layer_len))
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "version-1 layers"))?;
    if cursor + 5 > main_len {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "version-1 scene fields are truncated",
        ));
    }
    cursor += 5;
    if cursor >= main_len {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "version-1 scenario slots are truncated",
        ));
    }
    let slot_count = usize::from(raw[cursor]);
    cursor = cursor
        .checked_add(1 + slot_count * 9)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "version-1 scenario slots"))?;
    if cursor + 4 > main_len {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "version-1 state fields are truncated",
        ));
    }
    let entry_count = usize::from(raw[cursor + 3]);
    cursor = cursor
        .checked_add(4 + entry_count.saturating_mul(5))
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "version-1 entries"))?;
    let at = cursor
        .checked_add(7)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "version-1 state fields"))?;
    if at + 2 > main_len {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "version-1 state fields are truncated",
        ));
    }
    Ok(at)
}

pub fn patch_native_body_script_position(
    variant: NativeVariant,
    raw: &[u8],
    position: NativeScriptPosition,
) -> Result<Vec<u8>, NativeIssue> {
    patch_native_body_script_position_with_tables(
        variant,
        raw,
        position,
        NativeBodyTables::default(),
    )
}

/// Patch script position and the build match values without re-encoding the
/// other body fields.
pub fn patch_native_body_script_position_with_tables(
    variant: NativeVariant,
    raw: &[u8],
    position: NativeScriptPosition,
    tables: NativeBodyTables,
) -> Result<Vec<u8>, NativeIssue> {
    validate_native_script_position(position)?;
    let _ = decode_native_body(variant, raw)?;
    let (at, a_build_time_at) = match variant {
        NativeVariant::Md5 => {
            let _ = decode_b_body(raw)?;
            (md5_b_script_field_offset(raw)?, None)
        }
        NativeVariant::Xxh64 => {
            let _ = decode_a_body(raw)?;
            let header_len = raw
                .iter()
                .take(32)
                .position(|&byte| byte == 0)
                .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadMagic, "extended header"))?
                + 1;
            let main_len = usize::from(body_read_u16(raw, header_len, "extended main")?);
            let main_end = header_len + main_len;
            let mut cursor = header_len + 2;
            cursor += raw[cursor..main_end]
                .iter()
                .position(|&byte| byte == 0)
                .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadMagic, "extended payload"))?
                + 1;
            let languages = usize::from(raw[cursor]);
            cursor += 1;
            for _ in 0..NATIVE_BODY_SEGMENTS {
                let len = usize::from(body_read_u16(raw, cursor, "extended block")?);
                cursor += 2 + len;
            }
            let pairs = usize::from(body_read_u16(raw, cursor, "extended pairs")?).saturating_sub(1);
            cursor += 2 + pairs * 4;
            let strings = usize::from(body_read_u16(raw, cursor, "extended strings")?);
            cursor += 2;
            for _ in 0..strings {
                for _ in 0..languages {
                    let _ = read_utf16_nul(raw, &mut cursor, main_end, "extended string")?;
                }
            }
            let build_time_at = a_body_build_time_from_script_offset(raw, cursor, main_end)?;
            (cursor, Some(build_time_at))
        }
    };
    let mut out = raw.to_vec();
    if at + 5 > out.len() {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "script fields are truncated",
        ));
    }
    out[at..at + 2].copy_from_slice(&(position.script_slot as u16).to_le_bytes());
    out[at + 2] = (position.script_offset & 0xff) as u8;
    out[at + 3] = ((position.script_offset >> 8) & 0xff) as u8;
    out[at + 4] = ((position.script_offset >> 16) & 0xff) as u8;
    if variant == NativeVariant::Md5
        && let Some(build_count) = tables.script_build_count
    {
        let build_at = md5_b_build_count_offset(raw)?;
        if build_at + 2 > out.len() {
            return Err(NativeIssue::new(
                NativeIssueKind::Truncated,
                "version-1 build field is truncated",
            ));
        }
        out[build_at..build_at + 2].copy_from_slice(&build_count.to_le_bytes());
    }
    if let Some(build_at) = a_build_time_at {
        if let Some(build_time) = tables.script_build_time {
            if build_at + 4 > out.len() {
                return Err(NativeIssue::new(
                    NativeIssueKind::Truncated,
                    "extended build field is truncated",
                ));
            }
            out[build_at..build_at + 4].copy_from_slice(&build_time.to_le_bytes());
        }
        if let Some(handle) = tables.script_handle {
            if build_at + 12 > out.len() {
                return Err(NativeIssue::new(
                    NativeIssueKind::Truncated,
                    "extended script handle is truncated",
                ));
            }
            out[build_at + 4..build_at + 12].copy_from_slice(&handle.to_le_bytes());
        }
    }
    let state = decode_native_body(variant, &out)?;
    if state.script_slot != position.script_slot || state.script_offset != position.script_offset {
        return Err(NativeIssue::new(
            NativeIssueKind::Unsupported,
            "patched body does not decode to the requested script position",
        ));
    }
    Ok(out)
}

/// Deterministic metadata record for a new slot in the given variant.
///
/// The first text field carries the runtime title the original programs
/// compare against their game-title buffer; every other text field is empty.
/// The 16-byte tail holds `[year, month, day, hour, minute, second, millis
/// low, millis high]`, matching the `SYSTEMTIME` prefix both original
/// validators read. Capacities, declared length, group count and version stay
/// the recorded values for the variant. Blank titles and invalid calendar
/// fields are rejected instead of producing a record the original programs
/// reject as damaged.
pub fn default_info_for_variant(
    variant: NativeVariant,
    title: &str,
    trailer: [u16; 8],
) -> Result<NativeInfo, NativeIssue> {
    if title.is_empty() {
        return Err(NativeIssue::new(
            NativeIssueKind::InvalidText,
            "slot title is empty",
        ));
    }
    let title_capacity = INFO_TEXT_FIELD_LENS[0];
    if title.len() >= title_capacity {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "slot title does not fit its field with a terminator",
        ));
    }
    validate_native_slot_trailer(trailer)?;
    match variant {
        NativeVariant::Md5 => {
            let mut texts = vec![String::new(); INFO_TEXT_FIELD_LENS.len()];
            texts[0] = title.to_string();
            Ok(NativeInfo {
                kind: NativeInfoKind::Compact,
                texts,
                capacities: INFO_TEXT_FIELD_LENS
                    .iter()
                    .map(|value| *value as u16)
                    .collect(),
                trailer,
                padding_nonzero: 0,
                declared_len: INFO_DECLARED_LEN,
                group_count: 0,
                version: None,
            })
        }
        NativeVariant::Xxh64 => {
            let capacities = vec![128u16, 128, 1024, 128, 128, 1024, 1024];
            let declared_len = capacities
                .iter()
                .map(|value| u32::from(*value))
                .sum::<u32>()
                + INFO_TRAILER_LEN as u32;
            let mut texts = vec![String::new(); capacities.len()];
            texts[0] = title.to_string();
            Ok(NativeInfo {
                kind: NativeInfoKind::Extended,
                texts,
                capacities,
                trailer,
                padding_nonzero: 0,
                declared_len,
                group_count: 3,
                version: Some(EXTENDED_INFO_VERSION),
            })
        }
    }
}

/// Fallback title used only when a caller supplies neither a runtime title
/// nor an existing valid slot title. It keeps metadata structurally valid;
/// original programs additionally compare it with their own title buffer.
pub const FALLBACK_NATIVE_SLOT_TITLE: &str = "Untitled";

const MILLIS_PER_SECOND: u128 = 1000;
const SECONDS_PER_DAY: i64 = 86_400;
const UNIX_EPOCH_CIVIL_OFFSET_DAYS: i64 = 719_468;

/// Current host wall-clock time encoded in the recorded 16-byte `.info`
/// tail. The timestamp is derived from `SystemTime` in UTC; the original
/// validators check calendar ranges only.
pub fn system_time_trailer() -> [u16; 8] {
    let micros = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_micros())
        .unwrap_or(0);
    trailer_from_unix_micros(micros)
}

/// Encode a Unix timestamp into `[year, month, day, hour, minute, second,
/// millis_low, millis_high]` for `.info` metadata. Years are clamped to the
/// recorded `u16` range for deterministic handling of extreme clocks.
pub fn trailer_from_unix_micros(micros: u128) -> [u16; 8] {
    let seconds = i64::try_from(micros / 1_000_000).unwrap_or(i64::MAX);
    let millis = ((micros % 1_000_000) / MILLIS_PER_SECOND) as u16;
    let days = seconds.div_euclid(SECONDS_PER_DAY);
    let second_of_day = seconds.rem_euclid(SECONDS_PER_DAY);
    let (year, month, day) = civil_from_unix_days(days);
    [
        u16::try_from(year.clamp(i64::from(u16::MIN), i64::from(u16::MAX)))
            .unwrap_or(u16::MAX),
        month as u16,
        day as u16,
        (second_of_day / 3600) as u16,
        ((second_of_day / 60) % 60) as u16,
        (second_of_day % 60) as u16,
        millis,
        0,
    ]
}

fn civil_from_unix_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + UNIX_EPOCH_CIVIL_OFFSET_DAYS;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_part = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_part + 2) / 5 + 1;
    let month = if month_part < 10 {
        month_part + 3
    } else {
        month_part - 9
    };
    (
        if month <= 2 { year + 1 } else { year },
        month as u32,
        day as u32,
    )
}

/// Check the calendar fields of a metadata time tail. Both original
/// validators require year >= 1970, month < 13, hour < 24, minute < 60 and
/// second < 60; generated values also keep day in 1..=31 and the millis high
/// word zero.
pub fn validate_native_slot_trailer(trailer: [u16; 8]) -> Result<(), NativeIssue> {
    let [year, month, day, hour, minute, second, _millis, millis_high] = trailer;
    if year < 1970
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour >= 24
        || minute >= 60
        || second >= 60
        || millis_high != 0
    {
        return Err(NativeIssue::new(
            NativeIssueKind::InvalidText,
            "slot metadata time tail is outside the recorded calendar range",
        ));
    }
    Ok(())
}

/// Whether decoded `.info` metadata matches a slot variant and already has
/// the runtime-visible title and legal calendar tail needed by the original
/// programs. Used when upgrading an old core skeleton so a valid existing
/// record is preserved.
pub fn info_has_slot_fields(variant: NativeVariant, info: &NativeInfo) -> bool {
    let expected_kind = match variant {
        NativeVariant::Md5 => NativeInfoKind::Compact,
        NativeVariant::Xxh64 => NativeInfoKind::Extended,
    };
    info.kind == expected_kind
        && info
            .texts
            .first()
            .is_some_and(|title| !title.is_empty() && title.len() < INFO_TEXT_FIELD_LENS[0])
        && validate_native_slot_trailer(info.trailer).is_ok()
        && encode_info(info).is_ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompressionKind {
    Raw,
    Lzw,
}

impl CompressionKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::Lzw => "lzw",
        }
    }
}

/// Container/header generation. `Md5` is the 29-byte `SAVEDATA` header with
/// a 16-byte MD5 over `bytes[25..]`; `Xxh64` is the 21-byte v2 header with an
/// 8-byte little-endian XXH64 (seed 0) over `bytes[17..]`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NativeVariant {
    #[default]
    Md5,
    Xxh64,
}

impl NativeVariant {
    pub fn label(self) -> &'static str {
        match self {
            Self::Md5 => "md5",
            Self::Xxh64 => "xxh64",
        }
    }

    pub fn is_md5(&self) -> bool {
        matches!(self, Self::Md5)
    }

    pub fn digest_len(self) -> usize {
        match self {
            Self::Md5 => 16,
            Self::Xxh64 => 8,
        }
    }

    /// Offset of the compression tag.
    pub fn tag_offset(self) -> usize {
        SAVEDATA_MAGIC.len() + self.digest_len()
    }

    /// Offset of the compression body (and LZW header fields).
    pub fn body_offset(self) -> usize {
        self.tag_offset() + 4
    }

    /// Recorded thumbnail dimensions for this format generation.
    pub fn thumbnail_size(self) -> (u32, u32) {
        match self {
            Self::Md5 => (NATIVE_THUMBNAIL_WIDTH, NATIVE_THUMBNAIL_HEIGHT),
            Self::Xxh64 => (NATIVE_THUMBNAIL_WIDTH_V2, NATIVE_THUMBNAIL_HEIGHT_V2),
        }
    }
}

/// `.info` record generation. `Compact` is the 1300-byte layout with three
/// text fields and no version word; `Extended` is the 3632-byte version-2
/// layout with `1 + 2 * group_count` size-prefixed text fields and a trailing
/// u32 format version.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NativeInfoKind {
    #[default]
    Compact,
    Extended,
}

impl NativeInfoKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Extended => "extended",
        }
    }
}

/// Role of a numbered `data%03d` slot. The system/Clear role of slot 000 and
/// the auxiliary role of the 200+ band are recorded as hypotheses in the
/// format spec; the naming itself is deterministic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeSlotClass {
    System,
    Manual,
    Auxiliary,
}

impl NativeSlotClass {
    pub fn label(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Manual => "manual",
            Self::Auxiliary => "auxiliary",
        }
    }
}

pub fn classify_slot(slot: u32) -> NativeSlotClass {
    if slot == SYSTEM_SLOT {
        NativeSlotClass::System
    } else if slot >= AUXILIARY_SLOT_BASE {
        NativeSlotClass::Auxiliary
    } else {
        NativeSlotClass::Manual
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LzwBlockHeader {
    pub compressed_words: u32,
    pub raw_size: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LzwLayout {
    pub total_raw: u32,
    pub blocks: Vec<LzwBlockHeader>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedataReport {
    pub variant: NativeVariant,
    pub digest: Vec<u8>,
    pub compression: CompressionKind,
    pub raw: Vec<u8>,
    pub raw_hash: u64,
    pub lzw: Option<LzwLayout>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InfoReport {
    pub kind: NativeInfoKind,
    pub declared_len: u32,
    pub text_lens: Vec<usize>,
    pub capacities: Vec<u16>,
    pub group_count: u16,
    pub version: Option<u32>,
    pub padding_nonzero: usize,
    pub trailer: [u16; 8],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KsdReport {
    pub compressed_bytes: u64,
    pub raw_bytes: u64,
    pub raw_hash: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BitmapReport {
    pub width: u32,
    pub height: u32,
    pub bit_depth: u16,
    pub pixel_offset: u32,
    pub row_stride: u32,
    pub pixel_bytes: usize,
    pub canvas_hash: u64,
    pub trailing_ksd: Option<KsdReport>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KsdData {
    pub compressed: Vec<u8>,
    pub raw: Vec<u8>,
    pub raw_hash: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BitmapThumbnail {
    pub report: BitmapReport,
    pub canvas: Canvas,
    pub trailing_ksd: Option<KsdData>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThumbnailReport {
    pub width: u32,
    pub height: u32,
    pub bit_depth: u8,
    pub color_type: u8,
    pub interlace: u8,
    pub chunks: usize,
    pub idat_chunks: usize,
    pub idat_bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigReport {
    pub tag: String,
    pub first_u32: u32,
    pub available_after_tag: usize,
    pub trailing: usize,
    pub payload_exact: bool,
    pub trailing_ascii_runs: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NativeParsed {
    Savedata(SavedataReport),
    Info(InfoReport),
    Thumbnail(ThumbnailReport),
    Config(ConfigReport),
    Ksd(KsdReport),
    Bitmap(BitmapReport),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeFileKind {
    Savedata,
    Info,
    Thumbnail,
    Config,
    Ksd,
    Bitmap,
    Unknown,
}

impl NativeFileKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Savedata => "savedata",
            Self::Info => "info",
            Self::Thumbnail => "thumbnail",
            Self::Config => "config",
            Self::Ksd => "ksd",
            Self::Bitmap => "bitmap",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeFileReport {
    pub relative: String,
    pub bytes: usize,
    pub kind: NativeFileKind,
    pub slot: Option<u32>,
    pub outcome: Result<NativeParsed, NativeIssue>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeProbeReport {
    pub files: Vec<NativeFileReport>,
    pub skipped: Vec<String>,
}

pub fn parse_savedata(bytes: &[u8]) -> Result<SavedataReport, NativeIssue> {
    if bytes.len() > MAX_NATIVE_FILE_BYTES {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "container exceeds file bound",
        ));
    }
    if bytes.len() < SAVEDATA_MAGIC.len() {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "shorter than the container magic",
        ));
    }
    if &bytes[..SAVEDATA_MAGIC.len()] != SAVEDATA_MAGIC {
        return Err(NativeIssue::new(
            NativeIssueKind::BadMagic,
            "container magic does not match",
        ));
    }
    if bytes.len() < SAVEDATA_MAGIC.len() + NativeVariant::Xxh64.digest_len() {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "shorter than the digest field",
        ));
    }
    // Version 1 header: 16-byte MD5 over bytes[25..].
    if bytes.len() >= NativeVariant::Md5.body_offset() {
        let stored = &bytes[9..25];
        if md5(&bytes[25..]) == stored {
            return parse_savedata_body(bytes, NativeVariant::Md5, stored.to_vec());
        }
    }
    // Version 2 header: 8-byte XXH64 (seed 0) over bytes[17..].
    let xxh_offset = SAVEDATA_MAGIC.len() + NativeVariant::Xxh64.digest_len();
    let stored_v2 = &bytes[9..xxh_offset];
    if xxh64(&bytes[xxh_offset..], 0).to_le_bytes() == stored_v2 {
        if bytes.len() < NativeVariant::Xxh64.body_offset() {
            return Err(NativeIssue::new(
                NativeIssueKind::Truncated,
                "shorter than the compression tag",
            ));
        }
        return parse_savedata_body(bytes, NativeVariant::Xxh64, stored_v2.to_vec());
    }
    if bytes.len() < SAVEDATA_HEADER_LEN {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "shorter than the recorded header",
        ));
    }
    Err(NativeIssue::new(
        NativeIssueKind::DigestMismatch,
        "recorded digest does not match the remaining bytes",
    ))
}

fn parse_savedata_body(
    bytes: &[u8],
    variant: NativeVariant,
    digest: Vec<u8>,
) -> Result<SavedataReport, NativeIssue> {
    let tag_offset = variant.tag_offset();
    let body_offset = variant.body_offset();
    let tag = bytes
        .get(tag_offset..body_offset)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, "shorter than the tag"))?;
    if tag == RAW_TAG {
        let raw = bytes[body_offset..].to_vec();
        if raw.len() > MAX_DECOMPRESSED_BYTES {
            return Err(NativeIssue::new(
                NativeIssueKind::BadLength,
                "raw body exceeds the decoded bound",
            ));
        }
        return Ok(SavedataReport {
            variant,
            digest,
            compression: CompressionKind::Raw,
            raw_hash: fnv1a64(&raw),
            raw,
            lzw: None,
        });
    }
    if tag == LZW_TAG {
        let (raw, layout) = parse_lzw_body(bytes, body_offset)?;
        if raw.len() > MAX_DECOMPRESSED_BYTES {
            return Err(NativeIssue::new(
                NativeIssueKind::BadLength,
                "decoded body exceeds the decoded bound",
            ));
        }
        return Ok(SavedataReport {
            variant,
            digest,
            compression: CompressionKind::Lzw,
            raw_hash: fnv1a64(&raw),
            raw,
            lzw: Some(layout),
        });
    }
    Err(NativeIssue::new(
        NativeIssueKind::UnknownCompression,
        "compression tag is neither zero nor LZW",
    ))
}

/// Script metadata can carry the ordinary LZW block container directly,
/// without any native save envelope.
pub(crate) fn unpack_lzw_entry(bytes: &[u8]) -> Result<Vec<u8>, NativeIssue> {
    if !bytes.starts_with(LZW_TAG) {
        return Err(NativeIssue::new(NativeIssueKind::BadMagic, "missing LZW entry tag"));
    }
    parse_lzw_body(bytes, LZW_TAG.len()).map(|(decoded, _)|decoded)
}

fn parse_lzw_body(bytes: &[u8], fields_start: usize) -> Result<(Vec<u8>, LzwLayout), NativeIssue> {
    let total_raw = read_u32(bytes, fields_start)?;
    let block_count = read_u32(bytes, fields_start + 4)? as usize;
    if block_count == 0 || block_count > MAX_LZW_BLOCKS {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "LZW block count is outside the recorded range",
        ));
    }
    if total_raw as usize > MAX_DECOMPRESSED_BYTES {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "declared decoded length exceeds the bound",
        ));
    }
    let table_bytes = block_count
        .checked_mul(8)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "LZW header overflows"))?;
    let header_end = fields_start
        .checked_add(8)
        .and_then(|value| value.checked_add(table_bytes))
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "LZW header overflows"))?;
    if bytes.len() < header_end {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "shorter than the LZW block table",
        ));
    }
    let mut blocks = Vec::with_capacity(block_count);
    let mut compressed_words = 0u64;
    let mut raw_sum = 0u64;
    for index in 0..block_count {
        let offset = fields_start + 8 + index * 8;
        let words = read_u32(bytes, offset)?;
        let raw_size = read_u32(bytes, offset + 4)?;
        if raw_size as usize > MAX_DECOMPRESSED_BYTES {
            return Err(NativeIssue::new(
                NativeIssueKind::BadLength,
                "block decoded length exceeds the bound",
            ));
        }
        compressed_words = compressed_words
            .checked_add(words as u64)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "LZW length overflows"))?;
        raw_sum = raw_sum
            .checked_add(raw_size as u64)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "LZW length overflows"))?;
        blocks.push(LzwBlockHeader {
            compressed_words: words,
            raw_size,
        });
    }
    if raw_sum != total_raw as u64 {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "block raw lengths do not sum to the declared total",
        ));
    }
    let payload_bytes = compressed_words
        .checked_mul(2)
        .and_then(|value| usize::try_from(value).ok())
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "payload length overflows"))?;
    let expected_end = header_end
        .checked_add(payload_bytes)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "payload end overflows"))?;
    if bytes.len() < expected_end {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "shorter than the declared LZW payload",
        ));
    }
    if bytes.len() != expected_end {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "trailing bytes after the declared LZW payload",
        ));
    }
    let mut raw = Vec::new();
    let mut cursor = header_end;
    for block in &blocks {
        let block_bytes = block.compressed_words as usize * 2;
        let slice = bytes
            .get(cursor..cursor.saturating_add(block_bytes))
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, "LZW payload is short"))?;
        let decoded = decode_lzw_words(slice, block.raw_size as usize)?;
        if raw.len().saturating_add(decoded.len()) > total_raw as usize {
            return Err(NativeIssue::new(
                NativeIssueKind::BadLength,
                "decoded bytes exceed the declared total",
            ));
        }
        raw.extend_from_slice(&decoded);
        cursor += block_bytes;
    }
    if raw.len() != total_raw as usize {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "decoded length does not match the declared total",
        ));
    }
    Ok((
        raw,
        LzwLayout {
            total_raw,
            blocks,
        },
    ))
}

fn decode_lzw_words(bytes: &[u8], expected: usize) -> Result<Vec<u8>, NativeIssue> {
    if expected > MAX_DECOMPRESSED_BYTES {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "block decoded length exceeds the bound",
        ));
    }
    if !bytes.len().is_multiple_of(2) {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "compressed word stream has an odd byte length",
        ));
    }
    let mut table = base_lzw_table();
    let mut next_code: u32 = 257;
    let mut dictionary_bytes = 0usize;
    let mut output = Vec::new();
    let mut previous: Option<Vec<u8>> = None;
    for pair in bytes.as_chunks::<2>().0 {
        let code = u16::from_le_bytes(*pair) as u32;
        if code == 256 {
            table = base_lzw_table();
            next_code = 257;
            dictionary_bytes = 0;
            previous = None;
            continue;
        }
        let entry = lookup_lzw_entry(&table, code, next_code, previous.as_deref())?;
        if output.len().saturating_add(entry.len()) > expected {
            return Err(NativeIssue::new(
                NativeIssueKind::BadLength,
                "decoded block exceeds its declared length",
            ));
        }
        output.extend_from_slice(&entry);
        if let Some(prev) = previous.as_ref()
            && next_code <= MAX_LZW_DICTIONARY_CODE
        {
            let first = entry
                .first()
                .copied()
                .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadCode, "empty entry"))?;
            let mut added = Vec::with_capacity(prev.len() + 1);
            added.extend_from_slice(prev);
            added.push(first);
            dictionary_bytes = dictionary_bytes.checked_add(added.len()).ok_or_else(|| {
                NativeIssue::new(NativeIssueKind::BadLength, "dictionary size overflows")
            })?;
            if dictionary_bytes > MAX_LZW_DICTIONARY_BYTES {
                return Err(NativeIssue::new(
                    NativeIssueKind::BadLength,
                    "LZW dictionary exceeds the bound",
                ));
            }
            if next_code as usize == table.len() {
                table.push(added);
            }
            next_code += 1;
        }
        previous = Some(entry);
    }
    if output.len() != expected {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "decoded block length does not match its declared length",
        ));
    }
    Ok(output)
}

fn base_lzw_table() -> Vec<Vec<u8>> {
    let mut table = Vec::with_capacity(257);
    for value in 0..=255u8 {
        table.push(vec![value]);
    }
    table.push(Vec::new());
    table
}

fn lookup_lzw_entry(
    table: &[Vec<u8>],
    code: u32,
    next_code: u32,
    previous: Option<&[u8]>,
) -> Result<Vec<u8>, NativeIssue> {
    if code < 256 {
        return Ok(vec![code as u8]);
    }
    if let Some(entry) = table.get(code as usize)
        && !entry.is_empty()
    {
        return Ok(entry.clone());
    }
    if code == next_code
        && let Some(prev) = previous
        && let Some(first) = prev.first().copied()
    {
        let mut entry = Vec::with_capacity(prev.len() + 1);
        entry.extend_from_slice(prev);
        entry.push(first);
        return Ok(entry);
    }
    Err(NativeIssue::new(
        NativeIssueKind::BadCode,
        "LZW code is outside the dictionary",
    ))
}

pub fn parse_info(bytes: &[u8]) -> Result<InfoReport, NativeIssue> {
    if bytes.len() < INFO_FILE_LEN {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "shorter than the recorded fixed record length",
        ));
    }
    if bytes.len() == INFO_FILE_LEN {
        return parse_compact_info(bytes);
    }
    if bytes.len() < EXTENDED_INFO_FILE_LEN {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "shorter than the extended record length",
        ));
    }
    if bytes.len() > EXTENDED_INFO_FILE_LEN {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "longer than the recorded extended record length",
        ));
    }
    parse_extended_info(bytes)
}

fn parse_compact_info(bytes: &[u8]) -> Result<InfoReport, NativeIssue> {
    let declared_len = read_u32(bytes, 0)?;
    if declared_len != INFO_DECLARED_LEN {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "declared record length does not match the fixed layout",
        ));
    }
    let mut offset = 4usize;
    let mut text_lens = Vec::with_capacity(INFO_TEXT_FIELD_LENS.len());
    let mut capacities = Vec::with_capacity(INFO_TEXT_FIELD_LENS.len());
    let mut padding_nonzero = 0usize;
    for field_len in INFO_TEXT_FIELD_LENS.iter() {
        let field = bytes
            .get(offset..offset + field_len)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, "text field is short"))?;
        let end = field
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(field.len());
        if std::str::from_utf8(&field[..end]).is_err() {
            return Err(NativeIssue::new(
                NativeIssueKind::InvalidText,
                "text field is not valid UTF-8",
            ));
        }
        padding_nonzero += field[end..].iter().filter(|&&byte| byte != 0).count();
        text_lens.push(end);
        capacities.push(u16::try_from(*field_len).map_err(|_| {
            NativeIssue::new(NativeIssueKind::BadLength, "field length exceeds u16")
        })?);
        offset += field_len;
    }
    let trailer_slice = bytes
        .get(offset..offset + INFO_TRAILER_LEN)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, "trailer is short"))?;
    let mut trailer = [0u16; 8];
    for (index, slot) in trailer.iter_mut().enumerate() {
        let at = index * 2;
        let pair = trailer_slice
            .get(at..at + 2)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, "trailer is short"))?;
        *slot = u16::from_le_bytes([pair[0], pair[1]]);
    }
    Ok(InfoReport {
        kind: NativeInfoKind::Compact,
        declared_len,
        text_lens,
        capacities,
        group_count: 0,
        version: None,
        padding_nonzero,
        trailer,
    })
}

fn parse_extended_info(bytes: &[u8]) -> Result<InfoReport, NativeIssue> {
    let stored = bytes
        .get(0..EXTENDED_INFO_HASH_LEN)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, "digest is short"))?;
    let computed = xxh64(&bytes[EXTENDED_INFO_HEADER_LEN..], 0).to_le_bytes();
    if stored != computed {
        return Err(NativeIssue::new(
            NativeIssueKind::DigestMismatch,
            "extended info digest does not match the remaining bytes",
        ));
    }
    let declared_len = read_u32(bytes, 8)?;
    let group_count = read_u16(bytes, 12)?;
    let version = read_u32(bytes, EXTENDED_INFO_FILE_LEN - 4)?;
    if version != EXTENDED_INFO_VERSION {
        return Err(NativeIssue::new(
            NativeIssueKind::Unsupported,
            "extended info version is not recorded",
        ));
    }
    if group_count == 0 || group_count > 16 {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "extended info group count is outside the bound",
        ));
    }
    let expected_fields = 1usize
        .checked_add(
            usize::from(group_count)
                .checked_mul(2)
                .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "group count overflows"))?,
        )
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "group count overflows"))?;
    let fields_end = EXTENDED_INFO_FILE_LEN - EXTENDED_INFO_TAIL_LEN;
    let mut offset = EXTENDED_INFO_HEADER_LEN;
    let mut text_lens = Vec::with_capacity(expected_fields);
    let mut capacities = Vec::with_capacity(expected_fields);
    let mut padding_nonzero = 0usize;
    let mut capacity_sum = 0u64;
    for _ in 0..expected_fields {
        let capacity = usize::from(read_u16(bytes, offset)?);
        let start = offset
            .checked_add(2)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "field offset overflows"))?;
        if capacity == 0 {
            return Err(NativeIssue::new(
                NativeIssueKind::BadLength,
                "extended info field capacity is zero",
            ));
        }
        let end = start
            .checked_add(capacity)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "field end overflows"))?;
        if end > fields_end {
            return Err(NativeIssue::new(
                if end > EXTENDED_INFO_FILE_LEN {
                    NativeIssueKind::BadLength
                } else {
                    NativeIssueKind::Truncated
                },
                "extended info field exceeds the field area",
            ));
        }
        let field = bytes
            .get(start..end)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, "text field is short"))?;
        let len = field
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(field.len());
        if std::str::from_utf8(&field[..len]).is_err() {
            return Err(NativeIssue::new(
                NativeIssueKind::InvalidText,
                "text field is not valid UTF-8",
            ));
        }
        padding_nonzero += field[len..].iter().filter(|&&byte| byte != 0).count();
        text_lens.push(len);
        capacities.push(u16::try_from(capacity).map_err(|_| {
            NativeIssue::new(NativeIssueKind::BadLength, "field capacity exceeds u16")
        })?);
        capacity_sum = capacity_sum
            .checked_add(capacity as u64)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "capacity sum overflows"))?;
        offset = end;
    }
    if offset != fields_end {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "extended info fields do not fill the recorded field area",
        ));
    }
    if capacity_sum.checked_add(INFO_TRAILER_LEN as u64) != Some(u64::from(declared_len)) {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "declared record length does not match fields plus the time tail",
        ));
    }
    let trailer_slice = bytes
        .get(fields_end..fields_end + INFO_TRAILER_LEN)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, "trailer is short"))?;
    let mut trailer = [0u16; 8];
    for (index, slot) in trailer.iter_mut().enumerate() {
        let at = index * 2;
        let pair = trailer_slice
            .get(at..at + 2)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, "trailer is short"))?;
        *slot = u16::from_le_bytes([pair[0], pair[1]]);
    }
    Ok(InfoReport {
        kind: NativeInfoKind::Extended,
        declared_len,
        text_lens,
        capacities,
        group_count,
        version: Some(version),
        padding_nonzero,
        trailer,
    })
}

pub fn parse_thumbnail(bytes: &[u8]) -> Result<ThumbnailReport, NativeIssue> {
    const SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < SIGNATURE.len() {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "shorter than the PNG signature",
        ));
    }
    if &bytes[..8] != SIGNATURE {
        return Err(NativeIssue::new(
            NativeIssueKind::BadMagic,
            "PNG signature does not match",
        ));
    }
    let mut position = 8usize;
    let mut chunks = 0usize;
    let mut idat_chunks = 0usize;
    let mut idat_bytes = 0usize;
    let mut header: Option<(u32, u32, u8, u8, u8)> = None;
    let mut saw_end = false;
    while position < bytes.len() {
        if bytes.len() - position < 12 {
            return Err(NativeIssue::new(
                NativeIssueKind::Truncated,
                "shorter than a PNG chunk header",
            ));
        }
        let chunk_len = read_u32_be(bytes, position)? as usize;
        let chunk_type = &bytes[position + 4..position + 8];
        let data_start = position + 8;
        let data_end = data_start.checked_add(chunk_len).ok_or_else(|| {
            NativeIssue::new(NativeIssueKind::InvalidPng, "chunk length overflows")
        })?;
        let crc_end = data_end.checked_add(4).ok_or_else(|| {
            NativeIssue::new(NativeIssueKind::InvalidPng, "chunk length overflows")
        })?;
        if crc_end > bytes.len() {
            return Err(NativeIssue::new(
                NativeIssueKind::Truncated,
                "shorter than the declared PNG chunk",
            ));
        }
        let stored_crc = read_u32_be(bytes, data_end)?;
        let computed_crc = crc32(&bytes[position + 4..data_end]);
        if stored_crc != computed_crc {
            return Err(NativeIssue::new(
                NativeIssueKind::InvalidPng,
                "PNG chunk CRC does not match",
            ));
        }
        chunks += 1;
        if chunks == 1 && chunk_type != b"IHDR" {
            return Err(NativeIssue::new(
                NativeIssueKind::InvalidPng,
                "first PNG chunk is not IHDR",
            ));
        }
        if chunk_type == b"IHDR" {
            if header.is_some() || chunk_len != 13 {
                return Err(NativeIssue::new(
                    NativeIssueKind::InvalidPng,
                    "IHDR chunk has an unexpected shape",
                ));
            }
            let width = read_u32_be(bytes, data_start)?;
            let height = read_u32_be(bytes, data_start + 4)?;
            let bit_depth = bytes[data_start + 8];
            let color_type = bytes[data_start + 9];
            let compression = bytes[data_start + 10];
            let filter = bytes[data_start + 11];
            let interlace = bytes[data_start + 12];
            if width == 0 || height == 0 || width > 16384 || height > 16384 {
                return Err(NativeIssue::new(
                    NativeIssueKind::InvalidPng,
                    "IHDR dimensions are outside the bound",
                ));
            }
            if !valid_png_depth(color_type, bit_depth) {
                return Err(NativeIssue::new(
                    NativeIssueKind::InvalidPng,
                    "IHDR color type and bit depth are not valid",
                ));
            }
            if compression != 0 || filter != 0 || interlace > 1 {
                return Err(NativeIssue::new(
                    NativeIssueKind::InvalidPng,
                    "IHDR method fields are not valid",
                ));
            }
            header = Some((width, height, bit_depth, color_type, interlace));
        } else if chunk_type == b"IDAT" {
            idat_chunks += 1;
            idat_bytes = idat_bytes.checked_add(chunk_len).ok_or_else(|| {
                NativeIssue::new(NativeIssueKind::InvalidPng, "IDAT length overflows")
            })?;
        } else if chunk_type == b"IEND" {
            if chunk_len != 0 {
                return Err(NativeIssue::new(
                    NativeIssueKind::InvalidPng,
                    "IEND chunk is not empty",
                ));
            }
            saw_end = true;
            position = crc_end;
            if position != bytes.len() {
                return Err(NativeIssue::new(
                    NativeIssueKind::BadLength,
                    "trailing bytes after IEND",
                ));
            }
            break;
        }
        position = crc_end;
    }
    if !saw_end {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "PNG stream ends before IEND",
        ));
    }
    let (width, height, bit_depth, color_type, interlace) = header.ok_or_else(|| {
        NativeIssue::new(NativeIssueKind::InvalidPng, "PNG stream has no IHDR chunk")
    })?;
    Ok(ThumbnailReport {
        width,
        height,
        bit_depth,
        color_type,
        interlace,
        chunks,
        idat_chunks,
        idat_bytes,
    })
}

fn valid_png_depth(color_type: u8, bit_depth: u8) -> bool {
    match color_type {
        0 => matches!(bit_depth, 1 | 2 | 4 | 8 | 16),
        2 => matches!(bit_depth, 8 | 16),
        3 => matches!(bit_depth, 1 | 2 | 4 | 8),
        4 | 6 => matches!(bit_depth, 8 | 16),
        _ => false,
    }
}

pub fn parse_config(bytes: &[u8]) -> Result<ConfigReport, NativeIssue> {
    if bytes.len() < 5 {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "shorter than the configuration header",
        ));
    }
    let first_u32 = read_u32(bytes, 0)?;
    let tag_start = 4usize;
    let search_end = usize::min(bytes.len(), tag_start + 32);
    let nul = bytes[tag_start..search_end]
        .iter()
        .position(|&byte| byte == 0)
        .ok_or_else(|| {
            NativeIssue::new(
                NativeIssueKind::InvalidConfig,
                "configuration tag is unterminated",
            )
        })?;
    if nul == 0 {
        return Err(NativeIssue::new(
            NativeIssueKind::InvalidConfig,
            "configuration tag is empty",
        ));
    }
    let tag_bytes = &bytes[tag_start..tag_start + nul];
    if !tag_bytes
        .iter()
        .all(|&byte| (0x20..=0x7e).contains(&byte))
    {
        return Err(NativeIssue::new(
            NativeIssueKind::InvalidConfig,
            "configuration tag is not printable ASCII",
        ));
    }
    let tag = std::str::from_utf8(tag_bytes)
        .map_err(|_| NativeIssue::new(NativeIssueKind::InvalidConfig, "tag is not UTF-8"))?
        .to_string();
    let payload_start = tag_start + nul + 1;
    let available_after_tag = bytes.len() - payload_start;
    let declared = first_u32 as usize;
    let payload_exact = declared == available_after_tag;
    let trailing = available_after_tag.saturating_sub(declared);
    let trailing_ascii_runs = ascii_runs(&bytes[payload_start..]);
    Ok(ConfigReport {
        tag,
        first_u32,
        available_after_tag,
        trailing,
        payload_exact,
        trailing_ascii_runs,
    })
}

fn ascii_runs(bytes: &[u8]) -> usize {
    let mut runs = 0usize;
    let mut current = 0usize;
    for &byte in bytes {
        if (0x20..=0x7e).contains(&byte) {
            current += 1;
        } else {
            if current >= 4 {
                runs += 1;
            }
            current = 0;
        }
    }
    if current >= 4 {
        runs += 1;
    }
    runs
}

/// Decoded `.info` record. Compact records hold three text fields; extended
/// records preserve every size-prefixed text field, capacities and version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeInfo {
    pub kind: NativeInfoKind,
    pub texts: Vec<String>,
    pub capacities: Vec<u16>,
    pub trailer: [u16; 8],
    pub padding_nonzero: usize,
    pub declared_len: u32,
    pub group_count: u16,
    pub version: Option<u32>,
}

/// Parse one `.ksd` system-data container: 5-byte magic, u64 compressed
/// length, u64 decoded length and a bounded zlib stream. The decoded bytes
/// stay opaque; only length, hash and determinism are exposed.
pub fn parse_ksd(bytes: &[u8]) -> Result<KsdReport, NativeIssue> {
    parse_ksd_inner(bytes).map(|(report, _)| report)
}

pub fn decode_ksd(bytes: &[u8]) -> Result<KsdData, NativeIssue> {
    let (_, raw) = parse_ksd_inner(bytes)?;
    if bytes.len() < KSD_HEADER_LEN {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "ksd header is short",
        ));
    }
    Ok(KsdData {
        compressed: bytes[KSD_HEADER_LEN..].to_vec(),
        raw_hash: fnv1a64(&raw),
        raw,
    })
}

fn parse_ksd_inner(bytes: &[u8]) -> Result<(KsdReport, Vec<u8>), NativeIssue> {
    if bytes.len() > MAX_NATIVE_FILE_BYTES {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "ksd container exceeds the file bound",
        ));
    }
    if bytes.len() < KSD_HEADER_LEN {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "shorter than the ksd header",
        ));
    }
    let magic = bytes
        .get(0..KSD_MAGIC.len())
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, "ksd magic is short"))?;
    if magic != KSD_MAGIC {
        return Err(NativeIssue::new(
            NativeIssueKind::BadMagic,
            "ksd magic does not match",
        ));
    }
    let compressed_len = read_u64(bytes, 5)?;
    let raw_len = read_u64(bytes, 13)?;
    let available = (bytes.len() - KSD_HEADER_LEN) as u64;
    if compressed_len > available {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "ksd payload is shorter than its declared length",
        ));
    }
    if compressed_len != available {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "trailing bytes after the declared ksd payload",
        ));
    }
    if compressed_len > MAX_NATIVE_FILE_BYTES as u64 {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "ksd compressed length exceeds the file bound",
        ));
    }
    if raw_len > MAX_KSD_RAW_BYTES as u64 {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "ksd decoded length exceeds the bound",
        ));
    }
    let expected = usize::try_from(raw_len).map_err(|_| {
        NativeIssue::new(NativeIssueKind::BadLength, "ksd decoded length overflows")
    })?;
    let compressed = bytes
        .get(KSD_HEADER_LEN..)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, "ksd payload is short"))?;
    let raw = inflate_zlib_bounded(compressed, expected, NativeIssueKind::InvalidKsd)?;
    let report = KsdReport {
        compressed_bytes: compressed_len,
        raw_bytes: raw_len,
        raw_hash: fnv1a64(&raw),
    };
    Ok((report, raw))
}

fn inflate_zlib_bounded(
    input: &[u8],
    expected: usize,
    kind: NativeIssueKind,
) -> Result<Vec<u8>, NativeIssue> {
    if expected > MAX_KSD_RAW_BYTES {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "zlib decoded length exceeds the bound",
        ));
    }
    let mut decoder = Decompress::new(true);
    let mut output = Vec::new();
    let mut input_pos = 0usize;
    let mut buffer = [0u8; 8192];
    loop {
        let before_in = decoder.total_in();
        let before_out = decoder.total_out();
        let status = decoder
            .decompress(&input[input_pos..], &mut buffer, FlushDecompress::None)
            .map_err(|_| NativeIssue::new(kind, "zlib stream is invalid"))?;
        let consumed = decoder.total_in().saturating_sub(before_in);
        let produced = decoder.total_out().saturating_sub(before_out);
        let produced_usize = usize::try_from(produced).map_err(|_| {
            NativeIssue::new(NativeIssueKind::BadLength, "zlib output length overflows")
        })?;
        if produced_usize > 0 {
            let next = output.len().checked_add(produced_usize).ok_or_else(|| {
                NativeIssue::new(NativeIssueKind::BadLength, "zlib output length overflows")
            })?;
            if next > expected {
                return Err(NativeIssue::new(
                    NativeIssueKind::BadLength,
                    "zlib output exceeds the declared length",
                ));
            }
            output.extend_from_slice(&buffer[..produced_usize]);
        }
        input_pos = input_pos.checked_add(consumed as usize).ok_or_else(|| {
            NativeIssue::new(NativeIssueKind::BadLength, "zlib input position overflows")
        })?;
        if input_pos > input.len() {
            return Err(NativeIssue::new(
                NativeIssueKind::Truncated,
                "zlib input position exceeds the stream",
            ));
        }
        match status {
            Status::StreamEnd => break,
            Status::Ok | Status::BufError => {
                if consumed == 0 && produced == 0 {
                    return Err(NativeIssue::new(
                        if input_pos >= input.len() {
                            NativeIssueKind::Truncated
                        } else {
                            kind
                        },
                        "zlib stream makes no progress",
                    ));
                }
            }
        }
    }
    if output.len() != expected {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "zlib decoded length does not match the declared length",
        ));
    }
    if input_pos != input.len() {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "trailing bytes after the zlib stream",
        ));
    }
    Ok(output)
}

impl KsdData {
    pub fn parse(bytes: &[u8]) -> Result<Self, NativeIssue> {
        decode_ksd(bytes)
    }

    pub fn from_raw(raw: Vec<u8>) -> Result<Self, NativeIssue> {
        if raw.len() > MAX_KSD_RAW_BYTES {
            return Err(NativeIssue::new(
                NativeIssueKind::BadLength,
                "ksd raw payload exceeds the bound",
            ));
        }
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(&raw)
            .map_err(|_| NativeIssue::new(NativeIssueKind::InvalidKsd, "zlib encode failed"))?;
        let compressed = encoder
            .finish()
            .map_err(|_| NativeIssue::new(NativeIssueKind::InvalidKsd, "zlib encode failed"))?;
        if compressed.len() > MAX_NATIVE_FILE_BYTES {
            return Err(NativeIssue::new(
                NativeIssueKind::BadLength,
                "ksd compressed payload exceeds the file bound",
            ));
        }
        Ok(Self {
            raw_hash: fnv1a64(&raw),
            compressed,
            raw,
        })
    }

    pub fn report(&self) -> Result<KsdReport, NativeIssue> {
        let raw_len = u64::try_from(self.raw.len()).map_err(|_| {
            NativeIssue::new(NativeIssueKind::BadLength, "ksd raw length overflows")
        })?;
        let compressed_len = u64::try_from(self.compressed.len()).map_err(|_| {
            NativeIssue::new(NativeIssueKind::BadLength, "ksd compressed length overflows")
        })?;
        Ok(KsdReport {
            compressed_bytes: compressed_len,
            raw_bytes: raw_len,
            raw_hash: self.raw_hash,
        })
    }

    pub fn encode(&self) -> Result<Vec<u8>, NativeIssue> {
        if self.raw.len() > MAX_KSD_RAW_BYTES {
            return Err(NativeIssue::new(
                NativeIssueKind::BadLength,
                "ksd raw payload exceeds the bound",
            ));
        }
        if fnv1a64(&self.raw) != self.raw_hash {
            return Err(NativeIssue::new(
                NativeIssueKind::BadLength,
                "ksd raw payload does not match its recorded hash",
            ));
        }
        let total = KSD_HEADER_LEN
            .checked_add(self.compressed.len())
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "ksd length overflows"))?;
        if self.compressed.is_empty() || total > MAX_NATIVE_FILE_BYTES {
            return Err(NativeIssue::new(
                NativeIssueKind::BadLength,
                "ksd compressed payload exceeds the file bound",
            ));
        }
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&KSD_MAGIC);
        out.extend_from_slice(&(self.compressed.len() as u64).to_le_bytes());
        out.extend_from_slice(&(self.raw.len() as u64).to_le_bytes());
        out.extend_from_slice(&self.compressed);
        Ok(out)
    }

    pub fn summary_line(&self) -> String {
        format!(
            "ksd compressed_bytes={} raw_bytes={} raw_hash={:016x}",
            self.compressed.len(),
            self.raw.len(),
            self.raw_hash
        )
    }
}

/// Parse a bitmap thumbnail variant (`BM`, BITMAPINFOHEADER, 24-bit BI_RGB,
/// bottom-up rows). A trailing `.ksd` container after the bitmap bytes is
/// validated and preserved.
pub fn parse_bitmap(bytes: &[u8]) -> Result<BitmapThumbnail, NativeIssue> {
    if bytes.len() > MAX_NATIVE_FILE_BYTES {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "bitmap exceeds the file bound",
        ));
    }
    if bytes.len() < BITMAP_PIXEL_OFFSET_MIN {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "shorter than the bitmap header",
        ));
    }
    let magic = bytes
        .get(0..2)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, "bitmap magic is short"))?;
    if magic != b"BM" {
        return Err(NativeIssue::new(
            NativeIssueKind::BadMagic,
            "bitmap magic does not match",
        ));
    }
    let file_size = read_u32(bytes, 2)?;
    let pixel_offset = read_u32(bytes, 10)?;
    let dib_size = read_u32(bytes, 14)?;
    if dib_size as usize != BITMAP_INFO_HEADER_LEN {
        return Err(NativeIssue::new(
            NativeIssueKind::InvalidBitmap,
            "bitmap info header size is not recorded",
        ));
    }
    let width_signed = read_i32(bytes, 18)?;
    let height_signed = read_i32(bytes, 22)?;
    if width_signed <= 0 || height_signed <= 0 {
        return Err(NativeIssue::new(
            NativeIssueKind::InvalidBitmap,
            "bitmap dimensions must be positive",
        ));
    }
    let width = u32::try_from(width_signed).map_err(|_| {
        NativeIssue::new(NativeIssueKind::InvalidBitmap, "bitmap width overflows")
    })?;
    let height = u32::try_from(height_signed).map_err(|_| {
        NativeIssue::new(NativeIssueKind::InvalidBitmap, "bitmap height overflows")
    })?;
    if width > MAX_BITMAP_DIMENSION || height > MAX_BITMAP_DIMENSION {
        return Err(NativeIssue::new(
            NativeIssueKind::InvalidBitmap,
            "bitmap dimensions exceed the bound",
        ));
    }
    let planes = read_u16(bytes, 26)?;
    let bit_depth = read_u16(bytes, 28)?;
    let compression = read_u32(bytes, 30)?;
    let image_size = read_u32(bytes, 34)?;
    if planes != 1 || bit_depth != BITMAP_BIT_DEPTH || compression != 0 {
        return Err(NativeIssue::new(
            NativeIssueKind::InvalidBitmap,
            "bitmap format is not 24-bit BI_RGB",
        ));
    }
    let row_bytes = usize::try_from(width)
        .ok()
        .and_then(|value| value.checked_mul(3))
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::InvalidBitmap, "row size overflows"))?;
    let row_stride = row_bytes
        .checked_add(3)
        .map(|value| value & !3)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::InvalidBitmap, "row stride overflows"))?;
    let pixel_bytes = row_stride
        .checked_mul(height as usize)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::InvalidBitmap, "pixel size overflows"))?;
    let expected_size = (pixel_offset as usize)
        .checked_add(pixel_bytes)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::InvalidBitmap, "bitmap size overflows"))?;
    if expected_size != file_size as usize {
        return Err(NativeIssue::new(
            NativeIssueKind::InvalidBitmap,
            "bitmap declared size does not match its headers",
        ));
    }
    if expected_size > bytes.len() {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "bitmap pixel data is short",
        ));
    }
    if (pixel_offset as usize) < BITMAP_PIXEL_OFFSET_MIN {
        return Err(NativeIssue::new(
            NativeIssueKind::InvalidBitmap,
            "bitmap pixel offset overlaps the header",
        ));
    }
    if image_size != 0 && image_size as usize != pixel_bytes {
        return Err(NativeIssue::new(
            NativeIssueKind::InvalidBitmap,
            "bitmap image size does not match its dimensions",
        ));
    }
    let trailing_ksd = if expected_size < bytes.len() {
        let trailing = bytes
            .get(expected_size..)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, "bitmap trailing is short"))?;
        Some(KsdData::parse(trailing)?)
    } else {
        None
    };
    let mut canvas = Canvas::new(width, height).map_err(|_| {
        NativeIssue::new(
            NativeIssueKind::InvalidBitmap,
            "bitmap canvas allocation failed",
        )
    })?;
    let pixel_base = pixel_offset as usize;
    for y in 0..height as usize {
        let source_row = (height as usize - 1).saturating_sub(y);
        let row_start = pixel_base
            .checked_add(source_row.saturating_mul(row_stride))
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::InvalidBitmap, "row offset overflows"))?;
        for x in 0..width as usize {
            let at = row_start
                .checked_add(x.saturating_mul(3))
                .ok_or_else(|| {
                    NativeIssue::new(NativeIssueKind::InvalidBitmap, "pixel offset overflows")
                })?;
            let pixel = bytes
                .get(at..at.saturating_add(3))
                .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, "bitmap pixel is short"))?;
            let target = (y * width as usize + x) * 4;
            let slot = canvas
                .pixels
                .get_mut(target..target + 4)
                .ok_or_else(|| {
                    NativeIssue::new(NativeIssueKind::InvalidBitmap, "bitmap pixel target is short")
                })?;
            slot[0] = pixel[2];
            slot[1] = pixel[1];
            slot[2] = pixel[0];
            slot[3] = 255;
        }
    }
    let canvas_hash = fnv1a64(&canvas.pixels);
    let report = BitmapReport {
        width,
        height,
        bit_depth,
        pixel_offset,
        row_stride: u32::try_from(row_stride).map_err(|_| {
            NativeIssue::new(NativeIssueKind::InvalidBitmap, "row stride overflows")
        })?,
        pixel_bytes,
        canvas_hash,
        trailing_ksd: match &trailing_ksd {
            Some(ksd) => Some(ksd.report()?),
            None => None,
        },
    };
    Ok(BitmapThumbnail {
        report,
        canvas,
        trailing_ksd,
    })
}

/// Encode an RGBA8 canvas as the 24-bit bottom-up bitmap thumbnail variant.
pub fn encode_bitmap_thumbnail(canvas: &Canvas) -> Result<Vec<u8>, NativeIssue> {
    if canvas.width == 0
        || canvas.height == 0
        || canvas.width > MAX_BITMAP_DIMENSION
        || canvas.height > MAX_BITMAP_DIMENSION
    {
        return Err(NativeIssue::new(
            NativeIssueKind::InvalidBitmap,
            "bitmap canvas dimensions are outside the bound",
        ));
    }
    let expected_pixels = (canvas.width as usize)
        .checked_mul(canvas.height as usize)
        .and_then(|value| value.checked_mul(4))
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::InvalidBitmap, "canvas size overflows"))?;
    if canvas.pixels.len() != expected_pixels {
        return Err(NativeIssue::new(
            NativeIssueKind::InvalidBitmap,
            "bitmap canvas buffer does not match its dimensions",
        ));
    }
    let row_bytes = (canvas.width as usize)
        .checked_mul(3)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::InvalidBitmap, "row size overflows"))?;
    let row_stride = row_bytes
        .checked_add(3)
        .map(|value| value & !3)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::InvalidBitmap, "row stride overflows"))?;
    let pixel_bytes = row_stride
        .checked_mul(canvas.height as usize)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::InvalidBitmap, "pixel size overflows"))?;
    let file_size = BITMAP_PIXEL_OFFSET_MIN
        .checked_add(pixel_bytes)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::InvalidBitmap, "bitmap size overflows"))?;
    if file_size > MAX_NATIVE_FILE_BYTES {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "encoded bitmap exceeds the file bound",
        ));
    }
    let file_size_u32 = u32::try_from(file_size).map_err(|_| {
        NativeIssue::new(NativeIssueKind::InvalidBitmap, "bitmap size overflows u32")
    })?;
    let mut out = Vec::with_capacity(file_size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&file_size_u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(BITMAP_PIXEL_OFFSET_MIN as u32).to_le_bytes());
    out.extend_from_slice(&(BITMAP_INFO_HEADER_LEN as u32).to_le_bytes());
    out.extend_from_slice(&(canvas.width as i32).to_le_bytes());
    out.extend_from_slice(&(canvas.height as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&BITMAP_BIT_DEPTH.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    let width = canvas.width as usize;
    let height = canvas.height as usize;
    for y in (0..height).rev() {
        for x in 0..width {
            let at = (y * width + x) * 4;
            let pixel = canvas
                .pixels
                .get(at..at + 4)
                .ok_or_else(|| NativeIssue::new(NativeIssueKind::InvalidBitmap, "pixel is short"))?;
            out.push(pixel[2]);
            out.push(pixel[1]);
            out.push(pixel[0]);
        }
        out.extend(std::iter::repeat_n(0u8, row_stride - row_bytes));
    }
    if out.len() != file_size {
        return Err(NativeIssue::new(
            NativeIssueKind::InvalidBitmap,
            "encoded bitmap length does not match its headers",
        ));
    }
    Ok(out)
}

impl BitmapThumbnail {
    pub fn encode(&self) -> Result<Vec<u8>, NativeIssue> {
        let mut out = encode_bitmap_thumbnail(&self.canvas)?;
        if let Some(ksd) = &self.trailing_ksd {
            out.extend_from_slice(&ksd.encode()?);
        }
        if out.len() > MAX_NATIVE_FILE_BYTES {
            return Err(NativeIssue::new(
                NativeIssueKind::BadLength,
                "encoded bitmap exceeds the file bound",
            ));
        }
        Ok(out)
    }
}

/// Decoded `.thm` thumbnail: layout report plus the RGBA8 canvas.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeThumbnail {
    pub report: ThumbnailReport,
    pub canvas: Canvas,
}

/// One decoded native slot. The container body is kept byte-for-byte; its
/// internal fields are not interpreted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeSlotImport {
    pub slot: u32,
    pub container: SavedataReport,
    pub info: Option<NativeInfo>,
    pub thumbnail: Option<NativeThumbnail>,
}

/// Serializable `.info` metadata needed to rebuild an extended record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeInfoMeta {
    pub kind: NativeInfoKind,
    pub declared_len: u32,
    pub capacities: Vec<u16>,
    pub group_count: u16,
    pub version: Option<u32>,
}

/// Serializable origin of a native slot carried by a core save snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeOrigin {
    pub slot: u32,
    #[serde(default, skip_serializing_if = "NativeVariant::is_md5")]
    pub variant: NativeVariant,
    pub compression: String,
    pub payload_bytes: usize,
    pub payload_hash: u64,
    pub lzw_blocks: Vec<u32>,
    pub info_texts: Vec<String>,
    pub info_trailer: Vec<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub info_meta: Option<NativeInfoMeta>,
    pub thumbnail: Option<(u32, u32)>,
    pub body_semantics: String,
    /// Verbatim original body bytes as lowercase hex, so a snapshot can be
    /// written back to a native slot without interpreting the opaque fields.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub payload_hex: String,
    /// Verified semantic fields decoded from the body; `None` when the body
    /// does not match a recorded layout and remains fully opaque.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_state: Option<NativeBodyState>,
}

impl NativeInfo {
    pub fn text_lens_label(&self) -> String {
        self.texts
            .iter()
            .map(|text| text.len().to_string())
            .collect::<Vec<_>>()
            .join("/")
    }

    pub fn info_hash(&self) -> u64 {
        fnv1a64(self.texts.join("\u{1f}").as_bytes())
    }

    /// Extra summary fields describing the extended layout; empty for the
    /// compact record so existing summaries stay byte-identical.
    pub fn variant_extra(&self) -> String {
        if self.kind != NativeInfoKind::Extended {
            return String::new();
        }
        let capacities: Vec<String> = self.capacities.iter().map(u16::to_string).collect();
        format!(
            " info_kind=extended info_version={} info_caps={}",
            self.version.unwrap_or(0),
            capacities.join("/")
        )
    }
}

impl NativeVariant {
    pub fn summary_extra(self) -> String {
        match self {
            Self::Md5 => String::new(),
            Self::Xxh64 => " container_variant=xxh64".to_string(),
        }
    }
}

impl NativeSlotImport {
    pub fn class(&self) -> NativeSlotClass {
        classify_slot(self.slot)
    }

    pub fn origin(&self) -> NativeOrigin {
        NativeOrigin {
            slot: self.slot,
            variant: self.container.variant,
            compression: self.container.compression.label().to_string(),
            payload_bytes: self.container.raw.len(),
            payload_hash: self.container.raw_hash,
            lzw_blocks: self
                .container
                .lzw
                .as_ref()
                .map(|layout| layout.blocks.iter().map(|block| block.raw_size).collect())
                .unwrap_or_default(),
            info_texts: self
                .info
                .as_ref()
                .map(|info| info.texts.clone())
                .unwrap_or_default(),
            info_trailer: self
                .info
                .as_ref()
                .map(|info| info.trailer.to_vec())
                .unwrap_or_default(),
            info_meta: self.info.as_ref().and_then(|info| {
                (info.kind == NativeInfoKind::Extended).then(|| NativeInfoMeta {
                    kind: info.kind,
                    declared_len: info.declared_len,
                    capacities: info.capacities.clone(),
                    group_count: info.group_count,
                    version: info.version,
                })
            }),
            thumbnail: self
                .thumbnail
                .as_ref()
                .map(|thumbnail| (thumbnail.canvas.width, thumbnail.canvas.height)),
            body_semantics: "opaque".to_string(),
            payload_hex: encode_hex(&self.container.raw),
            body_state: decode_native_body(self.container.variant, &self.container.raw).ok(),
        }
    }

    /// Decode the verified fields of this slot body. The raw body stays
    /// available in `container.raw` and is never rewritten.
    pub fn decode_body(&self) -> Result<NativeBodyState, NativeIssue> {
        decode_native_body(self.container.variant, &self.container.raw)
    }

    /// Deterministic body decode summary line without text content.
    pub fn body_summary_line(&self) -> String {
        match self.decode_body() {
            Ok(state) => format!("body slot={:03} {}", self.slot, state.summary_line()),
            Err(issue) => format!(
                "body slot={:03} status={}",
                self.slot,
                issue.kind.label()
            ),
        }
    }

    /// Deterministic numeric summary without text content.
    pub fn summary_line(&self) -> String {
        let info = match &self.info {
            Some(info) => {
                let trailer: Vec<String> = info.trailer.iter().map(u16::to_string).collect();
                format!(
                    "info_text_lens={} info_hash={:016x} trailer={}{}",
                    info.text_lens_label(),
                    info.info_hash(),
                    trailer.join(","),
                    info.variant_extra()
                )
            }
            None => "info=absent".to_string(),
        };
        let thumbnail = match &self.thumbnail {
            Some(thumbnail) => format!(
                "thumb={}x{} thumb_hash={:016x}",
                thumbnail.canvas.width,
                thumbnail.canvas.height,
                fnv1a64(&thumbnail.canvas.pixels)
            ),
            None => "thumb=absent".to_string(),
        };
        format!(
            "slot={:03} compression={} payload_bytes={} payload_hash={:016x}{} {} {}",
            self.slot,
            self.container.compression.label(),
            self.container.raw.len(),
            self.container.raw_hash,
            self.container.variant.summary_extra(),
            info,
            thumbnail
        )
    }
}

/// Parse the text fields of an `.info` record after validating its fixed
/// layout. Text is preserved verbatim as UTF-8; roles stay uninterpreted.
pub fn decode_info(bytes: &[u8]) -> Result<NativeInfo, NativeIssue> {
    let report = parse_info(bytes)?;
    let mut texts = Vec::with_capacity(report.text_lens.len());
    let mut offset = match report.kind {
        NativeInfoKind::Compact => 4usize,
        NativeInfoKind::Extended => EXTENDED_INFO_HEADER_LEN,
    };
    for (index, field_len) in report.capacities.iter().map(|cap| *cap as usize).enumerate() {
        if report.kind == NativeInfoKind::Extended {
            offset = offset
                .checked_add(2)
                .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "info field overflows"))?;
        }
        let end = offset
            .checked_add(field_len)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "info field overflows"))?;
        let field = bytes
            .get(offset..end)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, "text field is short"))?;
        let nul = report
            .text_lens
            .get(index)
            .copied()
            .unwrap_or(field.len())
            .min(field.len());
        let text = std::str::from_utf8(&field[..nul]).map_err(|_| {
            NativeIssue::new(NativeIssueKind::InvalidText, "text field is not valid UTF-8")
        })?;
        texts.push(text.to_string());
        offset = end;
    }
    Ok(NativeInfo {
        kind: report.kind,
        texts,
        capacities: report.capacities,
        trailer: report.trailer,
        padding_nonzero: report.padding_nonzero,
        declared_len: report.declared_len,
        group_count: report.group_count,
        version: report.version,
    })
}

/// Validate the PNG chunk structure and decode the thumbnail into RGBA8.
pub fn decode_thumbnail(bytes: &[u8]) -> Result<NativeThumbnail, NativeIssue> {
    let report = parse_thumbnail(bytes)?;
    let canvas = crate::save::format::decode_png(bytes)
        .map_err(|error| NativeIssue::new(NativeIssueKind::InvalidPng, error.to_string()))?;
    if canvas.width != report.width || canvas.height != report.height {
        return Err(NativeIssue::new(
            NativeIssueKind::InvalidPng,
            "decoded thumbnail size does not match IHDR",
        ));
    }
    Ok(NativeThumbnail { report, canvas })
}

/// Decode one native slot from its container bytes and optional paired
/// `.info` and `.thm` contents. Version branching uses only recorded facts:
/// the compression tag inside the container and the `.info` declared length;
/// the body prefix is carried verbatim and never branched on.
pub fn decode_slot(
    relative: &str,
    dat_bytes: &[u8],
    info_bytes: Option<&[u8]>,
    thumbnail_bytes: Option<&[u8]>,
) -> Result<NativeSlotImport, NativeIssue> {
    let name = relative
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(relative)
        .to_ascii_lowercase();
    if !(name.starts_with("data") && name.ends_with(".dat")) {
        return Err(NativeIssue::new(
            NativeIssueKind::Unsupported,
            "not a data slot container name",
        ));
    }
    let slot = slot_of(relative).ok_or_else(|| {
        NativeIssue::new(NativeIssueKind::Unsupported, "slot number is not recorded by name")
    })?;
    let container = parse_savedata(dat_bytes)?;
    let info = info_bytes.map(decode_info).transpose()?;
    let thumbnail = thumbnail_bytes.map(decode_thumbnail).transpose()?;
    Ok(NativeSlotImport {
        slot,
        container,
        info,
        thumbnail,
    })
}

/// One rejected slot component during a directory import.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeRejection {
    pub file: String,
    pub kind: NativeIssueKind,
}

/// Result of reading a savedata directory without modifying it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NativeDirectoryImport {
    pub slots: Vec<NativeSlotImport>,
    pub rejected: Vec<NativeRejection>,
    pub ignored: usize,
    pub skipped: usize,
}

impl NativeDirectoryImport {
    pub fn rejected_by_reason(&self) -> BTreeMap<&'static str, usize> {
        let mut counts = BTreeMap::new();
        for rejection in &self.rejected {
            *counts.entry(rejection.kind.label()).or_insert(0) += 1;
        }
        counts
    }

    pub fn slot_lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .slots
            .iter()
            .map(NativeSlotImport::summary_line)
            .collect();
        lines.sort();
        lines
    }

    /// Digest over the imported slot summaries only; rejections do not alter
    /// the imported state of a session.
    pub fn slots_digest(&self) -> u64 {
        fnv1a64(self.slot_lines().join("\n").as_bytes())
    }

    pub fn body_lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .slots
            .iter()
            .map(NativeSlotImport::body_summary_line)
            .collect();
        lines.sort();
        lines
    }

    pub fn body_summary(&self) -> NativeBodySummary {
        let mut summary = NativeBodySummary {
            slots: self.slots.len(),
            ..NativeBodySummary::default()
        };
        for slot in &self.slots {
            if let Ok(state) = slot.decode_body() {
                summary.decoded += 1;
                summary.verified_fields += state.verified_fields;
                summary.unknown_fields += state.unknown_fields;
                summary.unknown_bytes += state.unknown_bytes;
                summary.history_records += state.history_records;
                summary.queue_records += state.queue_records;
            }
        }
        summary.digest = fnv1a64(self.body_lines().join("\n").as_bytes());
        summary
    }

    pub fn report_hash(&self) -> u64 {
        fnv1a64(self.render_detail().as_bytes())
    }

    fn render_detail(&self) -> String {
        let mut lines = self.slot_lines();
        lines.extend(self.body_lines());
        let mut rejected: Vec<String> = self
            .rejected
            .iter()
            .map(|rejection| {
                format!(
                    "rejected file={} reason={}",
                    rejection.file,
                    rejection.kind.label()
                )
            })
            .collect();
        rejected.sort();
        lines.extend(rejected);
        lines.join("\n")
    }

    pub fn render(&self) -> String {
        let mut lines = self.slot_lines();
        lines.extend(self.body_lines());
        let mut rejected: Vec<String> = self
            .rejected
            .iter()
            .map(|rejection| {
                format!(
                    "rejected file={} reason={}",
                    rejection.file,
                    rejection.kind.label()
                )
            })
            .collect();
        rejected.sort();
        lines.extend(rejected);
        let body = self.body_summary();
        lines.push(format!(
            "native_import slots={} rejected={} ignored={} skipped={} body_decoded={} body_verified_fields={} body_unknown_fields={} body_unknown_bytes={} body_state_digest={:016x} hash={:016x}",
            self.slots.len(),
            self.rejected.len(),
            self.ignored,
            self.skipped,
            body.decoded,
            body.verified_fields,
            body.unknown_fields,
            body.unknown_bytes,
            body.digest,
            self.report_hash()
        ));
        lines.join("\n")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SlotPart {
    Data,
    Info,
    Thumbnail,
}

fn slot_file(name: &str) -> Option<(u32, SlotPart)> {
    let lower = name.to_ascii_lowercase();
    let part = if lower.ends_with(".dat") {
        SlotPart::Data
    } else if lower.ends_with(".info") {
        SlotPart::Info
    } else if lower.ends_with(".thm") {
        SlotPart::Thumbnail
    } else {
        return None;
    };
    let rest = lower.strip_prefix("data")?;
    let stem = rest.split('.').next()?;
    if stem.is_empty() || stem.len() > 6 || !stem.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let slot: u32 = stem.parse().ok()?;
    Some((slot, part))
}

/// Whether a file name is a native slot metadata (`.info`) file.
pub fn is_native_slot_metadata(name: &str) -> bool {
    matches!(slot_file(name), Some((_, SlotPart::Info)))
}

/// Whether a real directory directly holds at least one original native slot
/// whose metadata parses under a recorded layout, whose first text field
/// matches `expected_title` after whitespace/case normalisation, and whose
/// sibling container passes its recorded digest. Read-only and bounded.
pub fn directory_matches_slot_title(directory: &Path, expected_title: &str) -> bool {
    let Ok(metadata) = fs::symlink_metadata(directory) else {
        return false;
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return false;
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return false;
    };
    let mut names: Vec<String> = Vec::new();
    for (index, entry) in entries.flatten().enumerate() {
        if index >= MAX_NATIVE_SCAN_ENTRIES {
            break;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() || !kind.is_file() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str() {
            names.push(name.to_string());
        }
    }
    names.sort();
    for name in &names {
        if !is_native_slot_metadata(name) {
            continue;
        }
        let Some((slot, _)) = slot_file(name) else {
            continue;
        };
        let Ok(Some(info_bytes)) =
            read_file_bounded(&directory.join(name), EXTENDED_INFO_FILE_LEN)
        else {
            continue;
        };
        let Ok(info) = decode_info(&info_bytes) else {
            continue;
        };
        let Some(title) = info.texts.first() else {
            continue;
        };
        if title.is_empty() || !super::title_equivalent(title, expected_title) {
            continue;
        }
        let Some(dat_name) = names.iter().find(|candidate| {
            matches!(slot_file(candidate), Some((candidate_slot, SlotPart::Data)) if candidate_slot == slot)
        }) else {
            continue;
        };
        let Ok(Some(dat_bytes)) =
            read_file_bounded(&directory.join(dat_name), MAX_NATIVE_FILE_BYTES)
        else {
            continue;
        };
        if decode_slot(dat_name, &dat_bytes, Some(&info_bytes), None).is_ok() {
            return true;
        }
    }
    false
}

/// Import every `data%03d.*` group in a configuration savedata directory.
/// Files are read-only and bounded; malformed groups are rejected and
/// counted, unrelated files are ignored. Other directories are not entered.
pub fn import_directory(directory: &Path) -> Result<NativeDirectoryImport, LucaError> {
    let metadata = fs::symlink_metadata(directory)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(LucaError::Invalid(
            "native save import expects a real directory".to_string(),
        ));
    }
    let mut entries: Vec<(String, bool)> = Vec::new();
    for entry in fs::read_dir(directory)? {
        let Ok(entry) = entry else {
            continue;
        };
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let is_symlink = entry
            .file_type()
            .map(|kind| kind.is_symlink())
            .unwrap_or(true);
        entries.push((name, is_symlink));
    }
    entries.sort();
    let mut report = NativeDirectoryImport::default();
    let mut groups: BTreeMap<u32, BTreeMap<u8, String>> = BTreeMap::new();
    for (index, (name, is_symlink)) in entries.into_iter().enumerate() {
        if index >= MAX_NATIVE_SCAN_ENTRIES {
            report.skipped += 1;
            continue;
        }
        if is_symlink {
            report.skipped += 1;
            continue;
        }
        match slot_file(&name) {
            Some((slot, part)) => {
                let key = match part {
                    SlotPart::Data => 0u8,
                    SlotPart::Info => 1u8,
                    SlotPart::Thumbnail => 2u8,
                };
                groups
                    .entry(slot)
                    .or_default()
                    .entry(key)
                    .or_insert(name);
            }
            None => {
                let lower = name.to_ascii_lowercase();
                if lower.ends_with(".ksd") || lower.ends_with(".bmp") {
                    match read_file_bounded(&directory.join(&name), MAX_NATIVE_FILE_BYTES) {
                        Ok(Some(bytes)) => {
                            let parsed = if lower.ends_with(".ksd") {
                                parse_ksd(&bytes).map(|_| ())
                            } else {
                                parse_bitmap(&bytes).map(|_| ())
                            };
                            match parsed {
                                Ok(()) => report.ignored += 1,
                                Err(issue) => report.rejected.push(NativeRejection {
                                    file: name,
                                    kind: issue.kind,
                                }),
                            }
                        }
                        Ok(None) => report.rejected.push(NativeRejection {
                            file: name,
                            kind: NativeIssueKind::BadLength,
                        }),
                        Err(_) => report.skipped += 1,
                    }
                } else {
                    report.ignored += 1;
                }
            }
        }
    }
    for (_slot, mut parts) in groups {
        let Some(dat_name) = parts.remove(&0) else {
            let first = parts.values().next().cloned().unwrap_or_default();
            report.rejected.push(NativeRejection {
                file: first,
                kind: NativeIssueKind::MissingContainer,
            });
            continue;
        };
        let mut read_error = false;
        let mut part_rejected = false;
        let mut read_part = |name: Option<String>| -> Option<Vec<u8>> {
            let name = name?;
            match read_file_bounded(&directory.join(&name), MAX_NATIVE_FILE_BYTES) {
                Ok(Some(bytes)) => Some(bytes),
                Ok(None) => {
                    part_rejected = true;
                    report.rejected.push(NativeRejection {
                        file: name,
                        kind: NativeIssueKind::BadLength,
                    });
                    None
                }
                Err(_) => {
                    read_error = true;
                    None
                }
            }
        };
        let dat = read_part(Some(dat_name.clone()));
        let info = read_part(parts.remove(&1));
        let thumbnail = read_part(parts.remove(&2));
        if read_error || part_rejected {
            if read_error {
                report.skipped += 1;
            }
            continue;
        }
        let Some(dat) = dat else {
            continue;
        };
        match decode_slot(&dat_name, &dat, info.as_deref(), thumbnail.as_deref()) {
            Ok(slot_import) => report.slots.push(slot_import),
            Err(issue) => report.rejected.push(NativeRejection {
                file: dat_name,
                kind: issue.kind,
            }),
        }
    }
    report.slots.sort_by_key(|slot| slot.slot);
    Ok(report)
}

pub fn parse_named(relative: String, bytes: &[u8]) -> NativeFileReport {
    let kind = classify_file(&relative, bytes);
    let slot = slot_of(&relative);
    let outcome = match kind {
        NativeFileKind::Savedata => parse_savedata(bytes).map(NativeParsed::Savedata),
        NativeFileKind::Info => parse_info(bytes).map(NativeParsed::Info),
        NativeFileKind::Thumbnail => parse_thumbnail(bytes).map(NativeParsed::Thumbnail),
        NativeFileKind::Config => parse_config(bytes).map(NativeParsed::Config),
        NativeFileKind::Ksd => parse_ksd(bytes).map(NativeParsed::Ksd),
        NativeFileKind::Bitmap => parse_bitmap(bytes).map(|bitmap| NativeParsed::Bitmap(bitmap.report)),
        NativeFileKind::Unknown => Err(NativeIssue::new(
            NativeIssueKind::UnknownFile,
            "unrecognized save file kind",
        )),
    };
    NativeFileReport {
        relative,
        bytes: bytes.len(),
        kind,
        slot,
        outcome,
    }
}

fn classify_file(relative: &str, bytes: &[u8]) -> NativeFileKind {
    let name = relative
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(relative)
        .to_ascii_lowercase();
    if name.ends_with(".info") {
        NativeFileKind::Info
    } else if name.ends_with(".thm") {
        NativeFileKind::Thumbnail
    } else if name.ends_with(".ksd") {
        NativeFileKind::Ksd
    } else if name.ends_with(".bmp") {
        NativeFileKind::Bitmap
    } else if name.starts_with("config") && name.ends_with(".dat") {
        NativeFileKind::Config
    } else if (name.starts_with("data") && name.ends_with(".dat"))
        || bytes.starts_with(SAVEDATA_MAGIC)
    {
        NativeFileKind::Savedata
    } else {
        NativeFileKind::Unknown
    }
}

fn slot_of(relative: &str) -> Option<u32> {
    let name = relative.rsplit(['/', '\\']).next().unwrap_or(relative);
    let lower = name.to_ascii_lowercase();
    let rest = lower.strip_prefix("data")?;
    let stem = rest.split('.').next()?;
    if stem.is_empty() || stem.len() > 6 || !stem.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    stem.parse().ok()
}

impl NativeFileReport {
    pub fn line(&self) -> String {
        let kind = self.kind.label();
        let slot = self
            .slot
            .map(|value| format!("{value:03}"))
            .unwrap_or_else(|| "-".to_string());
        match &self.outcome {
            Ok(NativeParsed::Savedata(report)) => {
                let lzw = match &report.lzw {
                    Some(layout) => {
                        let sizes: Vec<String> = layout
                            .blocks
                            .iter()
                            .map(|block| block.raw_size.to_string())
                            .collect();
                        let words: u64 = layout
                            .blocks
                            .iter()
                            .map(|block| block.compressed_words as u64)
                            .sum();
                        format!(
                            " lzw_total={} lzw_blocks={} compressed_words={} block_raw={}",
                            layout.total_raw,
                            layout.blocks.len(),
                            words,
                            sizes.join(",")
                        )
                    }
                    None => String::new(),
                };
                let variant = report.variant.summary_extra();
                format!(
                    "file path={} bytes={} kind={} slot={} status=ok compression={}{} digest=ok raw_bytes={} raw_hash={:016x}{}",
                    self.relative,
                    self.bytes,
                    kind,
                    slot,
                    report.compression.label(),
                    variant,
                    report.raw.len(),
                    report.raw_hash,
                    lzw
                )
            }
            Ok(NativeParsed::Info(report)) => {
                let trailer: Vec<String> = report
                    .trailer
                    .iter()
                    .map(|value| value.to_string())
                    .collect();
                let lens: Vec<String> = report
                    .text_lens
                    .iter()
                    .map(|value| value.to_string())
                    .collect();
                let details = if report.kind == NativeInfoKind::Extended {
                    format!(
                        " kind=extended groups={} version={}",
                        report.group_count,
                        report.version.unwrap_or(0)
                    )
                } else {
                    String::new()
                };
                format!(
                    "file path={} bytes={} kind={} slot={} status=ok payload_len={} text_bytes={} trailer={} padding_nonzero={}{}",
                    self.relative,
                    self.bytes,
                    kind,
                    slot,
                    report.declared_len,
                    lens.join("/"),
                    trailer.join(","),
                    report.padding_nonzero,
                    details
                )
            }
            Ok(NativeParsed::Thumbnail(report)) => format!(
                "file path={} bytes={} kind={} slot={} status=ok width={} height={} bit_depth={} color_type={} interlace={} chunks={} idat_chunks={} idat_bytes={} crc=ok",
                self.relative,
                self.bytes,
                kind,
                slot,
                report.width,
                report.height,
                report.bit_depth,
                report.color_type,
                report.interlace,
                report.chunks,
                report.idat_chunks,
                report.idat_bytes
            ),
            Ok(NativeParsed::Config(report)) => format!(
                "file path={} bytes={} kind={} slot={} status=ok tag={} first_u32={} available={} trailing={} payload_exact={} trailing_ascii_runs={}",
                self.relative,
                self.bytes,
                kind,
                slot,
                report.tag,
                report.first_u32,
                report.available_after_tag,
                report.trailing,
                report.payload_exact,
                report.trailing_ascii_runs
            ),
            Ok(NativeParsed::Ksd(report)) => format!(
                "file path={} bytes={} kind={} slot={} status=ok compressed_bytes={} raw_bytes={} raw_hash={:016x}",
                self.relative,
                self.bytes,
                kind,
                slot,
                report.compressed_bytes,
                report.raw_bytes,
                report.raw_hash
            ),
            Ok(NativeParsed::Bitmap(report)) => {
                let trailing = match &report.trailing_ksd {
                    Some(ksd) => format!(
                        " trailing_ksd_raw={} trailing_ksd_hash={:016x}",
                        ksd.raw_bytes, ksd.raw_hash
                    ),
                    None => " trailing_ksd=absent".to_string(),
                };
                format!(
                    "file path={} bytes={} kind={} slot={} status=ok width={} height={} bit_depth={} pixel_bytes={} row_stride={} canvas_hash={:016x}{}",
                    self.relative,
                    self.bytes,
                    kind,
                    slot,
                    report.width,
                    report.height,
                    report.bit_depth,
                    report.pixel_bytes,
                    report.row_stride,
                    report.canvas_hash,
                    trailing
                )
            }
            Err(issue) => format!(
                "file path={} bytes={} kind={} slot={} status=rejected reason={}",
                self.relative,
                self.bytes,
                kind,
                slot,
                issue.kind.label()
            ),
        }
    }
}

impl NativeProbeReport {
    pub fn lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self.files.iter().map(NativeFileReport::line).collect();
        for skipped in &self.skipped {
            lines.push(format!("skipped {skipped}"));
        }
        lines
    }

    pub fn digest(&self) -> u64 {
        let joined = self.lines().join("\n");
        fnv1a64(joined.as_bytes())
    }

    pub fn render(&self) -> String {
        let mut lines = self.lines();
        let hash = fnv1a64(lines.join("\n").as_bytes());
        let mut savedata = 0usize;
        let mut info = 0usize;
        let mut thumbnail = 0usize;
        let mut config = 0usize;
        let mut ksd = 0usize;
        let mut bitmap = 0usize;
        let mut unknown = 0usize;
        let mut ok = 0usize;
        let mut rejected = 0usize;
        for file in &self.files {
            match file.kind {
                NativeFileKind::Savedata => savedata += 1,
                NativeFileKind::Info => info += 1,
                NativeFileKind::Thumbnail => thumbnail += 1,
                NativeFileKind::Config => config += 1,
                NativeFileKind::Ksd => ksd += 1,
                NativeFileKind::Bitmap => bitmap += 1,
                NativeFileKind::Unknown => unknown += 1,
            }
            match file.outcome {
                Ok(_) => ok += 1,
                Err(_) => rejected += 1,
            }
        }
        let extra = if ksd == 0 && bitmap == 0 {
            String::new()
        } else {
            format!(" ksd={ksd} bitmap={bitmap}")
        };
        lines.push(format!(
            "native_save_summary files={} ok={} rejected={} skipped={} savedata={} info={} thumbnail={} config={} unknown={}{} hash={:016x}",
            self.files.len(),
            ok,
            rejected,
            self.skipped.len(),
            savedata,
            info,
            thumbnail,
            config,
            unknown,
            extra,
            hash
        ));
        lines.join("\n")
    }
}

pub fn probe_paths(paths: &[PathBuf]) -> Result<NativeProbeReport, LucaError> {
    if paths.is_empty() {
        return Err(LucaError::Invalid(
            "native-save probe needs at least one path".to_string(),
        ));
    }
    let mut files = Vec::new();
    let mut skipped = Vec::new();
    let mut budget = MAX_NATIVE_SCAN_ENTRIES;
    for path in paths {
        let metadata = fs::symlink_metadata(path)?;
        if metadata.file_type().is_symlink() {
            skipped.push(format!("{}: symlink skipped", display_label(path)));
            continue;
        }
        if metadata.is_file() {
            let label = display_label(path);
            if budget == 0 {
                skipped.push(format!("{label}: entry budget reached"));
                continue;
            }
            budget -= 1;
            read_and_record(path, &label, &mut files, &mut skipped)?;
        } else if metadata.is_dir() {
            scan_directory(path, "", 0, &mut budget, &mut files, &mut skipped);
        } else {
            skipped.push(format!(
                "{}: not a regular file or directory",
                display_label(path)
            ));
        }
    }
    Ok(NativeProbeReport { files, skipped })
}

fn display_label(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("path")
        .to_string()
}

fn scan_directory(
    dir: &Path,
    prefix: &str,
    depth: usize,
    budget: &mut usize,
    files: &mut Vec<NativeFileReport>,
    skipped: &mut Vec<String>,
) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => {
            let label = if prefix.is_empty() { "." } else { prefix };
            skipped.push(format!("{label}: unreadable directory"));
            return;
        }
    };
    let mut children: Vec<(String, PathBuf, bool)> = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        children.push((name, entry.path(), file_type.is_dir()));
    }
    children.sort_by(|left, right| left.0.cmp(&right.0));
    for (name, path, is_dir) in children {
        let relative = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        if *budget == 0 {
            skipped.push(format!("{relative}: entry budget reached"));
            continue;
        }
        *budget -= 1;
        if is_dir {
            if depth < MAX_NATIVE_SCAN_DEPTH {
                scan_directory(&path, &relative, depth + 1, budget, files, skipped);
            } else {
                skipped.push(format!("{relative}: depth bound reached"));
            }
        } else if let Err(error) = read_and_record(&path, &relative, files, skipped) {
            skipped.push(format!("{relative}: {error}"));
        }
    }
}

fn read_and_record(
    path: &Path,
    relative: &str,
    files: &mut Vec<NativeFileReport>,
    skipped: &mut Vec<String>,
) -> Result<(), LucaError> {
    match read_file_bounded(path, MAX_NATIVE_FILE_BYTES)? {
        Some(bytes) => {
            files.push(parse_named(relative.to_string(), &bytes));
            Ok(())
        }
        None => {
            skipped.push(format!("{relative}: exceeds size bound"));
            Ok(())
        }
    }
}

fn read_file_bounded(path: &Path, limit: usize) -> Result<Option<Vec<u8>>, LucaError> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() {
        return Ok(None);
    }
    if metadata.len() > limit as u64 {
        return Ok(None);
    }
    let file = File::open(path)?;
    let mut bytes = Vec::new();
    let mut reader = file.take(limit as u64 + 1);
    reader.read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Ok(None);
    }
    Ok(Some(bytes))
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, NativeIssue> {
    let end = offset
        .checked_add(2)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "u16 offset overflows"))?;
    let slice = bytes
        .get(offset..end)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, "u16 field is short"))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, NativeIssue> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "u32 offset overflows"))?;
    let slice = bytes
        .get(offset..end)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, "u32 field is short"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_i32(bytes: &[u8], offset: usize) -> Result<i32, NativeIssue> {
    read_u32(bytes, offset).map(|value| i32::from_le_bytes(value.to_le_bytes()))
}

fn read_u64(bytes: &[u8], offset: usize) -> Result<u64, NativeIssue> {
    let end = offset
        .checked_add(8)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "u64 offset overflows"))?;
    let slice = bytes
        .get(offset..end)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, "u64 field is short"))?;
    Ok(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn read_u32_be(bytes: &[u8], offset: usize) -> Result<u32, NativeIssue> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "u32 offset overflows"))?;
    let slice = bytes
        .get(offset..end)
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, "u32 field is short"))?;
    Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// XXH64 (seed 0 by default) over a bounded slice.
pub fn xxh64(data: &[u8], seed: u64) -> u64 {
    const P1: u64 = 0x9e37_79b1_85eb_ca87;
    const P2: u64 = 0xc2b2_ae3d_27d4_eb4f;
    const P3: u64 = 0x1656_67b1_9e37_79f9;
    const P4: u64 = 0x85eb_ca77_c2b2_ae63;
    const P5: u64 = 0x27d4_eb2f_1656_67c5;
    let fr = |value: u64, shift: u32| value.rotate_left(shift);
    let round = |acc: u64, input: u64| {
        acc.wrapping_add(input.wrapping_mul(P2))
            .rotate_left(31)
            .wrapping_mul(P1)
    };
    let read_qword = |at: usize| -> u64 {
        let mut bytes = [0u8; 8];
        if let Some(slice) = data.get(at..at.saturating_add(8)) {
            bytes.copy_from_slice(slice);
        }
        u64::from_le_bytes(bytes)
    };
    let read_dword = |at: usize| -> u32 {
        let mut bytes = [0u8; 4];
        if let Some(slice) = data.get(at..at.saturating_add(4)) {
            bytes.copy_from_slice(slice);
        }
        u32::from_le_bytes(bytes)
    };
    let len = data.len();
    let mut index = 0usize;
    let mut hash: u64;
    if len >= 32 {
        let mut v1 = seed.wrapping_add(P1).wrapping_add(P2);
        let mut v2 = seed.wrapping_add(P2);
        let mut v3 = seed;
        let mut v4 = seed.wrapping_sub(P1);
        while index.saturating_add(32) <= len {
            v1 = round(v1, read_qword(index));
            v2 = round(v2, read_qword(index + 8));
            v3 = round(v3, read_qword(index + 16));
            v4 = round(v4, read_qword(index + 24));
            index += 32;
        }
        let merge = |acc: u64, value: u64| {
            let mixed = round(0, value);
            (acc ^ mixed).wrapping_mul(P1).wrapping_add(P4)
        };
        hash = fr(v1, 1)
            .wrapping_add(fr(v2, 7))
            .wrapping_add(fr(v3, 12))
            .wrapping_add(fr(v4, 18));
        hash = merge(hash, v1);
        hash = merge(hash, v2);
        hash = merge(hash, v3);
        hash = merge(hash, v4);
    } else {
        hash = seed.wrapping_add(P5);
    }
    hash = hash.wrapping_add(len as u64);
    while index.saturating_add(8) <= len {
        let k = round(0, read_qword(index));
        hash ^= k;
        hash = hash
            .rotate_left(27)
            .wrapping_mul(P1)
            .wrapping_add(P4);
        index += 8;
    }
    if index.saturating_add(4) <= len {
        hash ^= u64::from(read_dword(index)).wrapping_mul(P1);
        hash = hash.rotate_left(23).wrapping_mul(P2).wrapping_add(P3);
        index += 4;
    }
    while index < len {
        let byte = data.get(index).copied().unwrap_or(0);
        hash ^= u64::from(byte).wrapping_mul(P5);
        hash = hash.rotate_left(11).wrapping_mul(P1);
        index += 1;
    }
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(P2);
    hash ^= hash >> 29;
    hash = hash.wrapping_mul(P3);
    hash ^= hash >> 32;
    hash
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in bytes {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = if crc & 1 != 0 { 0xedb8_8320 } else { 0 };
            crc = (crc >> 1) ^ mask;
        }
    }
    !crc
}

fn md5(data: &[u8]) -> [u8; 16] {
    const SHIFTS: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20,
        5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6,
        10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76a_a478, 0xe8c7_b756, 0x2420_70db, 0xc1bd_ceee, 0xf57c_0faf, 0x4787_c62a, 0xa830_4613,
        0xfd46_9501, 0x6980_98d8, 0x8b44_f7af, 0xffff_5bb1, 0x895c_d7be, 0x6b90_1122, 0xfd98_7193,
        0xa679_438e, 0x49b4_0821, 0xf61e_2562, 0xc040_b340, 0x265e_5a51, 0xe9b6_c7aa, 0xd62f_105d,
        0x0244_1453, 0xd8a1_e681, 0xe7d3_fbc8, 0x21e1_cde6, 0xc337_07d6, 0xf4d5_0d87, 0x455a_14ed,
        0xa9e3_e905, 0xfcef_a3f8, 0x676f_02d9, 0x8d2a_4c8a, 0xfffa_3942, 0x8771_f681, 0x6d9d_6122,
        0xfde5_380c, 0xa4be_ea44, 0x4bde_cfa9, 0xf6bb_4b60, 0xbebf_bc70, 0x289b_7ec6, 0xeaa1_27fa,
        0xd4ef_3085, 0x0488_1d05, 0xd9d4_d039, 0xe6db_99e5, 0x1fa2_7cf8, 0xc4ac_5665, 0xf429_2244,
        0x432a_ff97, 0xab94_23a7, 0xfc93_a039, 0x655b_59c3, 0x8f0c_cc92, 0xffef_f47d, 0x8584_5dd1,
        0x6fa8_7e4f, 0xfe2c_e6e0, 0xa301_4314, 0x4e08_11a1, 0xf753_7e82, 0xbd3a_f235, 0x2ad7_d2bb,
        0xeb86_d391,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut message = Vec::with_capacity(data.len() + 72);
    message.extend_from_slice(data);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_le_bytes());
    let mut a0 = 0x6745_2301u32;
    let mut b0 = 0xefcd_ab89u32;
    let mut c0 = 0x98ba_dcfeu32;
    let mut d0 = 0x1032_5476u32;
    for chunk in message.as_chunks::<64>().0 {
        let mut words = [0u32; 16];
        for (index, word) in words.iter_mut().enumerate() {
            let at = index * 4;
            *word = u32::from_le_bytes([chunk[at], chunk[at + 1], chunk[at + 2], chunk[at + 3]]);
        }
        let mut a = a0;
        let mut b = b0;
        let mut c = c0;
        let mut d = d0;
        for index in 0..64 {
            let (function, word_index) = match index {
                0..=15 => ((b & c) | (!b & d), index),
                16..=31 => ((d & b) | (!d & c), (5 * index + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * index + 5) % 16),
                _ => (c ^ (b | !d), (7 * index) % 16),
            };
            let mixed = function
                .wrapping_add(a)
                .wrapping_add(K[index])
                .wrapping_add(words[word_index]);
            let next_b = b.wrapping_add(mixed.rotate_left(SHIFTS[index]));
            a = d;
            d = c;
            c = b;
            b = next_b;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

/// File names of one numbered slot under the recorded `data%03d` naming.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeSlotFileNames {
    pub data: String,
    pub info: String,
    pub thumbnail: String,
}

impl NativeSlotFileNames {
    pub fn for_slot(slot: u32) -> Result<Self, NativeIssue> {
        if slot > MAX_NATIVE_SLOT {
            return Err(NativeIssue::new(
                NativeIssueKind::Unsupported,
                "slot number exceeds the recorded name width",
            ));
        }
        let stem = format!("data{slot:03}");
        Ok(Self {
            data: format!("{stem}.dat"),
            info: format!("{stem}.info"),
            thumbnail: format!("{stem}.thm"),
        })
    }
}

/// Encode an original save container: magic, digest of everything after the
/// digest, compression tag and body. `Md5` writes the 16-byte MD5 header of
/// version 1; `Xxh64` writes the 8-byte little-endian XXH64 header of
/// version 2. Only the recorded raw and LZW tags are produced; LZW uses one
/// block and fixed 16-bit codes without clear codes.
pub fn encode_savedata(body: &[u8], compression: CompressionKind) -> Result<Vec<u8>, NativeIssue> {
    encode_savedata_variant(body, compression, NativeVariant::Md5)
}

pub fn encode_savedata_variant(
    body: &[u8],
    compression: CompressionKind,
    variant: NativeVariant,
) -> Result<Vec<u8>, NativeIssue> {
    if body.len() > MAX_DECOMPRESSED_BYTES {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "body exceeds the decoded bound",
        ));
    }
    let mut rest = Vec::new();
    match compression {
        CompressionKind::Raw => {
            push_bounded(&mut rest, 4 + body.len())?;
            rest.extend_from_slice(&RAW_TAG);
            rest.extend_from_slice(body);
        }
        CompressionKind::Lzw => {
            let codes = encode_lzw_codes(body);
            let total = u32::try_from(body.len()).map_err(|_| {
                NativeIssue::new(NativeIssueKind::BadLength, "body length overflows u32")
            })?;
            let words = u32::try_from(codes.len()).map_err(|_| {
                NativeIssue::new(NativeIssueKind::BadLength, "code count overflows u32")
            })?;
            let payload_bytes = codes.len().checked_mul(2).ok_or_else(|| {
                NativeIssue::new(NativeIssueKind::BadLength, "payload length overflows")
            })?;
            push_bounded(&mut rest, 4 + 4 + 8 + payload_bytes)?;
            rest.extend_from_slice(LZW_TAG);
            rest.extend_from_slice(&total.to_le_bytes());
            rest.extend_from_slice(&1u32.to_le_bytes());
            rest.extend_from_slice(&words.to_le_bytes());
            rest.extend_from_slice(&total.to_le_bytes());
            for code in codes {
                rest.extend_from_slice(&code.to_le_bytes());
            }
        }
    }
    let digest_len = variant.digest_len();
    let total_len = SAVEDATA_MAGIC
        .len()
        .checked_add(digest_len)
        .and_then(|value| value.checked_add(rest.len()))
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "container length overflows"))?;
    if total_len > MAX_NATIVE_FILE_BYTES {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "encoded container exceeds the file bound",
        ));
    }
    let digest: Vec<u8> = match variant {
        NativeVariant::Md5 => md5(&rest).to_vec(),
        NativeVariant::Xxh64 => xxh64(&rest, 0).to_le_bytes().to_vec(),
    };
    let mut out = Vec::new();
    out.try_reserve_exact(total_len).map_err(|_| {
        NativeIssue::new(NativeIssueKind::BadLength, "container allocation exceeds memory")
    })?;
    out.extend_from_slice(SAVEDATA_MAGIC);
    out.extend_from_slice(&digest);
    out.extend_from_slice(&rest);
    Ok(out)
}

fn push_bounded(target: &mut Vec<u8>, extra: usize) -> Result<(), NativeIssue> {
    target.try_reserve_exact(extra).map_err(|_| {
        NativeIssue::new(NativeIssueKind::BadLength, "container allocation exceeds memory")
    })
}

fn encode_lzw_codes(input: &[u8]) -> Vec<u16> {
    if input.is_empty() {
        return Vec::new();
    }
    let mut table: HashMap<(u32, u8), u16> = HashMap::new();
    let mut next: u32 = 257;
    let mut codes = Vec::new();
    let mut current = u32::from(input[0]);
    for &byte in &input[1..] {
        if let Some(&code) = table.get(&(current, byte)) {
            current = u32::from(code);
            continue;
        }
        codes.push(current as u16);
        if next <= MAX_LZW_DICTIONARY_CODE {
            table.insert((current, byte), next as u16);
            next += 1;
        }
        current = u32::from(byte);
    }
    codes.push(current as u16);
    codes
}

/// Encode an `.info` record in its recorded generation, preserving every
/// text field, capacity, the 16-byte time tail and the optional version word.
pub fn encode_info(info: &NativeInfo) -> Result<Vec<u8>, NativeIssue> {
    match info.kind {
        NativeInfoKind::Compact => encode_compact_info(info),
        NativeInfoKind::Extended => encode_extended_info(info),
    }
}

fn encode_compact_info(info: &NativeInfo) -> Result<Vec<u8>, NativeIssue> {
    if info.padding_nonzero != 0 {
        return Err(NativeIssue::new(
            NativeIssueKind::Unsupported,
            "compact info padding is non-zero and cannot be re-encoded losslessly",
        ));
    }
    if info.texts.len() != INFO_TEXT_FIELD_LENS.len()
        || info.capacities.len() != INFO_TEXT_FIELD_LENS.len()
        || info.capacities.iter().zip(INFO_TEXT_FIELD_LENS.iter()).any(|(cap, expected)| {
            usize::from(*cap) != *expected
        })
        || info.declared_len != INFO_DECLARED_LEN
        || info.group_count != 0
        || info.version.is_some()
    {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "compact info metadata does not match the fixed layout",
        ));
    }
    let mut out = vec![0u8; INFO_FILE_LEN];
    out[0..4].copy_from_slice(&INFO_DECLARED_LEN.to_le_bytes());
    let mut offset = 4usize;
    for (index, field_len) in INFO_TEXT_FIELD_LENS.iter().enumerate() {
        let bytes = info.texts[index].as_bytes();
        if bytes.len() >= *field_len {
            return Err(NativeIssue::new(
                NativeIssueKind::BadLength,
                "info text does not fit its field with a terminator",
            ));
        }
        let end = offset + bytes.len();
        out[offset..end].copy_from_slice(bytes);
        offset += *field_len;
    }
    for (index, value) in info.trailer.iter().enumerate() {
        let at = offset + index * 2;
        out[at..at + 2].copy_from_slice(&value.to_le_bytes());
    }
    Ok(out)
}

fn encode_extended_info(info: &NativeInfo) -> Result<Vec<u8>, NativeIssue> {
    if info.padding_nonzero != 0 {
        return Err(NativeIssue::new(
            NativeIssueKind::Unsupported,
            "extended info padding is non-zero and cannot be re-encoded losslessly",
        ));
    }
    if info.texts.len() != info.capacities.len() {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "extended info text and capacity counts differ",
        ));
    }
    let version = info.version.ok_or_else(|| {
        NativeIssue::new(
            NativeIssueKind::BadLength,
            "extended info has no format version",
        )
    })?;
    if version != EXTENDED_INFO_VERSION {
        return Err(NativeIssue::new(
            NativeIssueKind::Unsupported,
            "extended info version is not recorded",
        ));
    }
    if info.group_count == 0 || info.group_count > 16 {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "extended info group count is outside the bound",
        ));
    }
    let expected_fields = 1usize
        .checked_add(
            usize::from(info.group_count)
                .checked_mul(2)
                .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "group count overflows"))?,
        )
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "group count overflows"))?;
    if info.capacities.len() != expected_fields {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "extended info field count does not match its group count",
        ));
    }
    let mut capacity_sum = 0u64;
    for capacity in &info.capacities {
        if *capacity == 0 {
            return Err(NativeIssue::new(
                NativeIssueKind::BadLength,
                "extended info field capacity is zero",
            ));
        }
        capacity_sum = capacity_sum
            .checked_add(u64::from(*capacity))
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "capacity sum overflows"))?;
    }
    let expected_declared = capacity_sum
        .checked_add(INFO_TRAILER_LEN as u64)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "declared length overflows"))?;
    if info.declared_len != expected_declared {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "extended info declared length does not match its fields",
        ));
    }
    let fields_end = EXTENDED_INFO_FILE_LEN - EXTENDED_INFO_TAIL_LEN;
    let mut out = vec![0u8; EXTENDED_INFO_FILE_LEN];
    out[8..12].copy_from_slice(&expected_declared.to_le_bytes());
    out[12..14].copy_from_slice(&info.group_count.to_le_bytes());
    let mut offset = EXTENDED_INFO_HEADER_LEN;
    for (index, capacity) in info.capacities.iter().enumerate() {
        let capacity_usize = usize::from(*capacity);
        let text = info.texts[index].as_bytes();
        if text.len() >= capacity_usize {
            return Err(NativeIssue::new(
                NativeIssueKind::BadLength,
                "info text does not fit its field with a terminator",
            ));
        }
        let next = offset
            .checked_add(2)
            .and_then(|value| value.checked_add(capacity_usize))
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "field offset overflows"))?;
        if next > fields_end {
            return Err(NativeIssue::new(
                NativeIssueKind::BadLength,
                "extended info fields exceed the recorded field area",
            ));
        }
        out[offset..offset + 2].copy_from_slice(&capacity.to_le_bytes());
        let text_end = offset + 2 + text.len();
        out[offset + 2..text_end].copy_from_slice(text);
        offset = next;
    }
    if offset != fields_end {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "extended info fields do not fill the recorded field area",
        ));
    }
    for (index, value) in info.trailer.iter().enumerate() {
        let at = fields_end + index * 2;
        out[at..at + 2].copy_from_slice(&value.to_le_bytes());
    }
    out[fields_end + INFO_TRAILER_LEN..fields_end + EXTENDED_INFO_TAIL_LEN]
        .copy_from_slice(&version.to_le_bytes());
    let digest = xxh64(&out[EXTENDED_INFO_HEADER_LEN..], 0).to_le_bytes();
    out[0..EXTENDED_INFO_HASH_LEN].copy_from_slice(&digest);
    Ok(out)
}

/// Encode a slot thumbnail as the recorded 8-bit RGB PNG with 8192-byte IDAT
/// chunks. A source canvas of another size is resampled to the recorded
/// version-1 dimensions with nearest-neighbour sampling.
pub fn encode_thumbnail(canvas: &Canvas) -> Result<Vec<u8>, NativeIssue> {
    encode_thumbnail_sized(canvas, NATIVE_THUMBNAIL_WIDTH, NATIVE_THUMBNAIL_HEIGHT)
}

/// Encode a thumbnail PNG at the dimensions recorded for a format variant.
pub fn encode_thumbnail_sized(
    canvas: &Canvas,
    target_width: u32,
    target_height: u32,
) -> Result<Vec<u8>, NativeIssue> {
    if canvas.width == 0
        || canvas.height == 0
        || target_width == 0
        || target_height == 0
        || target_width > 16384
        || target_height > 16384
    {
        return Err(NativeIssue::new(
            NativeIssueKind::InvalidPng,
            "thumbnail canvas has a zero or oversized dimension",
        ));
    }
    let expected = usize::try_from(canvas.width)
        .ok()
        .and_then(|width| {
            usize::try_from(canvas.height)
                .ok()
                .and_then(|height| width.checked_mul(height))
        })
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "thumbnail size overflows"))?;
    if canvas.pixels.len() != expected {
        return Err(NativeIssue::new(
            NativeIssueKind::BadLength,
            "thumbnail buffer does not match its dimensions",
        ));
    }
    let width = usize::try_from(target_width)
        .map_err(|_| NativeIssue::new(NativeIssueKind::BadLength, "thumbnail width overflows"))?;
    let height = usize::try_from(target_height)
        .map_err(|_| NativeIssue::new(NativeIssueKind::BadLength, "thumbnail height overflows"))?;
    let rgb_len = width
        .checked_mul(height)
        .and_then(|value| value.checked_mul(3))
        .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "thumbnail size overflows"))?;
    let mut rgb = Vec::new();
    push_bounded(&mut rgb, rgb_len)?;
    for y in 0..target_height {
        let source_y = (u64::from(y) * u64::from(canvas.height) / u64::from(target_height))
            as usize;
        for x in 0..target_width {
            let source_x = (u64::from(x) * u64::from(canvas.width) / u64::from(target_width))
                as usize;
            let at = (source_y * canvas.width as usize + source_x) * 4;
            let pixel = canvas
                .pixels
                .get(at..at + 4)
                .ok_or_else(|| NativeIssue::new(NativeIssueKind::BadLength, "thumbnail pixel is short"))?;
            rgb.extend_from_slice(&pixel[..3]);
        }
    }
    use image::ImageEncoder;
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    let mut png = Vec::new();
    PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::Adaptive)
        .write_image(
            &rgb,
            target_width,
            target_height,
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|error| {
            NativeIssue::new(
                NativeIssueKind::InvalidPng,
                format!("thumbnail PNG encode failed: {error}"),
            )
        })?;
    let normalized = renormalize_png_idat(&png)?;
    let report = parse_thumbnail(&normalized)?;
    if report.width != target_width
        || report.height != target_height
        || report.bit_depth != 8
        || report.color_type != 2
        || report.interlace != 0
    {
        return Err(NativeIssue::new(
            NativeIssueKind::InvalidPng,
            "encoded thumbnail does not match the recorded PNG format",
        ));
    }
    Ok(normalized)
}

fn renormalize_png_idat(png: &[u8]) -> Result<Vec<u8>, NativeIssue> {
    const SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if png.len() < SIGNATURE.len() || &png[..SIGNATURE.len()] != SIGNATURE {
        return Err(NativeIssue::new(
            NativeIssueKind::InvalidPng,
            "encoded PNG signature does not match",
        ));
    }
    let mut position = SIGNATURE.len();
    let mut header: Option<&[u8]> = None;
    let mut idat = Vec::new();
    let mut saw_end = false;
    while position < png.len() {
        if png.len() - position < 12 {
            return Err(NativeIssue::new(
                NativeIssueKind::Truncated,
                "encoded PNG chunk is short",
            ));
        }
        let chunk_len = read_u32_be(png, position)? as usize;
        let chunk_type = png
            .get(position + 4..position + 8)
            .ok_or_else(|| NativeIssue::new(NativeIssueKind::Truncated, "PNG type is short"))?;
        let data_start = position + 8;
        let data_end = data_start.checked_add(chunk_len).ok_or_else(|| {
            NativeIssue::new(NativeIssueKind::InvalidPng, "PNG chunk length overflows")
        })?;
        let crc_end = data_end.checked_add(4).ok_or_else(|| {
            NativeIssue::new(NativeIssueKind::InvalidPng, "PNG chunk length overflows")
        })?;
        if crc_end > png.len() {
            return Err(NativeIssue::new(
                NativeIssueKind::Truncated,
                "encoded PNG chunk is truncated",
            ));
        }
        let stored = read_u32_be(png, data_end)?;
        let computed = crc32(&png[position + 4..data_end]);
        if stored != computed {
            return Err(NativeIssue::new(
                NativeIssueKind::InvalidPng,
                "encoded PNG chunk CRC does not match",
            ));
        }
        let data = &png[data_start..data_end];
        if chunk_type == b"IHDR" {
            if header.is_some() || chunk_len != 13 {
                return Err(NativeIssue::new(
                    NativeIssueKind::InvalidPng,
                    "encoded PNG header has an unexpected shape",
                ));
            }
            header = Some(data);
        } else if chunk_type == b"IDAT" {
            idat.extend_from_slice(data);
        } else if chunk_type == b"IEND" {
            if !data.is_empty() {
                return Err(NativeIssue::new(
                    NativeIssueKind::InvalidPng,
                    "encoded PNG IEND is not empty",
                ));
            }
            saw_end = true;
            position = crc_end;
            if position != png.len() {
                return Err(NativeIssue::new(
                    NativeIssueKind::BadLength,
                    "encoded PNG has trailing bytes",
                ));
            }
            break;
        } else {
            return Err(NativeIssue::new(
                NativeIssueKind::InvalidPng,
                "encoded PNG carries an unexpected chunk",
            ));
        }
        position = crc_end;
    }
    let header = header.ok_or_else(|| {
        NativeIssue::new(NativeIssueKind::InvalidPng, "encoded PNG has no header")
    })?;
    if !saw_end || idat.is_empty() {
        return Err(NativeIssue::new(
            NativeIssueKind::Truncated,
            "encoded PNG stream is incomplete",
        ));
    }
    let mut out = Vec::new();
    out.extend_from_slice(SIGNATURE);
    push_png_chunk(&mut out, b"IHDR", header);
    for part in idat.chunks(NATIVE_IDAT_CHUNK_BYTES) {
        push_png_chunk(&mut out, b"IDAT", part);
    }
    push_png_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let mut crc_input = Vec::with_capacity(4 + data.len());
    crc_input.extend_from_slice(chunk_type);
    crc_input.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
}

/// Everything needed to encode and write one native slot. The body stays
/// opaque; it is compressed and copied verbatim into the container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeSlotWrite {
    pub slot: u32,
    pub body: Vec<u8>,
    pub compression: CompressionKind,
    pub variant: NativeVariant,
    pub info: Option<NativeInfo>,
    pub thumbnail: Option<Canvas>,
}

impl NativeSlotWrite {
    pub fn from_import(import: &NativeSlotImport) -> Self {
        Self {
            slot: import.slot,
            body: import.container.raw.clone(),
            compression: import.container.compression,
            variant: import.container.variant,
            info: import.info.clone(),
            thumbnail: import.thumbnail.as_ref().map(|thumbnail| thumbnail.canvas.clone()),
        }
    }

    /// Rebuild a native write draft from a core snapshot carrying the opaque
    /// original body. Snapshots without that body cannot be written back.
    pub fn from_core_save(save: &crate::save::SaveFile) -> Result<Self, LucaError> {
        let origin = save.native.as_ref().ok_or_else(|| {
            LucaError::Invalid("core snapshot carries no native slot origin".to_string())
        })?;
        let compression = match origin.compression.as_str() {
            "raw" => CompressionKind::Raw,
            "lzw" => CompressionKind::Lzw,
            other => {
                return Err(LucaError::Invalid(format!(
                    "native snapshot compression {other:?} is not recorded"
                )));
            }
        };
        let body = decode_hex(&origin.payload_hex).ok_or_else(|| {
            LucaError::Invalid("native snapshot body is not valid hex".to_string())
        })?;
        if body.len() != origin.payload_bytes || fnv1a64(&body) != origin.payload_hash {
            return Err(LucaError::Invalid(
                "native snapshot body does not match its recorded length or hash".to_string(),
            ));
        }
        let body = match save.script_position {
            Some(position) => patch_native_body_script_position(origin.variant, &body, position)
                .map_err(|issue| {
                    LucaError::Invalid(format!("native snapshot body script update: {issue}"))
                })?,
            None => body,
        };
        let info = if origin.info_texts.is_empty() && origin.info_trailer.is_empty() {
            None
        } else {
            let trailer: [u16; 8] = origin.info_trailer.clone().try_into().map_err(|_| {
                LucaError::Invalid("native snapshot info does not carry eight trailer words".to_string())
            })?;
            match &origin.info_meta {
                None => {
                    let texts: [String; 3] = origin.info_texts.clone().try_into().map_err(|_| {
                        LucaError::Invalid(
                            "native snapshot info does not carry three texts".to_string(),
                        )
                    })?;
                    Some(NativeInfo {
                        kind: NativeInfoKind::Compact,
                        texts: texts.to_vec(),
                        capacities: INFO_TEXT_FIELD_LENS
                            .iter()
                            .map(|value| *value as u16)
                            .collect(),
                        trailer,
                        padding_nonzero: 0,
                        declared_len: INFO_DECLARED_LEN,
                        group_count: 0,
                        version: None,
                    })
                }
                Some(meta) => {
                    if meta.kind != NativeInfoKind::Extended {
                        return Err(LucaError::Invalid(
                            "native snapshot info metadata kind is not recorded".to_string(),
                        ));
                    }
                    if origin.info_texts.len() != meta.capacities.len() {
                        return Err(LucaError::Invalid(
                            "native snapshot info texts do not match its capacities".to_string(),
                        ));
                    }
                    Some(NativeInfo {
                        kind: NativeInfoKind::Extended,
                        texts: origin.info_texts.clone(),
                        capacities: meta.capacities.clone(),
                        trailer,
                        padding_nonzero: 0,
                        declared_len: meta.declared_len,
                        group_count: meta.group_count,
                        version: meta.version,
                    })
                }
            }
        };
        let thumbnail = if origin.thumbnail.is_some() {
            Some(save.thumbnail.clone())
        } else {
            None
        };
        Ok(Self {
            slot: origin.slot,
            body,
            compression,
            variant: origin.variant,
            info,
            thumbnail,
        })
    }

    /// Build a native write draft from a core snapshot that carries no opaque
    /// original body. Only the verified script position is encoded; unknown
    /// fields stay deterministic zeros and the record layout follows the
    /// selected variant. `info` must already carry the slot title and legal
    /// calendar tail selected by the caller.
    pub fn from_core_state(
        save: &crate::save::SaveFile,
        slot: u32,
        variant: NativeVariant,
        info: NativeInfo,
        compression: CompressionKind,
    ) -> Result<Self, LucaError> {
        Self::from_core_state_with_tables(
            save,
            slot,
            variant,
            info,
            compression,
            NativeBodyTables::default(),
        )
    }

    /// Build a native write draft carrying the A `_build_time`, variable-bank
    /// layout and the VM integer/flag state captured in the core snapshot.
    pub fn from_core_state_with_tables(
        save: &crate::save::SaveFile,
        slot: u32,
        variant: NativeVariant,
        info: NativeInfo,
        compression: CompressionKind,
        tables: NativeBodyTables,
    ) -> Result<Self, LucaError> {
        let position = save.script_position.unwrap_or_default();
        let string_vars: BTreeMap<u16, [String; TEXT_SLOTS]> = save
            .state
            .texts
            .iter()
            .map(|(id, value)| (*id, value.texts.clone()))
            .collect();
        let scene_layers: Vec<NativeBodyLayer> = save
            .scene
            .layers
            .iter()
            .filter_map(|layer| {
                let image = layer.image.or(layer.update_image)?;
                Some(NativeBodyLayer {
                    low: layer.id.low(),
                    high: layer.id.high(),
                    image,
                    position: layer.position,
                    scale: layer.scale,
                    opacity: layer.opacity,
                })
            })
            .collect();
        let mut script_vars = save.state.ints.clone();
        for flag in &save.state.flags {
            script_vars.entry(*flag).or_insert(1);
        }
        let mut tables = tables;
        if tables.script_pairs.is_none() {
            let max_id = save
                .state
                .pairs
                .keys()
                .copied()
                .max()
                .unwrap_or(0);
            let slots = usize::from(max_id.max(3)).min(100);
            let mut entries = vec![NativeBodyPair::default(); slots];
            for (id, (script_slot, text_id)) in &save.state.pairs {
                if let Some(slot) = entries.get_mut(usize::from(*id).saturating_sub(1)) {
                    *slot = NativeBodyPair {
                        script_slot: *script_slot,
                        text_id: *text_id,
                    };
                }
            }
            tables.script_pairs = Some(entries);
        }
        let body = encode_native_body_with_tables(
            variant,
            position,
            tables,
            &string_vars,
            &scene_layers,
            &script_vars,
        )
        .map_err(|issue| LucaError::Invalid(format!("core native body encode: {issue}")))?;
        Ok(Self {
            slot,
            body,
            compression,
            variant,
            info: Some(info),
            thumbnail: Some(save.thumbnail.clone()),
        })
    }

    pub fn encode_slot(&self) -> Result<NativeEncodedSlot, NativeIssue> {
        let names = NativeSlotFileNames::for_slot(self.slot)?;
        let data = encode_savedata_variant(&self.body, self.compression, self.variant)?;
        let info = self.info.as_ref().map(encode_info).transpose()?;
        let (width, height) = self.variant.thumbnail_size();
        let thumbnail = self
            .thumbnail
            .as_ref()
            .map(|canvas| encode_thumbnail_sized(canvas, width, height))
            .transpose()?;
        Ok(NativeEncodedSlot {
            names,
            data,
            info,
            thumbnail,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeEncodedSlot {
    pub names: NativeSlotFileNames,
    pub data: Vec<u8>,
    pub info: Option<Vec<u8>>,
    pub thumbnail: Option<Vec<u8>>,
}

impl NativeEncodedSlot {
    pub fn digest(&self) -> u64 {
        let mut joined = Vec::new();
        joined.extend_from_slice(&self.data);
        if let Some(info) = &self.info {
            joined.extend_from_slice(info);
        }
        if let Some(thumbnail) = &self.thumbnail {
            joined.extend_from_slice(thumbnail);
        }
        fnv1a64(&joined)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeWriteOptions {
    /// Replacing an existing slot requires explicit confirmation.
    pub overwrite: bool,
    /// Keep a `.bak` copy of every replaced or removed slot file.
    pub backup: bool,
}

impl Default for NativeWriteOptions {
    fn default() -> Self {
        Self {
            overwrite: false,
            backup: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NativeWriteOutcome {
    pub written: Vec<String>,
    pub removed: Vec<String>,
    pub backups: Vec<String>,
}

/// Write one native slot below `directory` only. Existing files are replaced
/// only with `overwrite`; with `backup` their previous contents are saved as
/// `<name>.bak` first. Files the draft does not carry are removed on overwrite
/// only, so a stale thumbnail never survives a replace.
pub fn write_slot(
    directory: &Path,
    draft: &NativeSlotWrite,
    options: NativeWriteOptions,
) -> Result<NativeWriteOutcome, LucaError> {
    write_slot_components(directory, draft, options, None)
}

pub(crate) fn history_name(slot: u32) -> String {
    format!("data{slot:03}.lucahistory")
}

/// Native-only callers leave core extensions alone. A manager save includes
/// the optional rewind companion in preflight, backup and replacement.
pub(crate) fn write_slot_components(
    directory: &Path,
    draft: &NativeSlotWrite,
    options: NativeWriteOptions,
    history: Option<Option<&[u8]>>,
) -> Result<NativeWriteOutcome, LucaError> {
    fs::create_dir_all(directory)?;
    let metadata = fs::symlink_metadata(directory)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(LucaError::Invalid(
            "native save destination must be a real directory".to_string(),
        ));
    }
    let encoded = draft
        .encode_slot()
        .map_err(|issue| LucaError::Invalid(format!("native slot encode failed: {issue}")))?;
    let mut entries = vec![
        (encoded.names.data.as_str(), Some(encoded.data.as_slice())),
        (encoded.names.info.as_str(), encoded.info.as_deref()),
        (
            encoded.names.thumbnail.as_str(),
            encoded.thumbnail.as_deref(),
        ),
    ];
    let companion = history_name(draft.slot);
    if let Some(payload) = history {
        entries.push((&companion, payload));
    }
    let mut existing = Vec::new();
    for (name, _) in &entries {
        match fs::symlink_metadata(directory.join(name)) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(LucaError::Invalid(format!(
                        "native slot target {name} is not a regular file"
                    )));
                }
                existing.push(*name);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    if !existing.is_empty() && !options.overwrite {
        return Err(LucaError::Invalid(
            "native slot already exists and overwrite is not confirmed".to_string(),
        ));
    }
    let mut outcome = NativeWriteOutcome::default();
    if options.overwrite && options.backup {
        for name in &existing {
            let backup_name = format!("{name}.bak");
            let backup_path = directory.join(&backup_name);
            if let Ok(meta) = fs::symlink_metadata(&backup_path)
                && (meta.file_type().is_symlink() || !meta.is_file())
            {
                return Err(LucaError::Invalid(format!(
                    "native slot backup target {backup_name} is not a regular file"
                )));
            }
            let bytes = fs::read(directory.join(name))?;
            fs::write(&backup_path, bytes)?;
            outcome.backups.push(backup_name);
        }
    }
    for (name, content) in entries {
        let present = existing.contains(&name);
        match content {
            Some(bytes) => {
                fs::write(directory.join(name), bytes)?;
                outcome.written.push(name.to_string());
            }
            None if present => {
                fs::remove_file(directory.join(name))?;
                outcome.removed.push(name.to_string());
            }
            None => {}
        }
    }
    outcome.written.sort();
    outcome.removed.sort();
    outcome.backups.sort();
    Ok(outcome)
}

/// Write one plain-named file below a declared directory with the same
/// confirmation, backup and target-kind rules as native slot writes.
pub fn write_declared_file(
    directory: &Path,
    name: &str,
    bytes: &[u8],
    options: NativeWriteOptions,
) -> Result<NativeWriteOutcome, LucaError> {
    if name.is_empty()
        || name.contains(['/', '\\'])
        || name == "."
        || name == ".."
    {
        return Err(LucaError::Invalid(format!(
            "declared file name {name:?} is not a single plain name"
        )));
    }
    fs::create_dir_all(directory)?;
    let metadata = fs::symlink_metadata(directory)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(LucaError::Invalid(
            "declared destination must be a real directory".to_string(),
        ));
    }
    let target = directory.join(name);
    let mut outcome = NativeWriteOutcome::default();
    let existing = match fs::symlink_metadata(&target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(LucaError::Invalid(format!(
                    "declared target {name} is not a regular file"
                )));
            }
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    if existing && !options.overwrite {
        return Err(LucaError::Invalid(format!(
            "declared file {name} already exists and overwrite is not confirmed"
        )));
    }
    if existing && options.backup {
        let backup_name = format!("{name}.bak");
        let backup_path = directory.join(&backup_name);
        if let Ok(meta) = fs::symlink_metadata(&backup_path)
            && (meta.file_type().is_symlink() || !meta.is_file())
        {
            return Err(LucaError::Invalid(format!(
                "declared backup target {backup_name} is not a regular file"
            )));
        }
        let previous = fs::read(&target)?;
        fs::write(&backup_path, previous)?;
        outcome.backups.push(backup_name);
    }
    fs::write(&target, bytes)?;
    outcome.written.push(name.to_string());
    Ok(outcome)
}

/// Delete the declared files of one slot below `directory` only. Existing
/// files require explicit confirmation; optional backups keep `.bak` copies.
/// Symbolic links and non-regular files are rejected without deleting
/// anything.
pub fn delete_slot_files(
    directory: &Path,
    slot: u32,
    options: NativeWriteOptions,
) -> Result<NativeWriteOutcome, LucaError> {
    let names = NativeSlotFileNames::for_slot(slot)
        .map_err(|issue| LucaError::Invalid(format!("native slot names: {issue}")))?;
    let fallback = format!("data{slot:03}.luca");
    let history = history_name(slot);
    let candidates = [
        names.data.as_str(),
        names.info.as_str(),
        names.thumbnail.as_str(),
        fallback.as_str(),
        history.as_str(),
    ];
    delete_checked_files(directory, &candidates, options)
}

/// Delete every direct slot component file below `directory` only. The same
/// confirmation, backup and file-kind rules as [`delete_slot_files`] apply.
pub fn clear_slot_files(
    directory: &Path,
    options: NativeWriteOptions,
) -> Result<NativeWriteOutcome, LucaError> {
    let metadata = match fs::symlink_metadata(directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(NativeWriteOutcome::default());
        }
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(LucaError::Invalid(
            "native save destination must be a real directory".to_string(),
        ));
    }
    let mut candidates = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !is_slot_component_name(&name) {
            continue;
        }
        let meta = entry.metadata()?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(LucaError::Invalid(format!(
                "native slot target {name} is not a regular file"
            )));
        }
        candidates.push(name);
    }
    candidates.sort();
    let refs: Vec<&str> = candidates.iter().map(String::as_str).collect();
    delete_checked_files(directory, &refs, options)
}

fn is_slot_component_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("data") else {
        return false;
    };
    let Some((stem, extension)) = rest.split_once('.') else {
        return false;
    };
    if stem.len() < 3 || !stem.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    matches!(extension, "dat" | "info" | "thm" | "luca" | "lucahistory")
}

fn delete_checked_files(
    directory: &Path,
    candidates: &[&str],
    options: NativeWriteOptions,
) -> Result<NativeWriteOutcome, LucaError> {
    let metadata = match fs::symlink_metadata(directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(NativeWriteOutcome::default());
        }
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(LucaError::Invalid(
            "native save destination must be a real directory".to_string(),
        ));
    }
    let mut existing = Vec::new();
    for name in candidates {
        if name.is_empty()
            || name.contains(['/', '\\'])
            || *name == "."
            || *name == ".."
        {
            return Err(LucaError::Invalid(format!(
                "declared file name {name:?} is not a single plain name"
            )));
        }
        match fs::symlink_metadata(directory.join(name)) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(LucaError::Invalid(format!(
                        "native slot target {name} is not a regular file"
                    )));
                }
                existing.push(*name);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    if !existing.is_empty() && !options.overwrite {
        return Err(LucaError::Invalid(
            "native slot deletion is not confirmed".to_string(),
        ));
    }
    let mut outcome = NativeWriteOutcome::default();
    if options.backup {
        for name in &existing {
            let backup_name = format!("{name}.bak");
            let backup_path = directory.join(&backup_name);
            if let Ok(meta) = fs::symlink_metadata(&backup_path)
                && (meta.file_type().is_symlink() || !meta.is_file())
            {
                return Err(LucaError::Invalid(format!(
                    "native slot backup target {backup_name} is not a regular file"
                )));
            }
            let bytes = fs::read(directory.join(name))?;
            fs::write(&backup_path, bytes)?;
            outcome.backups.push(backup_name);
        }
    }
    for name in &existing {
        fs::remove_file(directory.join(name))?;
        outcome.removed.push((*name).to_string());
    }
    outcome.removed.sort();
    outcome.backups.sort();
    Ok(outcome)
}

pub fn encode_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

pub fn decode_hex(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let high = hex_digit(pair[0])?;
        let low = hex_digit(pair[1])?;
        out.push((high << 4) | low);
    }
    Some(out)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "luca-native-save-{}-{}-{tag}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temp root");
        path
    }

    fn wrap_container(rest: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(SAVEDATA_MAGIC);
        out.extend_from_slice(&md5(rest));
        out.extend_from_slice(rest);
        out
    }

    fn raw_container(body: &[u8]) -> Vec<u8> {
        let mut rest = Vec::new();
        rest.extend_from_slice(&RAW_TAG);
        rest.extend_from_slice(body);
        wrap_container(&rest)
    }

    fn lzw_codes(input: &[u8]) -> Vec<u16> {
        let mut table: HashMap<Vec<u8>, u16> = HashMap::new();
        for value in 0..=255u8 {
            table.insert(vec![value], value as u16);
        }
        let mut next: u32 = 257;
        let mut codes = Vec::new();
        let mut current: Vec<u8> = Vec::new();
        for &byte in input {
            let mut candidate = current.clone();
            candidate.push(byte);
            if table.contains_key(&candidate) {
                current = candidate;
            } else {
                if !current.is_empty() {
                    codes.push(table[&current]);
                }
                if next <= MAX_LZW_DICTIONARY_CODE {
                    table.insert(candidate, next as u16);
                    next += 1;
                }
                current = vec![byte];
            }
        }
        if !current.is_empty() {
            codes.push(table[&current]);
        }
        codes
    }

    fn lzw_container(input: &[u8]) -> Vec<u8> {
        let codes = lzw_codes(input);
        let mut rest = Vec::new();
        rest.extend_from_slice(LZW_TAG);
        rest.extend_from_slice(&(input.len() as u32).to_le_bytes());
        rest.extend_from_slice(&1u32.to_le_bytes());
        rest.extend_from_slice(&(codes.len() as u32).to_le_bytes());
        rest.extend_from_slice(&(input.len() as u32).to_le_bytes());
        for code in codes {
            rest.extend_from_slice(&code.to_le_bytes());
        }
        wrap_container(&rest)
    }

    fn lzw_blocks_container(blocks: &[(Vec<u16>, Vec<u8>)]) -> Vec<u8> {
        let mut rest = Vec::new();
        rest.extend_from_slice(LZW_TAG);
        let total: u32 = blocks.iter().map(|(_, raw)| raw.len() as u32).sum();
        rest.extend_from_slice(&total.to_le_bytes());
        rest.extend_from_slice(&(blocks.len() as u32).to_le_bytes());
        for (codes, raw) in blocks {
            rest.extend_from_slice(&(codes.len() as u32).to_le_bytes());
            rest.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        }
        for (codes, _) in blocks {
            for code in codes {
                rest.extend_from_slice(&code.to_le_bytes());
            }
        }
        wrap_container(&rest)
    }

    fn info_fixture(title: &str, chapter: &str, preview: &str, trailer: [u16; 8]) -> Vec<u8> {
        let mut bytes = vec![0u8; INFO_FILE_LEN];
        bytes[0..4].copy_from_slice(&INFO_DECLARED_LEN.to_le_bytes());
        for (index, text) in [title, chapter, preview].iter().enumerate() {
            let offset = 4 + INFO_TEXT_FIELD_LENS[..index].iter().sum::<usize>();
            let end = offset + text.len();
            assert!(end < offset + INFO_TEXT_FIELD_LENS[index]);
            bytes[offset..end].copy_from_slice(text.as_bytes());
            bytes[end] = 0;
        }
        let trailer_start = 4 + INFO_TEXT_FIELD_LENS.iter().sum::<usize>();
        for (index, value) in trailer.iter().enumerate() {
            bytes[trailer_start + index * 2..trailer_start + index * 2 + 2]
                .copy_from_slice(&value.to_le_bytes());
        }
        bytes
    }

    fn push_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(chunk_type);
        out.extend_from_slice(data);
        let mut crc_input = Vec::with_capacity(4 + data.len());
        crc_input.extend_from_slice(chunk_type);
        crc_input.extend_from_slice(data);
        out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
    }

    fn png_fixture(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        push_chunk(&mut out, b"IHDR", &ihdr);
        push_chunk(&mut out, b"IDAT", &[0, 1, 2, 3, 4]);
        push_chunk(&mut out, b"IEND", &[]);
        out
    }

    fn config_fixture(tag: &str, first: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&first.to_le_bytes());
        out.extend_from_slice(tag.as_bytes());
        out.push(0);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn md5_matches_recorded_vectors() {
        assert_eq!(
            md5(b""),
            [
                0xd4, 0x1d, 0x8c, 0xd9, 0x8f, 0x00, 0xb2, 0x04, 0xe9, 0x80, 0x09, 0x98, 0xec, 0xf8,
                0x42, 0x7e
            ]
        );
        assert_eq!(
            md5(b"abc"),
            [
                0x90, 0x01, 0x50, 0x98, 0x3c, 0xd2, 0x4f, 0xb0, 0xd6, 0x96, 0x3f, 0x7d, 0x28, 0xe1,
                0x7f, 0x72
            ]
        );
    }

    #[test]
    fn savedata_records_raw_lzw_clear_and_multi_block_variants() {
        let raw_body = b"RAW-BODY-OF-THE-SAVE-CONTAINER".to_vec();
        let raw = raw_container(&raw_body);
        let report = parse_savedata(&raw).expect("raw container parses");
        assert_eq!(report.compression, CompressionKind::Raw);
        assert_eq!(report.raw, raw_body);
        assert_eq!(report.raw_hash, fnv1a64(&report.raw));
        assert!(report.lzw.is_none());

        let lzw_body = b"ALPHA-BETA-GAMMA-ALPHA-BETA-GAMMA-ALPHA".to_vec();
        let lzw = lzw_container(&lzw_body);
        let report = parse_savedata(&lzw).expect("LZW container parses");
        assert_eq!(report.compression, CompressionKind::Lzw);
        assert_eq!(report.raw, lzw_body);
        let layout = report.lzw.expect("layout is present");
        assert_eq!(layout.total_raw as usize, lzw_body.len());
        assert_eq!(layout.blocks.len(), 1);
        assert_eq!(layout.blocks[0].raw_size as usize, lzw_body.len());

        // A clear code resets the dictionary back to its base table.
        let codes = vec![b'A' as u16, b'B' as u16, 256, b'C' as u16];
        let clear = lzw_blocks_container(&[(codes, b"ABC".to_vec())]);
        let report = parse_savedata(&clear).expect("clear code stream parses");
        assert_eq!(report.raw, b"ABC");

        // The block table is general over block count even though the
        // recorded reference samples use a single block.
        let first_codes = lzw_codes(b"first-block-data");
        let second_codes = lzw_codes(b"second-block-data-longer");
        let multi = lzw_blocks_container(&[
            (first_codes, b"first-block-data".to_vec()),
            (second_codes, b"second-block-data-longer".to_vec()),
        ]);
        let report = parse_savedata(&multi).expect("multi-block parses");
        assert_eq!(report.raw, b"first-block-datasecond-block-data-longer");
        assert_eq!(report.lzw.expect("layout").blocks.len(), 2);
    }

    #[test]
    fn savedata_rejects_truncated_corrupt_and_oversized_boundaries() {
        let body = b"payload-payload-payload".to_vec();
        let valid = lzw_container(&body);
        for end in [0usize, 4, 8, 9, 20, 24, 25, 27, 29, 35, 44] {
            let issue = parse_savedata(&valid[..end]).expect_err("truncated container rejects");
            assert!(
                matches!(
                    issue.kind,
                    NativeIssueKind::Truncated | NativeIssueKind::DigestMismatch
                ),
                "end={end} issue={issue}"
            );
        }

        let mut bad_magic = valid.clone();
        bad_magic[0] = b'X';
        assert_eq!(
            parse_savedata(&bad_magic).expect_err("magic rejects").kind,
            NativeIssueKind::BadMagic
        );

        let mut corrupt = valid.clone();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 1;
        assert_eq!(
            parse_savedata(&corrupt).expect_err("digest rejects").kind,
            NativeIssueKind::DigestMismatch
        );

        let mut unknown_tag = Vec::new();
        unknown_tag.extend_from_slice(b"ZZZZ");
        unknown_tag.extend_from_slice(b"abc");
        let unknown = wrap_container(&unknown_tag);
        assert_eq!(
            parse_savedata(&unknown).expect_err("tag rejects").kind,
            NativeIssueKind::UnknownCompression
        );

        // Declaring a huge decoded length must reject before allocation.
        let mut huge_rest = Vec::new();
        huge_rest.extend_from_slice(LZW_TAG);
        huge_rest.extend_from_slice(&u32::MAX.to_le_bytes());
        huge_rest.extend_from_slice(&1u32.to_le_bytes());
        huge_rest.extend_from_slice(&1u32.to_le_bytes());
        huge_rest.extend_from_slice(&u32::MAX.to_le_bytes());
        huge_rest.extend_from_slice(&u16::MAX.to_le_bytes());
        let huge = wrap_container(&huge_rest);
        assert_eq!(
            parse_savedata(&huge).expect_err("huge length rejects").kind,
            NativeIssueKind::BadLength
        );

        // Payload shorter than its declared word count.
        let mut short_payload = Vec::new();
        short_payload.extend_from_slice(LZW_TAG);
        short_payload.extend_from_slice(&3u32.to_le_bytes());
        short_payload.extend_from_slice(&1u32.to_le_bytes());
        short_payload.extend_from_slice(&2u32.to_le_bytes());
        short_payload.extend_from_slice(&3u32.to_le_bytes());
        short_payload.extend_from_slice(&(b'A' as u16).to_le_bytes());
        let short = wrap_container(&short_payload);
        assert_eq!(
            parse_savedata(&short).expect_err("short payload rejects").kind,
            NativeIssueKind::Truncated
        );

        // Decoded bytes longer than the declared block size.
        let mut overflow_rest = Vec::new();
        overflow_rest.extend_from_slice(LZW_TAG);
        overflow_rest.extend_from_slice(&1u32.to_le_bytes());
        overflow_rest.extend_from_slice(&1u32.to_le_bytes());
        overflow_rest.extend_from_slice(&2u32.to_le_bytes());
        overflow_rest.extend_from_slice(&1u32.to_le_bytes());
        overflow_rest.extend_from_slice(&(b'A' as u16).to_le_bytes());
        overflow_rest.extend_from_slice(&(b'B' as u16).to_le_bytes());
        let overflow = wrap_container(&overflow_rest);
        assert_eq!(
            parse_savedata(&overflow).expect_err("overflow rejects").kind,
            NativeIssueKind::BadLength
        );

        // Unknown dictionary code.
        let mut bad_code = Vec::new();
        bad_code.extend_from_slice(LZW_TAG);
        bad_code.extend_from_slice(&1u32.to_le_bytes());
        bad_code.extend_from_slice(&1u32.to_le_bytes());
        bad_code.extend_from_slice(&1u32.to_le_bytes());
        bad_code.extend_from_slice(&1u32.to_le_bytes());
        bad_code.extend_from_slice(&600u16.to_le_bytes());
        let bad = wrap_container(&bad_code);
        assert_eq!(
            parse_savedata(&bad).expect_err("bad code rejects").kind,
            NativeIssueKind::BadCode
        );
    }

    #[test]
    fn info_fixture_fields_and_errors_follow_the_record_layout() {
        let trailer = [2026, 12, 18, 1, 11, 22, 691, 0];
        let bytes = info_fixture("TITLE", "CHAPTER", "PREVIEW", trailer);
        let report = parse_info(&bytes).expect("info parses");
        assert_eq!(report.declared_len, 1296);
        assert_eq!(report.text_lens, [5, 7, 7]);
        assert_eq!(report.trailer, trailer);
        assert_eq!(report.padding_nonzero, 0);

        let truncated = parse_info(&bytes[..INFO_FILE_LEN - 1]).expect_err("truncated rejects");
        assert_eq!(truncated.kind, NativeIssueKind::Truncated);

        let mut bad_len = bytes.clone();
        bad_len[0..4].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            parse_info(&bad_len).expect_err("length rejects").kind,
            NativeIssueKind::BadLength
        );

        let mut bad_text = bytes.clone();
        bad_text[4] = 0xff;
        assert_eq!(
            parse_info(&bad_text).expect_err("text rejects").kind,
            NativeIssueKind::InvalidText
        );

        let mut padded = bytes.clone();
        padded[10] = 1;
        let report = parse_info(&padded).expect("nonzero padding counts");
        assert_eq!(report.padding_nonzero, 1);
    }

    #[test]
    fn thumbnail_fixture_reports_dimensions_and_rejects_corruption() {
        let png = png_fixture(328, 184);
        let report = parse_thumbnail(&png).expect("thumbnail parses");
        assert_eq!(report.width, 328);
        assert_eq!(report.height, 184);
        assert_eq!(report.bit_depth, 8);
        assert_eq!(report.color_type, 2);
        assert_eq!(report.interlace, 0);
        assert_eq!(report.chunks, 3);
        assert_eq!(report.idat_chunks, 1);
        assert_eq!(report.idat_bytes, 5);

        let truncated = parse_thumbnail(&png[..png.len() - 1]).expect_err("truncated PNG rejects");
        assert!(matches!(
            truncated.kind,
            NativeIssueKind::Truncated | NativeIssueKind::InvalidPng
        ));

        let mut bad_crc = png.clone();
        let idat_data_at = 8 + 12 + 13 + 8;
        bad_crc[idat_data_at] ^= 0x40;
        assert_eq!(
            parse_thumbnail(&bad_crc).expect_err("CRC rejects").kind,
            NativeIssueKind::InvalidPng
        );

        let mut bad_sig = png.clone();
        bad_sig[0] = 0;
        assert_eq!(
            parse_thumbnail(&bad_sig).expect_err("signature rejects").kind,
            NativeIssueKind::BadMagic
        );

        let mut trailing = png.clone();
        trailing.push(0);
        assert_eq!(
            parse_thumbnail(&trailing).expect_err("trailing rejects").kind,
            NativeIssueKind::BadLength
        );

        let zero_dim = png_fixture(0, 10);
        assert_eq!(
            parse_thumbnail(&zero_dim)
                .expect_err("zero dimension rejects")
                .kind,
            NativeIssueKind::InvalidPng
        );
    }

    #[test]
    fn config_tag_blocks_report_layout_and_reject_truncation() {
        let exact = config_fixture("config2", 6, &[0, 0, 1, 0, 0, 1]);
        let report = parse_config(&exact).expect("config2 parses");
        assert_eq!(report.tag, "config2");
        assert_eq!(report.first_u32, 6);
        assert_eq!(report.available_after_tag, 6);
        assert_eq!(report.trailing, 0);
        assert!(report.payload_exact);
        assert_eq!(report.trailing_ascii_runs, 0);

        let trailing = config_fixture(
            "config",
            3,
            &[1, 2, 3, 0, b'a', b'b', b'c', b'd', 0, 1],
        );
        let report = parse_config(&trailing).expect("config with trailing bytes parses");
        assert_eq!(report.tag, "config");
        assert_eq!(report.first_u32, 3);
        assert_eq!(report.available_after_tag, 10);
        assert_eq!(report.trailing, 7);
        assert!(!report.payload_exact);
        assert_eq!(report.trailing_ascii_runs, 1);

        assert_eq!(
            parse_config(&[1, 2, 3])
                .expect_err("short config rejects")
                .kind,
            NativeIssueKind::Truncated
        );
        let mut unterminated = 4u32.to_le_bytes().to_vec();
        unterminated.extend_from_slice(b"config");
        assert_eq!(
            parse_config(&unterminated)
                .expect_err("unterminated tag rejects")
                .kind,
            NativeIssueKind::InvalidConfig
        );
    }

    #[test]
    fn native_save_probe_is_read_only_and_bounded() {
        let root = temp_root("probe");
        let files = [
            ("data000.dat", raw_container(b"system")),
            ("data001.dat", lzw_container(b"slot-one-slot-one")),
            (
                "data001.info",
                info_fixture("TITLE", "CHAPTER", "PREVIEW", [1; 8]),
            ),
            ("data001.thm", png_fixture(328, 184)),
            ("config.dat", config_fixture("config", 2, &[1, 2, 3, 4])),
        ];
        for (name, bytes) in &files {
            fs::write(root.join(name), bytes).expect("fixture writes");
        }
        let corrupt = root.join("data009.dat");
        let mut corrupt_bytes = raw_container(b"damaged");
        corrupt_bytes[25] ^= 0x80;
        corrupt_bytes[9] ^= 0x01;
        fs::write(&corrupt, &corrupt_bytes).expect("corrupt fixture writes");
        let truncated = root.join("data010.info");
        let info_bytes = info_fixture("TITLE", "CHAPTER", "PREVIEW", [0; 8]);
        let secret = b"SECRET_TITLE";
        let mut secret_info = info_bytes.clone();
        secret_info[4..4 + secret.len()].copy_from_slice(secret);
        fs::write(&truncated, &secret_info[..900]).expect("truncated fixture writes");
        fs::write(root.join("unknown.bin"), b"not a save").expect("unknown writes");

        let mut before_names: Vec<String> = fs::read_dir(&root)
            .expect("root reads")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        before_names.sort();
        let mut before_files: Vec<(String, Vec<u8>)> = Vec::new();
        for entry in fs::read_dir(&root).expect("root reads") {
            let entry = entry.expect("entry");
            before_files.push((
                entry.file_name().to_string_lossy().into_owned(),
                fs::read(entry.path()).expect("fixture reads"),
            ));
        }
        before_files.sort();

        let first = probe_paths(std::slice::from_ref(&root)).expect("first probe");
        let second = probe_paths(std::slice::from_ref(&root)).expect("second probe");
        assert_eq!(
            first.render(),
            second.render(),
            "probe output is deterministic"
        );
        assert_eq!(first.digest(), second.digest());
        assert_eq!(first.files.len(), 8);
        assert_eq!(
            first
                .files
                .iter()
                .filter(|file| file.outcome.is_ok())
                .count(),
            5
        );
        assert_eq!(
            first
                .files
                .iter()
                .filter(|file| file.outcome.is_err())
                .count(),
            3
        );
        let rendered = first.render();
        assert!(
            !rendered.contains("SECRET_TITLE"),
            "probe must not print text content"
        );
        assert!(rendered.contains("native_save_summary files=8 ok=5 rejected=3 skipped=0"));

        let mut after_names: Vec<String> = fs::read_dir(&root)
            .expect("root reads")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        after_names.sort();
        let mut after_files: Vec<(String, Vec<u8>)> = Vec::new();
        for entry in fs::read_dir(&root).expect("root reads") {
            let entry = entry.expect("entry");
            after_files.push((
                entry.file_name().to_string_lossy().into_owned(),
                fs::read(entry.path()).expect("fixture reads"),
            ));
        }
        after_files.sort();
        assert_eq!(before_names, after_names);
        assert_eq!(before_files, after_files, "probe must leave samples untouched");

        // A lowered entry budget bounds directory traversal without touching files.
        let mut budget = 2usize;
        let mut bounded_files = Vec::new();
        let mut bounded_skipped = Vec::new();
        scan_directory(
            &root,
            "",
            0,
            &mut budget,
            &mut bounded_files,
            &mut bounded_skipped,
        );
        assert!(budget == 0);
        assert!(
            bounded_skipped
                .iter()
                .any(|entry| entry.contains("entry budget reached"))
        );

        assert!(
            read_file_bounded(&root.join("unknown.bin"), 4)
                .expect("bounded read succeeds")
                .is_none()
        );
        assert!(
            read_file_bounded(&root.join("unknown.bin"), 64)
                .expect("bounded read succeeds")
                .is_some()
        );

        let _ = fs::remove_dir_all(&root);
    }

    fn real_png_fixture(width: u32, height: u32) -> Vec<u8> {
        use image::ImageEncoder;

        let mut pixels = Vec::new();
        for y in 0..height {
            for x in 0..width {
                pixels.extend_from_slice(&[
                    (x * 40 % 256) as u8,
                    (y * 50 % 256) as u8,
                    77,
                    255,
                ]);
            }
        }
        let mut out = Vec::new();
        image::codecs::png::PngEncoder::new(&mut out)
            .write_image(
                &pixels,
                width,
                height,
                image::ExtendedColorType::Rgba8,
            )
            .expect("fixture PNG encodes");
        out
    }

    fn directory_snapshot(root: &Path) -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<(String, Vec<u8>)> = fs::read_dir(root)
            .expect("root reads")
            .map(|entry| {
                let entry = entry.expect("entry");
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    fs::read(entry.path()).expect("file reads"),
                )
            })
            .collect();
        files.sort();
        files
    }

    struct TestClock;

    impl crate::vm::exec::Clock for TestClock {
        fn now_micros(&self) -> u64 {
            0
        }
    }

    #[test]
    fn native_import_decodes_slots_metadata_and_maps_snapshot() {
        let root = temp_root("import-valid");
        let system_body = b"system-opaque-body".to_vec();
        let slot_body = b"slot-one-slot-one-slot-one".to_vec();
        let info = info_fixture(
            "TITLE-TEXT",
            "CHAPTER-TEXT",
            "PREVIEW-TEXT",
            [2026, 12, 18, 1, 11, 22, 691, 0],
        );
        let png = real_png_fixture(4, 3);
        let first_codes = lzw_codes(b"first-block-data");
        let second_codes = lzw_codes(b"second-block-data-longer");
        let multi = lzw_blocks_container(&[
            (first_codes, b"first-block-data".to_vec()),
            (second_codes, b"second-block-data-longer".to_vec()),
        ]);
        fs::write(root.join("data000.dat"), raw_container(&system_body)).expect("slot 0");
        fs::write(root.join("data001.dat"), lzw_container(&slot_body)).expect("slot 1");
        fs::write(root.join("data001.info"), &info).expect("info");
        fs::write(root.join("data001.thm"), &png).expect("thm");
        fs::write(root.join("data002.dat"), &multi).expect("multi block slot");
        fs::write(root.join("config.dat"), config_fixture("config", 2, &[1, 2])).expect("config");
        fs::write(root.join("readme.txt"), b"not a save").expect("unrelated file");
        let before = directory_snapshot(&root);

        let first = import_directory(&root).expect("directory imports");
        let second = import_directory(&root).expect("directory imports twice");
        assert_eq!(first.render(), second.render(), "import report is deterministic");
        assert_eq!(first.slots_digest(), second.slots_digest());
        assert_eq!(before, directory_snapshot(&root), "import leaves samples untouched");
        assert!(first.rejected.is_empty(), "valid fixtures import: {:?}", first.rejected);
        assert_eq!(first.ignored, 2);
        assert_eq!(first.skipped, 0);
        let slots: Vec<u32> = first.slots.iter().map(|slot| slot.slot).collect();
        assert_eq!(slots, vec![0, 1, 2]);

        let slot0 = &first.slots[0];
        assert_eq!(slot0.container.compression, CompressionKind::Raw);
        assert_eq!(slot0.container.raw, system_body);
        assert!(slot0.info.is_none());
        assert!(slot0.thumbnail.is_none());

        let slot1 = &first.slots[1];
        assert_eq!(slot1.container.compression, CompressionKind::Lzw);
        assert_eq!(slot1.container.raw, slot_body);
        let decoded_info = slot1.info.as_ref().expect("info decoded");
        assert_eq!(
            decoded_info.texts,
            ["TITLE-TEXT", "CHAPTER-TEXT", "PREVIEW-TEXT"]
        );
        assert_eq!(decoded_info.trailer, [2026, 12, 18, 1, 11, 22, 691, 0]);
        assert_eq!(decoded_info.padding_nonzero, 0);
        let thumbnail = slot1.thumbnail.as_ref().expect("thumbnail decoded");
        assert_eq!((thumbnail.canvas.width, thumbnail.canvas.height), (4, 3));
        assert_eq!((thumbnail.report.width, thumbnail.report.height), (4, 3));
        assert_eq!(thumbnail.canvas.pixel(0, 0), Some([0, 0, 77, 255]));
        assert_eq!(thumbnail.canvas.pixel(3, 2), Some([120, 100, 77, 255]));

        let slot2 = &first.slots[2];
        assert_eq!(
            slot2.container.raw,
            b"first-block-datasecond-block-data-longer"
        );
        assert_eq!(
            slot2
                .container
                .lzw
                .as_ref()
                .expect("layout")
                .blocks
                .len(),
            2
        );

        let rendered = first.render();
        assert!(!rendered.contains("TITLE-TEXT"), "report never prints text content");
        assert!(!rendered.contains("CHAPTER-TEXT"));
        assert!(rendered.contains("native_import slots=3 rejected=0 ignored=2 skipped=0"));

        // Native import maps only recorded metadata into a core snapshot; the
        // original body travels opaquely and its internal fields are not read.
        let mapped = crate::save::SaveFile::import_native(slot1);
        let origin = mapped.native.as_ref().expect("origin attached");
        assert_eq!(origin.slot, 1);
        assert_eq!(origin.compression, "lzw");
        assert_eq!(origin.payload_bytes, slot_body.len());
        assert_eq!(origin.payload_hash, fnv1a64(&slot_body));
        assert_eq!(origin.body_semantics, "opaque");
        assert_eq!(origin.info_texts, vec!["TITLE-TEXT", "CHAPTER-TEXT", "PREVIEW-TEXT"]);
        assert_eq!(origin.thumbnail, Some((4, 3)));
        let encoded = mapped.encode().expect("mapped save encodes");
        let decoded = crate::save::SaveFile::decode(&encoded).expect("mapped save decodes");
        assert_eq!(decoded, mapped);
        assert_eq!(decoded.restore_state(), crate::vm::state::State::new());
        assert_eq!(decoded.thumbnail, thumbnail.canvas);

        let mapped0 = crate::save::SaveFile::import_native(slot0);
        assert_eq!((mapped0.thumbnail.width, mapped0.thumbnail.height), (1, 1));
        assert_eq!(mapped0.thumbnail.pixel(0, 0), Some([0, 0, 0, 0]));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn native_import_rejects_corrupt_truncated_and_missing_parts() {
        let root = temp_root("import-reject");
        let valid = lzw_container(b"valid-slot-body");
        fs::write(root.join("data001.dat"), &valid).expect("valid slot");

        let mut corrupt_digest = raw_container(b"corrupt");
        corrupt_digest[9] ^= 0x40;
        fs::write(root.join("data002.dat"), &corrupt_digest).expect("corrupt digest");

        fs::write(root.join("data003.dat"), &valid[..20]).expect("truncated container");

        let mut unknown_rest = Vec::new();
        unknown_rest.extend_from_slice(b"ZZZZ");
        unknown_rest.extend_from_slice(b"payload");
        fs::write(root.join("data004.dat"), wrap_container(&unknown_rest)).expect("unknown tag");

        let mut bad_info = info_fixture("SECRET", "C", "P", [0; 8]);
        bad_info[0..4].copy_from_slice(&12u32.to_le_bytes());
        fs::write(root.join("data005.dat"), raw_container(b"info bad")).expect("info slot");
        fs::write(root.join("data005.info"), &bad_info).expect("bad info");

        let mut bad_png = real_png_fixture(2, 2);
        let idat_data_at = 8 + 12 + 13 + 8;
        bad_png[idat_data_at] ^= 0x20;
        fs::write(root.join("data006.dat"), raw_container(b"png bad")).expect("png slot");
        fs::write(root.join("data006.thm"), &bad_png).expect("bad thm");

        fs::write(
            root.join("data007.info"),
            info_fixture("SECRET", "C", "P", [0; 8]),
        )
        .expect("orphan info");

        let mut bad_text = info_fixture("TITLE", "CHAPTER", "PREVIEW", [0; 8]);
        bad_text[4] = 0xff;
        fs::write(root.join("data008.dat"), raw_container(b"text bad")).expect("text slot");
        fs::write(root.join("data008.info"), &bad_text).expect("bad text info");

        let before = directory_snapshot(&root);
        let report = import_directory(&root).expect("directory imports");
        assert_eq!(before, directory_snapshot(&root), "rejections leave files untouched");
        assert_eq!(report.slots.len(), 1);
        assert_eq!(report.slots[0].slot, 1);
        assert_eq!(report.rejected.len(), 7);
        let reasons = report.rejected_by_reason();
        assert_eq!(reasons.get("digest_mismatch"), Some(&1));
        assert_eq!(reasons.get("truncated"), Some(&1));
        assert_eq!(reasons.get("unknown_compression"), Some(&1));
        assert_eq!(reasons.get("bad_length"), Some(&1));
        assert_eq!(reasons.get("invalid_png"), Some(&1));
        assert_eq!(reasons.get("missing_container"), Some(&1));
        assert_eq!(reasons.get("invalid_text"), Some(&1));
        let rendered = report.render();
        assert!(!rendered.contains("SECRET"), "rejection report never prints text content");
        assert!(rendered.contains("native_import slots=1 rejected=7 ignored=0 skipped=0"));
        assert_eq!(rendered, import_directory(&root).unwrap().render());

        // An oversized slot component is rejected instead of being imported
        // partially.
        let small = temp_root("import-oversize");
        fs::write(small.join("data001.dat"), raw_container(b"body")).expect("slot");
        let mut pinned = info_fixture("TITLE", "CHAPTER", "PREVIEW", [0; 8]);
        pinned.truncate(INFO_FILE_LEN - 1);
        fs::write(small.join("data001.info"), &pinned).expect("bad info");
        let report = import_directory(&small).expect("directory imports");
        assert!(report.slots.is_empty());
        assert_eq!(report.rejected.len(), 1);
        assert_eq!(report.rejected[0].kind, NativeIssueKind::Truncated);

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&small);
    }

    #[test]
    fn native_save_reader_never_reads_past_entry_bounds() {
        let dat = lzw_container(b"bounded-slot-payload-bounded-slot-payload");
        let info = info_fixture("TITLE", "CHAPTER", "PREVIEW", [1; 8]);
        let png = real_png_fixture(2, 2);

        for end in 0..dat.len() {
            assert!(
                decode_slot("data001.dat", &dat[..end], None, None).is_err(),
                "container truncation at {end} must reject"
            );
        }
        assert!(decode_slot("data001.dat", &dat, None, None).is_ok());
        for end in 0..info.len() {
            assert!(
                decode_info(&info[..end]).is_err(),
                "info truncation at {end} must reject"
            );
        }
        assert!(decode_info(&info).is_ok());
        for end in 0..png.len() {
            assert!(
                decode_thumbnail(&png[..end]).is_err(),
                "thumbnail truncation at {end} must reject"
            );
        }
        assert!(decode_thumbnail(&png).is_ok());

        let mut trailing = dat.clone();
        trailing.push(0);
        assert!(parse_savedata(&trailing).is_err());

        // Lying block tables must be rejected before any read past the entry.
        let mut lying_rest = Vec::new();
        lying_rest.extend_from_slice(LZW_TAG);
        lying_rest.extend_from_slice(&4u32.to_le_bytes());
        lying_rest.extend_from_slice(&1u32.to_le_bytes());
        lying_rest.extend_from_slice(&2u32.to_le_bytes());
        lying_rest.extend_from_slice(&4u32.to_le_bytes());
        lying_rest.extend_from_slice(&(b'A' as u16).to_le_bytes());
        let lying = wrap_container(&lying_rest);
        assert_eq!(
            parse_savedata(&lying).expect_err("short payload rejects").kind,
            NativeIssueKind::Truncated
        );

        let mut bad_count_rest = Vec::new();
        bad_count_rest.extend_from_slice(LZW_TAG);
        bad_count_rest.extend_from_slice(&0u32.to_le_bytes());
        bad_count_rest.extend_from_slice(&u32::MAX.to_le_bytes());
        let bad_count = wrap_container(&bad_count_rest);
        assert_eq!(
            parse_savedata(&bad_count).expect_err("huge block table rejects").kind,
            NativeIssueKind::BadLength
        );

        let mut bad_png = Vec::new();
        bad_png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        bad_png.extend_from_slice(&u32::MAX.to_be_bytes());
        bad_png.extend_from_slice(b"IHDR");
        assert!(decode_thumbnail(&bad_png).is_err());

        let mut unpacked = vec![0u8; INFO_FILE_LEN];
        unpacked[0..4].copy_from_slice(&INFO_DECLARED_LEN.to_le_bytes());
        unpacked[4] = 0xff;
        assert_eq!(
            decode_info(&unpacked).expect_err("invalid first field rejects").kind,
            NativeIssueKind::InvalidText
        );

        // Session import counts rejections and preserves earlier imports.
        let root = temp_root("import-session");
        fs::write(root.join("data001.dat"), &dat).expect("slot");
        fs::write(root.join("data001.info"), &info).expect("info");
        fs::write(root.join("data001.thm"), &png).expect("thumb");
        let session = crate::session::Session::with_clock_and_audio(
            1,
            TestClock,
            crate::audio::output::AudioDevice::Null,
        );
        let first = session.import_native_saves(&root).expect("session import");
        let first_digest = first.slots_digest();
        let diagnostics = session.diagnostics();
        assert_eq!(diagnostics.native_slots_imported, 1);
        assert_eq!(diagnostics.native_slots_rejected, 0);
        assert_eq!(diagnostics.native_import_hash, first_digest);

        let mut broken = raw_container(b"broken");
        broken[9] ^= 0xff;
        fs::write(root.join("data001.dat"), &broken).expect("corrupt slot");
        let second = session.import_native_saves(&root).expect("session reimport");
        assert_eq!(second.slots.len(), 0);
        assert_eq!(second.rejected.len(), 1);
        let diagnostics = session.diagnostics();
        assert_eq!(diagnostics.native_slots_imported, 1);
        assert_eq!(diagnostics.native_slots_rejected, 1);
        assert_eq!(
            diagnostics.native_reject_reasons.get("digest_mismatch"),
            Some(&1)
        );
        assert_eq!(diagnostics.native_import_hash, first_digest);
        assert_eq!(
            fs::read(root.join("data001.dat")).expect("corrupt fixture stays"),
            broken
        );
        let _ = session.close();
        let _ = fs::remove_dir_all(&root);

        // Bounded file reads report files above the limit as absent.
        let bounded = temp_root("import-bounded");
        let path = bounded.join("five.bin");
        fs::write(&path, b"12345").expect("file writes");
        assert!(
            read_file_bounded(&path, 4)
                .expect("bounded read")
                .is_none()
        );
        assert!(read_file_bounded(&path, 5).expect("bounded read").is_some());
        let _ = fs::remove_dir_all(&bounded);
    }

    fn thumbnail_canvas(width: u32, height: u32) -> Canvas {
        let mut canvas = Canvas::new(width, height).expect("canvas");
        for y in 0..height {
            for x in 0..width {
                let at = ((y * width + x) * 4) as usize;
                canvas.pixels[at] = (x * 7 % 256) as u8;
                canvas.pixels[at + 1] = (y * 5 % 256) as u8;
                canvas.pixels[at + 2] = ((x + y) * 3 % 256) as u8;
                canvas.pixels[at + 3] = 255;
            }
        }
        canvas
    }

    fn compact_info(texts: [&str; 3], trailer: [u16; 8]) -> NativeInfo {
        NativeInfo {
            kind: NativeInfoKind::Compact,
            texts: texts.iter().map(|text| text.to_string()).collect(),
            capacities: vec![128, 128, 1024],
            trailer,
            padding_nonzero: 0,
            declared_len: 1296,
            group_count: 0,
            version: None,
        }
    }

    #[test]
    fn native_write_roundtrips_containers_info_and_thumbnails() {
        let info = compact_info(
            ["TITLE-TEXT", "CHAPTER-TEXT", "PREVIEW-TEXT-LONGER"],
            [2026, 12, 18, 1, 11, 22, 691, 0],
        );
        let encoded_info = encode_info(&info).expect("info encodes");
        assert_eq!(encode_info(&info).unwrap(), encoded_info, "info is deterministic");
        assert_eq!(decode_info(&encoded_info).expect("info decodes"), info);
        assert_eq!(encoded_info.len(), INFO_FILE_LEN);
        let long = "x".repeat(128);
        let oversized = compact_info([long.as_str(), "", ""], [0; 8]);
        assert!(encode_info(&oversized).is_err());

        let canvas = thumbnail_canvas(NATIVE_THUMBNAIL_WIDTH, NATIVE_THUMBNAIL_HEIGHT);
        let encoded_thumb = encode_thumbnail(&canvas).expect("thumbnail encodes");
        assert_eq!(
            encode_thumbnail(&canvas).unwrap(),
            encoded_thumb,
            "thumbnail is deterministic"
        );
        let decoded_thumb = decode_thumbnail(&encoded_thumb).expect("thumbnail decodes");
        assert_eq!(decoded_thumb.canvas, canvas);
        assert_eq!(decoded_thumb.report.width, NATIVE_THUMBNAIL_WIDTH);
        assert_eq!(decoded_thumb.report.height, NATIVE_THUMBNAIL_HEIGHT);
        assert_eq!(decoded_thumb.report.bit_depth, 8);
        assert_eq!(decoded_thumb.report.color_type, 2);
        assert_eq!(decoded_thumb.report.interlace, 0);
        assert_eq!(decoded_thumb.report.chunks, 2 + decoded_thumb.report.idat_chunks);
        assert_eq!(decoded_thumb.report.idat_chunks, 1 + (decoded_thumb.report.idat_bytes.saturating_sub(1) / NATIVE_IDAT_CHUNK_BYTES));
        let resampled = encode_thumbnail(&thumbnail_canvas(4, 3)).expect("small canvas encodes");
        let resampled_report = decode_thumbnail(&resampled).expect("resampled decodes").report;
        assert_eq!(
            (resampled_report.width, resampled_report.height),
            (NATIVE_THUMBNAIL_WIDTH, NATIVE_THUMBNAIL_HEIGHT)
        );
        for end in [0, 8, 33, encoded_thumb.len() - 1] {
            assert!(decode_thumbnail(&encoded_thumb[..end]).is_err());
        }

        let bodies = [
            b"native-write-opaque-body-native-write-opaque-body".to_vec(),
            b"\x00\x01\x02\x03\x04\x05\x06\x07\x08\x09".to_vec(),
        ];
        for (index, body) in bodies.iter().enumerate() {
            let compression = if index == 0 {
                CompressionKind::Lzw
            } else {
                CompressionKind::Raw
            };
            let encoded = encode_savedata(body, compression).expect("container encodes");
            assert_eq!(
                encode_savedata(body, compression).unwrap(),
                encoded,
                "container is deterministic"
            );
            let report = parse_savedata(&encoded).expect("container decodes");
            assert_eq!(report.compression, compression);
            assert_eq!(report.raw, *body);
            assert_eq!(report.raw_hash, fnv1a64(body));
            for end in [0, 9, 25, 29, encoded.len() - 1] {
                if end < encoded.len() {
                    assert!(parse_savedata(&encoded[..end]).is_err());
                }
            }
            let mut corrupt = encoded.clone();
            corrupt[9] ^= 0x40;
            assert_eq!(
                parse_savedata(&corrupt).expect_err("bad digest rejects").kind,
                NativeIssueKind::DigestMismatch
            );
        }
        let empty = encode_savedata(&[], CompressionKind::Lzw).expect("empty body encodes");
        assert!(parse_savedata(&empty).expect("empty body decodes").raw.is_empty());

        let header = NativeSlotFileNames::for_slot(201).expect("names");
        assert_eq!(header.data, "data201.dat");
        assert_eq!(header.info, "data201.info");
        assert_eq!(header.thumbnail, "data201.thm");
        assert_eq!(
            NativeSlotFileNames::for_slot(0).unwrap().data,
            "data000.dat"
        );
        assert!(NativeSlotFileNames::for_slot(MAX_NATIVE_SLOT + 1).is_err());

        // Write, read back and check deterministic bytes across fresh roots.
        let body = b"slot-write-roundtrip-slot-write-roundtrip".to_vec();
        let draft = NativeSlotWrite {
            slot: 7,
            body: body.clone(),
            compression: CompressionKind::Lzw,
            variant: NativeVariant::Md5,
            info: Some(info.clone()),
            thumbnail: Some(canvas.clone()),
        };
        let encoded = draft.encode_slot().expect("slot encodes");
        assert_eq!(draft.encode_slot().unwrap(), encoded);
        assert_eq!(draft.encode_slot().unwrap().digest(), encoded.digest());
        let mut digests = Vec::new();
        for pass in 0..3 {
            let root = temp_root(&format!("write-{pass}"));
            let outcome = write_slot(&root, &draft, NativeWriteOptions::default())
                .expect("slot writes");
            assert_eq!(outcome.written, vec!["data007.dat", "data007.info", "data007.thm"]);
            assert!(outcome.backups.is_empty());
            let imported = import_directory(&root).expect("written slot imports");
            assert!(imported.rejected.is_empty());
            assert_eq!(imported.slots.len(), 1);
            let slot = &imported.slots[0];
            assert_eq!(slot.slot, 7);
            assert_eq!(slot.container.raw, body);
            assert_eq!(slot.container.compression, CompressionKind::Lzw);
            assert_eq!(slot.info.as_ref(), Some(&info));
            assert_eq!(
                slot.thumbnail.as_ref().map(|thumbnail| &thumbnail.canvas),
                Some(&canvas)
            );
            let mut first_bytes = Vec::new();
            for name in ["data007.dat", "data007.info", "data007.thm"] {
                first_bytes.extend_from_slice(&fs::read(root.join(name)).expect("read back"));
            }
            digests.push(fnv1a64(&first_bytes));
            if pass == 0 {
                // Snapshot import maps back to an identical native write draft.
                let save = crate::save::SaveFile::import_native(slot);
                let rebuilt =
                    NativeSlotWrite::from_core_save(&save).expect("snapshot restores draft");
                assert_eq!(rebuilt, draft);
                assert_eq!(rebuilt.encode_slot().unwrap(), encoded);
            }
            let _ = fs::remove_dir_all(&root);
        }
        assert_eq!(digests[0], digests[1]);
        assert_eq!(digests[1], digests[2]);

        // Overwrite needs confirmation; a confirmed write backs up old files
        // and removes a component the new draft omits.
        let root = temp_root("write-overwrite");
        write_slot(&root, &draft, NativeWriteOptions::default()).expect("initial write");
        let before = directory_snapshot(&root);
        let replacement = NativeSlotWrite {
            slot: 7,
            body: b"replacement-body".to_vec(),
            compression: CompressionKind::Raw,
            variant: NativeVariant::Md5,
            info: None,
            thumbnail: None,
        };
        let refused = write_slot(&root, &replacement, NativeWriteOptions::default())
            .expect_err("unconfirmed overwrite is refused");
        assert!(refused.to_string().contains("overwrite"));
        assert_eq!(before, directory_snapshot(&root), "refusal leaves files untouched");
        let outcome = write_slot(
            &root,
            &replacement,
            NativeWriteOptions {
                overwrite: true,
                backup: true,
            },
        )
        .expect("confirmed overwrite writes");
        assert_eq!(outcome.written, vec!["data007.dat"]);
        assert_eq!(outcome.removed, vec!["data007.info", "data007.thm"]);
        assert_eq!(
            outcome.backups,
            vec!["data007.dat.bak", "data007.info.bak", "data007.thm.bak"]
        );
        assert!(!root.join("data007.info").exists());
        assert!(!root.join("data007.thm").exists());
        assert_eq!(
            fs::read(root.join("data007.dat.bak")).expect("backup reads"),
            before
                .iter()
                .find(|(name, _)| name == "data007.dat")
                .map(|(_, bytes)| bytes.clone())
                .expect("original data")
        );
        let imported = import_directory(&root).expect("replacement imports");
        assert_eq!(imported.slots.len(), 1);
        assert_eq!(imported.slots[0].container.raw, b"replacement-body");
        assert_eq!(imported.slots[0].container.compression, CompressionKind::Raw);
        assert!(imported.slots[0].info.is_none());
        assert!(imported.slots[0].thumbnail.is_none());

        // A snapshot without native origin or with a mismatched body rejects.
        let core_only = crate::save::SaveFile::capture(
            &crate::vm::state::State::new(),
            &crate::scene::Scene::new(),
            thumbnail_canvas(2, 2),
        );
        assert!(NativeSlotWrite::from_core_save(&core_only).is_err());
        let mut tampered = crate::save::SaveFile::import_native(&imported.slots[0]);
        tampered
            .native
            .as_mut()
            .expect("origin")
            .payload_hex
            .replace_range(0..2, "ff");
        assert!(NativeSlotWrite::from_core_save(&tampered).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn native_save_writer_never_writes_outside_declared_directory() {
        let root = temp_root("write-scope");
        let declared = root.join("declared");
        let outside = root.join("outside");
        fs::create_dir_all(&declared).expect("declared root");
        fs::create_dir_all(&outside).expect("outside root");
        fs::write(outside.join("keep.txt"), b"keep").expect("outside file");
        let session = crate::session::Session::with_clock_and_audio(
            1,
            TestClock,
            crate::audio::output::AudioDevice::Null,
        )
        .with_directories(crate::save::Directories {
            save_directory: declared.clone(),
            cache_directory: None,
            data_directory: None,
        });
        let draft = NativeSlotWrite {
            slot: 201,
            body: b"scoped-body".to_vec(),
            compression: CompressionKind::Lzw,
            variant: NativeVariant::Md5,
            info: Some(compact_info(["TITLE", "C", "P"], [1; 8])),
            thumbnail: Some(thumbnail_canvas(8, 6)),
        };
        let outcome = session
            .write_native_slot(&draft, NativeWriteOptions::default())
            .expect("session writes declared slot");
        assert_eq!(
            outcome.written,
            vec!["data201.dat", "data201.info", "data201.thm"]
        );
        let declared_names: Vec<String> = directory_snapshot(&declared)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(
            declared_names,
            vec!["data201.dat", "data201.info", "data201.thm"]
        );
        let outside_snapshot = directory_snapshot(&outside);
        assert_eq!(outside_snapshot.len(), 1);
        assert_eq!(outside_snapshot[0].0, "keep.txt");
        assert_eq!(outside_snapshot[0].1, b"keep");
        let mut root_names: Vec<String> = fs::read_dir(&root)
            .expect("root reads")
            .map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        root_names.sort();
        assert_eq!(root_names, vec!["declared", "outside"]);

        // Only slots below the recorded range are named; oversized slots and
        // a session without declared directories write nothing.
        let oversized = NativeSlotWrite {
            slot: MAX_NATIVE_SLOT + 1,
            ..draft.clone()
        };
        assert!(
            write_slot(&declared, &oversized, NativeWriteOptions {
                overwrite: true,
                backup: true,
            })
            .is_err()
        );
        assert_eq!(
            directory_snapshot(&declared).len(),
            3,
            "oversized slot writes nothing"
        );
        let undeclared = crate::session::Session::with_clock_and_audio(
            1,
            TestClock,
            crate::audio::output::AudioDevice::Null,
        );
        assert!(
            undeclared
                .write_native_slot(&draft, NativeWriteOptions::default())
                .is_err()
        );
        assert_eq!(directory_snapshot(&declared).len(), 3);

        // A destination that is a regular file is refused untouched.
        let file_target = root.join("not-a-directory");
        fs::write(&file_target, b"content").expect("file target");
        assert!(
            write_slot(&file_target, &draft, NativeWriteOptions::default()).is_err()
        );
        assert_eq!(fs::read(&file_target).expect("target reads"), b"content");

        let _ = session.close();
        let _ = fs::remove_dir_all(&root);
    }

    fn xxh_container(rest: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(SAVEDATA_MAGIC);
        out.extend_from_slice(&xxh64(rest, 0).to_le_bytes());
        out.extend_from_slice(rest);
        out
    }

    fn rehash_extended(bytes: &mut [u8]) {
        let digest = xxh64(&bytes[EXTENDED_INFO_HEADER_LEN..], 0).to_le_bytes();
        bytes[..EXTENDED_INFO_HASH_LEN].copy_from_slice(&digest);
    }

    fn extended_info_fixture() -> NativeInfo {
        NativeInfo {
            kind: NativeInfoKind::Extended,
            texts: [
                "TITLE-TEXT",
                "jp-title",
                "jp-preview-long",
                "en-title",
                "",
                "zc-title",
                "zc-preview",
            ]
            .iter()
            .map(|text| text.to_string())
            .collect(),
            capacities: vec![128, 128, 1024, 128, 128, 1024, 1024],
            trailer: [2026, 12, 18, 12, 42, 34, 290, 0],
            padding_nonzero: 0,
            declared_len: 3600,
            group_count: 3,
            version: Some(2),
        }
    }

    fn ksd_fixture(raw: &[u8]) -> KsdData {
        KsdData::from_raw(raw.to_vec()).expect("ksd encodes")
    }

    #[test]
    fn xxh64_matches_standard_vectors() {
        assert_eq!(xxh64(b"", 0), 0xef46_db37_51d8_e999);
        assert_eq!(xxh64(b"a", 0), 0xd24e_c4f1_a98c_6e5b);
        assert_eq!(xxh64(b"abc", 0), 0x44bc_2cf5_ad77_0999);
        assert_eq!(xxh64(b"abc", 1), xxh64(b"abc", 1));
        assert_ne!(xxh64(b"abc", 0), xxh64(b"abc", 1));
        let long: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
        assert_ne!(xxh64(&long, 0), xxh64(&long, 7));
    }

    #[test]
    fn native_save_variants_parse_without_overflow_and_reject_corrupt() {
        // Version-2 container header: XXH64 digest over bytes[17..], raw and
        // LZW bodies, truncation at every prefix and dict corruption.
        let body = b"variant-two-raw-body\x00\x01\xff".to_vec();
        let raw = encode_savedata_variant(&body, CompressionKind::Raw, NativeVariant::Xxh64)
            .expect("v2 raw encodes");
        assert_eq!(raw.len(), 21 + body.len());
        assert_eq!(&raw[..9], SAVEDATA_MAGIC);
        assert_eq!(&raw[9..17], &xxh64(&raw[17..], 0).to_le_bytes());
        assert_eq!(&raw[17..21], RAW_TAG);
        let report = parse_savedata(&raw).expect("v2 raw parses");
        assert_eq!(report.variant, NativeVariant::Xxh64);
        assert_eq!(report.digest, raw[9..17].to_vec());
        assert_eq!(report.compression, CompressionKind::Raw);
        assert_eq!(report.raw, body);
        for end in 0..raw.len() {
            assert!(parse_savedata(&raw[..end]).is_err(), "truncated v2 at {end}");
        }
        let mut corrupt = raw.clone();
        corrupt[9] ^= 0x80;
        assert_eq!(
            parse_savedata(&corrupt).expect_err("v2 digest rejects").kind,
            NativeIssueKind::DigestMismatch
        );
        let mut unknown_tag = raw.clone();
        unknown_tag[17..21].copy_from_slice(b"NOPE");
        let digest = xxh64(&unknown_tag[17..], 0).to_le_bytes();
        unknown_tag[9..17].copy_from_slice(&digest);
        assert_eq!(
            parse_savedata(&unknown_tag).expect_err("unknown tag rejects").kind,
            NativeIssueKind::UnknownCompression
        );

        let lzw_body: Vec<u8> = b"variant-two-lzw-body-".repeat(24);
        let lzw = encode_savedata_variant(&lzw_body, CompressionKind::Lzw, NativeVariant::Xxh64)
            .expect("v2 lzw encodes");
        let report = parse_savedata(&lzw).expect("v2 lzw parses");
        assert_eq!(report.variant, NativeVariant::Xxh64);
        assert_eq!(report.compression, CompressionKind::Lzw);
        assert_eq!(report.raw, lzw_body);
        assert_eq!(report.lzw.as_ref().expect("layout").blocks.len(), 1);
        for end in [0, 8, 9, 16, 17, 20, 21, 22, 29, lzw.len() / 2, lzw.len() - 1] {
            assert!(parse_savedata(&lzw[..end]).is_err(), "truncated lzw at {end}");
        }
        let mut trailing = lzw.clone();
        trailing.push(0);
        assert!(parse_savedata(&trailing).is_err(), "trailing byte rejects");

        // Lying LZW headers never allocate unbounded or read past the entry.
        let mut rest = Vec::new();
        rest.extend_from_slice(LZW_TAG);
        rest.extend_from_slice(&4u32.to_le_bytes());
        rest.extend_from_slice(&u32::MAX.to_le_bytes());
        let lying = xxh_container(&rest);
        assert_eq!(
            parse_savedata(&lying).expect_err("huge block count rejects").kind,
            NativeIssueKind::BadLength
        );
        let mut rest = Vec::new();
        rest.extend_from_slice(LZW_TAG);
        rest.extend_from_slice(&u32::MAX.to_le_bytes());
        rest.extend_from_slice(&1u32.to_le_bytes());
        let lying = xxh_container(&rest);
        assert_eq!(
            parse_savedata(&lying).expect_err("huge raw length rejects").kind,
            NativeIssueKind::BadLength
        );
        let mut rest = Vec::new();
        rest.extend_from_slice(LZW_TAG);
        rest.extend_from_slice(&4u32.to_le_bytes());
        rest.extend_from_slice(&1u32.to_le_bytes());
        rest.extend_from_slice(&u32::MAX.to_le_bytes());
        rest.extend_from_slice(&4u32.to_le_bytes());
        let lying = xxh_container(&rest);
        assert!(parse_savedata(&lying).is_err(), "huge words count rejects");
        let mut rest = Vec::new();
        rest.extend_from_slice(LZW_TAG);
        rest.extend_from_slice(&4u32.to_le_bytes());
        rest.extend_from_slice(&0u32.to_le_bytes());
        let lying = xxh_container(&rest);
        assert_eq!(
            parse_savedata(&lying).expect_err("zero blocks rejects").kind,
            NativeIssueKind::BadLength
        );

        // Version-2 extended `.info`: layout, digest and structural rejects.
        let info = extended_info_fixture();
        let encoded_info = encode_info(&info).expect("extended info encodes");
        assert_eq!(encoded_info.len(), EXTENDED_INFO_FILE_LEN);
        assert_eq!(&encoded_info[..8], &xxh64(&encoded_info[14..], 0).to_le_bytes());
        assert_eq!(read_u32(&encoded_info, 8).unwrap(), 3600);
        assert_eq!(read_u16(&encoded_info, 12).unwrap(), 3);
        assert_eq!(read_u16(&encoded_info, 14).unwrap(), 128);
        assert_eq!(read_u32(&encoded_info, 3628).unwrap(), 2);
        let parsed = parse_info(&encoded_info).expect("extended info parses");
        assert_eq!(parsed.kind, NativeInfoKind::Extended);
        assert_eq!(parsed.declared_len, 3600);
        assert_eq!(parsed.group_count, 3);
        assert_eq!(parsed.version, Some(2));
        assert_eq!(parsed.capacities, info.capacities);
        assert_eq!(
            parsed.text_lens,
            info.texts.iter().map(String::len).collect::<Vec<_>>()
        );
        assert_eq!(decode_info(&encoded_info).expect("extended decodes"), info);
        for end in 0..encoded_info.len() {
            assert!(parse_info(&encoded_info[..end]).is_err(), "truncated info at {end}");
        }
        let mut digest_bad = encoded_info.clone();
        digest_bad[0] ^= 1;
        assert_eq!(
            parse_info(&digest_bad).expect_err("info digest rejects").kind,
            NativeIssueKind::DigestMismatch
        );
        let mut wrong_version = encoded_info.clone();
        wrong_version[3628..3632].copy_from_slice(&3u32.to_le_bytes());
        rehash_extended(&mut wrong_version);
        assert_eq!(
            parse_info(&wrong_version).expect_err("version rejects").kind,
            NativeIssueKind::Unsupported
        );
        for groups in [0u16, 17u16] {
            let mut bad = encoded_info.clone();
            bad[12..14].copy_from_slice(&groups.to_le_bytes());
            rehash_extended(&mut bad);
            assert_eq!(
                parse_info(&bad).expect_err("group count rejects").kind,
                NativeIssueKind::BadLength
            );
        }
        let mut bad = encoded_info.clone();
        bad[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        rehash_extended(&mut bad);
        assert_eq!(
            parse_info(&bad).expect_err("declared length rejects").kind,
            NativeIssueKind::BadLength
        );
        let mut bad = encoded_info.clone();
        bad[14..16].copy_from_slice(&0u16.to_le_bytes());
        rehash_extended(&mut bad);
        assert_eq!(
            parse_info(&bad).expect_err("zero capacity rejects").kind,
            NativeIssueKind::BadLength
        );
        let mut bad = encoded_info.clone();
        bad[14..16].copy_from_slice(&u16::MAX.to_le_bytes());
        rehash_extended(&mut bad);
        assert_eq!(
            parse_info(&bad).expect_err("oversized capacity rejects").kind,
            NativeIssueKind::BadLength
        );
        let mut bad = encoded_info.clone();
        bad[16] = 0xff;
        rehash_extended(&mut bad);
        assert_eq!(
            parse_info(&bad).expect_err("invalid UTF-8 rejects").kind,
            NativeIssueKind::InvalidText
        );
        let mut padded = encoded_info.clone();
        padded[16 + "TITLE-TEXT".len() + 1] = 0x5a;
        rehash_extended(&mut padded);
        let padding_report = parse_info(&padded).expect("nonzero padding is recorded");
        assert_eq!(padding_report.padding_nonzero, 1);
        let mut decoded_padded = decode_info(&padded).expect("nonzero padding decodes");
        assert!(encode_info(&decoded_padded).is_err());
        decoded_padded.padding_nonzero = 0;
        let mut bad_meta = info.clone();
        bad_meta.version = None;
        assert!(encode_info(&bad_meta).is_err());
        bad_meta = info.clone();
        bad_meta.version = Some(3);
        assert!(encode_info(&bad_meta).is_err());
        bad_meta = info.clone();
        bad_meta.group_count = 2;
        assert!(encode_info(&bad_meta).is_err());
        bad_meta = info.clone();
        bad_meta.capacities[0] = 0;
        assert!(encode_info(&bad_meta).is_err());
        bad_meta = info.clone();
        bad_meta.texts[2] = "x".repeat(1024);
        assert!(encode_info(&bad_meta).is_err());
        bad_meta = info.clone();
        bad_meta.declared_len += 1;
        assert!(encode_info(&bad_meta).is_err());
        bad_meta = info.clone();
        bad_meta.padding_nonzero = 1;
        assert!(encode_info(&bad_meta).is_err());

        // `.ksd` synthetic zlib container: round-trip and corrupt headers.
        let ksd_raw: Vec<u8> = (0..512u32)
            .flat_map(|value| [value as u8, (value >> 8) as u8])
            .collect();
        let ksd = ksd_fixture(&ksd_raw);
        let encoded_ksd = ksd.encode().expect("ksd container encodes");
        assert_eq!(encoded_ksd.len(), KSD_HEADER_LEN + ksd.compressed.len());
        assert_eq!(&encoded_ksd[..5], KSD_MAGIC);
        assert_eq!(read_u64(&encoded_ksd, 5).unwrap() as usize, ksd.compressed.len());
        assert_eq!(read_u64(&encoded_ksd, 13).unwrap() as usize, ksd_raw.len());
        assert_eq!(parse_ksd(&encoded_ksd).expect("ksd report"), ksd.report().unwrap());
        assert_eq!(decode_ksd(&encoded_ksd).expect("ksd decodes"), ksd);
        assert_eq!(KsdData::parse(&encoded_ksd).expect("ksd parses"), ksd);
        assert_eq!(ksd.encode().unwrap(), encoded_ksd);
        for end in 0..encoded_ksd.len() {
            assert!(decode_ksd(&encoded_ksd[..end]).is_err(), "truncated ksd at {end}");
        }
        let mut bad = encoded_ksd.clone();
        bad[0] ^= 1;
        assert_eq!(
            decode_ksd(&bad).expect_err("ksd magic rejects").kind,
            NativeIssueKind::BadMagic
        );
        let mut bad = encoded_ksd.clone();
        bad[5..13].copy_from_slice(&u64::MAX.to_le_bytes());
        assert_eq!(
            decode_ksd(&bad).expect_err("ksd compressed length rejects").kind,
            NativeIssueKind::Truncated
        );
        let mut bad = encoded_ksd.clone();
        bad[5..13].copy_from_slice(&((encoded_ksd.len() - KSD_HEADER_LEN - 1) as u64).to_le_bytes());
        assert_eq!(
            decode_ksd(&bad).expect_err("ksd trailing rejects").kind,
            NativeIssueKind::BadLength
        );
        let mut bad = encoded_ksd.clone();
        bad[13..21].copy_from_slice(&((MAX_KSD_RAW_BYTES as u64) + 1).to_le_bytes());
        assert_eq!(
            decode_ksd(&bad).expect_err("ksd raw bound rejects").kind,
            NativeIssueKind::BadLength
        );
        let mut bad = encoded_ksd.clone();
        let last = bad.len() - 1;
        bad[last] ^= 0xff;
        assert!(decode_ksd(&bad).is_err(), "corrupt zlib rejects");
        let mut bad = encoded_ksd.clone();
        bad[13..21].copy_from_slice(&((ksd_raw.len() + 1) as u64).to_le_bytes());
        assert!(decode_ksd(&bad).is_err(), "raw length mismatch rejects");
        let mut trailing_ksd = encoded_ksd.clone();
        trailing_ksd.push(0);
        assert!(decode_ksd(&trailing_ksd).is_err(), "ksd trailing byte rejects");
        let mut missing_compressed = ksd.clone();
        missing_compressed.compressed.clear();
        assert!(missing_compressed.encode().is_err());
        let mut tampered = ksd.clone();
        tampered.raw[0] ^= 1;
        assert!(tampered.encode().is_err());

        // Bitmap variant (24-bit BI_RGB, bottom-up rows) with synthetic
        // dimensions and a trailing `.ksd`.
        let small_canvas = thumbnail_canvas(4, 3);
        let small_bmp = encode_bitmap_thumbnail(&small_canvas).expect("bitmap encodes");
        assert_eq!(small_bmp.len(), 54 + 12 * 3);
        let decoded_small = parse_bitmap(&small_bmp).expect("bitmap parses");
        assert_eq!(decoded_small.canvas, small_canvas);
        assert_eq!((decoded_small.report.width, decoded_small.report.height), (4, 3));
        assert_eq!(decoded_small.report.row_stride, 12);
        for end in 0..small_bmp.len() {
            assert!(parse_bitmap(&small_bmp[..end]).is_err(), "truncated bmp at {end}");
        }
        let bmp_canvas = thumbnail_canvas(154, 86);
        let bmp = encode_bitmap_thumbnail(&bmp_canvas).expect("154x86 bitmap encodes");
        assert_eq!(bmp.len(), 39958);
        assert_eq!(read_u32(&bmp, 2).unwrap() as usize, bmp.len());
        let decoded_bmp = parse_bitmap(&bmp).expect("154x86 bitmap parses");
        assert_eq!(decoded_bmp.canvas, bmp_canvas);
        assert_eq!(
            (
                decoded_bmp.report.width,
                decoded_bmp.report.height,
                decoded_bmp.report.bit_depth,
                decoded_bmp.report.pixel_offset,
                decoded_bmp.report.row_stride,
                decoded_bmp.report.pixel_bytes,
            ),
            (154, 86, 24, 54, 464, 39904)
        );
        assert_eq!(decoded_bmp.report.canvas_hash, fnv1a64(&bmp_canvas.pixels));
        assert_eq!(encode_bitmap_thumbnail(&decoded_bmp.canvas).unwrap(), bmp);
        let with_ksd = BitmapThumbnail {
            report: decoded_bmp.report.clone(),
            canvas: decoded_bmp.canvas.clone(),
            trailing_ksd: Some(ksd.clone()),
        };
        let encoded_with_ksd = with_ksd.encode().expect("bitmap with ksd encodes");
        assert_eq!(encoded_with_ksd.len(), bmp.len() + encoded_ksd.len());
        let decoded_with_ksd = parse_bitmap(&encoded_with_ksd).expect("trailing ksd parses");
        assert_eq!(decoded_with_ksd.trailing_ksd.as_ref(), Some(&ksd));
        assert_eq!(
            decoded_with_ksd.report.trailing_ksd.as_ref(),
            Some(&ksd.report().unwrap())
        );
        assert_eq!(decoded_with_ksd.encode().unwrap(), encoded_with_ksd);

        let mut bad = bmp.clone();
        bad[0] = b'X';
        assert_eq!(
            parse_bitmap(&bad).expect_err("bmp magic rejects").kind,
            NativeIssueKind::BadMagic
        );
        let mut bad = bmp.clone();
        bad[14..18].copy_from_slice(&12u32.to_le_bytes());
        assert_eq!(
            parse_bitmap(&bad).expect_err("dib size rejects").kind,
            NativeIssueKind::InvalidBitmap
        );
        let mut bad = bmp.clone();
        bad[28..30].copy_from_slice(&8u16.to_le_bytes());
        assert_eq!(
            parse_bitmap(&bad).expect_err("bit depth rejects").kind,
            NativeIssueKind::InvalidBitmap
        );
        let mut bad = bmp.clone();
        bad[30..34].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            parse_bitmap(&bad).expect_err("compression rejects").kind,
            NativeIssueKind::InvalidBitmap
        );
        let mut bad = bmp.clone();
        bad[18..22].copy_from_slice(&i32::MAX.to_le_bytes());
        assert_eq!(
            parse_bitmap(&bad).expect_err("huge width rejects").kind,
            NativeIssueKind::InvalidBitmap
        );
        let mut bad = bmp.clone();
        bad[22..26].copy_from_slice(&(-86i32).to_le_bytes());
        assert_eq!(
            parse_bitmap(&bad).expect_err("top-down rejects").kind,
            NativeIssueKind::InvalidBitmap
        );
        let mut bad = bmp.clone();
        bad[34..38].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            parse_bitmap(&bad).expect_err("image size rejects").kind,
            NativeIssueKind::InvalidBitmap
        );
        let mut bad = bmp.clone();
        bad[2..6].copy_from_slice(&(bmp.len() as u32 + 1).to_le_bytes());
        assert_eq!(
            parse_bitmap(&bad).expect_err("file size mismatch rejects").kind,
            NativeIssueKind::InvalidBitmap
        );
        let mut bad = bmp.clone();
        bad[10..14].copy_from_slice(&10u32.to_le_bytes());
        assert_eq!(
            parse_bitmap(&bad).expect_err("pixel offset rejects").kind,
            NativeIssueKind::InvalidBitmap
        );
        let mut bad = bmp.clone();
        bad.pop();
        assert_eq!(
            parse_bitmap(&bad).expect_err("short pixels reject").kind,
            NativeIssueKind::Truncated
        );
        let mut bad = bmp.clone();
        bad.extend_from_slice(b"trailing");
        assert!(parse_bitmap(&bad).is_err(), "invalid trailing ksd rejects");

        // Directory import validates `.ksd`/`.bmp` side files and rejects
        // corrupt variant components without importing partial slots.
        let root = temp_root("corrupt-variants");
        fs::write(root.join("datasc.ksd"), &encoded_ksd).expect("ksd writes");
        fs::write(root.join("data109.bmp"), &encoded_with_ksd).expect("bmp writes");
        let mut slot_dat = encode_savedata_variant(
            b"variant-slot-body",
            CompressionKind::Raw,
            NativeVariant::Xxh64,
        )
        .expect("v2 slot encodes");
        slot_dat[9] ^= 0xff;
        fs::write(root.join("data321.dat"), &slot_dat).expect("corrupt dat writes");
        fs::write(root.join("data321.info"), &encoded_info).expect("extended info writes");
        let report = import_directory(&root).expect("directory imports");
        assert!(report.slots.is_empty());
        assert_eq!(report.rejected.len(), 1);
        assert_eq!(report.rejected[0].kind, NativeIssueKind::DigestMismatch);
        assert_eq!(report.ignored, 2, "valid ksd and bmp files are ignored as side data");
        fs::write(root.join("data321.dat"), &lzw).expect("valid lzw writes");
        fs::write(root.join("datasc.ksd"), b"corrupt-ksd-data-not-valid-header")
            .expect("corrupt ksd writes");
        let mut bad_bmp = bmp.clone();
        bad_bmp[14..18].copy_from_slice(&12u32.to_le_bytes());
        fs::write(root.join("data109.bmp"), &bad_bmp).expect("corrupt bmp writes");
        let report = import_directory(&root).expect("directory imports");
        assert_eq!(report.slots.len(), 1, "valid slot still imports");
        assert_eq!(report.slots[0].slot, 321);
        assert_eq!(report.rejected.len(), 2);
        let mut reasons: Vec<NativeIssueKind> =
            report.rejected.iter().map(|entry| entry.kind).collect();
        reasons.sort_by_key(|kind| kind.label());
        assert!(reasons.contains(&NativeIssueKind::InvalidBitmap));
        assert!(reasons.contains(&NativeIssueKind::BadMagic));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn native_save_variants_roundtrip_extended_info_ksd_bmp_and_write() {
        let info = extended_info_fixture();
        let canvas = thumbnail_canvas(320, 180);
        let body = b"variant-two-slot-write-body-".repeat(8);
        let draft = NativeSlotWrite {
            slot: 321,
            body: body.clone(),
            compression: CompressionKind::Lzw,
            variant: NativeVariant::Xxh64,
            info: Some(info.clone()),
            thumbnail: Some(canvas.clone()),
        };
        let encoded = draft.encode_slot().expect("v2 slot encodes");
        assert_eq!(draft.encode_slot().unwrap(), encoded);
        let parsed_dat = parse_savedata(&encoded.data).expect("v2 data parses");
        assert_eq!(parsed_dat.variant, NativeVariant::Xxh64);
        assert_eq!(parsed_dat.compression, CompressionKind::Lzw);
        assert_eq!(parsed_dat.raw, body);
        assert_eq!(
            decode_info(encoded.info.as_deref().expect("info exists")).expect("v2 info decodes"),
            info
        );
        let thumb = decode_thumbnail(encoded.thumbnail.as_ref().expect("thumbnail exists"))
            .expect("v2 thumbnail decodes");
        assert_eq!(
            (thumb.report.width, thumb.report.height, thumb.report.bit_depth),
            (320, 180, 8)
        );
        assert_eq!(thumb.canvas.width, 320);
        assert_eq!(thumb.canvas.height, 180);

        let root = temp_root("v2-write");
        let outcome = write_slot(&root, &draft, NativeWriteOptions::default())
            .expect("v2 slot writes");
        assert_eq!(outcome.written, vec!["data321.dat", "data321.info", "data321.thm"]);
        let imported = import_directory(&root).expect("v2 writes import");
        assert!(imported.rejected.is_empty());
        assert_eq!(imported.slots.len(), 1);
        let slot = &imported.slots[0];
        assert_eq!(slot.slot, 321);
        assert_eq!(slot.container.variant, NativeVariant::Xxh64);
        assert_eq!(slot.container.raw, body);
        assert_eq!(slot.info.as_ref(), Some(&info));
        assert_eq!(
            slot.thumbnail.as_ref().map(|thumb| &thumb.canvas),
            Some(&thumb.canvas)
        );
        let save = crate::save::SaveFile::import_native(slot);
        let rebuilt = NativeSlotWrite::from_core_save(&save).expect("v2 snapshot rebuilds");
        assert_eq!(rebuilt, draft);
        assert_eq!(rebuilt.encode_slot().unwrap(), encoded);

        // Member writes and system-store `.ksd` loading stay read-only.
        let ksd = ksd_fixture(b"ksd-synthetic-system-data");
        let store_root = temp_root("v2-store");
        fs::write(store_root.join("datasu.ksd"), ksd.encode().expect("ksd encodes"))
            .expect("ksd writes");
        let store = crate::save::system::SystemDataStore::load_directory(&store_root)
            .expect("system store loads ksd");
        assert_eq!(store.ksd_files().len(), 1);
        assert_eq!(store.ksd_files().get("datasu.ksd"), Some(&ksd));
        let _ = fs::remove_dir_all(&store_root);
        let _ = fs::remove_dir_all(&root);
    }

    fn ida_accepts_info(
        variant: NativeVariant,
        bytes: &[u8],
        title: &str,
        now_year: u16,
        slot: u32,
        has_dat: bool,
        has_thm: bool,
    ) -> bool {
        let Ok(info) = decode_info(bytes) else {
            return false;
        };
        let Some(parsed_title) = info.texts.first() else {
            return false;
        };
        if !parsed_title.eq_ignore_ascii_case(title) {
            return false;
        }
        let trailer = info.trailer;
        if trailer[0] < 1970
            || trailer[0] > now_year
            || trailer[1] > 12
            || trailer[3] >= 24
            || trailer[4] >= 60
            || trailer[5] >= 60
        {
            return false;
        }
        if !has_dat {
            return false;
        }
        let thm_optional = match variant {
            NativeVariant::Xxh64 => slot == 0,
            NativeVariant::Md5 => slot == 0 || slot == 255,
        };
        thm_optional || has_thm
    }

    #[test]
    fn native_savedata_validator_conditions_match_ida() {
        for variant in [NativeVariant::Md5, NativeVariant::Xxh64] {
            let info = default_info_for_variant(
                variant,
                "TITLE",
                [2026, 12, 21, 1, 2, 3, 4, 0],
            )
            .expect("info");
            let bytes = encode_info(&info).expect("info encodes");
            assert!(ida_accepts_info(variant, &bytes, "TITLE", 2026, 1, true, true));
            assert!(ida_accepts_info(variant, &bytes, "title", 2026, 1, true, true));
            assert!(!ida_accepts_info(variant, &bytes, "OTHER", 2026, 1, true, true));
            assert!(!ida_accepts_info(variant, &bytes, "TITLE", 2025, 1, true, true));
            assert!(!ida_accepts_info(variant, &bytes, "TITLE", 2026, 1, false, true));
            assert!(!ida_accepts_info(variant, &bytes, "TITLE", 2026, 1, true, false));
            assert!(ida_accepts_info(variant, &bytes, "TITLE", 2026, 0, true, false));
            assert_eq!(
                ida_accepts_info(variant, &bytes, "TITLE", 2026, 255, true, false),
                variant == NativeVariant::Md5
            );

            let mut bad_title = info.clone();
            bad_title.texts[0] = "OTHER".to_string();
            let bad_title = encode_info(&bad_title).expect("bad title encodes");
            assert!(!ida_accepts_info(variant, &bad_title, "TITLE", 2026, 1, true, true));

            for trailer in [
                [1969, 12, 21, 1, 2, 3, 4, 0],
                [2027, 12, 21, 1, 2, 3, 4, 0],
                [2026, 13, 21, 1, 2, 3, 4, 0],
                [2026, 12, 21, 24, 2, 3, 4, 0],
                [2026, 12, 21, 1, 60, 3, 4, 0],
                [2026, 12, 21, 1, 2, 60, 4, 0],
            ] {
                let mut bad = info.clone();
                bad.trailer = trailer;
                let bad = encode_info(&bad).expect("bad trailer encodes");
                assert!(!ida_accepts_info(variant, &bad, "TITLE", 2026, 1, true, true));
            }

            let mut corrupt = bytes.clone();
            corrupt[0] ^= 0x40;
            assert!(!ida_accepts_info(variant, &corrupt, "TITLE", 2026, 1, true, true));
        }

        let mut body = encode_savedata_variant(
            &encode_native_body(
                NativeVariant::Md5,
                NativeScriptPosition {
                    script_slot: 1,
                    script_offset: 0,
                },
            )
            .expect("body"),
            CompressionKind::Lzw,
            NativeVariant::Md5,
        )
        .expect("container");
        let len = body.len();
        body[len - 1] ^= 0x01;
        assert!(parse_savedata(&body).is_err());

        let position = NativeScriptPosition {
            script_slot: 1,
            script_offset: 0x100,
        };
        let body = encode_native_body(NativeVariant::Md5, position).expect("body");
        for end in 0..body.len() {
            assert!(decode_native_body(NativeVariant::Md5, &body[..end]).is_err());
        }
        assert!(decode_native_body(NativeVariant::Md5, &body).is_ok());
        let mut bad = body.clone();
        bad[0..2].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(decode_native_body(NativeVariant::Md5, &bad).is_err());
        let mut bad = body.clone();
        bad[2..4].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(decode_native_body(NativeVariant::Md5, &bad).is_err());
        let body = encode_native_body(NativeVariant::Xxh64, position).expect("body");
        for end in 0..body.len() {
            assert!(decode_native_body(NativeVariant::Xxh64, &body[..end]).is_err());
        }
        assert!(decode_native_body(NativeVariant::Xxh64, &body).is_ok());
    }

    #[test]
    fn version1_body_matches_the_full_record_shape() {
        let position = NativeScriptPosition {
            script_slot: 2,
            script_offset: 0x4fa,
        };
        let body = encode_native_body(NativeVariant::Md5, position).expect("version-1 body encodes");
        assert_eq!(
            body.len(),
            NATIVE_BODY_MD5_MAIN_RECORD_LEN
                + 2
                + NATIVE_BODY_MD5_HISTORY_RECORD_LEN
                + 2
                + 1
        );
        let mut cursor = 2usize;
        let mut prefix_lengths = Vec::new();
        for _ in 0..NATIVE_BODY_SEGMENTS {
            let length = usize::from(u16::from_le_bytes([body[cursor], body[cursor + 1]]));
            prefix_lengths.push(length);
            cursor += 2 + length;
        }
        assert_eq!(
            prefix_lengths,
            [0, 4, 69, 0, 0, 0, 0, 5, 1, 66],
            "recorded prefix segment lengths"
        );
        assert_eq!(cursor, 167, "prefix payloads end before count1");
        assert_eq!(u16::from_le_bytes([body[167], body[168]]), 5, "count1");
        assert_eq!(&body[179..181], &[2, 0], "script slot");
        assert_eq!(&body[181..184], &[0xfa, 0x04, 0x00], "script offset u24");
        assert_eq!(body[189], 8, "frame count");
        assert_eq!((body[264], body[265]), (0, 0x54), "object table header");
        assert_eq!((body[266], body[267]), (2, 0x7c), "layer table header");
        assert_eq!(u16::from_le_bytes([body[607], body[608]]), 1);
        assert_eq!(
            u16::from_le_bytes([body[609], body[610]]),
            NATIVE_BODY_MD5_HISTORY_RECORD_LEN as u16
        );
        assert_eq!(u16::from_le_bytes([body[941], body[942]]), 0);
        assert_eq!(body[943], 0);
        let state = decode_native_body(NativeVariant::Md5, &body).expect("version-1 decodes");
        assert_eq!(state.script_position(), position);
        assert_eq!(state.history_records, 1);
        assert_eq!(state.queue_records, 0);
    }

    #[test]
    fn version1_body_writes_script_build_count_and_reference_defaults() {
        let position = NativeScriptPosition {
            script_slot: 2,
            script_offset: 0x636,
        };
        let body = encode_native_body_with_tables(
            NativeVariant::Md5,
            position,
            NativeBodyTables {
                script_build_count: Some(172),
                ..NativeBodyTables::default()
            },
            &BTreeMap::new(),
            &[],
            &BTreeMap::new(),
        )
        .expect("version-1 body encodes");
        assert_eq!(body.len(), 944);
        let at = md5_b_build_count_offset(&body).expect("build field offset");
        assert_eq!(at, 560);
        assert_eq!(&body[at..at + 2], &[0xac, 0x00]);
        assert_eq!(body[522], 2, "scene mode default");
        assert_eq!(&body[523..525], &[0x00, 0x3c], "scene scale 1.0 half");
        assert_eq!(body[557], 0xff, "default sentinel byte");
        assert_eq!(&body[562..564], &[0xff, 0xff], "default sentinel word");
        assert_eq!(body[566], 2, "default mode byte");
        let moved = NativeScriptPosition {
            script_slot: 1,
            script_offset: 0x48a,
        };
        let patched = patch_native_body_script_position_with_tables(
            NativeVariant::Md5,
            &body,
            moved,
            NativeBodyTables {
                script_build_count: Some(140),
                ..NativeBodyTables::default()
            },
        )
        .expect("build count patches");
        assert_eq!(&patched[at..at + 2], &[0x8c, 0x00]);
        assert_eq!(
            decode_native_body(NativeVariant::Md5, &patched)
                .expect("patched body decodes")
                .script_position(),
            moved
        );
        assert_eq!(build_count_from_bytes(&[0x8c, 0x00, 0xac, 0x00], 0), Some(140));
        assert_eq!(build_count_from_bytes(&[0x8c, 0x00, 0xac, 0x00], 2), Some(172));
        assert_eq!(build_count_from_bytes(&[0x8c, 0x00], 2), None);
    }

    #[test]
    fn version1_body_carries_reference_prefix_and_display_config() {
        let position = NativeScriptPosition {
            script_slot: 2,
            script_offset: 0x68e,
        };
        let body = encode_native_body(NativeVariant::Md5, position)
            .expect("version-1 body encodes");
        assert_eq!(body.len(), 944, "main, history and queue records");
        assert_eq!(u16::from_le_bytes([body[0], body[1]]), 607);

        let mut cursor = 2usize;
        let mut ranges = Vec::new();
        for _ in 0..NATIVE_BODY_SEGMENTS {
            let length = usize::from(u16::from_le_bytes([body[cursor], body[cursor + 1]]));
            ranges.push((cursor + 2, length));
            cursor += 2 + length;
        }
        let lengths: Vec<usize> = ranges.iter().map(|&(_, length)| length).collect();
        assert_eq!(lengths, [0, 4, 69, 0, 0, 0, 0, 5, 1, 66]);
        let (display_at, display_len) = ranges[9];
        assert_eq!(display_len, 66);
        let config: Vec<u16> = body[display_at..display_at + display_len]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        assert_eq!(config.len(), 33);
        assert_eq!(config[0], 1920, "viewport width");
        assert_eq!(config[1], 1080, "viewport height");
        assert_eq!(config[2], 7, "display mode default");
        assert!(config[3..].iter().all(|&value| value == 0));
        assert_eq!(md5_b_build_count_offset(&body).expect("build offset"), 560);
    }

    #[test]
    fn encoded_body_layouts_roundtrip_script_position_and_state() {
        let position = NativeScriptPosition {
            script_slot: 7,
            script_offset: 0x123456,
        };
        let mut strings = BTreeMap::new();
        let mut texts: [String; TEXT_SLOTS] = Default::default();
        texts[0] = "title".to_string();
        texts[1] = "localized".to_string();
        strings.insert(NATIVE_BODY_STRING_VAR_BASE + 1, texts);
        let layers = vec![NativeBodyLayer {
            low: 2,
            high: 5,
            image: 42,
            position: [10.0, 20.0],
            scale: [1.0, 1.0],
            opacity: 0.5,
        }];
        let a_body =
            encode_native_body_with_state(NativeVariant::Xxh64, position, &strings, &layers)
                .expect("extended body encodes");
        let a_state = decode_native_body(NativeVariant::Xxh64, &a_body).expect("extended decodes");
        assert_eq!(a_state.script_position(), position);
        assert_eq!(
            a_state.string_vars.get(&(NATIVE_BODY_STRING_VAR_BASE + 1)),
            strings.get(&(NATIVE_BODY_STRING_VAR_BASE + 1))
        );
        assert_eq!(a_state.scene_layers, layers);
        let moved = NativeScriptPosition {
            script_slot: 11,
            script_offset: 0x0abcde,
        };
        let patched = patch_native_body_script_position(
            NativeVariant::Xxh64,
            &a_body,
            moved,
        )
        .expect("extended patch");
        assert_eq!(
            decode_native_body(NativeVariant::Xxh64, &patched)
                .expect("patched decodes")
                .script_position(),
            moved
        );
        let container = encode_savedata_variant(
            &a_body,
            CompressionKind::Lzw,
            NativeVariant::Xxh64,
        )
        .expect("extended container");
        let parsed = parse_savedata(&container).expect("extended container parses");
        assert_eq!(parsed.variant, NativeVariant::Xxh64);
        assert_eq!(parsed.raw, a_body);

        let b_body = encode_native_body(NativeVariant::Md5, position)
            .expect("version-1 body encodes");
        assert_eq!(b_body.len(), 944);
        assert_eq!(u16::from_le_bytes([b_body[0], b_body[1]]), 607);
        assert_eq!(u16::from_le_bytes([b_body[167], b_body[168]]), 5);
        assert_eq!(b_body[189], 8);
        assert_eq!((b_body[264], b_body[265]), (0, 0x54));
        assert_eq!((b_body[266], b_body[267]), (2, 0x7c));
        assert_eq!(u16::from_le_bytes([b_body[607], b_body[608]]), 1);
        assert_eq!(u16::from_le_bytes([b_body[609], b_body[610]]), 332);
        assert_eq!(u16::from_le_bytes([b_body[941], b_body[942]]), 0);
        assert_eq!(b_body[943], 0);
        let b_state = decode_native_body(NativeVariant::Md5, &b_body).expect("version-1 decodes");
        assert_eq!(b_state.script_position(), position);
        assert_eq!(b_state.history_records, 1);
        assert_eq!(b_state.queue_records, 0);
        let patched = patch_native_body_script_position(
            NativeVariant::Md5,
            &b_body,
            moved,
        )
        .expect("version-1 patch");
        assert_eq!(
            decode_native_body(NativeVariant::Md5, &patched)
                .expect("patched version-1 decodes")
                .script_position(),
            moved
        );
    }

    #[test]
    fn version1_body_exposes_build_count_and_detects_slot_mismatch() {
        let position = NativeScriptPosition {
            script_slot: 2,
            script_offset: 0x636,
        };
        let body = encode_native_body_with_tables(
            NativeVariant::Md5,
            position,
            NativeBodyTables {
                script_build_count: Some(172),
                ..NativeBodyTables::default()
            },
            &BTreeMap::new(),
            &[],
            &BTreeMap::new(),
        )
        .expect("version-1 body encodes");
        let state = decode_native_body(NativeVariant::Md5, &body).expect("version-1 body decodes");
        assert_eq!(state.script_build_count, Some(172));
        assert_eq!(state.script_build_count(), Some(172));
        assert!(script_build_count_matches(&state, Some(172)));
        assert!(!script_build_count_matches(&state, Some(140)));
        assert!(script_build_count_matches(&state, None));

        let patched = patch_native_body_script_position_with_tables(
            NativeVariant::Md5,
            &body,
            position,
            NativeBodyTables {
                script_build_count: Some(140),
                ..NativeBodyTables::default()
            },
        )
        .expect("build count patches");
        let patched_state =
            decode_native_body(NativeVariant::Md5, &patched).expect("patched body decodes");
        assert_eq!(patched_state.script_build_count(), Some(140));
        assert!(!script_build_count_matches(&patched_state, Some(172)));

        let zero = encode_native_body(NativeVariant::Md5, position).expect("zero build body");
        let zero_state = decode_native_body(NativeVariant::Md5, &zero).expect("zero body decodes");
        assert_eq!(zero_state.script_build_count(), Some(0));
        assert!(!script_build_count_matches(&zero_state, Some(140)));

        let a_body = encode_native_body(NativeVariant::Xxh64, position).expect("extended body");
        let a_state = decode_native_body(NativeVariant::Xxh64, &a_body).expect("extended decodes");
        assert_eq!(a_state.script_build_count(), None);
        assert!(script_build_count_matches(&a_state, Some(140)));
    }

    #[test]
    fn script_build_tables_are_one_based_and_return_none_past_end() {
        use crate::fixtures::{PakEntry, PakPlan, build_pak};

        let root = temp_root("build-tables");
        let plan = PakPlan::new(
            0x080b_0601,
            vec![
                PakEntry::new("_build_count", vec![0x8c, 0x00, 0xac, 0x00]),
                PakEntry::new(
                    "_build_time",
                    vec![
                        0x03, 0x00, 0x44, 0x33, 0x22, 0x11, 0x88, 0x77, 0x66, 0x55,
                    ],
                ),
                PakEntry::new("_varnum", var_num_fixture()),
                PakEntry::new("fixture_script", vec![0x04, 0x00, 0x19, 0x00]),
            ],
        );
        fs::write(root.join("TEST.PAK"), build_pak(&plan)).expect("synthetic pak writes");
        let index = ResourceIndex::open(&root).expect("synthetic resource index opens");
        assert_eq!(script_build_count(&index, 1), Some(140));
        assert_eq!(script_build_count(&index, 2), Some(172));
        assert_eq!(script_build_count(&index, 3), None);
        assert_eq!(script_build_count(&index, 0), None);
        assert_eq!(script_build_time(&index, 1), Some(0x1122_3344));
        assert_eq!(script_build_time(&index, 2), Some(0x5566_7788));
        assert_eq!(script_build_time(&index, 3), None);
        assert_eq!(script_build_time(&index, 0), None);
        let counts = script_var_counts(&index).expect("var counts");
        assert_eq!(counts.byte_vars, 5);
        assert_eq!(counts.short_vars, 3);
        assert_eq!(counts.int_vars, 2);
        assert_eq!(counts.flag_vars, 9);
        assert_eq!(counts.two_bit_vars, 4);
        assert_eq!(counts.four_bit_vars, 3);
        assert_eq!(counts.array_records, 2);
        assert_eq!(counts.high_flag_vars, 7);
        assert_eq!(counts.high_byte_vars, 1);
        assert_eq!(counts.high_u16_vars, 6);
        let script_bytes = [0x04, 0x00, 0x19, 0x00];
        assert_eq!(
            script_script_handle(&index, 4),
            Some(xxh64(&script_bytes, 0))
        );
        assert_eq!(script_script_handle(&index, 99), None);
    }

    fn a_body_var_segments(raw: &[u8]) -> Vec<Vec<u8>> {
        let header_len = raw.iter().take(32).position(|&byte| byte == 0).unwrap() + 1;
        let main_len = usize::from(u16::from_le_bytes([raw[header_len], raw[header_len + 1]]));
        let main_end = header_len + main_len;
        let mut cursor = header_len + 2;
        cursor += raw[cursor..main_end]
            .iter()
            .position(|&byte| byte == 0)
            .unwrap()
            + 1;
        cursor += 1; // language count
        let mut segments = Vec::new();
        for _ in 0..NATIVE_BODY_SEGMENTS {
            let length = usize::from(u16::from_le_bytes([raw[cursor], raw[cursor + 1]]));
            cursor += 2;
            segments.push(raw[cursor..cursor + length].to_vec());
            cursor += length;
        }
        segments
    }

    #[test]
    fn extended_body_roundtrips_handle_frames_and_route_flag_bits() {
        let mut vars = BTreeMap::new();
        for id in 6..=17u16 {
            vars.insert(id, 1);
        }
        let counts = NativeVarCounts {
            flag_vars: 487,
            ..NativeVarCounts::default()
        };
        let mut frames = [NativeBodyFrame::default(); NATIVE_BODY_FRAME_SLOTS];
        frames[0] = NativeBodyFrame {
            slot: 6,
            aux: 0,
            offset: 1080,
            build_time: 0x1122_3344,
            handle: 0x8ad6_de00_c741_ef6b,
        };
        frames[1] = NativeBodyFrame {
            slot: 281,
            aux: 18,
            offset: 170_014,
            build_time: 0x5566_7788,
            handle: 0x89a1_9bb3_eac7_e345,
        };
        let tables = NativeBodyTables {
            script_build_time: Some(0x36f8_b942),
            var_counts: Some(counts),
            script_array_index: Some(2),
            script_handle: Some(0x06f6_a45a_6f9f_cdf4),
            script_frames: Some(frames),
            ..NativeBodyTables::default()
        };
        let position = NativeScriptPosition {
            script_slot: 7,
            script_offset: 0x348e,
        };
        let body = encode_native_body_with_tables(
            NativeVariant::Xxh64,
            position,
            tables,
            &BTreeMap::new(),
            &[],
            &vars,
        )
        .expect("extended body encodes");
        let segments = a_body_var_segments(&body);
        assert_eq!(segments[5].len(), 61);
        assert_eq!(&segments[5][..3], &[0xe0, 0xff, 0x01]);
        let decoded =
            decode_native_body(NativeVariant::Xxh64, &body).expect("extended body decodes");
        assert_eq!(decoded.script_vars, vars);
        assert_eq!(decoded.script_handle, Some(0x06f6_a45a_6f9f_cdf4));
        assert_eq!(decoded.script_array_index, 2);
        assert_eq!(decoded.script_frames.len(), NATIVE_BODY_FRAME_SLOTS);
        assert_eq!(&decoded.script_frames[..2], &frames[..2]);
        assert!(decoded.script_frames[2..].iter().all(|frame| *frame == NativeBodyFrame::default()));
        assert!(script_script_handle_matches(
            &decoded,
            Some(0x06f6_a45a_6f9f_cdf4)
        ));
        assert!(!script_script_handle_matches(
            &decoded,
            Some(0x06f6_a45a_6f9f_cdf5)
        ));

        let patched = patch_native_body_script_position_with_tables(
            NativeVariant::Xxh64,
            &body,
            position,
            NativeBodyTables {
                script_handle: Some(0x1234_5678_9abc_def0),
                ..NativeBodyTables::default()
            },
        )
        .expect("handle patches");
        let patched_state =
            decode_native_body(NativeVariant::Xxh64, &patched).expect("patched body decodes");
        assert_eq!(patched_state.script_handle, Some(0x1234_5678_9abc_def0));
        assert_eq!(&patched_state.script_frames[..2], &frames[..2]);
    }

    #[test]
    fn extended_body_preserves_tail_and_trailer_on_reencode() {
        let position = NativeScriptPosition {
            script_slot: 7,
            script_offset: 0x348e,
        };
        let base = encode_native_body_with_tables(
            NativeVariant::Xxh64,
            position,
            NativeBodyTables {
                script_build_time: Some(0x1111_2222),
                script_handle: Some(0x3333_4444_5555_6666),
                ..NativeBodyTables::default()
            },
            &BTreeMap::new(),
            &[],
            &BTreeMap::new(),
        )
        .expect("base body encodes");
        let (mut tail, mut trailer) =
            a_preserved_tail_sections(&base).expect("base tail sections");
        tail[0] ^= 0x5a;
        // A valid trailer with one history record (3-byte payload) and one
        // queue record (1-byte payload), followed by the conventional zero.
        trailer.clear();
        trailer.extend_from_slice(&1u16.to_le_bytes());
        trailer.extend_from_slice(&5u16.to_le_bytes());
        trailer.extend_from_slice(&[1, 2, 3]);
        trailer.extend_from_slice(&1u16.to_le_bytes());
        trailer.extend_from_slice(&3u16.to_le_bytes());
        trailer.push(9);
        trailer.push(0);
        let reencoded = encode_native_body_with_tables(
            NativeVariant::Xxh64,
            position,
            NativeBodyTables {
                script_build_time: Some(0xaaaa_bbbb),
                script_handle: Some(0xcccc_dddd_eeee_ffff),
                script_tail: Some(tail.clone()),
                script_trailer: Some(trailer.clone()),
                ..NativeBodyTables::default()
            },
            &BTreeMap::new(),
            &[],
            &BTreeMap::new(),
        )
        .expect("preserved body encodes");
        let (tail2, trailer2) =
            a_preserved_tail_sections(&reencoded).expect("reencoded tail sections");
        assert_eq!(trailer2, trailer);
        assert_eq!(tail2[0], tail[0]);
        let build_at = a_tail_build_time_offset(&tail2, 0, tail2.len()).expect("build offset");
        assert_eq!(&tail2[build_at..build_at + 4], &0xaaaa_bbbbu32.to_le_bytes());
        assert_eq!(
            &tail2[build_at + 4..build_at + 12],
            &0xcccc_dddd_eeee_ffffu64.to_le_bytes()
        );
        assert_eq!(
            decode_native_body(NativeVariant::Xxh64, &reencoded)
                .expect("preserved body decodes")
                .script_build_time(),
            Some(0xaaaa_bbbb)
        );
    }

    #[test]
    fn extended_tail_typed_records_and_trailer_validate() {
        let position = NativeScriptPosition {
            script_slot: 7,
            script_offset: 0x348e,
        };
        let base = encode_native_body_with_tables(
            NativeVariant::Xxh64,
            position,
            NativeBodyTables::default(),
            &BTreeMap::new(),
            &[],
            &BTreeMap::new(),
        )
        .expect("base body encodes");
        let (tail_raw, mut trailer_raw) =
            a_preserved_tail_sections(&base).expect("base tail sections");
        let mut parsed_tail = AExtendedTail::parse(&tail_raw, 0, tail_raw.len()).expect("tail parses");
        assert_eq!(parsed_tail.to_bytes().expect("tail encodes"), tail_raw);
        let object = AExtendedSceneObject {
            script_offset: 0x031017,
            trailing: [0x02, 0x00, 0x3c, 0x00, 0x00, 0x00],
        };
        let object_bytes = [
            0x17, 0x10, 0x03, 0x02, 0x00, 0x3c, 0x00, 0x00, 0x00,
        ];
        parsed_tail.scene_objects.push(object);
        assert_eq!(parsed_tail.scene_objects[0].script_offset, 0x031017);
        let object_encoded = parsed_tail.to_bytes().expect("tail with object encodes");
        let object_at = 6;
        assert_eq!(&object_encoded[object_at..object_at + 9], &object_bytes);
        parsed_tail.entries.push([0x9a, 0x34, 0x00, 0x51, 0x00]);
        parsed_tail.entries.push([0x00, 0x00, 0x00, 0x00, 0x00]);
        parsed_tail.trailing = vec![0xaa, 0xbb];
        parsed_tail.build_time = 0x1234_5678;
        parsed_tail.script_handle = 0x0102_0304_0506_0708;
        let tail_bytes = parsed_tail.to_bytes().expect("typed tail encodes");
        let parsed_again =
            AExtendedTail::parse(&tail_bytes, 0, tail_bytes.len()).expect("typed tail reparses");
        assert_eq!(parsed_again, parsed_tail);
        assert_eq!(parsed_again.scene_objects.len(), 1);
        assert_eq!(parsed_again.entries.len(), 2);
        assert_eq!(parsed_again.trailing, vec![0xaa, 0xbb]);

        trailer_raw.clear();
        trailer_raw.extend_from_slice(&2u16.to_le_bytes());
        trailer_raw.extend_from_slice(&6u16.to_le_bytes());
        trailer_raw.extend_from_slice(&[1, 2, 3, 4]);
        trailer_raw.extend_from_slice(&4u16.to_le_bytes());
        trailer_raw.extend_from_slice(&[5, 6]);
        trailer_raw.extend_from_slice(&2u16.to_le_bytes());
        trailer_raw.extend_from_slice(&3u16.to_le_bytes());
        trailer_raw.push(7);
        trailer_raw.extend_from_slice(&4u16.to_le_bytes());
        trailer_raw.extend_from_slice(&[8, 9]);
        trailer_raw.push(0);
        let trailer = AHistoryQueueTrailer::parse(&trailer_raw, 0).expect("trailer parses");
        assert_eq!(trailer.history_record_lengths, vec![6, 4]);
        assert_eq!(trailer.queue_record_lengths, vec![3, 4]);
        assert_eq!(trailer.history_count(), 2);
        assert_eq!(trailer.queue_count(), 2);

        let body = encode_native_body_with_tables(
            NativeVariant::Xxh64,
            position,
            NativeBodyTables {
                script_tail: Some(tail_bytes.clone()),
                script_trailer: Some(trailer_raw.clone()),
                script_build_time: Some(0x1234_5678),
                script_handle: Some(0x0102_0304_0506_0708),
                ..NativeBodyTables::default()
            },
            &BTreeMap::new(),
            &[],
            &BTreeMap::new(),
        )
        .expect("typed body encodes");
        let state = decode_native_body(NativeVariant::Xxh64, &body).expect("typed body decodes");
        assert_eq!(state.history_records, 2);
        assert_eq!(state.queue_records, 2);
        assert_eq!(state.script_build_time(), Some(0x1234_5678));
        assert_eq!(state.script_handle, Some(0x0102_0304_0506_0708));
        let (tail2, trailer2) = a_preserved_tail_sections(&body).expect("preserved sections");
        assert_eq!(tail2, tail_bytes);
        assert_eq!(trailer2, trailer_raw);

        // Malformed record/truncation/count/tail cases are rejected.
        let mut bad = trailer_raw.clone();
        bad.pop();
        assert!(AHistoryQueueTrailer::parse(&bad, 0).is_err());
        let mut bad = trailer_raw.clone();
        let last = bad.len() - 1;
        bad[last] = 1;
        assert!(AHistoryQueueTrailer::parse(&bad, 0).is_err());
        let mut bad = trailer_raw.clone();
        bad.extend_from_slice(&[0xde, 0xad]);
        assert!(AHistoryQueueTrailer::parse(&bad, 0).is_err());
        let mut bad = trailer_raw.clone();
        bad[2..4].copy_from_slice(&1u16.to_le_bytes());
        assert!(AHistoryQueueTrailer::parse(&bad, 0).is_err());
        let bad_body = {
            let mut bytes = body.clone();
            let cut = bytes.len() - 1;
            bytes[cut] = 1;
            bytes
        };
        assert!(decode_native_body(NativeVariant::Xxh64, &bad_body).is_err());
    }

    #[test]
    fn extended_body_roundtrips_local_varstr_pairs() {
        let pairs = vec![
            NativeBodyPair {
                script_slot: 6,
                text_id: 202,
            },
            NativeBodyPair::default(),
            NativeBodyPair::default(),
        ];
        let body = encode_native_body_with_tables(
            NativeVariant::Xxh64,
            NativeScriptPosition {
                script_slot: 7,
                script_offset: 0x348e,
            },
            NativeBodyTables {
                script_pairs: Some(pairs.clone()),
                ..NativeBodyTables::default()
            },
            &BTreeMap::new(),
            &[],
            &BTreeMap::new(),
        )
        .expect("pair body encodes");
        let decoded =
            decode_native_body(NativeVariant::Xxh64, &body).expect("pair body decodes");
        assert_eq!(decoded.script_pairs, pairs);
    }

    #[test]
    fn version1_body_maps_variable_banks_and_high_flags() {
        let mut vars = BTreeMap::new();
        vars.insert(8001, 0x026a);
        vars.insert(6069, 1);
        vars.insert(26001, 1);
        vars.insert(26032, 1);
        vars.insert(26034, 1);
        let body = encode_native_body_with_tables(
            NativeVariant::Md5,
            NativeScriptPosition {
                script_slot: 2,
                script_offset: 0x636,
            },
            NativeBodyTables::default(),
            &BTreeMap::new(),
            &[],
            &vars,
        )
        .expect("bank body encodes");
        let prefix = parse_prefix_segments(&body);
        assert_eq!(
            prefix.iter().map(Vec::len).collect::<Vec<_>>(),
            vec![0, 4, 69, 0, 0, 0, 0, 5, 1, 66]
        );
        assert_eq!(prefix[1], vec![0x6a, 0x02, 0x00, 0x00]);
        assert_eq!(prefix[2][68], 1);
        assert_eq!(prefix[7], vec![0x01, 0x00, 0x00, 0x80, 0x02]);
        assert_eq!(&prefix[9][..6], &[0x80, 0x07, 0x38, 0x04, 0x07, 0x00]);
        let decoded =
            decode_native_body(NativeVariant::Md5, &body).expect("bank body decodes");
        assert_eq!(decoded.script_vars.get(&8001), Some(&0x026a));
        assert_eq!(decoded.script_vars.get(&6069), Some(&1));
        assert_eq!(decoded.script_vars.get(&26001), Some(&1));
        assert_eq!(decoded.script_vars.get(&26032), Some(&1));
        assert_eq!(decoded.script_vars.get(&26034), Some(&1));
        assert_eq!(decoded.script_vars.get(&30001), Some(&1920));
        assert_eq!(decoded.script_vars.get(&30002), Some(&1080));
        assert_eq!(decoded.script_vars.get(&30003), Some(&7));
    }

    fn parse_prefix_segments(raw: &[u8]) -> Vec<Vec<u8>> {
        let mut cursor = 2usize;
        let mut segments = Vec::new();
        for _ in 0..NATIVE_BODY_SEGMENTS {
            let length = usize::from(u16::from_le_bytes([raw[cursor], raw[cursor + 1]]));
            cursor += 2;
            segments.push(raw[cursor..cursor + length].to_vec());
            cursor += length;
        }
        segments
    }

    #[test]
    fn version1_body_roundtrips_string_vars() {
        let mut strings = BTreeMap::new();
        for (offset, text) in ["alpha", "beta"].into_iter().enumerate() {
            let mut texts: [String; TEXT_SLOTS] = Default::default();
            texts[0] = text.to_string();
            strings.insert(NATIVE_BODY_STRING_VAR_BASE + offset as u16, texts);
        }
        let body = encode_native_body_with_tables(
            NativeVariant::Md5,
            NativeScriptPosition {
                script_slot: 2,
                script_offset: 0x636,
            },
            NativeBodyTables {
                script_build_count: Some(172),
                ..NativeBodyTables::default()
            },
            &strings,
            &[],
            &BTreeMap::new(),
        )
        .expect("string body encodes");
        assert!(body.len() > NATIVE_BODY_MD5_MAIN_RECORD_LEN);
        let decoded =
            decode_native_body(NativeVariant::Md5, &body).expect("string body decodes");
        assert_eq!(
            decoded
                .string_vars
                .get(&NATIVE_BODY_STRING_VAR_BASE)
                .and_then(|texts| texts.first())
                .map(String::as_str),
            Some("alpha")
        );
        assert_eq!(
            decoded
                .string_vars
                .get(&(NATIVE_BODY_STRING_VAR_BASE + 1))
                .and_then(|texts| texts.first())
                .map(String::as_str),
            Some("beta")
        );
        assert_eq!(decoded.script_build_count(), Some(172));
    }

    fn var_num_fixture() -> Vec<u8> {
        let mut values = [0u16; 24];
        values[0] = 5;
        values[1] = 3;
        values[2] = 2;
        values[3] = 9;
        values[4] = 4;
        values[5] = 3;
        values[10] = 2;
        values[13] = 7;
        values[14] = 1;
        values[15] = 6;
        values
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect()
    }

    #[test]
    fn extended_body_roundtrips_script_var_banks_and_build_time() {
        let position = NativeScriptPosition {
            script_slot: 7,
            script_offset: 0x123456,
        };
        let counts = NativeVarCounts {
            byte_vars: 3,
            short_vars: 2,
            int_vars: 3,
            flag_vars: 10,
            two_bit_vars: 2,
            four_bit_vars: 3,
            array_records: 2,
            high_flag_vars: 9,
            high_byte_vars: 2,
            high_u16_vars: 3,
        };
        let mut vars = BTreeMap::new();
        for id in [1u16, 6, 10] {
            vars.insert(id, 1);
        }
        vars.insert(2001, 2);
        vars.insert(2002, 1);
        vars.insert(4001, 9);
        vars.insert(4002, 5);
        vars.insert(4003, 15);
        vars.insert(6001, -5);
        vars.insert(6002, 12);
        vars.insert(8001, -300);
        vars.insert(8002, 1234);
        vars.insert(10001, 2000);
        vars.insert(10002, -70_000);
        vars.insert(20001, 77);
        vars.insert(20002, -3);
        vars.insert(26002, 1);
        vars.insert(26009, 1);
        vars.insert(28002, 200);
        vars.insert(30001, 1920);
        vars.insert(30003, 65_535);

        let mut strings = BTreeMap::new();
        let mut texts: [String; TEXT_SLOTS] = Default::default();
        texts[0] = "alpha".to_string();
        texts[1] = "beta".to_string();
        strings.insert(NATIVE_BODY_STRING_VAR_BASE, texts);
        let layers = vec![NativeBodyLayer {
            low: 1,
            high: 2,
            image: 42,
            position: [10.0, 20.0],
            scale: [1.0, 0.5],
            opacity: 0.5,
        }];
        let build_time = 0x1234_5678u32;
        let tables = NativeBodyTables {
            script_build_count: None,
            script_build_time: Some(build_time),
            var_counts: Some(counts),
            script_array_index: Some(1),
            ..NativeBodyTables::default()
        };
        let body = encode_native_body_with_tables(
            NativeVariant::Xxh64,
            position,
            tables,
            &strings,
            &layers,
            &vars,
        )
        .expect("extended body encodes");
        let decoded =
            decode_native_body(NativeVariant::Xxh64, &body).expect("extended body decodes");
        assert_eq!(decoded.script_position(), position);
        assert_eq!(decoded.script_build_time(), Some(build_time));
        assert!(script_build_time_matches(&decoded, Some(build_time)));
        assert!(!script_build_time_matches(&decoded, Some(build_time ^ 1)));
        assert_eq!(decoded.script_array_index, 1);
        assert_eq!(decoded.script_vars, vars);
        assert_eq!(decoded.string_vars, strings);
        assert_eq!(decoded.scene_layers, layers);

        // Dynamic segment offsets follow the original layout formula:
        // version(8)+main_len(2), inner version(8), languages(1), then ten
        // u16 length-prefixed segments.
        let expected_lengths = [
            12usize,
            4,
            3,
            2,
            1,
            2,
            64,
            2,
            2,
            6,
        ];
        let header_len = 8usize;
        let main_end = header_len
            + usize::from(u16::from_le_bytes([body[header_len], body[header_len + 1]]));
        let mut cursor = header_len + 2;
        cursor += body[cursor..main_end]
            .iter()
            .position(|&byte| byte == 0)
            .expect("inner version terminator")
            + 1;
        let languages = usize::from(body[cursor]);
        cursor += 1;
        let mut segment_offsets = Vec::new();
        for (index, expected) in expected_lengths.iter().enumerate() {
            let length = usize::from(body_read_u16(&body, cursor, "segment length").unwrap());
            assert_eq!(length, *expected, "segment {index}");
            segment_offsets.push(cursor + 2);
            cursor += 2 + length;
        }
        assert_eq!(segment_offsets[0], 21);
        let path = &body[segment_offsets[0]..segment_offsets[0] + 12];
        assert_eq!(
            path.as_chunks::<4>()
                .0
                .iter()
                .map(|c| i32::from_le_bytes(*c))
                .collect::<Vec<_>>(),
            vec![2000, -70_000, 0]
        );
        // Flags: ids 1 and 6 map to bits 0 and 5 of segment 6.
        let flags_at = segment_offsets[5];
        assert_eq!(body[flags_at], 0b0010_0001);
        // Byte bank: signed -5 and 12; high u16 bank: 1920 and 0 and 65535.
        let bytes_at = segment_offsets[2];
        assert_eq!(&body[bytes_at..bytes_at + 3], &[0xfb, 12, 0]);
        let u16_at = segment_offsets[9];
        let expected_u16_at = segment_offsets[0]
            + expected_lengths[..9]
                .iter()
                .map(|length| 2 + length)
                .sum::<usize>();
        assert_eq!(u16_at, expected_u16_at);
        // Skip pair/string/script/frames/scene/layer headers to the tail.
        let pairs =
            usize::from(body_read_u16(&body, cursor, "pair count").unwrap()).saturating_sub(1);
        cursor += 2 + pairs * 4;
        let string_groups = usize::from(body_read_u16(&body, cursor, "string count").unwrap());
        cursor += 2;
        for _ in 0..string_groups {
            for _ in 0..languages {
                let _ = read_utf16_nul(&body, &mut cursor, main_end, "test string").unwrap();
            }
        }
        let script_at = cursor;
        assert!(script_at > segment_offsets[9] + 10);
        cursor += 11;
        let frames = usize::from(body[script_at + 10]);
        cursor += frames * NATIVE_BODY_FRAME_LEN + 2;
        let scene_count = usize::from(body[cursor]);
        let scene_len = usize::from(body[cursor + 1]);
        cursor += 2 + scene_count * (1 + scene_len);
        let layer_count = usize::from(body[cursor]);
        let layer_len = usize::from(body[cursor + 1]);
        cursor += 2 + layer_count * (2 + layer_len);
        let build_at = a_tail_build_time_offset(&body, cursor, main_end).unwrap();
        assert_eq!(
            &body[build_at..build_at + 4],
            &build_time.to_le_bytes()
        );

        let moved = NativeScriptPosition {
            script_slot: 9,
            script_offset: 0x0abcde,
        };
        let patched = patch_native_body_script_position_with_tables(
            NativeVariant::Xxh64,
            &body,
            moved,
            NativeBodyTables {
                script_build_time: Some(0x2222_3333),
                ..NativeBodyTables::default()
            },
        )
        .expect("patched extended body");
        let patched_state =
            decode_native_body(NativeVariant::Xxh64, &patched).expect("patched decodes");
        assert_eq!(patched_state.script_position(), moved);
        assert_eq!(patched_state.script_build_time(), Some(0x2222_3333));
        assert_eq!(patched_state.script_vars, vars);
        assert_eq!(patched_state.script_array_index, 1);
        assert_eq!(patched_state.string_vars, strings);
        assert_eq!(patched_state.scene_layers, layers);
    }

    #[test]
    fn core_native_draft_encodes_vm_ints_flags_and_build_time() {
        use crate::save::SaveFile;

        let position = NativeScriptPosition {
            script_slot: 7,
            script_offset: 0x1234,
        };
        let mut state = crate::vm::state::State::new();
        state.set_int(6, 1);
        state.set_int(6001, 7);
        state.set_int(10001, 2000);
        state.set_int(30001, 1920);
        state.set_script_pair(1, 6, 202);
        let scene = crate::scene::Scene::new();
        let save = SaveFile::capture_with_position(
            &state,
            &scene,
            thumbnail_canvas(2, 2),
            Some(position),
        );
        let counts = NativeVarCounts {
            byte_vars: 1,
            int_vars: 1,
            flag_vars: 6,
            high_u16_vars: 1,
            ..NativeVarCounts::default()
        };
        let build_time = 0x55aa_1234u32;
        let draft = NativeSlotWrite::from_core_state_with_tables(
            &save,
            7,
            NativeVariant::Xxh64,
            extended_info_fixture(),
            CompressionKind::Lzw,
            NativeBodyTables {
                script_build_time: Some(build_time),
                var_counts: Some(counts),
                ..NativeBodyTables::default()
            },
        )
        .expect("core draft encodes");
        let decoded =
            decode_native_body(NativeVariant::Xxh64, &draft.body).expect("draft body decodes");
        assert_eq!(decoded.script_position(), position);
        assert_eq!(decoded.script_build_time(), Some(build_time));
        assert_eq!(decoded.script_vars.get(&6), Some(&1));
        assert_eq!(decoded.script_vars.get(&6001), Some(&7));
        assert_eq!(decoded.script_vars.get(&10001), Some(&2000));
        assert_eq!(decoded.script_vars.get(&30001), Some(&1920));
        assert_eq!(decoded.script_pairs.len(), 3);
        assert_eq!(
            decoded.script_pairs[0],
            NativeBodyPair {
                script_slot: 6,
                text_id: 202,
            }
        );
        assert_eq!(
            &decoded.script_pairs[1..],
            &[NativeBodyPair::default(), NativeBodyPair::default()]
        );
    }
}
