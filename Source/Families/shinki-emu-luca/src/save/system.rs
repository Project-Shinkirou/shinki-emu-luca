//! Native system/Clear save data and shared system persistence.
//!
//! The system slot (`data000.*`) shares the `SAVEDATA` container, `.info`
//! record and `.thm` thumbnail layout with ordinary slots. Its body fields
//! are not interpreted until the format spec records them, so the body stays
//! byte-for-byte and every unknown field survives a read/encode/write cycle.
//! Clear-save flags, gallery unlocks, voice collection favorites and save-data
//! management share one persistence store; core-only progress uses a sidecar
//! container assembled from the native tagged-block document codec and the
//! native compressed/checksummed container codec.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::native::{
    self as config_native, NativeConfigBlock, NativeConfigDocument, MAX_NATIVE_CONFIG_BYTES,
};
use crate::error::LucaError;
use crate::save::format::SlotCoreState;
use crate::save::native::{
    self, classify_slot, encode_savedata, encode_savedata_variant, encode_thumbnail_sized,
    parse_savedata, write_declared_file, write_slot, CompressionKind, KsdData, NativeInfo,
    NativeIssue, NativeIssueKind, NativeSlotClass, NativeSlotFileNames, NativeSlotImport,
    NativeSlotWrite, NativeThumbnail, NativeWriteOptions, NativeWriteOutcome, SavedataReport,
    MAX_NATIVE_FILE_BYTES, MAX_NATIVE_SCAN_ENTRIES, SYSTEM_SLOT,
};

/// Core-owned sidecar file below the declared save directory. It is not an
/// engine file and contains only the core progress record.
pub const SYSTEM_SIDECAR_FILE: &str = "system.luca";
const SYSTEM_SIDECAR_TAG: &str = "luca.system";
const SYSTEM_SIDECAR_VERSION: u32 = 1;
const SLOT_STATE_SIDECAR_TAG: &str = "luca.slots";
const SLOT_STATE_VERSION: u32 = 1;
const MAX_SYSTEM_SIDECAR_BYTES: usize = MAX_NATIVE_CONFIG_BYTES;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SlotStateDocument {
    version: u32,
    slots: BTreeMap<u32, SlotCoreState>,
}

/// One decoded native system slot. Unknown body fields stay opaque.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemSaveData {
    pub slot: u32,
    pub container: SavedataReport,
    pub info: Option<NativeInfo>,
    pub thumbnail: Option<NativeThumbnail>,
}

impl SystemSaveData {
    /// Convert an imported slot after checking its recorded slot class.
    pub fn from_import(import: &NativeSlotImport) -> Result<Self, NativeIssue> {
        if classify_slot(import.slot) != NativeSlotClass::System {
            return Err(NativeIssue {
                kind: NativeIssueKind::Unsupported,
                detail: "slot is not classified as system data".to_string(),
            });
        }
        Ok(Self {
            slot: import.slot,
            container: import.container.clone(),
            info: import.info.clone(),
            thumbnail: import.thumbnail.clone(),
        })
    }

    pub fn decode(
        relative: &str,
        dat_bytes: &[u8],
        info_bytes: Option<&[u8]>,
        thumbnail_bytes: Option<&[u8]>,
    ) -> Result<Self, NativeIssue> {
        let import = native::decode_slot(relative, dat_bytes, info_bytes, thumbnail_bytes)?;
        Self::from_import(&import)
    }

    pub fn to_import(&self) -> NativeSlotImport {
        NativeSlotImport {
            slot: self.slot,
            container: self.container.clone(),
            info: self.info.clone(),
            thumbnail: self.thumbnail.clone(),
        }
    }

    pub fn class(&self) -> NativeSlotClass {
        classify_slot(self.slot)
    }

    /// Opaque body bytes whose internal fields are not interpreted.
    pub fn unknown_body(&self) -> &[u8] {
        &self.container.raw
    }

    pub fn body_hash(&self) -> u64 {
        self.container.raw_hash
    }

    /// Encode the container, optional `.info` and optional `.thm` using the
    /// shared native codecs. The body is copied verbatim.
    pub fn encode(&self) -> Result<SystemEncoded, NativeIssue> {
        let names = NativeSlotFileNames::for_slot(self.slot)?;
        let data = encode_savedata_variant(
            &self.container.raw,
            self.container.compression,
            self.container.variant,
        )?;
        let info = self.info.as_ref().map(native::encode_info).transpose()?;
        let (width, height) = self.container.variant.thumbnail_size();
        let thumbnail = self
            .thumbnail
            .as_ref()
            .map(|thumbnail| encode_thumbnail_sized(&thumbnail.canvas, width, height))
            .transpose()?;
        Ok(SystemEncoded {
            names,
            data,
            info,
            thumbnail,
        })
    }

    /// Write this system save below the declared directory with the shared
    /// confirmation, backup and target-kind rules.
    pub fn write(
        &self,
        directory: &Path,
        options: NativeWriteOptions,
    ) -> Result<NativeWriteOutcome, LucaError> {
        let draft = NativeSlotWrite::from_import(&self.to_import());
        write_slot(directory, &draft, options)
    }

    /// Deterministic numeric summary without text content or paths.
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
                native::fnv1a64(&thumbnail.canvas.pixels)
            ),
            None => "thumb=absent".to_string(),
        };
        format!(
            "slot={:03} class={} compression={} payload_bytes={} payload_hash={:016x}{} {} {}",
            self.slot,
            NativeSlotClass::System.label(),
            self.container.compression.label(),
            self.container.raw.len(),
            self.container.raw_hash,
            self.container.variant.summary_extra(),
            info,
            thumbnail
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemEncoded {
    pub names: NativeSlotFileNames,
    pub data: Vec<u8>,
    pub info: Option<Vec<u8>>,
    pub thumbnail: Option<Vec<u8>>,
}

impl SystemEncoded {
    pub fn digest(&self) -> u64 {
        let mut joined = Vec::new();
        joined.extend_from_slice(&self.data);
        if let Some(info) = &self.info {
            joined.extend_from_slice(info);
        }
        if let Some(thumbnail) = &self.thumbnail {
            joined.extend_from_slice(thumbnail);
        }
        native::fnv1a64(&joined)
    }
}

/// Numeric metadata of one save slot recorded for save-data management.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveSlotSummary {
    pub slot: u32,
    pub class: String,
    pub compression: String,
    pub payload_bytes: usize,
    pub payload_hash: u64,
    pub has_info: bool,
    pub has_thumbnail: bool,
}

impl SaveSlotSummary {
    pub fn of_slot(slot: &NativeSlotImport) -> Self {
        Self {
            slot: slot.slot,
            class: slot.class().label().to_string(),
            compression: slot.container.compression.label().to_string(),
            payload_bytes: slot.container.raw.len(),
            payload_hash: slot.container.raw_hash,
            has_info: slot.info.is_some(),
            has_thumbnail: slot.thumbnail.is_some(),
        }
    }
}

/// Persisted progress shared by clear-save, gallery unlock, voice collection
/// and save-data management.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SystemProgress {
    pub version: u32,
    pub cleared: bool,
    pub clear_count: u32,
    pub gallery_unlocked: BTreeSet<u32>,
    pub voice_favorites: BTreeSet<u32>,
    #[serde(default)]
    pub music_favorites: BTreeSet<u32>,
    pub save_slots: BTreeMap<u32, SaveSlotSummary>,
}

impl Default for SystemProgress {
    fn default() -> Self {
        Self {
            version: SYSTEM_SIDECAR_VERSION,
            cleared: false,
            clear_count: 0,
            gallery_unlocked: BTreeSet::new(),
            voice_favorites: BTreeSet::new(),
            music_favorites: BTreeSet::new(),
            save_slots: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SystemWriteOutcome {
    pub native: Option<NativeWriteOutcome>,
    pub sidecar: Option<NativeWriteOutcome>,
}

/// Shared persistence handle for system data and core progress. Every feature
/// that persists system-level state goes through this store so the native
/// system files and the shared progress record stay consistent.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SystemDataStore {
    native: Option<SystemSaveData>,
    progress: SystemProgress,
    sidecar: Option<NativeConfigDocument>,
    ksd: BTreeMap<String, KsdData>,
    slot_states: BTreeMap<u32, SlotCoreState>,
}

impl SystemDataStore {
    pub fn new(native: Option<SystemSaveData>) -> Self {
        Self {
            native,
            progress: SystemProgress::default(),
            sidecar: None,
            ksd: BTreeMap::new(),
            slot_states: BTreeMap::new(),
        }
    }

    /// Load the native system slot (when present), every `.ksd` system-data
    /// container and the core sidecar read-only. Malformed or unsupported
    /// files are rejected with an error instead of being partially applied.
    pub fn load_directory(directory: &Path) -> Result<Self, LucaError> {
        let names = NativeSlotFileNames::for_slot(SYSTEM_SLOT)
            .map_err(|issue| LucaError::Invalid(format!("system slot names: {issue}")))?;
        let dat = read_optional_bounded(directory, &names.data)?;
        let info = read_optional_bounded(directory, &names.info)?;
        let thumbnail = read_optional_bounded(directory, &names.thumbnail)?;
        let native = match (dat, &info, &thumbnail) {
            (Some(dat), _, _) => {
                let system = SystemSaveData::decode(
                    &names.data,
                    &dat,
                    info.as_deref(),
                    thumbnail.as_deref(),
                )
                .map_err(|issue| LucaError::Invalid(format!("native system save: {issue}")))?;
                Some(system)
            }
            (None, None, None) => None,
            (None, _, _) => {
                return Err(LucaError::Invalid(
                    "system metadata exists without its container".to_string(),
                ));
            }
        };
        let sidecar = match read_optional_sidecar(directory)? {
            Some(bytes) => Some(decode_sidecar_document(&bytes)?),
            None => None,
        };
        let progress = match &sidecar {
            Some(document) => decode_progress(document)?,
            None => SystemProgress::default(),
        };
        let slot_states = match &sidecar {
            Some(document) => decode_slot_states(document)?,
            None => BTreeMap::new(),
        };
        let ksd = load_ksd_files(directory)?;
        Ok(Self {
            native,
            progress,
            sidecar,
            ksd,
            slot_states,
        })
    }

    pub fn native(&self) -> Option<&SystemSaveData> {
        self.native.as_ref()
    }

    /// `.ksd` system-data files read from the declared directory, keyed by
    /// their plain file name. They are preserved read-only and never rewritten
    /// by core progress persistence.
    pub fn ksd_files(&self) -> &BTreeMap<String, KsdData> {
        &self.ksd
    }

    pub fn set_native(&mut self, native: Option<SystemSaveData>) {
        self.native = native;
    }

    pub fn progress(&self) -> &SystemProgress {
        &self.progress
    }

    /// Reset the shared progress record to its initial values.
    pub fn reset_progress(&mut self) {
        self.progress = SystemProgress::default();
    }

    /// Record a clear; returns whether this transitioned from uncleared.
    pub fn mark_cleared(&mut self) -> bool {
        let newly = !self.progress.cleared;
        self.progress.cleared = true;
        self.progress.clear_count = self.progress.clear_count.saturating_add(1);
        newly
    }

    pub fn is_cleared(&self) -> bool {
        self.progress.cleared
    }

    pub fn clear_count(&self) -> u32 {
        self.progress.clear_count
    }

    /// Unlock one gallery entry; returns whether it was newly unlocked.
    pub fn unlock_gallery(&mut self, id: u32) -> bool {
        self.progress.gallery_unlocked.insert(id)
    }

    pub fn gallery_unlocked(&self, id: u32) -> bool {
        self.progress.gallery_unlocked.contains(&id)
    }

    /// Set or clear one voice collection favorite; returns whether it changed.
    pub fn set_voice_favorite(&mut self, id: u32, favorite: bool) -> bool {
        if favorite {
            self.progress.voice_favorites.insert(id)
        } else {
            self.progress.voice_favorites.remove(&id)
        }
    }

    pub fn voice_favorite(&self, id: u32) -> bool {
        self.progress.voice_favorites.contains(&id)
    }

    /// Set or clear one music favourite; returns whether it changed.
    pub fn set_music_favorite(&mut self, id: u32, favorite: bool) -> bool {
        if favorite {
            self.progress.music_favorites.insert(id)
        } else {
            self.progress.music_favorites.remove(&id)
        }
    }

    pub fn music_favorite(&self, id: u32) -> bool {
        self.progress.music_favorites.contains(&id)
    }

    /// Record one save slot for save-data management listings.
    pub fn register_slot(&mut self, slot: &NativeSlotImport) {
        self.progress
            .save_slots
            .insert(slot.slot, SaveSlotSummary::of_slot(slot));
    }

    pub fn remove_slot(&mut self, slot: u32) -> bool {
        self.slot_states.remove(&slot);
        self.progress.save_slots.remove(&slot).is_some()
    }

    pub fn save_slots(&self) -> &BTreeMap<u32, SaveSlotSummary> {
        &self.progress.save_slots
    }

    /// Core snapshot recorded for one slot alongside its native container.
    pub fn slot_state(&self, slot: u32) -> Option<&SlotCoreState> {
        self.slot_states.get(&slot)
    }

    pub fn slot_states(&self) -> &BTreeMap<u32, SlotCoreState> {
        &self.slot_states
    }

    pub fn set_slot_state(&mut self, slot: u32, state: SlotCoreState) {
        self.slot_states.insert(slot, state);
    }

    pub fn remove_slot_state(&mut self, slot: u32) -> Option<SlotCoreState> {
        self.slot_states.remove(&slot)
    }

    pub fn clear_slot_states(&mut self) {
        self.slot_states.clear();
    }

    /// Serialize the shared progress sidecar. Unknown blocks and trailing
    /// bytes from an existing document stay byte-for-byte.
    pub fn encode_sidecar(&self) -> Result<Vec<u8>, LucaError> {
        let json = serde_json::to_vec(&self.progress).map_err(|error| {
            LucaError::Invalid(format!("system progress encode failed: {error}"))
        })?;
        let payload = encode_savedata(&json, CompressionKind::Lzw)
            .map_err(|issue| LucaError::Invalid(format!("system progress container: {issue}")))?;
        let mut document = match &self.sidecar {
            Some(document) => document.clone(),
            None => NativeConfigDocument::default(),
        };
        match document.block_mut(SYSTEM_SIDECAR_TAG) {
            Some(block) => block.payload = payload,
            None => document.blocks.push(NativeConfigBlock {
                tag: SYSTEM_SIDECAR_TAG.to_string(),
                payload,
            }),
        }
        let slot_states_payload = if self.slot_states.is_empty() {
            None
        } else {
            let document = SlotStateDocument {
                version: SLOT_STATE_VERSION,
                slots: self.slot_states.clone(),
            };
            let json = serde_json::to_vec(&document).map_err(|error| {
                LucaError::Invalid(format!("slot state encode failed: {error}"))
            })?;
            Some(
                encode_savedata(&json, CompressionKind::Lzw).map_err(|issue| {
                    LucaError::Invalid(format!("slot state container: {issue}"))
                })?,
            )
        };
        match slot_states_payload {
            Some(payload) => match document.block_mut(SLOT_STATE_SIDECAR_TAG) {
                Some(block) => block.payload = payload,
                None => document.blocks.push(NativeConfigBlock {
                    tag: SLOT_STATE_SIDECAR_TAG.to_string(),
                    payload,
                }),
            },
            None => {
                if let Some(index) = document
                    .blocks
                    .iter()
                    .position(|block| block.tag == SLOT_STATE_SIDECAR_TAG)
                {
                    document.blocks.remove(index);
                }
            }
        }
        document.serialize().map_err(|error| {
            LucaError::Invalid(format!("system sidecar serialize failed: {error}"))
        })
    }

    /// Write the shared progress sidecar below the declared directory.
    pub fn write_sidecar(
        &self,
        directory: &Path,
        options: NativeWriteOptions,
    ) -> Result<NativeWriteOutcome, LucaError> {
        let bytes = self.encode_sidecar()?;
        if bytes.len() > MAX_SYSTEM_SIDECAR_BYTES {
            return Err(LucaError::Invalid(
                "system sidecar exceeds the size bound".to_string(),
            ));
        }
        write_declared_file(directory, SYSTEM_SIDECAR_FILE, &bytes, options)
    }

    /// Persist the native system slot (when loaded) and the shared progress
    /// sidecar below the declared directory only.
    pub fn persist(
        &self,
        directory: &Path,
        options: NativeWriteOptions,
    ) -> Result<SystemWriteOutcome, LucaError> {
        let native = self
            .native
            .as_ref()
            .map(|system| system.write(directory, options))
            .transpose()?;
        let sidecar = Some(self.write_sidecar(directory, options)?);
        Ok(SystemWriteOutcome { native, sidecar })
    }
}

fn read_optional_bounded(directory: &Path, name: &str) -> Result<Option<Vec<u8>>, LucaError> {
    let path = directory.join(name);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(LucaError::Invalid(format!(
            "system file {name} is not a regular file"
        )));
    }
    if metadata.len() > MAX_NATIVE_FILE_BYTES as u64 {
        return Err(LucaError::Invalid(format!(
            "system file {name} exceeds the native file bound"
        )));
    }
    Ok(Some(fs::read(&path)?))
}

fn load_ksd_files(directory: &Path) -> Result<BTreeMap<String, KsdData>, LucaError> {
    let mut out = BTreeMap::new();
    let metadata = match fs::symlink_metadata(directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(LucaError::Invalid(
            "system ksd source is not a real directory".to_string(),
        ));
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(directory)? {
        let Ok(entry) = entry else {
            continue;
        };
        if names.len() >= MAX_NATIVE_SCAN_ENTRIES {
            break;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() || !kind.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.to_ascii_lowercase().ends_with(".ksd") {
            names.push(name);
        }
    }
    names.sort();
    for name in names {
        let Some(bytes) = read_optional_bounded(directory, &name)? else {
            continue;
        };
        let data = KsdData::parse(&bytes).map_err(|issue| {
            LucaError::Invalid(format!("native ksd file {name}: {issue}"))
        })?;
        out.insert(name, data);
    }
    Ok(out)
}

fn read_optional_sidecar(directory: &Path) -> Result<Option<Vec<u8>>, LucaError> {
    let path = directory.join(SYSTEM_SIDECAR_FILE);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(LucaError::Invalid(
            "system sidecar target is not a regular file".to_string(),
        ));
    }
    if metadata.len() > MAX_SYSTEM_SIDECAR_BYTES as u64 {
        return Err(LucaError::Invalid(
            "system sidecar exceeds the size bound".to_string(),
        ));
    }
    Ok(Some(fs::read(&path)?))
}

fn decode_sidecar_document(bytes: &[u8]) -> Result<NativeConfigDocument, LucaError> {
    config_native::parse(bytes).map_err(|error| {
        LucaError::Invalid(format!("system sidecar container: {error}"))
    })
}

fn decode_progress(document: &NativeConfigDocument) -> Result<SystemProgress, LucaError> {
    let Some(block) = document.block(SYSTEM_SIDECAR_TAG) else {
        return Err(LucaError::Invalid(
            "system sidecar has no core progress block".to_string(),
        ));
    };
    let container = parse_savedata(&block.payload).map_err(|issue| {
        LucaError::Invalid(format!("system sidecar payload: {issue}"))
    })?;
    let progress: SystemProgress = serde_json::from_slice(&container.raw).map_err(|error| {
        LucaError::Invalid(format!("system progress decode failed: {error}"))
    })?;
    if progress.version != SYSTEM_SIDECAR_VERSION {
        return Err(LucaError::Unsupported(format!(
            "system progress version {}",
            progress.version
        )));
    }
    Ok(progress)
}

fn decode_slot_states(
    document: &NativeConfigDocument,
) -> Result<BTreeMap<u32, SlotCoreState>, LucaError> {
    let Some(block) = document.block(SLOT_STATE_SIDECAR_TAG) else {
        return Ok(BTreeMap::new());
    };
    let container = parse_savedata(&block.payload).map_err(|issue| {
        LucaError::Invalid(format!("slot state sidecar payload: {issue}"))
    })?;
    let state: SlotStateDocument = serde_json::from_slice(&container.raw).map_err(|error| {
        LucaError::Invalid(format!("slot state decode failed: {error}"))
    })?;
    if state.version != SLOT_STATE_VERSION {
        return Err(LucaError::Unsupported(format!(
            "slot state version {}",
            state.version
        )));
    }
    Ok(state.slots)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::path::PathBuf;

    use super::*;
    use crate::scene::Canvas;

    fn temp_root(tag: &str) -> PathBuf {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "luca-system-save-{}-{}-{tag}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temp root");
        path
    }

    fn info_fixture(title: &str, label: &str, preview: &str, trailer: [u16; 8]) -> NativeInfo {
        NativeInfo {
            kind: crate::save::native::NativeInfoKind::Compact,
            texts: vec![title.to_string(), label.to_string(), preview.to_string()],
            capacities: vec![128, 128, 1024],
            trailer,
            padding_nonzero: 0,
            declared_len: 1296,
            group_count: 0,
            version: None,
        }
    }

    fn thumbnail_canvas() -> Canvas {
        let mut canvas = Canvas::new(
            crate::save::native::NATIVE_THUMBNAIL_WIDTH,
            crate::save::native::NATIVE_THUMBNAIL_HEIGHT,
        )
        .expect("thumbnail canvas");
        for (index, pixel) in canvas.pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let value = (index % 251) as u8;
            pixel[0] = value;
            pixel[1] = value.wrapping_add(17);
            pixel[2] = value.wrapping_mul(3);
            pixel[3] = 255;
        }
        canvas
    }

    fn system_fixture(
        body: &[u8],
        compression: CompressionKind,
        with_thumbnail: bool,
    ) -> SystemSaveData {
        let encoded = encode_savedata(body, compression).expect("container encodes");
        let report = parse_savedata(&encoded).expect("container parses");
        let info = info_fixture(
            "TITLE-TEXT",
            "SYSTEM-LABEL",
            "",
            [2026, 12, 18, 2, 3, 4, 5, 0],
        );
        let thumbnail = if with_thumbnail {
            let canvas = thumbnail_canvas();
            let png = native::encode_thumbnail(&canvas).expect("thumbnail encodes");
            Some(native::decode_thumbnail(&png).expect("thumbnail decodes"))
        } else {
            None
        };
        SystemSaveData {
            slot: SYSTEM_SLOT,
            container: report,
            info: Some(info),
            thumbnail,
        }
    }

    fn plain_slot_import(slot: u32, body: &[u8]) -> NativeSlotImport {
        let encoded = encode_savedata(body, CompressionKind::Lzw).expect("slot encodes");
        let container = parse_savedata(&encoded).expect("slot parses");
        NativeSlotImport {
            slot,
            container,
            info: None,
            thumbnail: None,
        }
    }

    #[test]
    fn slot_classes_follow_recorded_numbering() {
        assert_eq!(classify_slot(0), NativeSlotClass::System);
        assert_eq!(classify_slot(1), NativeSlotClass::Manual);
        assert_eq!(classify_slot(199), NativeSlotClass::Manual);
        assert_eq!(classify_slot(200), NativeSlotClass::Auxiliary);
        assert_eq!(classify_slot(201), NativeSlotClass::Auxiliary);
        let names = NativeSlotFileNames::for_slot(0).expect("system names");
        assert_eq!(names.data, "data000.dat");
        assert_eq!(names.info, "data000.info");
        assert_eq!(names.thumbnail, "data000.thm");
    }

    #[test]
    fn system_save_roundtrip_preserves_unknown_fields() {
        // Two configurations: raw body without a thumbnail and an LZW body
        // with a recorded-format thumbnail. In both, the body carries unknown
        // sentinel fields that must stay byte-for-byte.
        let cases = [
            (
                b"SYSTEM-UNKNOWN-FIELDS\x00\x01\x02\x03\xff\xfe\xfd\x7f".to_vec(),
                CompressionKind::Raw,
                false,
            ),
            (
                b"LZW-SYSTEM-BODY-WITH-UNKNOWN-FIELDS-0123456789-0123456789".to_vec(),
                CompressionKind::Lzw,
                true,
            ),
        ];
        for (index, (body, compression, with_thumbnail)) in cases.iter().enumerate() {
            let root = temp_root(&format!("roundtrip-{index}"));
            let system = system_fixture(body, *compression, *with_thumbnail);
            let encoded = system.encode().expect("system encodes");
            assert_eq!(system.encode().unwrap(), encoded, "encode is deterministic");
            assert_eq!(encoded.names.data, "data000.dat");
            let decoded_container = parse_savedata(&encoded.data).expect("encoded data parses");
            assert_eq!(decoded_container.raw, *body);
            assert_eq!(decoded_container.compression, *compression);
            if *with_thumbnail {
                let png = encoded.thumbnail.as_ref().expect("thumbnail bytes");
                let report = native::parse_thumbnail(png).expect("thumbnail parses");
                assert_eq!(
                    (report.width, report.height),
                    (
                        native::NATIVE_THUMBNAIL_WIDTH,
                        native::NATIVE_THUMBNAIL_HEIGHT
                    )
                );
                assert_eq!(report.bit_depth, 8);
                assert_eq!(report.color_type, 2);
                assert_eq!(report.interlace, 0);
                assert_eq!(report.chunks, 2 + report.idat_chunks);
                assert_eq!(
                    report.idat_chunks,
                    1 + (report.idat_bytes.saturating_sub(1) / native::NATIVE_IDAT_CHUNK_BYTES)
                );
            } else {
                assert!(encoded.thumbnail.is_none());
            }

            // A store with native data and shared feature progress persists
            // below the declared directory only.
            let mut store = SystemDataStore::new(Some(system.clone()));
            assert!(store.mark_cleared(), "first clear transitions");
            assert!(!store.mark_cleared(), "second clear keeps cleared");
            assert_eq!(store.clear_count(), 2);
            assert!(store.unlock_gallery(42));
            assert!(!store.unlock_gallery(42));
            assert!(store.set_voice_favorite(9, true));
            assert!(store.voice_favorite(9));
            store.register_slot(&plain_slot_import(1, b"slot-one-body"));
            store.register_slot(&plain_slot_import(201, b"slot-201-body"));
            assert!(store.remove_slot(201));
            let outcome = store
                .persist(&root, NativeWriteOptions::default())
                .expect("store persists");
            let native_outcome = outcome.native.expect("native files written");
            let mut expected_written = vec!["data000.dat", "data000.info"];
            if *with_thumbnail {
                expected_written.push("data000.thm");
            }
            assert_eq!(native_outcome.written, expected_written);
            assert_eq!(
                outcome.sidecar.expect("sidecar written").written,
                vec![SYSTEM_SIDECAR_FILE]
            );
            assert_eq!(root.join("data000.thm").exists(), *with_thumbnail);

            let first_bytes = (
                fs::read(root.join("data000.dat")).expect("data"),
                fs::read(root.join("data000.info")).expect("info"),
                fs::read(root.join(SYSTEM_SIDECAR_FILE)).expect("sidecar"),
            );
            assert_eq!(first_bytes.0, encoded.data);
            assert_eq!(first_bytes.1, encoded.info.clone().expect("info bytes"));

            // Reload and check every recorded field and unknown body byte.
            let loaded = SystemDataStore::load_directory(&root).expect("store reloads");
            let loaded_native = loaded.native().expect("native system loaded");
            assert_eq!(loaded_native, &system);
            assert_eq!(loaded_native.unknown_body(), body.as_slice());
            assert_eq!(loaded_native.body_hash(), native::fnv1a64(body));
            assert!(loaded.is_cleared());
            assert_eq!(loaded.clear_count(), 2);
            assert!(loaded.gallery_unlocked(42));
            assert!(loaded.voice_favorite(9));
            assert_eq!(loaded.save_slots().len(), 1);
            assert_eq!(loaded.save_slots()[&1].class, "manual");

            // Repeated encodes are identical.
            assert_eq!(
                loaded.encode_sidecar().unwrap(),
                loaded.encode_sidecar().unwrap()
            );
            let reloaded_encoded = loaded_native.encode().expect("reloaded encodes");
            assert_eq!(reloaded_encoded, encoded);

            // Unconfirmed overwrite is refused and leaves bytes untouched.
            assert!(loaded.persist(&root, NativeWriteOptions::default()).is_err());
            assert_eq!(
                (
                    fs::read(root.join("data000.dat")).expect("data"),
                    fs::read(root.join("data000.info")).expect("info"),
                    fs::read(root.join(SYSTEM_SIDECAR_FILE)).expect("sidecar"),
                ),
                first_bytes
            );

            // Mutating only the known metadata fields keeps unknown body bytes
            // and preserves extra unknown sidecar blocks and trailing bytes.
            let mut sidecar = config_native::parse(&first_bytes.2).expect("sidecar parses");
            sidecar.blocks.push(NativeConfigBlock {
                tag: "unknown.engine".to_string(),
                payload: vec![0xde, 0xad, 0xbe, 0xef],
            });
            sidecar.trailing = vec![0x07, 0x00, 0x00, 0x00, 0x11, 0x22];
            fs::write(
                root.join(SYSTEM_SIDECAR_FILE),
                sidecar.serialize().expect("sidecar serializes"),
            )
            .expect("sidecar written");

            let mut edited =
                SystemDataStore::load_directory(&root).expect("store reloads with unknown fields");
            let mut updated_native = edited.native().expect("native").clone();
            updated_native.info = Some(info_fixture(
                "TITLE-UPDATED",
                "SYSTEM-UPDATED",
                "PREVIEW-UPDATED",
                [2027, 1, 2, 3, 4, 5, 6, 1],
            ));
            edited.set_native(Some(updated_native));
            assert!(edited.unlock_gallery(77));
            let overwrite = NativeWriteOptions {
                overwrite: true,
                backup: true,
            };
            let outcome = edited
                .persist(&root, overwrite)
                .expect("confirmed overwrite");
            assert!(!outcome.native.expect("native outcome").backups.is_empty());

            let reread = SystemDataStore::load_directory(&root).expect("edited store reloads");
            let reread_native = reread.native().expect("native");
            assert_eq!(
                reread_native.unknown_body(),
                body.as_slice(),
                "unknown body stays opaque"
            );
            assert_eq!(reread_native.container.digest, system.container.digest);
            assert_eq!(
                reread_native.info.as_ref().expect("info").texts,
                ["TITLE-UPDATED", "SYSTEM-UPDATED", "PREVIEW-UPDATED"]
            );
            assert_eq!(
                reread_native.info.as_ref().expect("info").trailer,
                [2027, 1, 2, 3, 4, 5, 6, 1]
            );
            assert!(reread.gallery_unlocked(42));
            assert!(reread.gallery_unlocked(77));
            let sidecar_after =
                config_native::parse(&fs::read(root.join(SYSTEM_SIDECAR_FILE)).expect("sidecar"))
                    .expect("sidecar parses");
            let unknown = sidecar_after
                .block("unknown.engine")
                .expect("unknown block preserved");
            assert_eq!(unknown.payload, vec![0xde, 0xad, 0xbe, 0xef]);
            assert_eq!(
                sidecar_after.trailing,
                vec![0x07, 0x00, 0x00, 0x00, 0x11, 0x22]
            );
            assert_eq!(
                fs::read(root.join("data000.dat.bak")).expect("backup exists"),
                first_bytes.0
            );
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn system_save_rejects_non_system_slots_and_corrupt_sidecar() {
        let slot = plain_slot_import(1, b"manual-body");
        assert_eq!(
            SystemSaveData::from_import(&slot)
                .expect_err("manual slot rejects")
                .kind,
            NativeIssueKind::Unsupported
        );
        let auxiliary = plain_slot_import(201, b"aux-body");
        assert_eq!(
            SystemSaveData::from_import(&auxiliary)
                .expect_err("aux slot rejects")
                .kind,
            NativeIssueKind::Unsupported
        );

        let root = temp_root("reject-sidecar");
        // Corrupt sidecar containers are rejected without touching native files.
        fs::write(root.join(SYSTEM_SIDECAR_FILE), b"\x01\x00\x00\x00bad").expect("bad sidecar");
        assert!(SystemDataStore::load_directory(&root).is_err());

        // A sidecar without the core progress block is rejected.
        let mut doc = NativeConfigDocument::default();
        doc.blocks.push(NativeConfigBlock {
            tag: "other".to_string(),
            payload: vec![1, 2, 3],
        });
        fs::write(
            root.join(SYSTEM_SIDECAR_FILE),
            doc.serialize().expect("serialize"),
        )
        .expect("sidecar");
        assert!(SystemDataStore::load_directory(&root).is_err());

        // Unknown version in a valid payload is rejected as unsupported.
        let progress = SystemProgress {
            version: 99,
            ..Default::default()
        };
        let json = serde_json::to_vec(&progress).expect("json");
        let payload = encode_savedata(&json, CompressionKind::Raw).expect("container");
        let mut doc = NativeConfigDocument::default();
        doc.blocks.push(NativeConfigBlock {
            tag: SYSTEM_SIDECAR_TAG.to_string(),
            payload,
        });
        fs::write(
            root.join(SYSTEM_SIDECAR_FILE),
            doc.serialize().expect("serialize"),
        )
        .expect("sidecar");
        match SystemDataStore::load_directory(&root) {
            Err(LucaError::Unsupported(_)) => {}
            other => panic!("expected unsupported version, got {other:?}"),
        }

        // System metadata without a container is rejected as a missing container.
        let root = temp_root("reject-missing-container");
        fs::write(
            root.join("data000.info"),
            native::encode_info(&info_fixture("T", "L", "", [0; 8])).expect("info"),
        )
        .expect("info only");
        assert!(SystemDataStore::load_directory(&root).is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn system_save_thumbnail_format_and_writes_stay_in_declared_directory() {
        let root = temp_root("thumb");
        let mut system = system_fixture(b"body", CompressionKind::Raw, true);
        let encoded = system.encode().expect("encodes");
        let png = encoded.thumbnail.expect("thumbnail present");
        let report = native::parse_thumbnail(&png).expect("thumbnail parses");
        assert_eq!((report.width, report.height), (328, 184));
        assert_eq!(
            (report.bit_depth, report.color_type, report.interlace),
            (8, 2, 0)
        );

        // A replacement canvas of another size still encodes to the recorded
        // thumbnail dimensions and PNG format.
        system.thumbnail.as_mut().expect("thumb").canvas =
            Canvas::new(640, 360).expect("canvas");
        let encoded = system.encode().expect("resized thumbnail encodes");
        let report =
            native::parse_thumbnail(encoded.thumbnail.as_ref().expect("thumb")).expect("parses");
        assert_eq!((report.width, report.height), (328, 184));

        let parent = root.join("declared");
        fs::create_dir_all(&parent).expect("declared dir");
        let outside = root.join("outside.txt");
        fs::write(&outside, b"outside").expect("outside");
        system
            .write(&parent, NativeWriteOptions::default())
            .expect("writes inside");
        assert_eq!(fs::read(&outside).expect("outside"), b"outside");
        assert!(parent.join("data000.dat").is_file());
        assert!(parent.join("data000.info").is_file());
        assert!(parent.join("data000.thm").is_file());

        // A plain file name that could escape is refused.
        assert!(
            write_declared_file(&parent, "../escape", b"x", NativeWriteOptions::default()).is_err()
        );
        let _ = fs::remove_dir_all(&root);
    }
}
