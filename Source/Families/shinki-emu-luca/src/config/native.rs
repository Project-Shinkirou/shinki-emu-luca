//! Native engine configuration container (`config.dat` / `config2.dat`).
//!
//! The observed container is a sequence of `[u32 payload_len][tag\0][payload]`
//! blocks optionally followed by opaque trailing bytes. The payload fields of
//! the engine's own blocks are not interpreted; they stay byte-for-byte. The
//! core's own settings travel in a block tagged [`CORE_SETTINGS_TAG`] whose
//! payload is the same `key=value` text as [`super::GlobalConfig::write_text`].

use crate::config::{ConfigIssue, GlobalConfig};
use crate::save::native::NativeVariant;

/// Upper bound on a native configuration file read into memory.
pub const MAX_NATIVE_CONFIG_BYTES: usize = 16 * 1024 * 1024;
/// Longest accepted block tag.
pub const MAX_NATIVE_CONFIG_TAG_LEN: usize = 64;
/// Largest number of leading tagged blocks accepted.
pub const MAX_NATIVE_CONFIG_BLOCKS: usize = 64;
/// Tag of the block holding the core's own `key=value` settings.
pub const CORE_SETTINGS_TAG: &str = "luca";

/// One tagged length-prefixed payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeConfigBlock {
    pub tag: String,
    pub payload: Vec<u8>,
}

/// Parsed native configuration document.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NativeConfigDocument {
    pub blocks: Vec<NativeConfigBlock>,
    /// Bytes after the last parsed block, kept verbatim.
    pub trailing: Vec<u8>,
}

/// Reason a native configuration document was rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeConfigIssue {
    pub message: String,
}

impl NativeConfigIssue {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for NativeConfigIssue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

/// Parse a native configuration document, preserving all blocks and trailing
/// bytes. The first block must be well formed; later bytes that do not form a
/// valid block are kept as opaque trailing data.
pub fn parse(bytes: &[u8]) -> Result<NativeConfigDocument, NativeConfigIssue> {
    if bytes.is_empty() {
        return Err(NativeConfigIssue::new("native configuration is empty"));
    }
    if bytes.len() > MAX_NATIVE_CONFIG_BYTES {
        return Err(NativeConfigIssue::new(
            "native configuration exceeds the size bound",
        ));
    }
    let mut document = NativeConfigDocument::default();
    let mut at = 0usize;
    while at < bytes.len() {
        match parse_block(bytes, at) {
            Ok((block, end)) => {
                document.blocks.push(block);
                at = end;
                if document.blocks.len() >= MAX_NATIVE_CONFIG_BLOCKS {
                    if at < bytes.len() {
                        document.trailing = bytes[at..].to_vec();
                    }
                    break;
                }
            }
            Err(error) => {
                if document.blocks.is_empty() {
                    return Err(error);
                }
                document.trailing = bytes[at..].to_vec();
                break;
            }
        }
    }
    Ok(document)
}

fn parse_block(bytes: &[u8], at: usize) -> Result<(NativeConfigBlock, usize), NativeConfigIssue> {
    let header = at
        .checked_add(4)
        .ok_or_else(|| NativeConfigIssue::new("configuration offset overflow"))?;
    let header_bytes = bytes
        .get(at..header)
        .ok_or_else(|| NativeConfigIssue::new("truncated configuration block length"))?;
    let declared = u32::from_le_bytes([
        header_bytes[0],
        header_bytes[1],
        header_bytes[2],
        header_bytes[3],
    ]) as usize;
    if declared > MAX_NATIVE_CONFIG_BYTES {
        return Err(NativeConfigIssue::new(
            "configuration block length exceeds the size bound",
        ));
    }
    let tag_start = header;
    let scan_limit = bytes
        .len()
        .min(tag_start.saturating_add(MAX_NATIVE_CONFIG_TAG_LEN + 1));
    let mut cursor = tag_start;
    let mut tag_end = None;
    while cursor < scan_limit {
        if bytes[cursor] == 0 {
            tag_end = Some(cursor);
            break;
        }
        cursor += 1;
    }
    let tag_end =
        tag_end.ok_or_else(|| NativeConfigIssue::new("configuration tag is not terminated"))?;
    let tag_bytes = bytes
        .get(tag_start..tag_end)
        .ok_or_else(|| NativeConfigIssue::new("configuration tag is out of range"))?;
    if tag_bytes.is_empty() {
        return Err(NativeConfigIssue::new("configuration tag is empty"));
    }
    if !tag_bytes.iter().all(|byte| (0x20..=0x7e).contains(byte)) {
        return Err(NativeConfigIssue::new(
            "configuration tag is not printable ASCII",
        ));
    }
    let tag = String::from_utf8(tag_bytes.to_vec())
        .map_err(|_| NativeConfigIssue::new("configuration tag is not ASCII"))?;
    let payload_start = tag_end
        .checked_add(1)
        .ok_or_else(|| NativeConfigIssue::new("configuration payload offset overflow"))?;
    let payload_end = payload_start
        .checked_add(declared)
        .ok_or_else(|| NativeConfigIssue::new("configuration payload end overflow"))?;
    let payload = bytes
        .get(payload_start..payload_end)
        .ok_or_else(|| NativeConfigIssue::new("configuration payload is truncated"))?
        .to_vec();
    Ok((NativeConfigBlock { tag, payload }, payload_end))
}

impl NativeConfigDocument {
    /// A fresh document holding only a core settings block.
    pub fn from_core_settings(config: &GlobalConfig) -> Result<Self, NativeConfigIssue> {
        let mut document = Self::default();
        document.blocks.push(NativeConfigBlock {
            tag: CORE_SETTINGS_TAG.to_string(),
            payload: config.write_text().into_bytes(),
        });
        Ok(document)
    }

    /// Serialize the document back to its native byte layout.
    pub fn serialize(&self) -> Result<Vec<u8>, NativeConfigIssue> {
        let mut out = Vec::new();
        for block in &self.blocks {
            if block.tag.is_empty()
                || block.tag.len() > MAX_NATIVE_CONFIG_TAG_LEN
                || !block.tag.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
            {
                return Err(NativeConfigIssue::new(
                    "configuration block tag is not valid printable ASCII",
                ));
            }
            let length = u32::try_from(block.payload.len())
                .map_err(|_| NativeConfigIssue::new("configuration payload is too large"))?;
            out.extend_from_slice(&length.to_le_bytes());
            out.extend_from_slice(block.tag.as_bytes());
            out.push(0);
            out.extend_from_slice(&block.payload);
            if out.len() > MAX_NATIVE_CONFIG_BYTES {
                return Err(NativeConfigIssue::new(
                    "native configuration exceeds the size bound",
                ));
            }
        }
        out.extend_from_slice(&self.trailing);
        if out.len() > MAX_NATIVE_CONFIG_BYTES {
            return Err(NativeConfigIssue::new(
                "native configuration exceeds the size bound",
            ));
        }
        Ok(out)
    }

    pub fn block(&self, tag: &str) -> Option<&NativeConfigBlock> {
        self.blocks.iter().find(|block| block.tag == tag)
    }

    pub fn block_mut(&mut self, tag: &str) -> Option<&mut NativeConfigBlock> {
        self.blocks.iter_mut().find(|block| block.tag == tag)
    }

    /// Replace an existing block payload in place, preserving every other
    /// block and the trailing bytes. Returns `false` when the tag is absent;
    /// unknown tags are never invented.
    pub fn set_block_payload(&mut self, tag: &str, payload: Vec<u8>) -> bool {
        match self.block_mut(tag) {
            Some(block) => {
                block.payload = payload;
                true
            }
            None => false,
        }
    }

    /// Read the engine's native screen-mode field without touching any other
    /// payload byte.
    ///
    /// Variant A stores a six-byte record in the `config2` block
    /// (`[u8, screen_mode, u8, i16, u8]`); offset 1 is the persisted screen
    /// mode (0 = windowed, 1 = fullscreen). Variant B keeps a legacy
    /// empty-tag block in the trailing bytes of `config.dat`; its payload is
    /// seven bytes and offset 0 is the same screen-mode flag. Unknown or
    /// differently shaped layouts remain untouched.
    pub fn read_native_screen_mode(
        &self,
        variant: NativeVariant,
    ) -> Result<Option<bool>, NativeConfigIssue> {
        match variant {
            NativeVariant::Xxh64 => {
                let Some(block) = self.block("config2") else {
                    return Ok(None);
                };
                if block.payload.len() != 6 {
                    return Err(NativeConfigIssue::new(
                        "config2 screen-mode record must be 6 bytes",
                    ));
                }
                decode_screen_mode(block.payload[1])
            }
            NativeVariant::Md5 => {
                if !self.blocks.iter().any(|block| block.tag == "config") {
                    return Ok(None);
                }
                let Some((payload, _)) = parse_empty_tag_record(&self.trailing) else {
                    return Ok(None);
                };
                if payload.len() != 7 {
                    return Err(NativeConfigIssue::new(
                        "config screen-mode record must be 7 bytes",
                    ));
                }
                decode_screen_mode(payload[0])
            }
        }
    }

    /// Persist the verified screen-mode byte in the native layout, preserving
    /// every other byte. Returns `false` when the expected record is absent
    /// or has an unexpected shape; unknown layouts are never rewritten.
    pub fn write_native_screen_mode(
        &mut self,
        variant: NativeVariant,
        fullscreen: bool,
    ) -> Result<bool, NativeConfigIssue> {
        let byte = u8::from(fullscreen);
        match variant {
            NativeVariant::Xxh64 => {
                let Some(block) = self.block_mut("config2") else {
                    return Ok(false);
                };
                if block.payload.len() != 6 {
                    return Err(NativeConfigIssue::new(
                        "config2 screen-mode record must be 6 bytes",
                    ));
                }
                block.payload[1] = byte;
                Ok(true)
            }
            NativeVariant::Md5 => {
                if !self.blocks.iter().any(|block| block.tag == "config") {
                    return Ok(false);
                }
                let Some((_, end)) = parse_empty_tag_record(&self.trailing) else {
                    return Ok(false);
                };
                let len = self.trailing.get(0..4).ok_or_else(|| {
                    NativeConfigIssue::new("config trailing block is truncated")
                })?;
                let declared = u32::from_le_bytes([len[0], len[1], len[2], len[3]]) as usize;
                if declared != 7 || end != 5 + declared {
                    return Ok(false);
                }
                self.trailing[5] = byte;
                Ok(true)
            }
        }
    }

    /// Read the core's `key=value` settings when its block is present.
    pub fn read_core_settings(
        &self,
        config: &mut GlobalConfig,
    ) -> Result<Vec<ConfigIssue>, NativeConfigIssue> {
        let Some(block) = self.block(CORE_SETTINGS_TAG) else {
            return Ok(Vec::new());
        };
        let text = std::str::from_utf8(&block.payload)
            .map_err(|_| NativeConfigIssue::new("core settings block is not UTF-8"))?;
        Ok(config.read_text(text))
    }

    /// Write the core's settings into its own block. Existing engine blocks
    /// and trailing bytes stay untouched. Returns `false` without modifying
    /// the document when the core block is absent.
    pub fn write_core_settings(
        &mut self,
        config: &GlobalConfig,
    ) -> Result<bool, NativeConfigIssue> {
        let Some(block) = self.block_mut(CORE_SETTINGS_TAG) else {
            return Ok(false);
        };
        block.payload = config.write_text().into_bytes();
        Ok(true)
    }
}

fn decode_screen_mode(byte: u8) -> Result<Option<bool>, NativeConfigIssue> {
    match byte {
        0 => Ok(Some(false)),
        1 => Ok(Some(true)),
        _ => Err(NativeConfigIssue::new(
            "screen-mode byte is not 0 or 1",
        )),
    }
}

/// Parse one legacy block whose tag is empty (`[len][0][payload]`). Such a
/// block is intentionally not part of the main block list and stays in
/// `trailing` verbatim.
fn parse_empty_tag_record(bytes: &[u8]) -> Option<(&[u8], usize)> {
    let header = bytes.get(0..4)?;
    let declared = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if declared > MAX_NATIVE_CONFIG_BYTES || bytes.get(4) != Some(&0) {
        return None;
    }
    let payload_start = 5usize;
    let payload_end = payload_start.checked_add(declared)?;
    let payload = bytes.get(payload_start..payload_end)?;
    Some((payload, payload_end))
}

/// Standalone helper used by probes and tests.
pub fn roundtrip(bytes: &[u8]) -> Result<Vec<u8>, NativeConfigIssue> {
    parse(bytes)?.serialize()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(tag: &str, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(tag.as_bytes());
        out.push(0);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn native_config_parses_blocks_and_preserves_trailing_bytes() {
        let mut bytes = block("config", &[0x09, 0x01, 0x00, 0x00, 0x20]);
        bytes.extend_from_slice(&block("config2", &[0x00, 0x01]));
        bytes.extend_from_slice(&[0x07, 0x00, 0x00, 0x00, 0xde, 0xad, 0xbe, 0xef]);
        let document = parse(&bytes).expect("document parses");
        assert_eq!(document.blocks.len(), 2);
        assert_eq!(document.blocks[0].tag, "config");
        assert_eq!(document.blocks[0].payload, vec![0x09, 0x01, 0x00, 0x00, 0x20]);
        assert_eq!(document.blocks[1].tag, "config2");
        assert_eq!(document.blocks[1].payload, vec![0x00, 0x01]);
        assert_eq!(document.trailing, vec![0x07, 0x00, 0x00, 0x00, 0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(document.serialize().expect("serialize"), bytes);
    }

    #[test]
    fn native_config_rejects_truncated_and_corrupt_blocks() {
        assert!(parse(&[]).is_err());
        assert!(parse(&[1, 0, 0, 0, b'x', 0]).is_err(), "declared payload exceeds the buffer");
        assert!(parse(&[1, 0, 0, 0, 0]).is_err(), "empty tag");
        assert!(parse(&[1, 0, 0, 0, b'x']).is_err(), "unterminated tag");
        assert!(parse(&[0xff, 0xff, 0xff, 0xff, b'x', 0]).is_err(), "oversized block");
        let mut bytes = block("config", &[1, 2, 3]);
        bytes.extend_from_slice(&[0x00, 0x00]);
        let document = parse(&bytes).expect("trailing garbage is preserved");
        assert_eq!(document.blocks.len(), 1);
        assert_eq!(document.trailing, vec![0x00, 0x00]);
        assert_eq!(document.serialize().expect("serialize"), bytes);
    }

    #[test]
    fn native_screen_mode_reads_variant_a_config2_without_mutating_bytes() {
        let payload = [0x11, 0x01, 0x22, 0x33, 0x44, 0x55];
        let bytes = block("config2", &payload);
        let document = parse(&bytes).expect("document parses");
        assert_eq!(
            document
                .read_native_screen_mode(NativeVariant::Xxh64)
                .expect("variant A screen mode reads"),
            Some(true)
        );
        assert_eq!(
            document
                .read_native_screen_mode(NativeVariant::Md5)
                .expect("variant B layout stays opaque"),
            None
        );
        assert_eq!(document.blocks[0].payload, payload);
        assert_eq!(document.serialize().expect("serialize"), bytes);
    }

    #[test]
    fn native_screen_mode_reads_variant_b_legacy_trailing_record() {
        let mut bytes = block("config", &[0x09, 0x01, 0x00]);
        bytes.extend_from_slice(&[7, 0, 0, 0, 0, 1, 1, 0, 0, 0, 1, 1]);
        bytes.extend_from_slice(&[0x00, 0x00, 0x00, b't', b'a', b's', b'k']);
        let document = parse(&bytes).expect("document parses");
        assert_eq!(document.blocks.len(), 1);
        assert_eq!(document.trailing.len(), 19);
        assert_eq!(
            document
                .read_native_screen_mode(NativeVariant::Md5)
                .expect("variant B screen mode reads"),
            Some(true)
        );
        assert_eq!(
            document
                .read_native_screen_mode(NativeVariant::Xxh64)
                .expect("variant A requires config2"),
            None
        );
        assert_eq!(document.serialize().expect("serialize"), bytes);
    }

    #[test]
    fn native_screen_mode_rejects_variant_b_unknown_mode() {
        let mut bytes = block("config", &[0x09, 0x01, 0x00]);
        bytes.extend_from_slice(&[7, 0, 0, 0, 0, 2, 1, 0, 0, 0, 1, 1]);
        let document = parse(&bytes).expect("document parses");
        assert!(document
            .read_native_screen_mode(NativeVariant::Md5)
            .is_err());
    }

    #[test]
    fn native_screen_mode_write_preserves_other_bytes_for_both_variants() {
        let mut a = parse(&block("config2", &[0x11, 0x01, 0x22, 0x33, 0x44, 0x55]))
            .expect("A config2 parses");
        assert!(a
            .write_native_screen_mode(NativeVariant::Xxh64, false)
            .expect("A screen mode writes"));
        assert_eq!(
            a.blocks[0].payload,
            vec![0x11, 0x00, 0x22, 0x33, 0x44, 0x55]
        );
        assert_eq!(
            a.read_native_screen_mode(NativeVariant::Xxh64)
                .expect("A screen mode reads"),
            Some(false)
        );

        let mut bytes = block("config", &[0x09, 0x01, 0x00]);
        bytes.extend_from_slice(&[7, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 1]);
        bytes.extend_from_slice(&[0xaa, 0xbb, 0xcc]);
        let mut b = parse(&bytes).expect("B config parses");
        assert!(b
            .write_native_screen_mode(NativeVariant::Md5, true)
            .expect("B screen mode writes"));
        assert_eq!(
            b.read_native_screen_mode(NativeVariant::Md5)
                .expect("B screen mode reads"),
            Some(true)
        );
        let written = b.serialize().expect("B serializes");
        assert_eq!(&written[written.len() - 3..], &[0xaa, 0xbb, 0xcc]);
        assert_eq!(written[14 + 5], 1);
        assert_eq!(&written[20..26], &[1, 0, 0, 0, 1, 1]);
    }

    #[test]
    fn native_screen_mode_rejects_unknown_mode_and_bad_length() {
        let bad_mode = block("config2", &[0x11, 0x02, 0x22, 0x33, 0x44, 0x55]);
        let document = parse(&bad_mode).expect("document parses");
        assert!(document
            .read_native_screen_mode(NativeVariant::Xxh64)
            .is_err());
        let bad_len = block("config2", &[0x11, 0x01, 0x22]);
        let document = parse(&bad_len).expect("document parses");
        assert!(document
            .read_native_screen_mode(NativeVariant::Xxh64)
            .is_err());
    }

    #[test]
    fn options_roundtrip_preserves_unknown_fields() {
        let original = GlobalConfig::with_frame(1280, 720);
        let mut document = NativeConfigDocument::default();
        document.blocks.push(NativeConfigBlock {
            tag: "config".to_string(),
            payload: vec![0x09, 0x01, 0x00, 0x00, 0xaa, 0xbb, 0xcc],
        });
        document.blocks.push(NativeConfigBlock {
            tag: CORE_SETTINGS_TAG.to_string(),
            payload: original.write_text().into_bytes(),
        });
        document.trailing = vec![0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00];
        let bytes = document.serialize().expect("baseline document serializes");

        let mut loaded = parse(&bytes).expect("document parses");
        let mut config = GlobalConfig::with_frame(640, 360);
        let mut issues = Vec::new();
        issues.extend(
            loaded
                .read_core_settings(&mut config)
                .expect("core block is UTF-8"),
        );
        assert!(issues.is_empty());
        assert_eq!(config.text.reveal_micros, original.text.reveal_micros);
        assert_eq!(config.audio, original.audio);

        config.text.reveal_micros = 12_000;
        config.audio.bgm = 40;
        config.read_text("unknown.field=kept\n");
        assert!(loaded.write_core_settings(&config).expect("core block exists"));

        let written = loaded.serialize().expect("written document serializes");
        let reread = parse(&written).expect("written document parses");
        assert_eq!(reread.blocks[0].tag, "config");
        assert_eq!(
            reread.blocks[0].payload,
            vec![0x09, 0x01, 0x00, 0x00, 0xaa, 0xbb, 0xcc],
            "engine block payload is untouched"
        );
        assert_eq!(
            reread.trailing, document.trailing,
            "unknown trailing bytes are preserved verbatim"
        );
        let mut applied = GlobalConfig::with_frame(1280, 720);
        assert!(reread
            .read_core_settings(&mut applied)
            .expect("core block reads")
            .is_empty());
        assert_eq!(applied.text.reveal_micros, 12_000);
        assert_eq!(applied.audio.bgm, 40);
        assert_eq!(applied.extra.get("unknown.field").map(String::as_str), Some("kept"));
        assert_eq!(
            written.len(),
            bytes.len() + (config.write_text().len() - original.write_text().len()),
            "only the core block payload length changes"
        );
    }
}
