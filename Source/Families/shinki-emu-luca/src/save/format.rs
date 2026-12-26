//! Self-owned save container: JSON metadata followed by a PNG thumbnail.
//!
//! The original save layout is `[open]` (`tasks/LUCA-SPEC.md` §7), so this
//! format is independent of it. One file holds a fixed header, a UTF-8 JSON
//! metadata block (the variable state snapshot and the persistent scene
//! snapshot) and a PNG-encoded RGBA8 thumbnail rendered by the caller. A
//! checksum over both payloads plus strict length checks lets a damaged or
//! foreign file be rejected with [`LucaError::Invalid`] instead of being
//! partially applied.
//!
//! Container layout (little-endian):
//!
//! | offset | size | content |
//! |---:|---:|---|
//! | 0 | 8 | magic `LUCASV01` |
//! | 8 | 4 | JSON metadata length |
//! | 12 | 4 | PNG thumbnail length |
//! | 16 | 8 | FNV-1a 64 checksum of metadata followed by thumbnail |
//! | 24 | metadata length | UTF-8 JSON metadata |
//! | 24 + metadata length | thumbnail length | PNG thumbnail |

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use image::ImageEncoder;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use serde::{Deserialize, Serialize};

use crate::error::LucaError;
use crate::save::native::{NativeOrigin, NativeScriptPosition, NativeSlotImport};
use crate::scene::{Canvas, Scene, SceneSnapshot};
use crate::vm::state::{State, StateSnapshot};

const MAGIC: [u8; 8] = *b"LUCASV01";
const HEADER_LEN: usize = 24;
const FORMAT_TAG: &str = "shinki-emu-luca.save";
const FORMAT_VERSION: u32 = 1;
const MAX_METADATA_BYTES: usize = 16 * 1024 * 1024;
const MAX_THUMBNAIL_BYTES: usize = 16 * 1024 * 1024;
const MAX_SAVE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_THUMBNAIL_DIMENSION: u32 = 4096;

#[derive(Serialize, Deserialize)]
struct Metadata {
    format: String,
    version: u32,
    state: StateSnapshot,
    scene: SceneSnapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native: Option<NativeOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    script_position: Option<NativeScriptPosition>,
}

/// Core-owned snapshot stored next to a native slot so a core load restores
/// the exact variable/scene state; the original container keeps only its
/// verified fields and unknown opaque bytes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SlotCoreState {
    #[serde(default,skip_serializing_if="Option::is_none")]
    pub stage:Option<crate::ui::stage::StageSnapshot>,
    #[serde(default,skip_serializing_if="Option::is_none")]
    pub continuation:Option<super::continuation::Continuation>,
    /// Fingerprint of the optional, core-owned log and rewind companion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_hash: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<crate::audio::mixer::AudioSnapshot>,
    pub state: StateSnapshot,
    pub scene: SceneSnapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_position: Option<NativeScriptPosition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_name: Option<String>,
}

/// A decoded save: the variable state, the persistent scene state and the
/// thumbnail, all as owned values.
#[derive(Clone, Debug, PartialEq)]
pub struct SaveFile {
    pub state: StateSnapshot,
    pub scene: SceneSnapshot,
    pub thumbnail: Canvas,
    /// Verified metadata of an imported original save, when this snapshot
    /// was created from a native slot. The original body fields remain opaque.
    pub native: Option<NativeOrigin>,
    /// Verified script position carried into a native body when one can be
    /// encoded from core state.
    pub script_position: Option<NativeScriptPosition>,
}

impl SaveFile {
    /// Capture the current state and scene together with a rendered thumbnail.
    pub fn capture(state: &State, scene: &Scene, thumbnail: Canvas) -> Self {
        Self::capture_with_position(state, scene, thumbnail, None)
    }

    /// Capture the current state and the verified script position when one
    /// is known.
    pub fn capture_with_position(
        state: &State,
        scene: &Scene,
        thumbnail: Canvas,
        script_position: Option<NativeScriptPosition>,
    ) -> Self {
        Self {
            state: state.snapshot(),
            scene: scene.snapshot(),
            thumbnail,
            native: None,
            script_position,
        }
    }

    /// Map an imported original save into a core snapshot. Only fields whose
    /// layout is recorded in the format spec are mapped; the original body
    /// travels verbatim in the metadata and its internal fields stay
    /// uninterpreted. Core variable and scene state start empty.
    pub fn import_native(import: &NativeSlotImport) -> Self {
        let thumbnail = import
            .thumbnail
            .as_ref()
            .map(|thumbnail| thumbnail.canvas.clone())
            .unwrap_or_else(|| Canvas {
                width: 1,
                height: 1,
                pixels: vec![0, 0, 0, 0],
            });
        let script_position = import.decode_body().ok().map(|state| state.script_position());
        Self {
            state: State::new().snapshot(),
            scene: Scene::new().snapshot(),
            thumbnail,
            native: Some(import.origin()),
            script_position,
        }
    }

    /// Rebuild the variable state from this save.
    pub fn restore_state(&self) -> State {
        State::from_snapshot(self.state.clone())
    }

    /// Rebuild the scene from this save; transient tweens and transitions start
    /// empty.
    pub fn restore_scene(&self) -> Scene {
        Scene::from_snapshot(self.scene.clone())
    }

    /// Serialize the container bytes.
    pub fn encode(&self) -> Result<Vec<u8>, LucaError> {
        let metadata = Metadata {
            format: FORMAT_TAG.to_string(),
            version: FORMAT_VERSION,
            state: self.state.clone(),
            scene: self.scene.clone(),
            native: self.native.clone(),
            script_position: self.script_position,
        };
        let json = serde_json::to_vec(&metadata)
            .map_err(|error| LucaError::Invalid(format!("save metadata encode failed: {error}")))?;
        if json.len() > MAX_METADATA_BYTES {
            return Err(LucaError::Invalid(format!(
                "save metadata is {} bytes, limit is {MAX_METADATA_BYTES}",
                json.len()
            )));
        }
        let png = encode_png(&self.thumbnail)?;
        if png.len() > MAX_THUMBNAIL_BYTES {
            return Err(LucaError::Invalid(format!(
                "save thumbnail is {} bytes, limit is {MAX_THUMBNAIL_BYTES}",
                png.len()
            )));
        }
        let json_len = u32::try_from(json.len())
            .map_err(|_| LucaError::Invalid("save metadata length overflows u32".to_string()))?;
        let png_len = u32::try_from(png.len())
            .map_err(|_| LucaError::Invalid("save thumbnail length overflows u32".to_string()))?;
        let checksum = fnv1a64(&[&json, &png]);

        let total = HEADER_LEN + json.len() + png.len();
        let mut out = Vec::new();
        out.try_reserve_exact(total)
            .map_err(|_| LucaError::Invalid("save buffer allocation exceeds memory".to_string()))?;
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&json_len.to_le_bytes());
        out.extend_from_slice(&png_len.to_le_bytes());
        out.extend_from_slice(&checksum.to_le_bytes());
        out.extend_from_slice(&json);
        out.extend_from_slice(&png);
        Ok(out)
    }

    /// Parse container bytes, rejecting truncated, trailing, foreign or
    /// damaged input with an error rather than a partial save.
    pub fn decode(bytes: &[u8]) -> Result<Self, LucaError> {
        if bytes.len() < HEADER_LEN {
            return Err(LucaError::Invalid(format!(
                "save is {} bytes, shorter than the {HEADER_LEN}-byte header",
                bytes.len()
            )));
        }
        if bytes[..MAGIC.len()] != MAGIC {
            return Err(LucaError::Invalid("save magic does not match".to_string()));
        }
        let json_len = read_u32(bytes, 8)? as usize;
        let png_len = read_u32(bytes, 12)? as usize;
        let expected_checksum = read_u64(bytes, 16)?;
        if json_len == 0 {
            return Err(LucaError::Invalid("save metadata is empty".to_string()));
        }
        if json_len > MAX_METADATA_BYTES {
            return Err(LucaError::Invalid(format!(
                "save metadata length {json_len} exceeds limit {MAX_METADATA_BYTES}"
            )));
        }
        if png_len == 0 {
            return Err(LucaError::Invalid("save thumbnail is empty".to_string()));
        }
        if png_len > MAX_THUMBNAIL_BYTES {
            return Err(LucaError::Invalid(format!(
                "save thumbnail length {png_len} exceeds limit {MAX_THUMBNAIL_BYTES}"
            )));
        }
        let expected_len = HEADER_LEN
            .checked_add(json_len)
            .and_then(|len| len.checked_add(png_len))
            .ok_or_else(|| LucaError::Invalid("save lengths overflow".to_string()))?;
        if bytes.len() != expected_len {
            return Err(LucaError::Invalid(format!(
                "save is {} bytes, header declares {expected_len}",
                bytes.len()
            )));
        }
        let json = &bytes[HEADER_LEN..HEADER_LEN + json_len];
        let png = &bytes[HEADER_LEN + json_len..];
        let checksum = fnv1a64(&[json, png]);
        if checksum != expected_checksum {
            return Err(LucaError::Invalid(format!(
                "save checksum {checksum:#018x} does not match header {expected_checksum:#018x}"
            )));
        }
        let metadata: Metadata = serde_json::from_slice(json)
            .map_err(|error| LucaError::Invalid(format!("save metadata decode failed: {error}")))?;
        if metadata.format != FORMAT_TAG {
            return Err(LucaError::Invalid(format!(
                "save metadata format {:?} is not {FORMAT_TAG:?}",
                metadata.format
            )));
        }
        if metadata.version != FORMAT_VERSION {
            return Err(LucaError::Unsupported(format!(
                "save format version {}",
                metadata.version
            )));
        }
        let thumbnail = decode_png(png)?;
        Ok(Self {
            state: metadata.state,
            scene: metadata.scene,
            thumbnail,
            native: metadata.native,
            script_position: metadata.script_position,
        })
    }

    /// Write `<name>.luca` inside `directory`, creating it when absent.
    ///
    /// The name must be a single safe component so a caller cannot escape the
    /// directory the host handed over.
    pub fn write(&self, directory: &Path, name: &str) -> Result<PathBuf, LucaError> {
        validate_name(name)?;
        fs::create_dir_all(directory)?;
        let path = directory.join(format!("{name}.luca"));
        fs::write(&path, self.encode()?)?;
        Ok(path)
    }

    /// Read and validate a save file. The file size is checked from metadata
    /// before the bytes are loaded.
    pub fn read(path: &Path) -> Result<Self, LucaError> {
        let size = fs::metadata(path)?.len();
        if size > MAX_SAVE_BYTES {
            return Err(LucaError::Invalid(format!(
                "save file is {size} bytes, limit is {MAX_SAVE_BYTES}"
            )));
        }
        let bytes = fs::read(path)?;
        Self::decode(&bytes)
    }
}

fn validate_name(name: &str) -> Result<(), LucaError> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return Err(LucaError::Invalid(format!(
            "save name {name:?} must be one component of ASCII letters, digits, '_' or '-'"
        )));
    }
    Ok(())
}

fn read_u32(bytes: &[u8], at: usize) -> Result<u32, LucaError> {
    let slice = bytes
        .get(at..at + 4)
        .ok_or_else(|| LucaError::Invalid("save header is truncated".to_string()))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64(bytes: &[u8], at: usize) -> Result<u64, LucaError> {
    let slice = bytes
        .get(at..at + 8)
        .ok_or_else(|| LucaError::Invalid("save header is truncated".to_string()))?;
    Ok(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn fnv1a64(parts: &[&[u8]]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for part in parts {
        for &byte in *part {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    hash
}

fn encode_png(canvas: &Canvas) -> Result<Vec<u8>, LucaError> {
    if canvas.width == 0
        || canvas.height == 0
        || canvas.width > MAX_THUMBNAIL_DIMENSION
        || canvas.height > MAX_THUMBNAIL_DIMENSION
    {
        return Err(LucaError::Invalid(format!(
            "thumbnail dimensions {}x{} are outside 1..={MAX_THUMBNAIL_DIMENSION}",
            canvas.width, canvas.height
        )));
    }
    let expected = usize::try_from(canvas.width)
        .ok()
        .and_then(|width| {
            usize::try_from(canvas.height)
                .ok()
                .and_then(|height| width.checked_mul(height))
        })
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| LucaError::Invalid("thumbnail dimensions overflow".to_string()))?;
    if canvas.pixels.len() != expected {
        return Err(LucaError::Invalid(format!(
            "thumbnail buffer is {} bytes, dimensions need {expected}",
            canvas.pixels.len()
        )));
    }
    let mut out = Vec::new();
    PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Adaptive)
        .write_image(
            &canvas.pixels,
            canvas.width,
            canvas.height,
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|error| LucaError::Invalid(format!("thumbnail PNG encode failed: {error}")))?;
    Ok(out)
}

pub(crate) fn decode_png(bytes: &[u8]) -> Result<Canvas, LucaError> {
    if bytes.is_empty() {
        return Err(LucaError::Invalid("thumbnail is empty".to_string()));
    }
    let mut reader =
        image::ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_THUMBNAIL_DIMENSION);
    limits.max_image_height = Some(MAX_THUMBNAIL_DIMENSION);
    limits.max_alloc = Some(
        u64::from(MAX_THUMBNAIL_DIMENSION) * u64::from(MAX_THUMBNAIL_DIMENSION) * 4,
    );
    reader.limits(limits);
    let image = reader
        .decode()
        .map_err(|error| LucaError::Invalid(format!("thumbnail PNG decode failed: {error}")))?;
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 || width > MAX_THUMBNAIL_DIMENSION || height > MAX_THUMBNAIL_DIMENSION
    {
        return Err(LucaError::Invalid(format!(
            "thumbnail dimensions {width}x{height} are outside 1..={MAX_THUMBNAIL_DIMENSION}"
        )));
    }
    let pixels = rgba.into_raw();
    let expected = usize::try_from(width)
        .ok()
        .and_then(|width| {
            usize::try_from(height)
                .ok()
                .and_then(|height| width.checked_mul(height))
        })
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| LucaError::Invalid("thumbnail dimensions overflow".to_string()))?;
    if pixels.len() != expected {
        return Err(LucaError::Invalid(format!(
            "thumbnail buffer is {} bytes, dimensions need {expected}",
            pixels.len()
        )));
    }
    Ok(Canvas {
        width,
        height,
        pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::{Layer, LayerId};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn sample_state() -> State {
        let mut state = State::with_seed(0x1234_5678);
        state.set_int(7, -42);
        state.set_int(20, 1000);
        state.allocate(3, [8, 16, 16]);
        state
            .set_text(
                3,
                [
                    "セーブ".to_string(),
                    "save".to_string(),
                    "存档".to_string(),
                ],
            )
            .expect("sample text fits the allocated capacity");
        state.set_flag(1);
        state.set_flag(700);
        state.set_cg_flag(12);
        state.set_ar_flag(9, vec![1, 2, 3]);
        state.set_bgm_flag(4);
        let _ = state.random(0, 10);
        state
    }

    fn sample_scene() -> Scene {
        let mut scene = Scene::new();
        let mut background = Layer::new(LayerId::from_bytes(1, 0));
        background.priority = 2;
        background.image = Some(5);
        background.position = [640.0, 360.0];
        background.scale = [1.5, 0.5];
        scene.insert(background);
        let mut sprite = Layer::new(LayerId::from_bytes(2, 1));
        sprite.priority = 9;
        sprite.visible = false;
        sprite.rotation = 30.0;
        sprite.opacity = 0.25;
        scene.insert(sprite);
        scene
    }

    fn sample_thumbnail() -> Canvas {
        let mut canvas = Canvas::new(3, 2).expect("small canvas");
        canvas.pixels = vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 10, 20, 30, 40, 50, 60, 70, 80, 90,
            100, 110, 120,
        ];
        canvas
    }

    fn temp_dir() -> PathBuf {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "shinki-emu-luca-save-{}-{counter}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn container_with(json: &[u8], png: &[u8]) -> Vec<u8> {
        let checksum = fnv1a64(&[json, png]);
        let mut out = Vec::new();
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&(json.len() as u32).to_le_bytes());
        out.extend_from_slice(&(png.len() as u32).to_le_bytes());
        out.extend_from_slice(&checksum.to_le_bytes());
        out.extend_from_slice(json);
        out.extend_from_slice(png);
        out
    }

    #[test]
    fn save_roundtrip_and_corrupt_detection() {
        let state = sample_state();
        let scene = sample_scene();
        let thumbnail = sample_thumbnail();
        let save = SaveFile::capture(&state, &scene, thumbnail);

        let directory = temp_dir();
        let path = save.write(&directory, "slot-01").expect("save writes");
        assert!(path.starts_with(&directory));
        let loaded = SaveFile::read(&path).expect("save reads back");
        assert_eq!(loaded, save);
        assert_eq!(loaded.restore_state(), state);
        assert_eq!(loaded.restore_scene(), scene);

        let encoded = save.encode().expect("save encodes");
        assert_eq!(SaveFile::decode(&encoded).expect("save decodes"), save);

        assert!(SaveFile::decode(&[]).is_err());
        assert!(SaveFile::decode(&encoded[..HEADER_LEN - 1]).is_err());
        assert!(SaveFile::decode(&encoded[..encoded.len() - 1]).is_err());
        let mut trailing = encoded.clone();
        trailing.push(0);
        assert!(SaveFile::decode(&trailing).is_err());
        let mut bad_magic = encoded.clone();
        bad_magic[0] ^= 0xff;
        assert!(SaveFile::decode(&bad_magic).is_err());
        let mut flipped = encoded.clone();
        let last = flipped.len() - 1;
        flipped[last] ^= 0xff;
        assert!(SaveFile::decode(&flipped).is_err());

        let json_len = read_u32(&encoded, 8).expect("header readable") as usize;
        let json = encoded[HEADER_LEN..HEADER_LEN + json_len].to_vec();
        let png = encoded[HEADER_LEN + json_len..].to_vec();
        let bad_json = vec![b'{', b'}'];
        assert!(SaveFile::decode(&container_with(&bad_json, &png)).is_err());
        assert!(SaveFile::decode(&container_with(&json, b"not a png")).is_err());

        let mut wrong_version = String::from_utf8(json.clone()).expect("metadata is UTF-8");
        wrong_version = wrong_version.replace(
            "\"version\":1",
            "\"version\":99",
        );
        assert!(
            SaveFile::decode(&container_with(wrong_version.as_bytes(), &png)).is_err(),
            "a newer format version must be rejected"
        );

        assert!(save.write(&directory, "../escape").is_err());
        assert!(save.write(&directory, "").is_err());
        let _ = fs::remove_dir_all(&directory);
    }
}
