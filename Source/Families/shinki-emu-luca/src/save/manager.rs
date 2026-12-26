//! Save-data manager: slot directory listing, native writes, deletion and
//! shared system-progress persistence for the save/load interface.
//!
//! Every file operation goes through the declared save directory and the
//! shared native write/delete rules: existing targets require confirmation,
//! symbol links and non-regular files are rejected before any file changes,
//! and the original opaque version-1 container body stays untouched when an
//! existing version-1 native slot is overwritten. Extended (A) slots are
//! re-encoded from core state so changed variable banks and build time
//! persist. Slots without a native body fall back to the core `LUCASV01`
//! container below the same directory.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::LucaError;
use crate::save::format::{SaveFile, SlotCoreState};
use crate::save::native::{
    self, CompressionKind, NativeBodyFrame, NativeBodyTables, NativeInfo, NativeScriptPosition,
    NativeSlotClass,
    NativeSlotImport, NativeSlotWrite, NativeVariant, NativeVarCounts, NativeWriteOptions,
    NativeWriteOutcome, AUXILIARY_SLOT_BASE, SYSTEM_SLOT,
};
use crate::save::system::{SaveSlotSummary, SystemDataStore, SystemWriteOutcome};
use crate::save::{same_path, SaveRootAccess, SaveRootPlan};
use crate::scene::{Canvas, Scene};
use crate::vm::state::State;

/// Highest manual slot number below the auxiliary slot range.
pub const MANUAL_SLOT_LIMIT: u32 = AUXILIARY_SLOT_BASE - 1;
/// Default quick-save slot when the executable does not name one.
pub const DEFAULT_QUICK_SLOT: u32 = AUXILIARY_SLOT_BASE + 1;
/// Default autosave slot when the executable does not name one.
pub const DEFAULT_AUTOSAVE_SLOT: u32 = AUXILIARY_SLOT_BASE;

/// How one slot was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveWriteMode {
    Native,
}

impl SaveWriteMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Native => "native",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveWriteOutcome {
    pub slot: u32,
    pub mode: SaveWriteMode,
    pub overwritten: bool,
    pub files: NativeWriteOutcome,
    pub system: Option<SystemWriteOutcome>,
}

/// Capture context for one native slot write through the save-data manager.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SaveSlotContext {
    pub stage:Option<crate::ui::stage::StageSnapshot>,
    pub continuation:Option<super::continuation::Continuation>,
    /// Compressed rewind checkpoints, separate from the native body.
    pub history: Option<Vec<u8>>,
    pub audio: Option<crate::audio::mixer::AudioSnapshot>,
    pub script_position: Option<NativeScriptPosition>,
    pub script_name: Option<String>,
    /// Version-1 `_build_count` value for the script slot, when available.
    pub script_build_count: Option<u16>,
    /// A `_build_time` value for the script slot, when available.
    pub script_build_time: Option<u32>,
    /// A script handle (`state+0x2458`) for the current script slot.
    pub script_handle: Option<u64>,
    /// A `_varnum` variable-bank sizes, when available.
    pub script_var_counts: Option<NativeVarCounts>,
    /// A return-stack depth (`state+0x3F40`).
    pub script_depth: Option<u16>,
    /// A caller frames, outer-to-inner.
    pub script_frames: Option<Vec<NativeBodyFrame>>,
    pub confirmed_overwrite: bool,
    pub backup: bool,
    /// Runtime title written into the first `.info` text field of a new slot.
    pub title: Option<String>,
    /// Current legal host time tail written into new `.info` metadata; the
    /// system clock is used when the caller injects none.
    pub trailer: Option<[u16; 8]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveDeleteOutcome {
    pub slot: u32,
    pub removed: bool,
    pub files: NativeWriteOutcome,
    pub system: Option<SystemWriteOutcome>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClearSavesOutcome {
    pub removed_files: Vec<String>,
    pub backups: Vec<String>,
    pub system: Option<SystemWriteOutcome>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotLoadState {
    Ready,
    /// The container was imported but its body failed the verified decoder.
    BodyRejected,
    /// Hidden system-data slot; not a user loadable slot and not rejected.
    System,
}

/// Slot directory view shared by the save/load UI and session diagnostics.
#[derive(Clone, Debug, Default)]
pub struct SaveDataManager {
    directory: PathBuf,
    writable: bool,
    read_only_sources: Vec<PathBuf>,
    read_only_slots: BTreeSet<u32>,
    native_slots: BTreeMap<u32, NativeSlotImport>,
    fallback_slots: BTreeMap<u32, SaveFile>,
    store: SystemDataStore,
    variant_hint: Option<NativeVariant>,
    native_variant: Option<NativeVariant>,
    pub variant_conflicts: usize,
    pub rejected: usize,
    pub ignored: usize,
    pub skipped: usize,
    pub store_error: bool,
    pub fallback_errors: usize,
}

impl SaveDataManager {
    /// Read the declared save directory without modifying any file. A missing
    /// directory starts empty; malformed native files are counted and skipped
    /// by the shared importer.
    pub fn load(directory: &Path) -> Result<Self, LucaError> {
        Self::load_with_variant_hint(directory, None)
    }

    /// Read the declared save directory with a variant hint learned from
    /// explicit read-only reference directories. Existing slots in the
    /// declared directory take precedence over the hint.
    pub fn load_with_variant_hint(
        directory: &Path,
        variant_hint: Option<NativeVariant>,
    ) -> Result<Self, LucaError> {
        Self::load_with_sources(directory, true, &[], variant_hint)
    }

    /// Read an explicit read-only save root. Every mutating operation is
    /// refused without touching any file.
    pub fn load_read_only(directory: &Path) -> Result<Self, LucaError> {
        Self::load_with_sources(directory, false, &[], None)
    }

    /// Read the writable root plus explicit read-only roots in priority order.
    /// Slots from read-only roots take precedence over same-numbered writable
    /// slots, and writes always go to the writable directory only.
    pub fn load_with_sources(
        directory: &Path,
        writable: bool,
        read_only_sources: &[PathBuf],
        variant_hint: Option<NativeVariant>,
    ) -> Result<Self, LucaError> {
        let mut manager = Self {
            directory: directory.to_path_buf(),
            writable,
            read_only_sources: read_only_sources.to_vec(),
            variant_hint,
            ..Self::default()
        };
        if fs::symlink_metadata(directory).is_ok() {
            let report = native::import_directory(directory)?;
            manager.rejected = report.rejected.len();
            manager.ignored = report.ignored;
            manager.skipped = report.skipped;
            for slot in report.slots {
                let variant = slot.container.variant;
                match manager.native_variant {
                    None => manager.native_variant = Some(variant),
                    Some(existing) if existing != variant => {
                        manager.variant_conflicts = manager.variant_conflicts.saturating_add(1);
                    }
                    Some(_) => {}
                }
                if !manager.writable {
                    manager.read_only_slots.insert(slot.slot);
                }
                manager.native_slots.insert(slot.slot, slot);
            }
            manager.fallback_slots = read_fallback_slots(directory, &mut manager.fallback_errors);
            if !manager.writable {
                for slot in manager.fallback_slots.keys().copied().collect::<Vec<_>>() {
                    manager.read_only_slots.insert(slot);
                }
            }
            match SystemDataStore::load_directory(directory) {
                Ok(store) => manager.store = store,
                Err(_) => {
                    manager.store_error = true;
                    manager.store = SystemDataStore::default();
                }
            }
        }
        for source in read_only_sources {
            if same_path(source, directory) || fs::symlink_metadata(source).is_err() {
                continue;
            }
            let Ok(report) = native::import_directory(source) else {
                manager.rejected = manager.rejected.saturating_add(1);
                continue;
            };
            manager.rejected = manager.rejected.saturating_add(report.rejected.len());
            manager.ignored = manager.ignored.saturating_add(report.ignored);
            manager.skipped = manager.skipped.saturating_add(report.skipped);
            for slot in report.slots {
                if manager.native_variant.is_none() {
                    manager.native_variant = Some(slot.container.variant);
                }
                let slot_number = slot.slot;
                manager.fallback_slots.remove(&slot_number);
                manager.native_slots.insert(slot_number, slot);
                manager.read_only_slots.insert(slot_number);
            }
            let mut errors = 0usize;
            let fallback = read_fallback_slots(source, &mut errors);
            manager.fallback_errors = manager.fallback_errors.saturating_add(errors);
            for (slot, save) in fallback {
                manager.native_slots.remove(&slot);
                manager.fallback_slots.insert(slot, save);
                manager.read_only_slots.insert(slot);
            }
        }
        Ok(manager)
    }

    /// Read using a resolved root plan: writes go to the plan's writable root
    /// and every listed root participates in priority order, so slots from a
    /// higher-priority root shadow same-numbered lower-priority slots.
    pub fn load_with_plan(
        plan: &SaveRootPlan,
        variant_hint: Option<NativeVariant>,
    ) -> Result<Self, LucaError> {
        let writable = plan.can_write_to(&plan.writable_root);
        let mut manager = Self {
            directory: plan.writable_root.clone(),
            writable,
            variant_hint,
            ..Self::default()
        };
        if fs::symlink_metadata(&plan.writable_root).is_ok() {
            match SystemDataStore::load_directory(&plan.writable_root) {
                Ok(store) => manager.store = store,
                Err(_) => {
                    manager.store_error = true;
                    manager.store = SystemDataStore::default();
                }
            }
        }
        for root in &plan.roots {
            if fs::symlink_metadata(&root.path).is_err() {
                continue;
            }
            let root_writable =
                root.access == SaveRootAccess::Writable && same_path(&root.path, &plan.writable_root);
            if !root_writable && !manager.read_only_sources.iter().any(|path| same_path(path, &root.path)) {
                manager.read_only_sources.push(root.path.clone());
            }
            let Ok(report) = native::import_directory(&root.path) else {
                manager.rejected = manager.rejected.saturating_add(1);
                continue;
            };
            manager.rejected = manager.rejected.saturating_add(report.rejected.len());
            manager.ignored = manager.ignored.saturating_add(report.ignored);
            manager.skipped = manager.skipped.saturating_add(report.skipped);
            for slot in report.slots {
                if manager.native_slots.contains_key(&slot.slot) {
                    continue;
                }
                if manager.native_variant.is_none() {
                    manager.native_variant = Some(slot.container.variant);
                } else if manager.native_variant != Some(slot.container.variant) {
                    manager.variant_conflicts = manager.variant_conflicts.saturating_add(1);
                }
                let slot_number = slot.slot;
                if !root_writable {
                    manager.read_only_slots.insert(slot_number);
                    manager.fallback_slots.remove(&slot_number);
                }
                manager.native_slots.insert(slot_number, slot);
            }
            let mut errors = 0usize;
            let fallback = read_fallback_slots(&root.path, &mut errors);
            manager.fallback_errors = manager.fallback_errors.saturating_add(errors);
            for (slot, save) in fallback {
                if manager.native_slots.contains_key(&slot)
                    || manager.fallback_slots.contains_key(&slot)
                {
                    continue;
                }
                if !root_writable {
                    manager.read_only_slots.insert(slot);
                }
                manager.fallback_slots.insert(slot, save);
            }
        }
        Ok(manager)
    }

    pub fn is_writable(&self) -> bool {
        self.writable
    }

    pub fn read_only_sources(&self) -> &[PathBuf] {
        &self.read_only_sources
    }

    pub fn read_only_slots(&self) -> &BTreeSet<u32> {
        &self.read_only_slots
    }

    pub fn read_only_slot_count(&self) -> usize {
        self.read_only_slots.len()
    }

    fn ensure_writable(&self) -> Result<(), LucaError> {
        if !self.writable {
            return Err(LucaError::Invalid(
                "save root is read-only until it is configured as writable".to_string(),
            ));
        }
        Ok(())
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Native container variant selected for new slots. An explicit runtime
    /// hint derived from executable features wins over variants observed in
    /// loaded slots; loaded slots remain the fallback when no hint exists.
    pub fn native_variant(&self) -> Option<NativeVariant> {
        self.variant_hint.or(self.native_variant)
    }

    pub fn set_variant_hint(&mut self, hint: Option<NativeVariant>) {
        self.variant_hint = hint;
    }

    pub fn slot_state(&self, slot: u32) -> Option<&SlotCoreState> {
        // A native slot can be replaced independently, or shadowed by a
        // different root. Never graft stale variables onto that new body.
        let native=self.native_slots.get(&slot)?;
        let summary=self.store.save_slots().get(&slot)?;
        if native.container.raw.len()!=summary.payload_bytes
            || native.container.raw_hash!=summary.payload_hash
        {
            return None;
        }
        self.store.slot_state(slot)
    }

    /// Read only the companion paired with this slot state. A missing,
    /// replaced or damaged companion must never be attached to a new slot.
    pub(crate) fn history_bytes(&self, slot: u32, expected: u64) -> Result<Vec<u8>, LucaError> {
        use std::io::Read;
        let path = self.directory.join(native::history_name(slot));
        let meta = fs::symlink_metadata(&path)?;
        let limit = native::MAX_NATIVE_FILE_BYTES as u64;
        if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > limit {
            return Err(LucaError::Invalid("invalid rewind companion".into()));
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        fs::File::open(path)?.take(limit + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit || native::fnv1a64(&bytes) != expected {
            return Err(LucaError::Invalid("rewind companion mismatch".into()));
        }
        Ok(bytes)
    }

    pub fn slot_states(&self) -> &BTreeMap<u32, SlotCoreState> {
        self.store.slot_states()
    }

    pub fn native_slots(&self) -> &BTreeMap<u32, NativeSlotImport> {
        &self.native_slots
    }

    pub fn fallback_slots(&self) -> &BTreeMap<u32, SaveFile> {
        &self.fallback_slots
    }

    pub fn native_slot(&self, slot: u32) -> Option<&NativeSlotImport> {
        self.native_slots.get(&slot)
    }

    pub fn fallback_slot(&self, slot: u32) -> Option<&SaveFile> {
        self.fallback_slots.get(&slot)
    }

    pub fn store(&self) -> &SystemDataStore {
        &self.store
    }

    pub fn store_mut(&mut self) -> &mut SystemDataStore {
        &mut self.store
    }

    pub fn occupancy(&self) -> BTreeSet<u32> {
        self.native_slots
            .keys()
            .chain(self.fallback_slots.keys())
            .copied()
            .collect()
    }

    /// Whether a listed slot can be handed to the session, distinguishing a
    /// rejected container (never listed) from a listed slot whose body decoder
    /// rejected the payload.
    pub fn slot_load_state(&self, slot: u32) -> Option<SlotLoadState> {
        if !self.native_slots.contains_key(&slot) && !self.fallback_slots.contains_key(&slot) {
            return None;
        }
        if native::classify_slot(slot) == native::NativeSlotClass::System {
            return Some(SlotLoadState::System);
        }
        if self.slot_state(slot).is_some() || self.fallback_slots.contains_key(&slot) {
            return Some(SlotLoadState::Ready);
        }
        let native = self.native_slots.get(&slot)?;
        Some(if native.decode_body().is_ok() {
            SlotLoadState::Ready
        } else {
            SlotLoadState::BodyRejected
        })
    }

    pub fn is_occupied(&self, slot: u32) -> bool {
        self.native_slots.contains_key(&slot) || self.fallback_slots.contains_key(&slot)
    }

    pub fn slot_summaries(&self) -> BTreeMap<u32, SaveSlotSummary> {
        self.store.save_slots().clone()
    }

    /// Most frequent non-empty title carried by slots already listed from
    /// the declared or read-only roots; generic metadata source when the
    /// caller has no runtime title.
    fn existing_native_title(&self) -> Option<String> {
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for slot in self.native_slots.values() {
            if let Some(info) = &slot.info
                && let Some(title) = info.texts.first()
                && !title.is_empty()
            {
                *counts.entry(title.as_str()).or_default() += 1;
            }
        }
        counts
            .into_iter()
            .max_by(|left, right| left.1.cmp(&right.1).then_with(|| right.0.cmp(left.0)))
            .map(|(title, _)| title.to_string())
    }

    fn new_slot_info(
        &self,
        variant: NativeVariant,
        title: Option<&str>,
        trailer: Option<[u16; 8]>,
    ) -> Result<NativeInfo, LucaError> {
        let title = title
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| self.existing_native_title())
            .unwrap_or_else(|| native::FALLBACK_NATIVE_SLOT_TITLE.to_string());
        let trailer = trailer.unwrap_or_else(native::system_time_trailer);
        native::default_info_for_variant(variant, &title, trailer)
            .map_err(|issue| LucaError::Invalid(format!("native slot metadata: {issue}")))
    }

    /// Write one save slot below the declared directory as an original native
    /// container. Existing targets require `confirmed_overwrite` before any
    /// file or store change. Missing script positions encode as zeros rather
    /// than guessing a position.
    pub fn save_slot(
        &mut self,
        slot: u32,
        state: &State,
        scene: &Scene,
        thumbnail: Canvas,
        confirmed_overwrite: bool,
        backup: bool,
    ) -> Result<SaveWriteOutcome, LucaError> {
        self.save_slot_at(
            slot,
            state,
            scene,
            thumbnail,
            SaveSlotContext {
                confirmed_overwrite,
                backup,
                ..SaveSlotContext::default()
            },
        )
    }

    /// Write one native save slot with the verified script position captured
    /// from the running core, if any.
    pub fn save_slot_at(
        &mut self,
        slot: u32,
        state: &State,
        scene: &Scene,
        thumbnail: Canvas,
        context: SaveSlotContext,
    ) -> Result<SaveWriteOutcome, LucaError> {
        let SaveSlotContext {
            stage,
            continuation,
            history,
            audio,
            script_position,
            script_name,
            script_build_count,
            script_build_time,
            script_handle,
            script_var_counts,
            script_depth,
            script_frames,
            confirmed_overwrite,
            backup,
            title,
            trailer,
        } = context;
        if history.as_ref().is_some_and(|data| data.is_empty() || data.len()>native::MAX_NATIVE_FILE_BYTES) {
            return Err(LucaError::Invalid("invalid rewind companion size".into()));
        }
        if script_depth.is_some_and(|depth|depth>8)
            || script_frames.as_ref().is_some_and(|frames|frames.len()>8)
        {
            return Err(LucaError::Unsupported(
                "the native slot cannot encode more than eight return frames".into(),
            ));
        }
        if let (Some(depth),Some(frames))=(script_depth,&script_frames)
            && usize::from(depth)!=frames.len()
        {
            return Err(LucaError::Invalid("return stack depth and frame count differ".into()));
        }
        let script_depth=script_depth.or_else(||script_frames.as_ref().map(|frames|frames.len()as u16));
        let script_frames = script_frames.map(|frames| {
            let mut slots = [NativeBodyFrame::default(); 8];
            for (target, frame) in slots.iter_mut().zip(frames) {
                *target = frame;
            }
            slots
        });
        let tables = NativeBodyTables {
            script_build_count,
            script_build_time,
            var_counts: script_var_counts,
            script_array_index: script_depth,
            script_handle,
            script_frames,
            script_pairs: None,
            script_tail: None,
            script_trailer: None,
        };
        self.ensure_writable()?;
        if native::classify_slot(slot) == NativeSlotClass::System {
            return Err(LucaError::Invalid(
                "system data slot cannot be written through the save slot manager".to_string(),
            ));
        }
        let writable_native = self.native_slots.get(&slot).cloned().filter(|_| {
            !self.read_only_slots.contains(&slot) || self.has_writable_slot_files(slot)
        });
        let existing_fallback = !self.read_only_slots.contains(&slot)
            && self.fallback_slots.contains_key(&slot);
        let overwritten =
            writable_native.is_some() || existing_fallback || self.read_only_slots.contains(&slot);
        let existing_native = writable_native;
        if overwritten && !confirmed_overwrite {
            return Err(LucaError::Invalid(
                "save slot already exists and overwrite is not confirmed".to_string(),
            ));
        }
        let options = NativeWriteOptions {
            overwrite: confirmed_overwrite,
            backup,
        };
        let target_variant = self.native_variant().unwrap_or_default();
        let files = if let Some(existing) = existing_native {
            let variant_matches = existing.container.variant == target_variant;
            // Version-1 keeps the original opaque body and only patches the
            // script position. Extended bodies carry VM variable banks and
            // build time from core state, so overwriting an A slot must
            // re-encode the full body instead of preserving stale segments.
            let patched_body = if variant_matches
                && existing.container.variant == NativeVariant::Md5
            {
                match script_position {
                    Some(position) => native::patch_native_body_script_position_with_tables(
                        existing.container.variant,
                        &existing.container.raw,
                        position,
                        tables.clone(),
                    )
                    .ok(),
                    None => Some(existing.container.raw.clone()),
                }
            } else {
                None
            };
            if let Some(body) = patched_body {
                let info = match existing.info.clone() {
                    Some(info)
                        if native::info_has_slot_fields(existing.container.variant, &info) =>
                    {
                        info
                    }
                    _ => self.new_slot_info(
                        existing.container.variant,
                        title.as_deref(),
                        trailer,
                    )?,
                };
                let draft = NativeSlotWrite {
                    slot,
                    body,
                    compression: existing.container.compression,
                    variant: existing.container.variant,
                    info: Some(info),
                    thumbnail: Some(thumbnail),
                };
                native::write_slot_components(&self.directory, &draft, options, Some(history.as_deref()))?
            } else {
                let fallback = native::decode_native_body(
                    existing.container.variant,
                    &existing.container.raw,
                )
                .ok()
                .map(|state| state.script_position());
                let position = script_position.or(fallback);
                let save =
                    SaveFile::capture_with_position(state, scene, thumbnail, position);
                let mut tables = tables;
                if variant_matches && target_variant == NativeVariant::Xxh64
                    && let Some((tail, trailer)) =
                        native::a_preserved_tail_sections(&existing.container.raw)
                {
                    tables.script_tail = Some(tail);
                    tables.script_trailer = Some(trailer);
                }
                let info = if variant_matches {
                    match existing.info.clone() {
                        Some(info)
                            if native::info_has_slot_fields(target_variant, &info) =>
                        {
                            info
                        }
                        _ => self.new_slot_info(
                            target_variant,
                            title.as_deref(),
                            trailer,
                        )?,
                    }
                } else {
                    self.new_slot_info(target_variant, title.as_deref(), trailer)?
                };
                let draft = NativeSlotWrite::from_core_state_with_tables(
                    &save,
                    slot,
                    target_variant,
                    info,
                    existing.container.compression,
                    tables,
                )?;
                native::write_slot_components(&self.directory, &draft, options, Some(history.as_deref()))?
            }
        } else {
            let variant = target_variant;
            let save = SaveFile::capture_with_position(state, scene, thumbnail, script_position);
            let info = self.new_slot_info(variant, title.as_deref(), trailer)?;
            let draft = NativeSlotWrite::from_core_state_with_tables(
                &save,
                slot,
                variant,
                info,
                CompressionKind::Lzw,
                tables,
            )?;
            let files = native::write_slot_components(&self.directory, &draft, options, Some(history.as_deref()))?;
            if existing_fallback {
                retire_fallback_file(&self.directory, slot, backup)?;
                self.fallback_slots.remove(&slot);
            }
            self.native_variant = Some(variant);
            files
        };
        let refreshed = native::import_directory(&self.directory)?;
        if let Some(updated) = refreshed.slots.into_iter().find(|entry| entry.slot == slot) {
            self.store.register_slot(&updated);
            self.native_slots.insert(slot, updated);
            self.read_only_slots.remove(&slot);
        }
        self.store.set_slot_state(
            slot,
            SlotCoreState {
                stage,
                continuation,
                history_hash: history.as_deref().map(native::fnv1a64),
                audio,
                state: state.snapshot(),
                scene: scene.snapshot(),
                script_position,
                script_name,
            },
        );
        let system = Some(self.persist_store()?);
        Ok(SaveWriteOutcome {
            slot,
            mode: SaveWriteMode::Native,
            overwritten,
            files,
            system,
        })
    }

    /// Delete one slot's declared files after confirmation. Existing files are
    /// backed up as `.bak` copies when `backup` is set.
    pub fn delete_slot(
        &mut self,
        slot: u32,
        confirmed: bool,
        backup: bool,
    ) -> Result<SaveDeleteOutcome, LucaError> {
        self.ensure_writable()?;
        if native::classify_slot(slot) == NativeSlotClass::System {
            return Err(LucaError::Invalid(
                "system data slot cannot be deleted through the save slot manager".to_string(),
            ));
        }
        let occupied = self.is_occupied(slot);
        if occupied && !confirmed {
            return Err(LucaError::Invalid(
                "save slot deletion is not confirmed".to_string(),
            ));
        }
        if self.read_only_slots.contains(&slot) && !self.has_writable_slot_files(slot) {
            return Err(LucaError::Invalid(
                "save slot belongs to a read-only save root".to_string(),
            ));
        }
        let files = native::delete_slot_files(
            &self.directory,
            slot,
            NativeWriteOptions {
                overwrite: confirmed,
                backup,
            },
        )?;
        let removed_native = if self.read_only_slots.contains(&slot) {
            !files.removed.is_empty()
        } else {
            self.native_slots.remove(&slot).is_some()
        };
        let removed_fallback = if self.read_only_slots.contains(&slot) {
            false
        } else {
            self.fallback_slots.remove(&slot).is_some()
        };
        let removed = removed_native || removed_fallback || !files.removed.is_empty();
        let system = if removed {
            self.store.remove_slot(slot);
            Some(self.persist_store()?)
        } else {
            None
        };
        Ok(SaveDeleteOutcome {
            slot,
            removed,
            files,
            system,
        })
    }

    /// Clear every slot component below the declared directory and reset the
    /// shared system progress. Existing files require confirmation and can be
    /// kept as `.bak` copies.
    pub fn clear_all(
        &mut self,
        confirmed: bool,
        backup: bool,
    ) -> Result<ClearSavesOutcome, LucaError> {
        self.ensure_writable()?;
        let occupied = !self.occupancy().is_empty();
        if occupied && !confirmed {
            return Err(LucaError::Invalid(
                "saving data deletion is not confirmed".to_string(),
            ));
        }
        let files = native::clear_slot_files(
            &self.directory,
            NativeWriteOptions {
                overwrite: confirmed,
                backup,
            },
        )?;
        self.native_slots
            .retain(|slot, _| self.read_only_slots.contains(slot));
        self.fallback_slots
            .retain(|slot, _| self.read_only_slots.contains(slot));
        self.store.set_native(None);
        self.store.reset_progress();
        self.store.clear_slot_states();
        let system = Some(self.persist_store()?);
        Ok(ClearSavesOutcome {
            removed_files: files.removed,
            backups: files.backups,
            system,
        })
    }

    /// Persist the shared system sidecar below the declared directory only.
    pub fn persist_store(&self) -> Result<SystemWriteOutcome, LucaError> {
        self.ensure_writable()?;
        let sidecar = self.store.write_sidecar(
            &self.directory,
            NativeWriteOptions {
                overwrite: true,
                backup: true,
            },
        )?;
        Ok(SystemWriteOutcome {
            native: None,
            sidecar: Some(sidecar),
        })
    }

    /// Register one imported native slot in the shared system store.
    pub fn register_native(&mut self, import: &NativeSlotImport) -> bool {
        if import.slot == SYSTEM_SLOT {
            return false;
        }
        if self.native_variant.is_none() {
            self.native_variant = Some(import.container.variant);
        }
        self.native_slots.insert(import.slot, import.clone());
        self.store.register_slot(import);
        true
    }

    fn has_writable_slot_files(&self, slot: u32) -> bool {
        let names = native::NativeSlotFileNames::for_slot(slot);
        let Ok(names) = names else {
            return false;
        };
        [names.data, names.info, names.thumbnail]
            .iter()
            .any(|name| self.directory.join(name).is_file())
    }
}

fn retire_fallback_file(directory: &Path, slot: u32, backup: bool) -> Result<(), LucaError> {
    let name = format!("data{slot:03}.luca");
    let path = directory.join(&name);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(LucaError::Invalid(format!(
            "legacy save target {name} is not a regular file"
        )));
    }
    if backup {
        let backup_name = format!("{name}.bak");
        let backup_path = directory.join(&backup_name);
        if let Ok(meta) = fs::symlink_metadata(&backup_path)
            && (meta.file_type().is_symlink() || !meta.is_file())
        {
            return Err(LucaError::Invalid(format!(
                "legacy save backup target {backup_name} is not a regular file"
            )));
        }
        let bytes = fs::read(&path)?;
        fs::write(&backup_path, bytes)?;
    }
    fs::remove_file(&path)?;
    Ok(())
}

fn read_fallback_slots(
    directory: &Path,
    errors: &mut usize,
) -> BTreeMap<u32, SaveFile> {
    let mut slots = BTreeMap::new();
    let Ok(entries) = fs::read_dir(directory) else {
        return slots;
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Some(slot) = fallback_slot_of(&name) else {
            continue;
        };
        names.push((slot, name));
    }
    names.sort();
    for (slot, name) in names.into_iter().take(native::MAX_NATIVE_SCAN_ENTRIES) {
        let path = directory.join(&name);
        let Ok(meta) = fs::symlink_metadata(&path) else {
            *errors += 1;
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            *errors += 1;
            continue;
        }
        match SaveFile::read(&path) {
            Ok(save) => {
                slots.insert(slot, save);
            }
            Err(_) => *errors += 1,
        }
    }
    slots
}

/// Deterministic summary of a resolved save-root plan and the read-only
/// external slots it exposes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SaveRootSummary {
    pub roots: usize,
    pub read_only_roots: usize,
    pub invalid_config: usize,
    pub invalid_environment: usize,
    pub invalid_native: usize,
    pub slots: usize,
    pub visible: usize,
    pub thumbs: usize,
    pub decoded: usize,
    pub verified_fields: usize,
    pub unknown_fields: usize,
    pub unknown_bytes: usize,
    pub rejected: usize,
    pub ignored: usize,
    pub skipped: usize,
    pub digest: u64,
}

impl SaveRootSummary {
    pub fn summary_line(&self) -> String {
        format!(
            "save_load_external_summary roots={} read_only_roots={} invalid_config={} invalid_environment={} invalid_native={} slots={} visible={} thumbs={} decoded={} verified_fields={} unknown_fields={} unknown_bytes={} rejected={} ignored={} skipped={} digest={:016x}",
            self.roots,
            self.read_only_roots,
            self.invalid_config,
            self.invalid_environment,
            self.invalid_native,
            self.slots,
            self.visible,
            self.thumbs,
            self.decoded,
            self.verified_fields,
            self.unknown_fields,
            self.unknown_bytes,
            self.rejected,
            self.ignored,
            self.skipped,
            self.digest
        )
    }
}

pub fn save_root_plan_line(plan: &SaveRootPlan) -> String {
    let lines: Vec<String> = plan
        .roots
        .iter()
        .enumerate()
        .map(|(index, root)| {
            format!(
                "root={index} source={} access={}",
                root.source.label(),
                root.access.label()
            )
        })
        .collect();
    let digest = native::fnv1a64(lines.join("\n").as_bytes());
    let writable = plan
        .roots
        .iter()
        .filter(|root| root.access == SaveRootAccess::Writable)
        .count();
    let sources: Vec<String> = plan
        .roots
        .iter()
        .map(|root| format!("{}:{}", root.source.label(), root.access.label()))
        .collect();
    format!(
        "save_load_root_summary roots={} read_only={} writable={} invalid_config={} invalid_environment={} invalid_native={} sources=[{}] digest={:016x}",
        plan.roots.len(),
        plan.roots.len().saturating_sub(writable),
        writable,
        plan.invalid_config,
        plan.invalid_environment,
        plan.invalid_native,
        sources.join(","),
        digest
    )
}

pub fn summarize_save_roots(
    plan: &SaveRootPlan,
    ui_plan: Option<&crate::ui::save_load::SaveLoadPlan>,
    config: &crate::config::GlobalConfig,
) -> SaveRootSummary {
    let mut summary = SaveRootSummary {
        roots: plan.roots.len(),
        read_only_roots: plan.read_only_roots().len(),
        invalid_config: plan.invalid_config,
        invalid_environment: plan.invalid_environment,
        invalid_native: plan.invalid_native,
        ..SaveRootSummary::default()
    };
    let mut lines = Vec::new();
    for (index, root) in plan.roots.iter().enumerate() {
        let writable = root.access == SaveRootAccess::Writable;
        let manager = SaveDataManager::load_with_sources(&root.path, writable, &[], None);
        let Ok(manager) = manager else {
            summary.rejected = summary.rejected.saturating_add(1);
            lines.push(format!(
                "root={index} source={} access={} slots=0 visible=0 thumbs=0 decoded=0 verified=0 unknown_fields=0 unknown_bytes=0 rejected=1 ignored=0 skipped=0",
                root.source.label(),
                root.access.label()
            ));
            continue;
        };
        let occupied = manager.occupancy();
        let visible = if let Some(ui_plan) = ui_plan {
            occupied
                .iter()
                .filter(|slot| {
                    **slot != 0
                        && (0..ui_plan.diagnostics.pages).any(|page| {
                            ui_plan
                                .page_slots_with_occupied(
                                    config,
                                    crate::ui::save_load::SaveLoadMode::Load,
                                    page,
                                    &occupied,
                                )
                                .contains(slot)
                        })
                })
                .count()
        } else {
            occupied.iter().filter(|slot| **slot != 0).count()
        };
        let mut thumbs = 0usize;
        let mut decoded = 0usize;
        let mut verified_fields = 0usize;
        let mut unknown_fields = 0usize;
        let mut unknown_bytes = 0usize;
        for slot in manager.native_slots().values() {
            if slot.thumbnail.is_some() {
                thumbs += 1;
            }
            if let Ok(body) = slot.decode_body() {
                decoded += 1;
                verified_fields += body.verified_fields;
                unknown_fields += body.unknown_fields;
                unknown_bytes += body.unknown_bytes;
            }
        }
        summary.slots = summary.slots.saturating_add(occupied.len());
        summary.visible = summary.visible.saturating_add(visible);
        summary.thumbs = summary.thumbs.saturating_add(thumbs);
        summary.decoded = summary.decoded.saturating_add(decoded);
        summary.verified_fields = summary.verified_fields.saturating_add(verified_fields);
        summary.unknown_fields = summary.unknown_fields.saturating_add(unknown_fields);
        summary.unknown_bytes = summary.unknown_bytes.saturating_add(unknown_bytes);
        summary.rejected = summary.rejected.saturating_add(manager.rejected);
        summary.ignored = summary.ignored.saturating_add(manager.ignored);
        summary.skipped = summary.skipped.saturating_add(manager.skipped);
        lines.push(format!(
            "root={index} source={} access={} slots={} visible={visible} thumbs={thumbs} decoded={decoded} verified={verified_fields} unknown_fields={unknown_fields} unknown_bytes={unknown_bytes} rejected={} ignored={} skipped={}",
            root.source.label(),
            root.access.label(),
            occupied.len(),
            manager.rejected,
            manager.ignored,
            manager.skipped
        ));
    }
    lines.sort();
    summary.digest = native::fnv1a64(lines.join("\n").as_bytes());
    summary
}

fn fallback_slot_of(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("data")?;
    let stem = rest.strip_suffix(".luca")?;
    if stem.len() < 3 || !stem.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    stem.parse::<u32>().ok()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;
    use crate::save::native::{NativeVarCounts, NativeVariant};

    fn temp_root(tag: &str) -> PathBuf {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "luca-manager-{}-{}-{tag}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temp root");
        path
    }

    fn canvas_fixture() -> Canvas {
        let mut canvas = Canvas::new(2, 2).expect("canvas");
        for pixel in canvas.pixels.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
        canvas
    }

    #[test]
    fn overwriting_extended_slot_persists_changed_variable_banks() {
        let root = temp_root("overwrite-xxh64");
        let mut manager = SaveDataManager::load_with_variant_hint(
            &root,
            Some(NativeVariant::Xxh64),
        )
        .expect("manager opens");
        let counts = NativeVarCounts {
            byte_vars: 1,
            int_vars: 1,
            flag_vars: 6,
            high_u16_vars: 1,
            ..NativeVarCounts::default()
        };
        let trailer = [2026u16, 12, 18, 12, 0, 0, 0, 0];
        let scene = Scene::new();

        let mut state = State::new();
        state.set_int(6001, 1);
        state.set_int(10001, 1);
        state.set_int(30001, 100);
        let first_position = NativeScriptPosition {
            script_slot: 7,
            script_offset: 0x100,
        };
        manager
            .save_slot_at(
                7,
                &state,
                &scene,
                canvas_fixture(),
                SaveSlotContext {
                    script_position: Some(first_position),
                    script_build_time: Some(0x1111_1111),
                    script_var_counts: Some(counts),
                    confirmed_overwrite: false,
                    backup: false,
                    title: Some("TEST TITLE".to_string()),
                    trailer: Some(trailer),
                    ..SaveSlotContext::default()
                },
            )
            .expect("initial extended slot writes");

        state.set_int(6, 1);
        state.set_int(6001, 9);
        state.set_int(10001, 42);
        state.set_int(30001, 1920);
        let second_position = NativeScriptPosition {
            script_slot: 11,
            script_offset: 0x0abcde,
        };
        let outcome = manager
            .save_slot_at(
                7,
                &state,
                &scene,
                canvas_fixture(),
                SaveSlotContext {
                    script_position: Some(second_position),
                    script_build_time: Some(0x2222_2222),
                    script_handle: Some(0x1234_5678_9abc_def0),
                    script_var_counts: Some(counts),
                    script_depth: Some(1),
                    script_frames: Some(vec![NativeBodyFrame {
                        slot: 6,
                        aux: 7,
                        offset: 0x123,
                        build_time: 0x4321,
                        handle: 0x8877_6655_4433_2211,
                    }]),
                    confirmed_overwrite: true,
                    backup: false,
                    title: Some("TEST TITLE".to_string()),
                    trailer: Some(trailer),
                    ..SaveSlotContext::default()
                },
            )
            .expect("existing extended slot overwrites");
        assert!(outcome.overwritten);

        let report = native::import_directory(&root).expect("saved directory imports");
        let saved = report
            .slots
            .iter()
            .find(|slot| slot.slot == 7)
            .expect("overwritten slot listed");
        assert_eq!(saved.container.variant, NativeVariant::Xxh64);
        let body = saved.decode_body().expect("overwritten body decodes");
        assert_eq!(body.script_position(), second_position);
        assert_eq!(body.script_build_time(), Some(0x2222_2222));
        assert_eq!(body.script_vars.get(&6), Some(&1));
        assert_eq!(body.script_vars.get(&6001), Some(&9));
        assert_eq!(body.script_vars.get(&10001), Some(&42));
        assert_eq!(body.script_vars.get(&30001), Some(&1920));
        assert_eq!(body.script_handle, Some(0x1234_5678_9abc_def0));
        assert_eq!(body.script_array_index, 1);
        assert_eq!(body.script_frames[0].slot, 6);
        assert_eq!(body.script_frames[0].aux, 7);
        assert_eq!(body.script_frames[0].offset, 0x123);
        assert_eq!(body.script_frames[0].build_time, 0x4321);
        assert_eq!(body.script_frames[0].handle, 0x8877_6655_4433_2211);

        let _ = fs::remove_dir_all(&root);
    }
}



