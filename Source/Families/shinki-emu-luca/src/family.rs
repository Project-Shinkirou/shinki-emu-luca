//! Runtime descriptor, configuration fields and read-only root probing.
//!
//! The descriptor is the Rust-side source of truth for the ABI `describe`
//! callback: identity, formats, capabilities and the typed startup
//! configuration. Probing only inspects package headers; it never parses
//! entries, names or payloads.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use shinki_emu_sdk::runtime::{
    ConfigField, ConfigKind, ConfigValue, MAX_CONFIG_TEXT_BYTES, RuntimeCapability,
    RuntimeDescriptor,
};

use crate::error::LucaError;
use crate::pak::{HEADER_LEN, INDEX_STRIDE, PakHeader};

/// Engine family ID shared with the host detection table.
pub const FAMILY_ID: &str = "luca-system";
/// Plugin ID of this native core.
pub const PLUGIN_ID: &str = "shinki.emu.luca";
/// The single format recognised by probing and opening.
pub const FORMAT: &str = "luca-system.pak";
/// Configuration field: resource root used instead of automatic detection.
pub const SCRIPT_ROOT: &str = "script_root";
/// Configuration field: directory for save files.
pub const SAVE_ROOT: &str = "save_root";
/// Configuration field: allow the bundled CJK font fallback.
pub const FONT_FALLBACK: &str = "font_fallback";
/// Configuration field: skip movie decoding and keep a placeholder.
pub const SKIP_MOVIE: &str = "skip_movie";
/// Configuration field selecting the audio output used by headless runs.
pub const HEADLESS_AUDIO_DEVICE: &str = "headless_audio_device";
/// Audio device choice: the system default output device.
pub const AUDIO_DEVICE_NATIVE: &str = "native";
/// Audio device choice: the paced SDK null endpoint for headless runs.
pub const AUDIO_DEVICE_NULL: &str = "nullaudiodevice";

/// Deepest package search below the candidate resource root.
const MAX_SCAN_DEPTH: usize = 4;
/// Entries visited during one probe.
const MAX_SCAN_ENTRIES: usize = 4096;
/// Package headers inspected during one probe.
const MAX_SCAN_FILES: usize = 1024;
/// Longest game ID reported by probing.
const MAX_GAME_ID_BYTES: usize = 256;

/// Result of a successful directory probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeReport {
    /// Opaque provider-defined identifier derived from the game directory.
    pub game_id: String,
    /// Declared format, always [`FORMAT`].
    pub format: &'static str,
    /// Confidence in ten-thousandths.
    pub confidence_permyriad: u32,
}

/// Descriptor returned by the `describe` callback.
///
/// Capabilities declare CPU surfaces and 48 kHz stereo PCM audio; formats and
/// configuration mirror the manifest in `.shinki/runtime.json`.
pub fn descriptor() -> RuntimeDescriptor {
    RuntimeDescriptor {
        family_id: FAMILY_ID.to_string(),
        plugin_id: PLUGIN_ID.to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        capabilities: vec![RuntimeCapability::CpuFrame, RuntimeCapability::PcmAudio],
        supported_formats: vec![FORMAT.to_string()],
        configuration: config_fields(),
    }
}

/// Typed startup configuration fields in schema order.
///
/// `script_root` empty selects automatic discovery below the game directory;
/// `save_root` empty selects the host-provided persistent directory.
pub fn config_fields() -> Vec<ConfigField> {
    let path_limit = MAX_CONFIG_TEXT_BYTES as u32;
    vec![
        ConfigField {
            id: SCRIPT_ROOT.to_string(),
            label: "Script root".to_string(),
            group: "Directories".to_string(),
            kind: ConfigKind::String {
                max_bytes: path_limit,
            },
            default: ConfigValue::String(String::new()),
        },
        ConfigField {
            id: SAVE_ROOT.to_string(),
            label: "Save root".to_string(),
            group: "Directories".to_string(),
            kind: ConfigKind::String {
                max_bytes: path_limit,
            },
            default: ConfigValue::String(String::new()),
        },
        ConfigField {
            id: FONT_FALLBACK.to_string(),
            label: "Font fallback".to_string(),
            group: "Rendering".to_string(),
            kind: ConfigKind::Bool,
            default: ConfigValue::Bool(true),
        },
        ConfigField {
            id: SKIP_MOVIE.to_string(),
            label: "Skip movies".to_string(),
            group: "Rendering".to_string(),
            kind: ConfigKind::Bool,
            default: ConfigValue::Bool(false),
        },
        ConfigField {
            id: HEADLESS_AUDIO_DEVICE.to_string(),
            label: "Headless audio device".to_string(),
            group: "Audio".to_string(),
            kind: ConfigKind::Enum {
                choices: vec![
                    AUDIO_DEVICE_NATIVE.to_string(),
                    AUDIO_DEVICE_NULL.to_string(),
                ],
            },
            default: ConfigValue::Enum(AUDIO_DEVICE_NATIVE.to_string()),
        },
    ]
}

/// Examine a game directory by reading only the 36-byte headers of package
/// files. Returns `Ok(None)` when no structurally valid package is present.
pub fn probe(root: &Path) -> Result<Option<ProbeReport>, LucaError> {
    if !root.is_dir() {
        return Ok(None);
    }
    let files = root.join("files");
    let start = if files.is_dir() { files } else { root.to_path_buf() };
    let mut candidates = Vec::new();
    let mut budget = ScanBudget::default();
    collect_candidates(&start, 0, &mut budget, &mut candidates);
    candidates.sort();
    for path in candidates {
        if inspect_pak(&path).is_ok() {
            return Ok(Some(ProbeReport {
                game_id: game_id(root),
                format: FORMAT,
                confidence_permyriad: 10_000,
            }));
        }
    }
    Ok(None)
}

#[derive(Default)]
struct ScanBudget {
    entries: usize,
    files: usize,
}

fn collect_candidates(
    directory: &Path,
    depth: usize,
    budget: &mut ScanBudget,
    out: &mut Vec<PathBuf>,
) {
    if depth > MAX_SCAN_DEPTH
        || budget.entries >= MAX_SCAN_ENTRIES
        || budget.files >= MAX_SCAN_FILES
    {
        return;
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries {
        if budget.entries >= MAX_SCAN_ENTRIES || budget.files >= MAX_SCAN_FILES {
            break;
        }
        let Ok(entry) = entry else {
            continue;
        };
        budget.entries += 1;
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() {
            continue;
        }
        let path = entry.path();
        if kind.is_dir() {
            collect_candidates(&path, depth + 1, budget, out);
        } else if kind.is_file() && has_pak_extension(&path) {
            budget.files += 1;
            out.push(path);
        }
    }
}

fn has_pak_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pak"))
}

fn game_id(root: &Path) -> String {
    let name = root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(FAMILY_ID);
    let mut end = name.len().min(MAX_GAME_ID_BYTES);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name[..end].to_string()
}

/// Read a package header without touching the index or payload.
fn inspect_pak(path: &Path) -> Result<(), LucaError> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    if length < HEADER_LEN as u64 {
        return Err(LucaError::Invalid(format!(
            "package header needs {HEADER_LEN} bytes, got {length}"
        )));
    }
    let mut bytes = [0u8; HEADER_LEN];
    file.read_exact(&mut bytes)?;
    let header = PakHeader::parse(&bytes)?;
    validate_pak_header(&header, length)
}

/// Structural header checks shared by probing and detection: the pre-data word
/// count must be recorded, the block unit non-zero, the index inside the file,
/// and the payload offset consistent with the index and name table.
fn validate_pak_header(header: &PakHeader, file_length: u64) -> Result<(), LucaError> {
    let pre = header
        .pre_count()
        .ok_or_else(|| LucaError::Invalid("unrecorded pre-data word count".to_string()))?;
    if header.block_size == 0 {
        return Err(LucaError::Invalid("block size is zero".to_string()));
    }
    if header.entry_count == 0 {
        return Err(LucaError::Invalid("package lists no entries".to_string()));
    }
    let index_offset = HEADER_LEN + pre as usize * 4;
    let index_length = (header.entry_count as usize)
        .checked_mul(INDEX_STRIDE)
        .ok_or_else(|| LucaError::Invalid("entry index length overflows".to_string()))?;
    let index_end = index_offset
        .checked_add(index_length)
        .ok_or_else(|| LucaError::Invalid("entry index end overflows".to_string()))?;
    let index_end = u64::try_from(index_end)
        .map_err(|_| LucaError::Invalid("entry index end overflows".to_string()))?;
    if index_end > file_length {
        return Err(LucaError::Invalid(
            "entry index ends past the file".to_string(),
        ));
    }
    let data_offset = u64::from(header.data_offset);
    if data_offset < index_end {
        return Err(LucaError::Invalid(
            "payload offset precedes the entry index".to_string(),
        ));
    }
    if data_offset > file_length {
        return Err(LucaError::Invalid(
            "payload offset is past the file".to_string(),
        ));
    }
    if header.subdir_offset != 0 {
        let subdir_offset = u64::from(header.subdir_offset);
        if subdir_offset < index_end || subdir_offset >= data_offset {
            return Err(LucaError::Invalid(
                "subdirectory offset is outside the name table region".to_string(),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    use serde_json::Value;

    use super::*;
    use crate::fixtures::{PakEntry, PakPlan, build_pak};

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "luca-family-{}-{}-{tag}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("temp root");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn write(&self, relative: &str, bytes: &[u8]) {
            let path = self.0.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("temp parent");
            }
            fs::write(path, bytes).expect("temp file");
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn package() -> Vec<u8> {
        build_pak(&PakPlan {
            flags: 0x080b_0601,
            block_size: 256,
            id_start: 0,
            subdir: Some("script".to_string()),
            entries: vec![PakEntry::new("entry0".to_string(), vec![1, 2, 3, 4])],
        })
    }

    /// The Rust descriptor must match the plugin manifest and declare the
    /// configuration defaults fixed by the plan.
    #[test]
    fn descriptor_matches_manifest() {
        let descriptor = descriptor();
        descriptor.validate().expect("descriptor is valid");
        assert_eq!(descriptor.family_id, "luca-system");
        assert_eq!(descriptor.plugin_id, "shinki.emu.luca");
        assert_eq!(descriptor.supported_formats, ["luca-system.pak"]);
        assert_eq!(
            descriptor.capabilities,
            [RuntimeCapability::CpuFrame, RuntimeCapability::PcmAudio]
        );

        let manifest_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.shinki/runtime.json");
        let manifest: Value = serde_json::from_str(
            &fs::read_to_string(&manifest_path).expect("manifest is readable"),
        )
        .expect("manifest is JSON");
        let implementations = manifest
            .get("implementations")
            .and_then(Value::as_array)
            .expect("manifest lists implementations");
        assert!(
            implementations.iter().any(|item| {
                item.get("plugin_id").and_then(Value::as_str)
                    == Some(descriptor.plugin_id.as_str())
                    && item.get("family_id").and_then(Value::as_str)
                        == Some(descriptor.family_id.as_str())
            }),
            "manifest must declare this plugin and family"
        );
    }

    #[test]
    fn config_fields_declare_documented_defaults() {
        let fields = config_fields();
        let ids: Vec<&str> = fields.iter().map(|field| field.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "script_root",
                "save_root",
                "font_fallback",
                "skip_movie",
                "headless_audio_device"
            ]
        );
        for field in &fields[..2] {
            assert_eq!(field.default, ConfigValue::String(String::new()));
            assert!(matches!(field.kind, ConfigKind::String { .. }));
        }
        assert_eq!(fields[2].default, ConfigValue::Bool(true));
        assert_eq!(fields[2].kind, ConfigKind::Bool);
        assert_eq!(fields[3].default, ConfigValue::Bool(false));
        assert_eq!(fields[3].kind, ConfigKind::Bool);
        assert_eq!(
            fields[4].default,
            ConfigValue::Enum("native".to_string())
        );
        assert_eq!(
            fields[4].kind,
            ConfigKind::Enum {
                choices: vec!["native".to_string(), "nullaudiodevice".to_string()],
            }
        );
    }

    #[test]
    fn probe_accepts_a_structurally_valid_package() {
        let root = TempRoot::new("valid");
        root.write("files/script/SCRIPT.PAK", &package());

        let report = probe(root.path())
            .expect("probe succeeds")
            .expect("valid package matches");
        assert_eq!(report.format, FORMAT);
        assert_eq!(report.confidence_permyriad, 10_000);
        assert!(report.game_id.starts_with("luca-family-"));
    }

    #[test]
    fn probe_rejects_truncated_pak() {
        let valid = package();

        let short = TempRoot::new("short");
        short.write("files/script/SCRIPT.PAK", &valid[..HEADER_LEN - 1]);
        assert_eq!(probe(short.path()).expect("probe succeeds"), None);

        let payload_cut = TempRoot::new("payload-cut");
        payload_cut.write("files/script/SCRIPT.PAK", &valid[..100]);
        assert_eq!(probe(payload_cut.path()).expect("probe succeeds"), None);

        let huge_index = TempRoot::new("huge-index");
        let mut header = valid.clone();
        header[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        huge_index.write("files/script/SCRIPT.PAK", &header);
        assert_eq!(probe(huge_index.path()).expect("probe succeeds"), None);

        let zero_block = TempRoot::new("zero-block");
        let mut header = valid.clone();
        header[12..16].copy_from_slice(&0u32.to_le_bytes());
        zero_block.write("files/script/SCRIPT.PAK", &header);
        assert_eq!(probe(zero_block.path()).expect("probe succeeds"), None);
    }
}
