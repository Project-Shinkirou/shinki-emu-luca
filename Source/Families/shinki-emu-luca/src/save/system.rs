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

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct ReadHistory {
    all: bool,
    seen: BTreeSet<(u16,u16)>,
    #[serde(default)]
    choices:BTreeSet<(u16,u16,u16)>,
}

/// Persisted progress shared by clear-save, gallery unlock, voice collection
/// and save-data management.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SystemProgress {
    pub version: u32,
    pub cleared: bool,
    /// Read messages by declared script slot and 14-bit message index.
    /// These are core-side records and never alter an imported native file.
    pub read_messages: BTreeSet<(u16, u16)>,
    pub selected_choices:BTreeSet<(u16,u16,u16)>,
    pub all_messages_read: bool,
    #[serde(skip_serializing_if="Option::is_none")]
    read_edition:Option<String>,
    #[serde(skip_serializing_if="BTreeMap::is_empty")]
    other_editions:BTreeMap<String,ReadHistory>,
    pub gallery_locked: BTreeSet<u16>,
    pub music_locked: BTreeSet<u32>,
    /// Script globals whose persistent semantics are selected by the profile.
    pub globals: BTreeMap<u16, i32>,
    #[serde(skip_serializing_if="String::is_empty")]
    preferences:String,
    pub music_unlocked: BTreeSet<u32>,
    pub trophies: BTreeSet<u16>,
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
            read_messages: BTreeSet::new(),
            selected_choices: BTreeSet::new(),
            all_messages_read: false,
            read_edition:None,
            other_editions:BTreeMap::new(),
            gallery_locked: BTreeSet::new(),
            music_locked: BTreeSet::new(),
            globals: BTreeMap::new(),
            preferences:String::new(),
            music_unlocked: BTreeSet::new(),
            trophies: BTreeSet::new(),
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

    pub(crate) fn merge_read_messages(&mut self, messages: &mut BTreeSet<(u16, u16)>) {
        self.progress.read_messages.append(messages);
    }

    pub(crate) fn merge_choices(&mut self,choices:&BTreeSet<(u16,u16,u16)>)->bool{
        let n=self.progress.selected_choices.len();
        self.progress.selected_choices.extend(choices.iter().copied());
        n!=self.progress.selected_choices.len()
    }

    /// A message inserted by another edition changes subsequent indices.
    /// Keep the active bank readable by older cores and retain the others.
    pub(crate) fn select_read_edition(&mut self,id:&str) {
        let p=&mut self.progress;
        if p.read_edition.as_deref()==Some(id){return;}
        let Some(old)=p.read_edition.replace(id.to_owned()) else{return;};
        let next=p.other_editions.remove(id).unwrap_or_default();
        let previous=ReadHistory{
            all:std::mem::replace(&mut p.all_messages_read,next.all),
            seen:std::mem::replace(&mut p.read_messages,next.seen),
            choices:std::mem::replace(&mut p.selected_choices,next.choices),
        };
        p.other_editions.insert(old,previous);
    }

    pub(crate) fn replace_read_history(&mut self, read:bool) {
        self.progress.read_messages.clear();
        self.progress.selected_choices.clear();
        self.progress.all_messages_read=read;
    }

    pub(crate) fn confirmed_preferences(directory:&Path)->Result<Option<String>,LucaError>{
        let Some(raw)=read_optional_sidecar(directory)? else{return Ok(None)};
        let document=decode_sidecar_document(&raw)?;
        let prefs=decode_progress(&document)?.preferences;
        Ok((!prefs.is_empty()).then_some(prefs))
    }

    pub(crate) fn set_preferences(&mut self,prefs:String)->bool{
        if self.progress.preferences==prefs{return false}
        self.progress.preferences=prefs;
        true
    }

    pub(crate) fn set_global(&mut self, id: u16, value: i32) -> bool {
        self.progress.globals.insert(id, value) != Some(value)
    }

    pub(crate) fn merge_unlocks(&mut self, state: &crate::vm::state::State) -> bool {
        let (images, music) = state.unlocks();
        let p = &mut self.progress;
        let mut dirty = false;
        for id in images {
            dirty |= p.gallery_locked.remove(&id);
            dirty |= p.gallery_unlocked.insert(u32::from(id));
        }
        for id in music {
            dirty |= p.music_locked.remove(&id);
            dirty |= p.music_unlocked.insert(id);
        }
        for &id in &state.cleared_cg {
            dirty |= p.gallery_unlocked.remove(&u32::from(id));
            dirty |= p.gallery_locked.insert(id);
        }
        for &id in &state.cleared_bgm {
            dirty |= p.music_unlocked.remove(&id);
            dirty |= p.music_locked.insert(id);
        }
        let before = p.trophies.len();
        p.trophies.extend(state.trophies.iter().copied());
        dirty || before != p.trophies.len()
    }

    pub fn progress(&self) -> &SystemProgress {
        &self.progress
    }

    /// Reset the shared progress record to its initial values.
    pub fn reset_progress(&mut self) {
        self.progress = SystemProgress {
            preferences:std::mem::take(&mut self.progress.preferences),
            ..SystemProgress::default()
        };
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
        if self.progress.save_slots.get(&slot.slot).is_some_and(|old| {
            old.payload_hash!=slot.container.raw_hash || old.payload_bytes!=slot.container.raw.len()
        }) {
            self.slot_states.remove(&slot.slot);
        }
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
mod read_edition_tests {
    use super::*;

    #[test]
    fn changing_an_edition_never_applies_shifted_read_tags_to_a_new_script() {
        let mut store=SystemDataStore::default();
        store.select_read_edition("old");
        store.merge_read_messages(&mut BTreeSet::from([(7,42)]));
        assert!(store.set_global(21,4));
        store.select_read_edition("new");
        assert!(store.progress().read_messages.is_empty());
        assert_eq!(store.progress().globals.get(&21),Some(&4));
        store.replace_read_history(true);
        let data=store.encode_sidecar().unwrap();
        let mut restored=SystemDataStore{progress:decode_progress(&decode_sidecar_document(&data).unwrap()).unwrap(),..Default::default()};
        restored.select_read_edition("old");
        assert!(!restored.progress().all_messages_read);
        assert_eq!(restored.progress().read_messages,BTreeSet::from([(7,42)]));
        restored.select_read_edition("new");
        assert!(restored.progress().all_messages_read);
    }
}
