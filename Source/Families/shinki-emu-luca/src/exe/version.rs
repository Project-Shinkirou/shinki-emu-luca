//! `VS_VERSIONINFO` (resource type 16) parsing.
//!
//! Every block starts with three `u16` values, a NUL-terminated UTF-16 key, a
//! value aligned to four bytes and nested children after the value. String
//! values count their length in UTF-16 code units; the fixed part and the
//! `Translation` list count bytes, which is why the reader tracks both.

use crate::error::LucaError;

/// Signature of the `VS_FIXEDFILEINFO` value.
const FIXED_SIGNATURE: u32 = 0xFEEF_04BD;
/// Byte size of `VS_FIXEDFILEINFO`.
const FIXED_LEN: usize = 52;
/// Upper bound on one block key, in UTF-16 code units.
const MAX_KEY_CHARS: usize = 256;
/// Upper bound on blocks read from one version resource.
const MAX_BLOCKS: usize = 4096;

/// Fixed part of a version resource; versions are four `u16` components.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FixedFileInfo {
    pub file_version: [u16; 4],
    pub product_version: [u16; 4],
    pub flags_mask: u32,
    pub flags: u32,
    pub os: u32,
    pub file_type: u32,
    pub subtype: u32,
}

/// One language/code-page string table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionTable {
    /// Table key as written in the resource, normally `LLLLCCCC` in hex.
    pub key: String,
    /// Language identifier decoded from an eight-hex-digit key.
    pub language: Option<u16>,
    /// Code page decoded from an eight-hex-digit key.
    pub code_page: Option<u16>,
    pub strings: Vec<(String, String)>,
}

/// One `Translation` pair: language identifier and code page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Translation {
    pub language: u16,
    pub code_page: u16,
}

/// Decoded version resource.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct VersionInfo {
    pub fixed: Option<FixedFileInfo>,
    pub tables: Vec<VersionTable>,
    pub translations: Vec<Translation>,
}

impl VersionInfo {
    /// Parse a `VS_VERSION_INFO` resource payload.
    pub fn parse(bytes: &[u8]) -> Result<Self, LucaError> {
        let root = Block::read(bytes, 0, bytes.len())?;
        if root.key != "VS_VERSION_INFO" {
            return Err(LucaError::Invalid(format!(
                "version resource key is {:?} instead of VS_VERSION_INFO",
                root.key
            )));
        }
        let fixed = if root.value_len == 0 {
            None
        } else {
            Some(read_fixed(bytes, root.value_at, root.value_len, root.end)?)
        };
        let mut info = Self {
            fixed,
            tables: Vec::new(),
            translations: Vec::new(),
        };

        let mut blocks = 0usize;
        let mut at = next_block(bytes, root.children_start()?, root.end)?;
        while at + 6 <= root.end {
            let child = Block::read(bytes, at, root.end)?;
            match child.key.as_str() {
                "StringFileInfo" => parse_string_file_info(bytes, &child, &mut info.tables)?,
                "VarFileInfo" => parse_var_file_info(bytes, &child, &mut info.translations)?,
                _ => {}
            }
            blocks += 1;
            if blocks > MAX_BLOCKS {
                return Err(LucaError::Invalid(format!(
                    "version resource exceeds {MAX_BLOCKS} blocks"
                )));
            }
            let next = align4(bytes, child.end)?;
            if next <= at {
                return Err(LucaError::Invalid(
                    "version block does not advance".to_string(),
                ));
            }
            at = next;
        }
        Ok(info)
    }

    /// First string value stored under `key`, matched case-insensitively.
    pub fn string(&self, key: &str) -> Option<&str> {
        self.tables
            .iter()
            .flat_map(|table| table.strings.iter())
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| value.as_str())
    }
}

fn read_fixed(bytes: &[u8], at: usize, len: usize, end: usize) -> Result<FixedFileInfo, LucaError> {
    if len < FIXED_LEN {
        return Err(LucaError::Invalid(format!(
            "version fixed value is {len} bytes, expected {FIXED_LEN}"
        )));
    }
    let value = slice(bytes, at, FIXED_LEN, end)?;
    let word = |index: usize| -> u32 {
        let o = index * 4;
        u32::from_le_bytes([value[o], value[o + 1], value[o + 2], value[o + 3]])
    };
    let signature = word(0);
    if signature != FIXED_SIGNATURE {
        return Err(LucaError::Invalid(format!(
            "version fixed signature is {signature:#010x}, expected {FIXED_SIGNATURE:#010x}"
        )));
    }
    let file_ms = word(2);
    let file_ls = word(3);
    let product_ms = word(4);
    let product_ls = word(5);
    Ok(FixedFileInfo {
        file_version: [
            (file_ms >> 16) as u16,
            file_ms as u16,
            (file_ls >> 16) as u16,
            file_ls as u16,
        ],
        product_version: [
            (product_ms >> 16) as u16,
            product_ms as u16,
            (product_ls >> 16) as u16,
            product_ls as u16,
        ],
        flags_mask: word(6),
        flags: word(7),
        os: word(8),
        file_type: word(9),
        subtype: word(10),
    })
}

fn parse_string_file_info(
    bytes: &[u8],
    block: &Block,
    tables: &mut Vec<VersionTable>,
) -> Result<(), LucaError> {
    let mut blocks = 0usize;
    let start = next_block(bytes, block.value_end()?, block.end)?;
    let mut at = start;
    while at + 6 <= block.end {
        let table = Block::read(bytes, at, block.end)?;
        let (language, code_page) = language_code_page(&table.key);
        let mut strings = Vec::new();
        let mut inner = 0usize;
        let mut entry_at = next_block(bytes, table.value_end()?, table.end)?;
        while entry_at + 6 <= table.end {
            let entry = Block::read(bytes, entry_at, table.end)?;
            let value_bytes = if entry.value_type == 1 {
                entry.value_len.checked_mul(2).ok_or_else(|| {
                    LucaError::Invalid("version string length overflows".to_string())
                })?
            } else {
                entry.value_len
            };
            let value = decode_wide_string(bytes, entry.value_at, value_bytes, entry.end)?;
            strings.push((entry.key, value));
            inner += 1;
            if inner > MAX_BLOCKS {
                return Err(LucaError::Invalid(format!(
                    "version string table exceeds {MAX_BLOCKS} entries"
                )));
            }
            let next = align4(bytes, entry.end)?;
            if next <= entry_at {
                return Err(LucaError::Invalid(
                    "version string block does not advance".to_string(),
                ));
            }
            entry_at = next;
        }
        tables.push(VersionTable {
            key: table.key,
            language,
            code_page,
            strings,
        });
        blocks += 1;
        if blocks > MAX_BLOCKS {
            return Err(LucaError::Invalid(format!(
                "version string file info exceeds {MAX_BLOCKS} tables"
            )));
        }
        let next = align4(bytes, table.end)?;
        if next <= at {
            return Err(LucaError::Invalid(
                "version table block does not advance".to_string(),
            ));
        }
        at = next;
    }
    Ok(())
}

fn parse_var_file_info(
    bytes: &[u8],
    block: &Block,
    translations: &mut Vec<Translation>,
) -> Result<(), LucaError> {
    let mut blocks = 0usize;
    let start = next_block(bytes, block.value_end()?, block.end)?;
    let mut at = start;
    while at + 6 <= block.end {
        let child = Block::read(bytes, at, block.end)?;
        if child.key == "Translation" {
            let value = slice(bytes, child.value_at, child.value_len, child.end)?;
            if child.value_len % 4 != 0 {
                return Err(LucaError::Invalid(format!(
                    "version translation length {} is not a multiple of four",
                    child.value_len
                )));
            }
            for pair in value.as_chunks::<4>().0 {
                translations.push(Translation {
                    language: u16::from_le_bytes([pair[0], pair[1]]),
                    code_page: u16::from_le_bytes([pair[2], pair[3]]),
                });
            }
        }
        blocks += 1;
        if blocks > MAX_BLOCKS {
            return Err(LucaError::Invalid(format!(
                "version var file info exceeds {MAX_BLOCKS} entries"
            )));
        }
        let next = align4(bytes, child.end)?;
        if next <= at {
            return Err(LucaError::Invalid(
                "version var block does not advance".to_string(),
            ));
        }
        at = next;
    }
    Ok(())
}

fn decode_wide_string(
    bytes: &[u8],
    at: usize,
    value_bytes: usize,
    end: usize,
) -> Result<String, LucaError> {
    let raw = slice(bytes, at, value_bytes, end)?;
    if raw.len() % 2 != 0 {
        return Err(LucaError::Invalid(format!(
            "version string at {at:#x} has an odd byte length {}",
            raw.len()
        )));
    }
    let mut units = Vec::with_capacity(raw.len() / 2);
    for pair in raw.as_chunks::<2>().0 {
        units.push(u16::from_le_bytes(*pair));
    }
    if units.last() == Some(&0) {
        units.pop();
    }
    String::from_utf16(&units)
        .map_err(|_| LucaError::Invalid(format!("version string at {at:#x} is not UTF-16")))
}

fn language_code_page(key: &str) -> (Option<u16>, Option<u16>) {
    if key.len() != 8 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return (None, None);
    }
    let language = u16::from_str_radix(&key[..4], 16).ok();
    let code_page = u16::from_str_radix(&key[4..], 16).ok();
    (language, code_page)
}

struct Block {
    key: String,
    value_at: usize,
    value_len: usize,
    value_type: u16,
    end: usize,
}

impl Block {
    fn read(bytes: &[u8], at: usize, limit: usize) -> Result<Self, LucaError> {
        let header = slice(bytes, at, 6, limit)?;
        let len = u16::from_le_bytes([header[0], header[1]]) as usize;
        let value_len = u16::from_le_bytes([header[2], header[3]]) as usize;
        let value_type = u16::from_le_bytes([header[4], header[5]]);
        if len < 6 {
            return Err(LucaError::Invalid(format!(
                "version block at {at:#x} has length {len}"
            )));
        }
        let end = at
            .checked_add(len)
            .ok_or_else(|| LucaError::Invalid("version block length overflows".to_string()))?;
        if end > limit {
            return Err(LucaError::Invalid(format!(
                "version block at {at:#x} of {len} bytes passes its parent end {limit:#x}"
            )));
        }
        let mut cursor = at + 6;
        let mut units = Vec::new();
        loop {
            let pair = slice(bytes, cursor, 2, end)?;
            cursor += 2;
            let unit = u16::from_le_bytes([pair[0], pair[1]]);
            if unit == 0 {
                break;
            }
            units.push(unit);
            if units.len() > MAX_KEY_CHARS {
                return Err(LucaError::Invalid(format!(
                    "version key at {at:#x} exceeds {MAX_KEY_CHARS} characters"
                )));
            }
        }
        let key = String::from_utf16(&units)
            .map_err(|_| LucaError::Invalid(format!("version key at {at:#x} is not UTF-16")))?;
        let value_at = align4(bytes, cursor)?;
        Ok(Self {
            key,
            value_at,
            value_len,
            value_type,
            end,
        })
    }

    /// Byte right after the value, taken as a byte count.
    fn value_end(&self) -> Result<usize, LucaError> {
        let end = self.value_at.checked_add(self.value_len).ok_or_else(|| {
            LucaError::Invalid("version value length overflows".to_string())
        })?;
        if end > self.end {
            return Err(LucaError::Invalid(format!(
                "version value at {:#x} of {} bytes passes block end {:#x}",
                self.value_at, self.value_len, self.end
            )));
        }
        Ok(end)
    }

    /// Where nested children of a block begin.
    fn children_start(&self) -> Result<usize, LucaError> {
        match self.value_len {
            0 => Ok(align4_bytes(self.value_at)),
            _ => Ok(align4_bytes(self.value_end()?)),
        }
    }
}

fn next_block(bytes: &[u8], end: usize, limit: usize) -> Result<usize, LucaError> {
    let next = align4(bytes, end)?;
    if next > limit {
        return Err(LucaError::Invalid(format!(
            "version block ends at {next:#x}, past {limit:#x}"
        )));
    }
    Ok(next)
}

fn align4_bytes(at: usize) -> usize {
    (at + 3) & !3
}

fn align4(bytes: &[u8], at: usize) -> Result<usize, LucaError> {
    let aligned = align4_bytes(at);
    if aligned > bytes.len() {
        return Err(LucaError::Invalid(format!(
            "alignment of {at:#x} passes the resource end"
        )));
    }
    Ok(aligned)
}

fn slice(bytes: &[u8], at: usize, len: usize, limit: usize) -> Result<&[u8], LucaError> {
    let end = at
        .checked_add(len)
        .ok_or_else(|| LucaError::Invalid("version field range overflows".to_string()))?;
    if end > limit || end > bytes.len() {
        return Err(LucaError::Invalid(format!(
            "version field at {at:#x} of {len} bytes is out of bounds"
        )));
    }
    bytes
        .get(at..end)
        .ok_or_else(|| LucaError::Invalid(format!("version field at {at:#x} is missing")))
}
