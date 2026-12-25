//! Read-only parameter tables stored in `PARAM*.PAK` and the global
//! configuration/system-data files the engine names in its own strings.
//!
//! Table names come from the package and, for the probe, from the executable
//! profile; no game-specific table list or field value is embedded here. Each
//! parser must consume the whole entry or return an error. Fields whose
//! meaning is not established are retained as raw words or bytes and counted,
//! never guessed.

use std::fs;
use std::io::{Read, Seek};
use std::path::Path;

use crate::error::LucaError;
use crate::pak::Pak;

/// Number of header words at the start of a CG table (`_cggallery`/`_cgmode`).
pub const CG_HEADER_WORDS: usize = 5;
/// Index of the header word that carries the page count. The preceding word
/// holds the same count in every observed table and stays uninterpreted.
pub const CG_PAGE_COUNT_WORD: usize = 4;
/// Largest character count accepted for a voice-name block, keeping the
/// name loop bounded on untrusted input.
const MAX_VOICE_CHARACTERS: u32 = 4096;
/// Largest number of localized name columns accepted per character.
const MAX_VOICE_COLUMNS: u32 = 16;
/// Longest NUL-terminated label accepted in a parameter table.
const MAX_LABEL_LEN: usize = 2048;
/// Candidate global configuration/system files named by engine strings.
pub const SYSTEM_FILE_NAMES: [&str; 2] = ["config.dat", "config2.dat"];
/// Largest system-data file kept verbatim by the scanner.
pub const MAX_SYSTEM_FILE_BYTES: usize = 16 * 1024 * 1024;
/// Directory recursion bound of the system-file scanner.
pub const SYSTEM_SCAN_DEPTH: usize = 2;
/// Number of directory entries the system-file scanner will inspect.
pub const SYSTEM_SCAN_BUDGET: usize = 4096;
/// Container magic observed on the engine's save/configuration files.
const SAVEDATA_MAGIC: &[u8] = b"SAVEDATA";

/// A parameter table family established from the package entry name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParamFamily {
    CgGallery,
    CgMode,
    VoiceParam,
    CharVolume,
    SeUsed,
    SeAdjust,
    MovieAdjust,
    MusicAdjust,
    /// Unrecognised entry; only its exact bytes are retained.
    Opaque,
}

impl ParamFamily {
    pub fn label(self) -> &'static str {
        match self {
            Self::CgGallery => "cg_gallery",
            Self::CgMode => "cg_mode",
            Self::VoiceParam => "voice_param",
            Self::CharVolume => "char_volume",
            Self::SeUsed => "se_used",
            Self::SeAdjust => "se_adjust",
            Self::MovieAdjust => "movie_adjust",
            Self::MusicAdjust => "music_adjust",
            Self::Opaque => "opaque",
        }
    }
}

/// Family selected by an entry name; every other name stays opaque.
pub fn family_for_name(name: Option<&str>) -> ParamFamily {
    match name.map(str::to_ascii_lowercase).as_deref() {
        Some("_cggallery") => ParamFamily::CgGallery,
        Some("_cgmode") => ParamFamily::CgMode,
        Some("_voice_param") => ParamFamily::VoiceParam,
        Some("_char_volume") => ParamFamily::CharVolume,
        Some("_se_used") => ParamFamily::SeUsed,
        Some("_se_adjust") => ParamFamily::SeAdjust,
        Some("_movie_adjust") => ParamFamily::MovieAdjust,
        Some("_music_adjust") => ParamFamily::MusicAdjust,
        _ => ParamFamily::Opaque,
    }
}

/// One page of a CG gallery table.
///
/// `entries` holds image ids and high-word references (`0xFFxx`, read back as
/// negative signed words) as stored; `aux` is the equal-length parallel word
/// array that follows the entries and has no established meaning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CgPage {
    pub entries: Vec<u16>,
    pub aux: Vec<u16>,
}

/// One named group of CG image ids.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CgGroup {
    pub ids: Vec<u16>,
}

/// One package slot domain: `id_start`, an uninterpreted tag word and one
/// slot word per package entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CgDomain {
    pub id_start: u16,
    pub tag: u16,
    pub slots: Vec<u16>,
}

/// Parsed CG gallery/mode table (`_cggallery` / `_cgmode`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CgTable {
    pub header: [u16; CG_HEADER_WORDS],
    pub pages: Vec<CgPage>,
    pub groups: Vec<CgGroup>,
    pub domains: Vec<CgDomain>,
}

/// Parsed `_voice_param` table.
///
/// The name block is followed by a header tag, the voice count, three
/// equal-length per-voice arrays (signed adjustment bytes, character-mask
/// words of `mask_bytes` bytes each, and 16-bit flag words) and an extra voice
/// table whose header is framed while its payload is retained verbatim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceParamTable {
    pub characters: u32,
    pub name_columns: u32,
    /// Whether the column count was stored explicitly before the names.
    pub declared_columns: bool,
    pub names: Vec<String>,
    pub header_tag: u32,
    pub voices: u32,
    pub adjustments: Vec<i8>,
    pub character_masks: Vec<u64>,
    pub mask_bytes: usize,
    pub voice_flags: Vec<u16>,
    pub extra_voice_id_start: u32,
    pub extra_voice_count: u32,
    pub extra_opaque: Vec<u8>,
}

/// One framed `(label, identifiers)` row of `_se_used`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeUsedRecord {
    pub label: String,
    pub ids: Vec<u32>,
}

/// One framed `(key, byte)` row of `_movie_adjust` / `_music_adjust`.
///
/// The byte is kept unsigned; it can also be viewed as a signed `i8` value,
/// but its meaning is not assumed by this layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedAdjustRecord {
    pub key: String,
    pub value: u8,
}

/// Parsed members of one parameter table. Unknown meanings remain visible as
/// raw words or bytes rather than being converted to guessed domain values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParamPayload {
    CgTable(CgTable),
    VoiceParam(VoiceParamTable),
    /// Little-endian 32-bit words retained without field names.
    CharVolume { words: Vec<u32> },
    SeUsed { records: Vec<SeUsedRecord> },
    /// Four-byte rows retained as little-endian 16-bit words without field
    /// meanings.
    SeAdjust { words: Vec<u16> },
    NamedAdjust { records: Vec<NamedAdjustRecord> },
    /// Only `ParamTable::raw` carries the entry bytes.
    Opaque,
}

/// One parsed entry of a parameter package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParamTable {
    pub entry_index: usize,
    pub name: Option<String>,
    pub family: ParamFamily,
    pub payload: ParamPayload,
    /// Exact entry bytes as stored in the package.
    pub raw: Vec<u8>,
    /// Number of stored atomic fields whose domain meaning is unestablished.
    pub unrecorded_fields: usize,
}

impl ParamTable {
    /// Number of framed top-level records for this family.
    pub fn record_count(&self) -> usize {
        match &self.payload {
            ParamPayload::CgTable(table) => {
                table.pages.len() + table.groups.len() + table.domains.len()
            }
            ParamPayload::VoiceParam(table) => {
                usize::try_from(table.voices).unwrap_or(usize::MAX)
            }
            ParamPayload::CharVolume { words } => words.len(),
            ParamPayload::SeUsed { records } => records.len(),
            ParamPayload::SeAdjust { words } => words.len(),
            ParamPayload::NamedAdjust { records } => records.len(),
            ParamPayload::Opaque => 0,
        }
    }

    /// Bytes kept verbatim but not interpreted as typed fields.
    pub fn opaque_bytes(&self) -> usize {
        match &self.payload {
            ParamPayload::VoiceParam(table) => table.extra_opaque.len(),
            ParamPayload::Opaque => self.raw.len(),
            _ => 0,
        }
    }
}

/// One entry that could not be read or decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParamIssue {
    pub entry_index: usize,
    pub name: Option<String>,
    pub category: String,
}

/// Result of scanning every entry in a parameter package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParamPackage {
    pub tables: Vec<ParamTable>,
    pub issues: Vec<ParamIssue>,
}

impl ParamPackage {
    pub fn errors(&self) -> usize {
        self.issues.len()
    }

    pub fn unrecorded_fields(&self) -> usize {
        self.tables
            .iter()
            .map(|table| table.unrecorded_fields)
            .sum()
    }

    pub fn opaque_bytes(&self) -> usize {
        self.tables.iter().map(ParamTable::opaque_bytes).sum()
    }
}

/// Parse every indexed entry of an opened parameter package.
pub fn parse_package<R: Read + Seek>(pak: &Pak<R>) -> Result<ParamPackage, LucaError> {
    let mut tables = Vec::new();
    let mut issues = Vec::new();
    for entry in 0..pak.entry_count() {
        let name = pak.entry_name(entry).map(str::to_owned);
        let bytes = match pak.entry_bytes(entry) {
            Ok(bytes) => bytes,
            Err(error) => {
                issues.push(ParamIssue {
                    entry_index: entry,
                    name,
                    category: error_category(&error),
                });
                continue;
            }
        };
        match parse_entry(entry, name.as_deref(), &bytes) {
            Ok(table) => tables.push(table),
            Err(error) => issues.push(ParamIssue {
                entry_index: entry,
                name,
                category: error_category(&error),
            }),
        }
    }
    Ok(ParamPackage { tables, issues })
}

/// Parse one table entry selected by the package's entry name.
///
/// Known engine table names choose a framing; every other name is preserved
/// as [`ParamFamily::Opaque`]. A recognised family with a malformed body is
/// an error rather than a silently guessed alternative layout.
pub fn parse_entry(
    entry_index: usize,
    name: Option<&str>,
    bytes: &[u8],
) -> Result<ParamTable, LucaError> {
    let family = family_for_name(name);
    let (payload, unrecorded_fields) = match family {
        ParamFamily::CgGallery | ParamFamily::CgMode => {
            let table = parse_cg_table(bytes)?;
            let aux_words: usize = table.pages.iter().map(|page| page.aux.len()).sum();
            let unrecorded =
                (CG_HEADER_WORDS - 1).saturating_add(aux_words).saturating_add(table.domains.len());
            (ParamPayload::CgTable(table), unrecorded)
        }
        ParamFamily::VoiceParam => {
            let table = parse_voice_param(bytes)?;
            let unrecorded = 1usize
                .saturating_add(table.adjustments.len())
                .saturating_add(table.character_masks.len())
                .saturating_add(table.voice_flags.len())
                .saturating_add(table.extra_opaque.len());
            (ParamPayload::VoiceParam(table), unrecorded)
        }
        ParamFamily::CharVolume => {
            let words = parse_words32(bytes)?;
            let count = words.len();
            (ParamPayload::CharVolume { words }, count)
        }
        ParamFamily::SeUsed => {
            let records = parse_se_used(bytes)?;
            let count = records
                .iter()
                .map(|record| 1usize.saturating_add(record.ids.len()))
                .sum();
            (ParamPayload::SeUsed { records }, count)
        }
        ParamFamily::SeAdjust => {
            let words = parse_se_adjust(bytes)?;
            let count = words.len();
            (ParamPayload::SeAdjust { words }, count)
        }
        ParamFamily::MovieAdjust | ParamFamily::MusicAdjust => {
            let records = parse_named_adjust(bytes)?;
            let count = records.len().saturating_mul(2);
            (ParamPayload::NamedAdjust { records }, count)
        }
        ParamFamily::Opaque => (ParamPayload::Opaque, bytes.len()),
    };
    Ok(ParamTable {
        entry_index,
        name: name.map(str::to_owned),
        family,
        payload,
        raw: bytes.to_vec(),
        unrecorded_fields,
    })
}

fn invalid(message: impl Into<String>) -> LucaError {
    LucaError::Invalid(format!("PARAM {}", message.into()))
}

fn error_category(error: &LucaError) -> String {
    match error {
        LucaError::Invalid(message) if message.starts_with("PARAM ") => message.clone(),
        LucaError::EmptyEntry => "PARAM entry is empty".to_string(),
        LucaError::Invalid(_) => "PARAM entry is structurally invalid".to_string(),
        LucaError::Io(_) => "PARAM entry I/O failed".to_string(),
        LucaError::NotFound => "PARAM entry not found".to_string(),
        LucaError::Unsupported(_) => "PARAM entry is unsupported".to_string(),
    }
}

struct WordCursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> WordCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn done(&self) -> bool {
        self.at >= self.bytes.len()
    }

    fn word(&mut self, what: &str) -> Result<u16, LucaError> {
        let end = self
            .at
            .checked_add(2)
            .ok_or_else(|| invalid(format!("{what} overflows")))?;
        let slice = self
            .bytes
            .get(self.at..end)
            .ok_or_else(|| invalid(format!("{what} is truncated")))?;
        self.at = end;
        Ok(u16::from_le_bytes([slice[0], slice[1]]))
    }

    fn words(&mut self, count: usize, what: &str) -> Result<Vec<u16>, LucaError> {
        let byte_len = count
            .checked_mul(2)
            .ok_or_else(|| invalid(format!("{what} length overflows")))?;
        let end = self
            .at
            .checked_add(byte_len)
            .ok_or_else(|| invalid(format!("{what} range overflows")))?;
        let slice = self
            .bytes
            .get(self.at..end)
            .ok_or_else(|| invalid(format!("{what} declares {count} words past the entry")))?;
        self.at = end;
        Ok(slice
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect())
    }
}

fn read_u32(bytes: &[u8], at: usize, what: &str) -> Result<u32, LucaError> {
    let end = at
        .checked_add(4)
        .ok_or_else(|| invalid(format!("{what} overflows")))?;
    let slice = bytes
        .get(at..end)
        .ok_or_else(|| invalid(format!("{what} is truncated")))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn parse_cg_table(bytes: &[u8]) -> Result<CgTable, LucaError> {
    if bytes.len() < CG_HEADER_WORDS * 2 || !bytes.len().is_multiple_of(2) {
        return Err(invalid(format!(
            "CG table length {} is not an even header-sized block",
            bytes.len()
        )));
    }
    let mut cursor = WordCursor::new(bytes);
    let header_words = cursor.words(CG_HEADER_WORDS, "CG table header")?;
    let mut header = [0u16; CG_HEADER_WORDS];
    header.copy_from_slice(&header_words);
    let page_count = usize::from(header[CG_PAGE_COUNT_WORD]);
    let mut pages = Vec::new();
    for _ in 0..page_count {
        let count = usize::from(cursor.word("CG page entry count")?);
        let entries = cursor.words(count, "CG page entries")?;
        let aux = cursor.words(count, "CG page auxiliary words")?;
        pages.push(CgPage { entries, aux });
    }
    let group_count = usize::from(cursor.word("CG group count")?);
    let mut groups = Vec::new();
    for _ in 0..group_count {
        let count = usize::from(cursor.word("CG group id count")?);
        let ids = cursor.words(count, "CG group ids")?;
        groups.push(CgGroup { ids });
    }
    let mut domains = Vec::new();
    while !cursor.done() {
        let id_start = cursor.word("CG domain id start")?;
        let tag = cursor.word("CG domain tag")?;
        let count = usize::from(cursor.word("CG domain slot count")?);
        let slots = cursor.words(count, "CG domain slots")?;
        domains.push(CgDomain {
            id_start,
            tag,
            slots,
        });
    }
    Ok(CgTable {
        header,
        pages,
        groups,
        domains,
    })
}

fn parse_voice_param(bytes: &[u8]) -> Result<VoiceParamTable, LucaError> {
    if bytes.len() < 8 {
        return Err(invalid("voice header is truncated"));
    }
    let characters = read_u32(bytes, 0, "voice character count")?;
    if characters == 0 || characters > MAX_VOICE_CHARACTERS {
        return Err(invalid(format!(
            "voice character count {characters} is out of range"
        )));
    }
    // The first reference stores an explicit per-character column count after
    // the character count; the second starts its first name immediately. Pick
    // the unique framing whose name block and per-voice sections consume the
    // entry structurally.
    let second = read_u32(bytes, 4, "voice column count")?;
    if (1..=MAX_VOICE_COLUMNS).contains(&second)
        && let Ok(table) = try_voice_layout(bytes, characters, 8, second, true)
    {
        return Ok(table);
    }
    for columns in 1..=MAX_VOICE_COLUMNS {
        if let Ok(table) = try_voice_layout(bytes, characters, 4, columns, false) {
            return Ok(table);
        }
    }
    Err(invalid(
        "voice table did not match a recorded name-section framing",
    ))
}

fn try_voice_layout(
    bytes: &[u8],
    characters: u32,
    names_at: usize,
    columns: u32,
    declared_columns: bool,
) -> Result<VoiceParamTable, LucaError> {
    let name_count = usize::try_from(characters)
        .ok()
        .and_then(|count| {
            usize::try_from(columns)
                .ok()
                .and_then(|columns| count.checked_mul(columns))
        })
        .ok_or_else(|| invalid("voice name count overflows"))?;
    if name_count == 0 || name_count > 65_536 {
        return Err(invalid(format!(
            "voice name count {name_count} is out of range"
        )));
    }
    let mut at = names_at;
    let mut names = Vec::with_capacity(name_count);
    for _ in 0..name_count {
        let (name, next) = take_cstring(bytes, at, "voice name")?;
        names.push(name);
        at = next;
    }
    let header_tag = read_u32(bytes, at, "voice header tag")?;
    at += 4;
    let voices = read_u32(bytes, at, "voice count")?;
    at += 4;
    if voices == 0 {
        return Err(invalid("voice count is zero"));
    }
    let voice_count =
        usize::try_from(voices).map_err(|_| invalid("voice count does not fit this target"))?;
    let adjust_end = at
        .checked_add(voice_count)
        .ok_or_else(|| invalid("voice adjustment range overflows"))?;
    let adjust_slice = bytes
        .get(at..adjust_end)
        .ok_or_else(|| invalid("voice adjustment array is truncated"))?;
    let adjustments: Vec<i8> = adjust_slice.iter().map(|byte| *byte as i8).collect();
    at = adjust_end;
    let mask_len = read_u32(bytes, at, "voice mask byte length")?;
    at += 4;
    let mask_len =
        usize::try_from(mask_len).map_err(|_| invalid("voice mask length does not fit"))?;
    if !mask_len.is_multiple_of(voice_count) {
        return Err(invalid(
            "voice mask byte length is not a multiple of the voice count",
        ));
    }
    let mask_bytes = mask_len / voice_count;
    if !matches!(mask_bytes, 1 | 2 | 4 | 8) {
        return Err(invalid(format!(
            "voice mask width {mask_bytes} bytes is not a recorded multiple"
        )));
    }
    let mask_end = at
        .checked_add(mask_len)
        .ok_or_else(|| invalid("voice mask range overflows"))?;
    let mask_slice = bytes
        .get(at..mask_end)
        .ok_or_else(|| invalid("voice mask array is truncated"))?;
    let character_masks: Vec<u64> = mask_slice
        .chunks_exact(mask_bytes)
        .map(|chunk| {
            let mut buffer = [0u8; 8];
            buffer[..mask_bytes].copy_from_slice(chunk);
            u64::from_le_bytes(buffer)
        })
        .collect();
    at = mask_end;
    let flags_len = read_u32(bytes, at, "voice flag byte length")?;
    at += 4;
    let flags_len =
        usize::try_from(flags_len).map_err(|_| invalid("voice flag length does not fit"))?;
    let expected_flags = voice_count
        .checked_mul(2)
        .ok_or_else(|| invalid("voice flag length overflows"))?;
    if flags_len != expected_flags {
        return Err(invalid(
            "voice flag byte length does not equal two bytes per voice",
        ));
    }
    let flags_end = at
        .checked_add(flags_len)
        .ok_or_else(|| invalid("voice flag range overflows"))?;
    let flags_slice = bytes
        .get(at..flags_end)
        .ok_or_else(|| invalid("voice flag array is truncated"))?;
    let voice_flags: Vec<u16> = flags_slice
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    at = flags_end;
    let extra_voice_id_start = read_u32(bytes, at, "voice extra id start")?;
    at += 4;
    let extra_voice_count = read_u32(bytes, at, "voice extra count")?;
    at += 4;
    let extra_opaque = bytes.get(at..).unwrap_or_default().to_vec();
    Ok(VoiceParamTable {
        characters,
        name_columns: columns,
        declared_columns,
        names,
        header_tag,
        voices,
        adjustments,
        character_masks,
        mask_bytes,
        voice_flags,
        extra_voice_id_start,
        extra_voice_count,
        extra_opaque,
    })
}

fn take_cstring(bytes: &[u8], at: usize, what: &str) -> Result<(String, usize), LucaError> {
    let tail = bytes
        .get(at..)
        .ok_or_else(|| invalid(format!("{what} starts past the entry")))?;
    let limit = tail.len().min(MAX_LABEL_LEN + 1);
    let end = tail[..limit]
        .iter()
        .position(|byte| *byte == 0)
        .ok_or_else(|| invalid(format!("{what} is not NUL terminated within bound")))?;
    if end == 0 {
        return Err(invalid(format!("{what} is empty")));
    }
    let text = std::str::from_utf8(&tail[..end])
        .map_err(|_| invalid(format!("{what} is not UTF-8")))?
        .to_owned();
    if text.chars().any(char::is_control) {
        return Err(invalid(format!("{what} contains control characters")));
    }
    Ok((text, at + end + 1))
}

fn parse_words32(bytes: &[u8]) -> Result<Vec<u32>, LucaError> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return Err(invalid(format!(
            "char_volume length {} is not a positive multiple of 4",
            bytes.len()
        )));
    }
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|word| u32::from_le_bytes(*word))
        .collect())
}

fn parse_se_used(bytes: &[u8]) -> Result<Vec<SeUsedRecord>, LucaError> {
    if bytes.is_empty() {
        return Err(invalid("se_used table is empty"));
    }
    let mut records = Vec::new();
    let mut at = 0usize;
    while at < bytes.len() {
        let (label, after_label) = take_cstring(bytes, at, "se_used label")?;
        let count_bytes = bytes
            .get(after_label..after_label.saturating_add(2))
            .ok_or_else(|| invalid("se_used count is truncated"))?;
        let count = usize::from(u16::from_le_bytes([count_bytes[0], count_bytes[1]]));
        let ids_at = after_label + 2;
        let byte_len = count
            .checked_mul(4)
            .ok_or_else(|| invalid("se_used id count overflows"))?;
        let end = ids_at
            .checked_add(byte_len)
            .ok_or_else(|| invalid("se_used id range overflows"))?;
        let raw_ids = bytes.get(ids_at..end).ok_or_else(|| {
            invalid(format!(
                "se_used row at {at} declares {count} ids past the entry"
            ))
        })?;
        let ids = raw_ids
            .as_chunks::<4>()
            .0
            .iter()
            .map(|id| u32::from_le_bytes(*id))
            .collect();
        records.push(SeUsedRecord { label, ids });
        at = end;
    }
    Ok(records)
}

fn parse_se_adjust(bytes: &[u8]) -> Result<Vec<u16>, LucaError> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return Err(invalid(format!(
            "se_adjust length {} is not a positive multiple of 4",
            bytes.len()
        )));
    }
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|row| {
            [
                u16::from_le_bytes([row[0], row[1]]),
                u16::from_le_bytes([row[2], row[3]]),
            ]
        })
        .collect())
}

fn parse_named_adjust(bytes: &[u8]) -> Result<Vec<NamedAdjustRecord>, LucaError> {
    if bytes.is_empty() {
        return Err(invalid("named adjust table is empty"));
    }
    let mut records = Vec::new();
    let mut at = 0usize;
    while at < bytes.len() {
        let (key, after_key) = take_cstring(bytes, at, "named adjust key")?;
        let value = *bytes
            .get(after_key)
            .ok_or_else(|| invalid(format!("named adjust row at {at} has no trailing byte")))?;
        records.push(NamedAdjustRecord { key, value });
        at = after_key + 1;
    }
    Ok(records)
}

/// Classification of a preserved global/system file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemFileKind {
    SavedataContainer,
    Text,
    Opaque,
}

impl SystemFileKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::SavedataContainer => "savedata_container",
            Self::Text => "text",
            Self::Opaque => "opaque",
        }
    }
}

/// One preserved global configuration/system-data file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemFile {
    pub name: String,
    /// Path relative to the scanned root, always with `/` separators.
    pub relative: String,
    pub kind: SystemFileKind,
    pub bytes: Vec<u8>,
    pub unrecorded_fields: usize,
}

/// Files found by [`scan_system_files`], plus entries that were skipped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SystemScan {
    pub files: Vec<SystemFile>,
    pub skipped: Vec<String>,
}

/// Scan `root` for the configuration/system file names the engine strings
/// declare and keep their exact bytes. Nothing is executed, parsed beyond
/// magic detection, or written.
pub fn scan_system_files(root: &Path) -> Result<SystemScan, LucaError> {
    let meta = fs::metadata(root)?;
    if !meta.is_dir() {
        return Err(invalid(format!(
            "system root {} is not a directory",
            root.display()
        )));
    }
    let configured_names: Vec<String> = crate::profile_model::BehaviorProfile::from_env()
        .ok()
        .flatten()
        .and_then(|profile| profile.runtime_model)
        .map(|model| model.config_file_names().to_vec())
        .unwrap_or_default();
    let mut scan = SystemScan::default();
    let mut budget = SYSTEM_SCAN_BUDGET;
    scan_system_dir(root, "", 0, &mut budget, &mut scan, &configured_names)?;
    scan.files.sort_by(|left, right| left.relative.cmp(&right.relative));
    scan.skipped.sort();
    Ok(scan)
}

fn scan_system_dir(
    dir: &Path,
    prefix: &str,
    depth: usize,
    budget: &mut usize,
    scan: &mut SystemScan,
    configured_names: &[String],
) -> Result<(), LucaError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if depth == 0 => return Err(LucaError::Io(error)),
        Err(_) => {
            scan.skipped.push(format!("{prefix}: unreadable directory"));
            return Ok(());
        }
    };
    let mut children: Vec<(String, std::path::PathBuf, bool)> = Vec::new();
    for entry in entries {
        if *budget == 0 {
            break;
        }
        *budget -= 1;
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => continue,
        };
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        children.push((name, path, file_type.is_dir()));
    }
    children.sort_by(|left, right| left.0.cmp(&right.0));
    for (name, path, is_dir) in children {
        let relative = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        if is_dir {
            if depth < SYSTEM_SCAN_DEPTH {
                scan_system_dir(
                    &path,
                    &relative,
                    depth + 1,
                    budget,
                    scan,
                    configured_names,
                )?;
            }
            continue;
        }
        let lower = name.to_ascii_lowercase();
        let configured = configured_names
            .iter()
            .any(|configured| configured.eq_ignore_ascii_case(&name));
        if !SYSTEM_FILE_NAMES.contains(&lower.as_str()) && !configured {
            continue;
        }
        let size = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        if size > MAX_SYSTEM_FILE_BYTES as u64 {
            scan.skipped.push(format!("{relative}: exceeds size bound"));
            continue;
        }
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(_) => {
                scan.skipped.push(format!("{relative}: unreadable file"));
                continue;
            }
        };
        let kind = classify_system_file(&bytes);
        let unrecorded_fields = bytes.len();
        scan.files.push(SystemFile {
            name,
            relative,
            kind,
            bytes,
            unrecorded_fields,
        });
    }
    Ok(())
}

fn classify_system_file(bytes: &[u8]) -> SystemFileKind {
    if bytes.starts_with(SAVEDATA_MAGIC) {
        SystemFileKind::SavedataContainer
    } else if !bytes.is_empty() && std::str::from_utf8(bytes).is_ok() {
        SystemFileKind::Text
    } else {
        SystemFileKind::Opaque
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::fixtures::{PakEntry, PakPlan, build_pak};

    fn words_to_bytes(words: &[u16]) -> Vec<u8> {
        words.iter().flat_map(|word| word.to_le_bytes()).collect()
    }

    fn encode_cg(
        pages: &[(&[u16], &[u16])],
        groups: &[&[u16]],
        domains: &[(u16, u16, &[u16])],
    ) -> Vec<u8> {
        let count = pages.len() as u16;
        let mut words = vec![0, 0, 0, count, count];
        for (entries, aux) in pages {
            words.push(entries.len() as u16);
            words.extend_from_slice(entries);
            words.extend_from_slice(aux);
        }
        words.push(groups.len() as u16);
        for ids in groups {
            words.push(ids.len() as u16);
            words.extend_from_slice(ids);
        }
        for (start, tag, slots) in domains {
            words.push(*start);
            words.push(*tag);
            words.push(slots.len() as u16);
            words.extend_from_slice(slots);
        }
        words_to_bytes(&words)
    }

    fn encode_voice(declared_columns: bool, characters: u32, columns: u32, mask_item: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&characters.to_le_bytes());
        if declared_columns {
            bytes.extend_from_slice(&columns.to_le_bytes());
        }
        for index in 0..(characters * columns) as usize {
            bytes.extend_from_slice(format!("voice-{index}").as_bytes());
            bytes.push(0);
        }
        bytes.extend_from_slice(&7u32.to_le_bytes());
        let voices = 4u32;
        bytes.extend_from_slice(&voices.to_le_bytes());
        bytes.extend_from_slice(&[0u8, 2, 0xfe, 0]);
        bytes.extend_from_slice(&((voices as usize * mask_item) as u32).to_le_bytes());
        for index in 0..voices as u64 {
            let mask = 1u64 << index;
            bytes.extend_from_slice(&mask.to_le_bytes()[..mask_item]);
        }
        bytes.extend_from_slice(&((voices as usize * 2) as u32).to_le_bytes());
        for index in 0..voices {
            bytes.extend_from_slice(&(index as u16).to_le_bytes());
        }
        bytes.extend_from_slice(&55_001u32.to_le_bytes());
        bytes.extend_from_slice(&2u32.to_le_bytes());
        bytes.extend_from_slice(&[0xde, 0xad, 0x01]);
        bytes
    }

    /// Both CG table names share one framing; page entries and their auxiliary
    /// words, groups and slot domains all round-trip from the stored words.
    #[test]
    fn cg_table_framing_parses_pages_groups_and_domains() {
        let first = encode_cg(
            &[( &[10, 0xffff, 11], &[0, 0, 0] ), ( &[20], &[0] )],
            &[&[1001, 1002], &[2001]],
            &[(1, 0, &[0xffff, 30001]), (64000, 0, &[0xffff])],
        );
        for name in ["_cggallery", "_cgmode"] {
            let table = parse_entry(0, Some(name), &first).expect("CG table parses");
            assert_eq!(table.family, family_for_name(Some(name)));
            let ParamPayload::CgTable(cg) = &table.payload else {
                panic!("expected CG table payload");
            };
            assert_eq!(cg.header, [0, 0, 0, 2, 2]);
            assert_eq!(cg.pages.len(), 2);
            assert_eq!(cg.pages[0].entries, [10, 0xffff, 11]);
            assert_eq!(cg.pages[0].aux, [0, 0, 0]);
            assert_eq!(cg.pages[1].entries, [20]);
            assert_eq!(cg.groups.len(), 2);
            assert_eq!(cg.groups[0].ids, [1001, 1002]);
            assert_eq!(cg.groups[1].ids, [2001]);
            assert_eq!(cg.domains.len(), 2);
            assert_eq!(cg.domains[0].id_start, 1);
            assert_eq!(cg.domains[0].tag, 0);
            assert_eq!(cg.domains[0].slots, [0xffff, 30001]);
            assert_eq!(cg.domains[1].slots, [0xffff]);
            assert_eq!(table.raw, first);
            // Four header words, the three aux words and one tag per domain.
            assert_eq!(table.unrecorded_fields, 4 + 4 + 2);
            assert_eq!(table.record_count(), 2 + 2 + 2);

            let second = encode_cg(&[(&[42], &[9])], &[], &[]);
            let parsed = parse_entry(1, Some(name), &second).expect("empty domain list parses");
            let ParamPayload::CgTable(cg) = &parsed.payload else {
                panic!("expected CG table payload");
            };
            assert_eq!(cg.header, [0, 0, 0, 1, 1]);
            assert_eq!(cg.pages[0].aux, [9]);
            assert_eq!(cg.groups.len(), 0);
            assert_eq!(cg.domains.len(), 0);
        }
    }

    /// The voice table has two recorded name-section shapes (explicit column
    /// count and implicit single column) while the per-voice arrays and the
    /// framed extra voice payload stay identical.
    #[test]
    fn voice_param_framing_handles_declared_and_implicit_name_columns() {
        for (declared, characters, columns, mask_item) in
            [(true, 2, 2, 8usize), (false, 3, 1, 4usize)]
        {
            let bytes = encode_voice(declared, characters, columns, mask_item);
            let table = parse_entry(3, Some("_voice_param"), &bytes).expect("voice table parses");
            assert_eq!(table.family, ParamFamily::VoiceParam);
            let ParamPayload::VoiceParam(voice) = &table.payload else {
                panic!("expected voice payload");
            };
            assert_eq!(voice.characters, characters);
            assert_eq!(voice.name_columns, columns);
            assert_eq!(voice.declared_columns, declared);
            assert_eq!(voice.names.len(), (characters * columns) as usize);
            assert_eq!(voice.names[0], "voice-0");
            assert_eq!(voice.header_tag, 7);
            assert_eq!(voice.voices, 4);
            assert_eq!(voice.adjustments, [0, 2, -2, 0]);
            assert_eq!(voice.mask_bytes, mask_item);
            assert_eq!(voice.character_masks, [1, 2, 4, 8]);
            assert_eq!(voice.voice_flags, [0, 1, 2, 3]);
            assert_eq!(voice.extra_voice_id_start, 55_001);
            assert_eq!(voice.extra_voice_count, 2);
            assert_eq!(voice.extra_opaque, [0xde, 0xad, 0x01]);
            assert_eq!(table.raw, bytes);
            assert_eq!(table.opaque_bytes(), 3);
            assert_eq!(table.record_count(), 4);
            assert_eq!(table.unrecorded_fields, 1 + 4 + 4 + 4 + 3);
        }
    }

    /// `_se_used` rows and named adjust rows consume their entries exactly.
    #[test]
    fn se_used_and_named_adjust_rows_parse_to_the_end() {
        let mut used = Vec::new();
        for (label, ids) in [("first", vec![1u32, 2, 300]), ("second", vec![7])] {
            used.extend_from_slice(label.as_bytes());
            used.push(0);
            used.extend_from_slice(&(ids.len() as u16).to_le_bytes());
            for id in &ids {
                used.extend_from_slice(&id.to_le_bytes());
            }
        }
        let table = parse_entry(4, Some("_se_used"), &used).expect("se_used parses");
        let ParamPayload::SeUsed { records } = &table.payload else {
            panic!("expected se_used payload");
        };
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].label, "first");
        assert_eq!(records[0].ids, [1, 2, 300]);
        assert_eq!(records[1].label, "second");
        assert_eq!(records[1].ids, [7]);
        assert_eq!(table.record_count(), 2);
        assert_eq!(table.unrecorded_fields, 6);
        assert_eq!(table.raw, used);

        let mut movies = Vec::new();
        for (key, value) in [("clip_a", 248u8), ("clip_b", 232)] {
            movies.extend_from_slice(key.as_bytes());
            movies.push(0);
            movies.push(value);
        }
        for name in ["_movie_adjust", "_music_adjust"] {
            let table = parse_entry(5, Some(name), &movies).expect("adjust table parses");
            assert_eq!(table.family, family_for_name(Some(name)));
            let ParamPayload::NamedAdjust { records } = &table.payload else {
                panic!("expected named adjust payload");
            };
            assert_eq!(records.len(), 2);
            assert_eq!(records[0].key, "clip_a");
            assert_eq!(records[0].value, 248);
            assert_eq!(records[1].key, "clip_b");
            assert_eq!(records[1].value, 232);
            assert_eq!(table.record_count(), 2);
            assert_eq!(table.unrecorded_fields, 4);
            assert_eq!(table.raw, movies);
        }
    }

    /// `_char_volume` and `_se_adjust` keep their words without field names;
    /// their length framings are checked instead of reinterpreted.
    #[test]
    fn char_volume_and_se_adjust_keep_raw_words() {
        let volume_bytes: Vec<u8> = [1u32, 0]
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect();
        let table = parse_entry(2, Some("_char_volume"), &volume_bytes).expect("volume parses");
        assert_eq!(table.family, ParamFamily::CharVolume);
        assert_eq!(
            table.payload,
            ParamPayload::CharVolume {
                words: vec![1, 0]
            }
        );
        assert_eq!(table.record_count(), 2);
        assert_eq!(table.unrecorded_fields, 2);
        assert_eq!(table.raw, volume_bytes);

        let adjust = [5u16, 6, 70, 0x1e03];
        let adjust_bytes = words_to_bytes(&adjust);
        let table = parse_entry(2, Some("_se_adjust"), &adjust_bytes).expect("se_adjust parses");
        assert_eq!(table.family, ParamFamily::SeAdjust);
        assert_eq!(
            table.payload,
            ParamPayload::SeAdjust {
                words: adjust.to_vec()
            }
        );
        assert_eq!(table.record_count(), 4);
        assert_eq!(table.unrecorded_fields, 4);
        assert_eq!(table.raw, adjust_bytes);
    }

    /// Unknown table names and unknown payload regions are stored verbatim
    /// and counted; the parser never assigns guessed field meanings.
    #[test]
    fn unrecorded_param_fields_are_kept_not_guessed() {
        let bytes = [0x00, 0xff, 0x13, 0x37, 0x80, 0x00, 0x42, 0xfe, 0x01];
        let table = parse_entry(9, Some("_samplevoice_volume"), &bytes).expect("opaque entry");
        assert_eq!(table.family, ParamFamily::Opaque);
        assert_eq!(table.payload, ParamPayload::Opaque);
        assert_eq!(table.record_count(), 0);
        assert_eq!(table.opaque_bytes(), bytes.len());
        assert_eq!(table.unrecorded_fields, bytes.len());
        assert_eq!(table.raw, bytes, "every uninterpreted byte is retained");
        assert_eq!(table.entry_index, 9);
        assert_eq!(table.name.as_deref(), Some("_samplevoice_volume"));

        let voice = encode_voice(false, 2, 1, 4);
        let table = parse_entry(4, Some("_voice_param"), &voice).expect("voice prefix");
        let ParamPayload::VoiceParam(parsed) = &table.payload else {
            panic!("expected voice payload");
        };
        assert_eq!(parsed.extra_opaque.as_slice(), &[0xde, 0xad, 0x01]);
        assert_eq!(table.raw, voice);
        assert_eq!(table.opaque_bytes(), 3);

        let cg = encode_cg(&[(&[7], &[0x1234])], &[], &[]);
        let table = parse_entry(1, Some("_cgmode"), &cg).expect("CG table");
        let ParamPayload::CgTable(parsed) = &table.payload else {
            panic!("expected CG payload");
        };
        assert_eq!(parsed.pages[0].aux, [0x1234]);
        // The non-zero auxiliary word is kept rather than read as a flag.
        assert_eq!(table.unrecorded_fields, 4 + 1);
    }

    /// Malformed bodies for recognised families are rejected with an error,
    /// not reinterpreted as a different table or allowed to panic.
    #[test]
    fn malformed_recognised_param_tables_are_rejected() {
        assert!(parse_entry(0, Some("_cgmode"), &[0; 10]).is_err());
        assert!(parse_entry(0, Some("_cgmode"), &words_to_bytes(&[0, 0, 0, 1, 1])).is_err());
        let bad_domain = encode_cg(&[], &[], &[(10, 0, &[])]);
        let mut truncated = bad_domain.clone();
        truncated.truncate(truncated.len() - 2);
        assert!(parse_entry(0, Some("_cgmode"), &truncated).is_err());

        assert!(parse_entry(0, Some("_char_volume"), &[1, 0, 0]).is_err());
        assert!(parse_entry(0, Some("_se_used"), b"label\0\x02\0\x01\0\0\0").is_err());
        assert!(parse_entry(0, Some("_se_adjust"), &[0; 6]).is_err());
        assert!(parse_entry(0, Some("_movie_adjust"), b"clip\0").is_err());
        assert!(parse_entry(0, Some("_music_adjust"), &[]).is_err());

        assert!(parse_entry(0, Some("_voice_param"), &[0; 8]).is_err());
        assert!(parse_entry(0, Some("_voice_param"), b"\x01\0\0\0\xff\0").is_err());
        let mut wrong_masks = encode_voice(false, 2, 1, 4);
        // Corrupt the mask byte-length prefix (after 2 names, tag, count, adjustments).
        let mask_len_at = 4 + b"voice-0\0".len() + b"voice-1\0".len() + 4 + 4 + 4;
        wrong_masks[mask_len_at] = 0x03;
        assert!(parse_entry(0, Some("_voice_param"), &wrong_masks).is_err());

        let mut wrong_flags = encode_voice(false, 2, 1, 4);
        let flags_len_at = mask_len_at + 4 + 16;
        wrong_flags[flags_len_at] = 0x06;
        assert!(parse_entry(0, Some("_voice_param"), &wrong_flags).is_err());
    }

    /// The package-level reader discovers tables from the archive entry names
    /// and keeps unknown entries without turning them into errors or guesses.
    #[test]
    fn synthetic_param_package_reads_every_entry() {
        let mut movies = b"clip_one\0".to_vec();
        movies.push(0xf8);
        let cg = encode_cg(&[(&[10, 0xffff], &[0, 0])], &[&[1001]], &[(1, 0, &[0xffff, 2])]);
        let bytes = build_pak(&PakPlan {
            flags: 0x0000_0600,
            block_size: 512,
            id_start: 1,
            subdir: None,
            entries: vec![
                PakEntry::new("_char_volume", [1u32, 0].iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>()),
                PakEntry::new("_movie_adjust", movies),
                PakEntry::new("_cgmode", cg),
                PakEntry::new("_future_table", vec![0, 1, 2, 0xff]),
            ],
        });
        let pak = Pak::from_reader(Cursor::new(bytes.clone()), bytes.len() as u64).expect("fixture pak");
        let report = parse_package(&pak).expect("fixture scans");
        assert_eq!(report.errors(), 0);
        assert_eq!(report.tables.len(), 4);
        assert_eq!(
            report.tables.iter().map(|table| table.family).collect::<Vec<_>>(),
            vec![
                ParamFamily::CharVolume,
                ParamFamily::MovieAdjust,
                ParamFamily::CgMode,
                ParamFamily::Opaque,
            ]
        );
        assert_eq!(report.tables[3].raw, [0, 1, 2, 0xff]);
        assert_eq!(report.tables[3].unrecorded_fields, 4);
        assert_eq!(report.opaque_bytes(), 4);
        assert_eq!(
            report.unrecorded_fields(),
            2 + 2 + (4 + 2 + 1) + 4
        );
    }

    /// Global configuration/system files are discovered by their engine-named
    /// file names, kept verbatim and classified only by their leading magic.
    #[test]
    fn system_files_are_scanned_and_preserved_verbatim() {
        let root = std::env::temp_dir().join(format!(
            "shinki-emu-luca-param-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(root.join("win32")).expect("temp tree creates");
        fs::write(root.join("win32").join("config.dat"), b"SAVEDATA\x00\x01\x02")
            .expect("config.dat writes");
        fs::write(root.join("ignore.txt"), b"not a system file").expect("unrelated file writes");

        let scan = scan_system_files(&root).expect("temp root scans");
        fs::remove_dir_all(&root).expect("temp tree removes");
        assert_eq!(scan.files.len(), 1);
        assert_eq!(scan.files[0].relative, "win32/config.dat");
        assert_eq!(scan.files[0].kind, SystemFileKind::SavedataContainer);
        assert_eq!(scan.files[0].bytes, b"SAVEDATA\x00\x01\x02");
        assert_eq!(scan.files[0].unrecorded_fields, 11);
        assert!(scan.skipped.is_empty());
        assert!(scan_system_files(&root.join("missing")).is_err());
    }
}
