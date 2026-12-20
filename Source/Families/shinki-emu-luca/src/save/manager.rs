//! Save-data manager: slot directory listing, native writes, deletion and
//! shared system-progress persistence for the save/load interface.
//!
//! Every file operation goes through the declared save directory and the
//! shared native write/delete rules: existing targets require confirmation,
//! symbol links and non-regular files are rejected before any file changes,
//! and the original opaque container body stays untouched when an existing
//! native slot is overwritten. Slots without a native body fall back to the
//! core `LUCASV01` container below the same directory.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::LucaError;
use crate::save::format::{SaveFile, SlotCoreState};
use crate::save::native::{
    self, CompressionKind, NativeInfo, NativeScriptPosition, NativeSlotClass, NativeSlotImport,
    NativeSlotWrite, NativeVariant, NativeWriteOptions, NativeWriteOutcome, AUXILIARY_SLOT_BASE,
    SYSTEM_SLOT,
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
    InternalFallback,
}

impl SaveWriteMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::InternalFallback => "fallback",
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
    pub script_position: Option<NativeScriptPosition>,
    pub script_name: Option<String>,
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
        self.store.slot_state(slot)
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
        if self.store.slot_state(slot).is_some() || self.fallback_slots.contains_key(&slot) {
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
            script_position,
            script_name,
            confirmed_overwrite,
            backup,
            title,
            trailer,
        } = context;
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
            let legacy_skeleton = native::is_legacy_core_skeleton(
                existing.container.variant,
                &existing.container.raw,
            );
            let variant_matches = existing.container.variant == target_variant;
            if variant_matches && !legacy_skeleton {
                let body = match script_position {
                    Some(position) => native::patch_native_body_script_position(
                        existing.container.variant,
                        &existing.container.raw,
                        position,
                    )
                    .map_err(|issue| {
                        LucaError::Invalid(format!("native slot body script update: {issue}"))
                    })?,
                    None => existing.container.raw.clone(),
                };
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
                native::write_slot(&self.directory, &draft, options)?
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
                let draft = NativeSlotWrite::from_core_state(
                    &save,
                    slot,
                    target_variant,
                    info,
                    existing.container.compression,
                )?;
                native::write_slot(&self.directory, &draft, options)?
            }
        } else {
            let variant = target_variant;
            let save = SaveFile::capture_with_position(state, scene, thumbnail, script_position);
            let info = self.new_slot_info(variant, title.as_deref(), trailer)?;
            let draft = NativeSlotWrite::from_core_state(
                &save,
                slot,
                variant,
                info,
                CompressionKind::Lzw,
            )?;
            let files = native::write_slot(&self.directory, &draft, options)?;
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

    /// Explicit legacy/internal fallback: write the core `LUCASV01`
    /// container below the declared directory. It is never selected for a new
    /// slot automatically.
    pub fn save_slot_legacy(
        &mut self,
        slot: u32,
        state: &State,
        scene: &Scene,
        thumbnail: Canvas,
        confirmed_overwrite: bool,
        backup: bool,
    ) -> Result<SaveWriteOutcome, LucaError> {
        self.ensure_writable()?;
        if native::classify_slot(slot) == NativeSlotClass::System {
            return Err(LucaError::Invalid(
                "system data slot cannot be written through the save slot manager".to_string(),
            ));
        }
        if self.native_slots.contains_key(&slot) {
            return Err(LucaError::Invalid(
                "legacy fallback cannot replace a native save slot".to_string(),
            ));
        }
        let existing_fallback = self.fallback_slots.contains_key(&slot);
        if existing_fallback && !confirmed_overwrite {
            return Err(LucaError::Invalid(
                "save slot already exists and overwrite is not confirmed".to_string(),
            ));
        }
        let options = NativeWriteOptions {
            overwrite: confirmed_overwrite,
            backup,
        };
        let save = SaveFile::capture(state, scene, thumbnail);
        let bytes = save.encode()?;
        let name = format!("data{slot:03}.luca");
        let files = native::write_declared_file(&self.directory, &name, &bytes, options)?;
        self.fallback_slots.insert(slot, save);
        self.store.remove_slot(slot);
        let system = Some(self.persist_store()?);
        Ok(SaveWriteOutcome {
            slot,
            mode: SaveWriteMode::InternalFallback,
            overwritten: existing_fallback,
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
    use crate::save::native::{CompressionKind, NativeInfo, NativeInfoKind};

    fn compact_info(texts: [&str; 3], trailer: [u16; 8]) -> NativeInfo {
        NativeInfo {
            kind: NativeInfoKind::Compact,
            texts: texts.map(str::to_string).to_vec(),
            capacities: vec![128, 128, 1024],
            trailer,
            padding_nonzero: 0,
            declared_len: 1300 - 4,
            group_count: 0,
            version: None,
        }
    }

    fn generated_info(variant: NativeVariant, title: &str, trailer: [u16; 8]) -> NativeInfo {
        native::default_info_for_variant(variant, title, trailer)
            .expect("generated slot info has a title and legal date")
    }

    fn temp_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "luca-manager-{}-{}-{tag}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temp directory");
        path
    }

    fn seed_native_slot(directory: &Path, slot: u32, body: &[u8]) {
        let draft = NativeSlotWrite {
            slot,
            body: body.to_vec(),
            compression: CompressionKind::Raw,
            variant: crate::save::native::NativeVariant::Md5,
            info: Some(compact_info(
                ["title", "chapter", "preview"],
                [2026, 12, 18, 1, 2, 3, 4, 0],
            )),
            thumbnail: None,
        };
        native::write_slot(directory, &draft, NativeWriteOptions::default())
            .expect("seed slot writes");
    }

    fn state_and_scene() -> (State, Scene) {
        let mut state = State::with_seed(3);
        state.set_int(1, 42);
        (state, Scene::new())
    }

    #[test]
    fn manager_roundtrips_native_overwrite_delete_and_fallback() {
        let directory = temp_dir("roundtrip");
        seed_native_slot(&directory, 2, b"opaque-slot-body");
        let mut manager = SaveDataManager::load(&directory).expect("manager loads");
        assert!(manager.is_occupied(2));
        assert_eq!(manager.native_slot(2).expect("native slot").container.raw, b"opaque-slot-body");

        let (state, scene) = state_and_scene();
        let thumbnail = Canvas::new(4, 4).expect("thumbnail");
        let error = manager
            .save_slot(2, &state, &scene, thumbnail.clone(), false, true)
            .expect_err("unconfirmed overwrite is rejected");
        assert!(error.to_string().contains("overwrite"));
        assert_eq!(
            fs::read(directory.join("data002.dat")).expect("sample intact"),
            {
                let draft = NativeSlotWrite {
                    slot: 2,
                    body: b"opaque-slot-body".to_vec(),
                    compression: CompressionKind::Raw,
                    variant: crate::save::native::NativeVariant::Md5,
                    info: Some(compact_info(
                        ["title", "chapter", "preview"],
                        [2026, 12, 18, 1, 2, 3, 4, 0],
                    )),
                    thumbnail: None,
                };
                draft.encode_slot().expect("encoded").data
            }
        );

        let written = manager
            .save_slot(2, &state, &scene, thumbnail.clone(), true, true)
            .expect("confirmed overwrite writes");
        assert_eq!(written.mode, SaveWriteMode::Native);
        assert!(written.overwritten);
        let updated = manager.native_slot(2).expect("updated slot");
        assert_eq!(updated.container.raw, b"opaque-slot-body");
        assert!(updated.thumbnail.is_some(), "overwrite adds the captured thumbnail");
        assert!(manager.store().save_slots().contains_key(&2));

        let saved = manager
            .save_slot(5, &state, &scene, thumbnail.clone(), false, true)
            .expect("empty slot writes a native container");
        assert_eq!(saved.mode, SaveWriteMode::Native);
        assert!(directory.join("data005.dat").is_file());
        assert!(directory.join("data005.info").is_file());
        assert!(directory.join("data005.thm").is_file());
        assert!(!directory.join("data005.luca").exists());
        assert!(manager.native_slot(5).is_some());
        assert!(manager.fallback_slot(5).is_none());
        assert!(manager.slot_state(5).is_some());

        let legacy = manager
            .save_slot_legacy(6, &state, &scene, thumbnail.clone(), false, true)
            .expect("explicit legacy fallback writes");
        assert_eq!(legacy.mode, SaveWriteMode::InternalFallback);
        assert!(directory.join("data006.luca").is_file());
        assert!(manager.fallback_slot(6).is_some());
        assert!(manager
            .save_slot_legacy(5, &state, &scene, thumbnail.clone(), true, true)
            .is_err());
        assert!(!directory.join("data005.luca").exists());

        let deleted = manager.delete_slot(2, true, true).expect("delete confirmed");
        assert!(deleted.removed);
        assert!(!directory.join("data002.dat").exists());
        assert!(directory.join("data002.dat.bak").is_file());
        assert!(!manager.is_occupied(2));
        assert!(!manager.store().save_slots().contains_key(&2));
        assert!(manager.slot_state(2).is_none());

        let cleared = manager.clear_all(true, true).expect("clear confirmed");
        assert!(!cleared.removed_files.is_empty());
        assert!(manager.occupancy().is_empty());
        assert!(manager.slot_state(5).is_none());
        assert!(!manager.store().is_cleared());
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn native_save_write_defaults_to_original_container() {
        let directory = temp_dir("native-default");
        let outside = temp_dir("native-default-outside");
        fs::write(outside.join("keep.txt"), b"outside").expect("outside marker");
        let seed = NativeSlotWrite {
            slot: 3,
            body: native::encode_native_body(
                NativeVariant::Xxh64,
                NativeScriptPosition {
                    script_slot: 4,
                    script_offset: 12,
                },
            )
            .expect("seed body encodes"),
            compression: CompressionKind::Lzw,
            variant: NativeVariant::Xxh64,
            info: Some(generated_info(
                NativeVariant::Xxh64,
                "Fixture Title",
                [2026, 12, 20, 0, 6, 0, 0, 0],
            )),
            thumbnail: None,
        };
        native::write_slot(&directory, &seed, NativeWriteOptions::default())
            .expect("seed native slot writes");
        let mut manager = SaveDataManager::load(&directory).expect("manager loads");
        assert_eq!(manager.native_variant(), Some(NativeVariant::Xxh64));

        let (state, scene) = state_and_scene();
        let thumbnail = Canvas::new(3, 2).expect("thumbnail");
        let position = NativeScriptPosition {
            script_slot: 9,
            script_offset: 4321,
        };
        let first = manager
            .save_slot_at(
                1,
                &state,
                &scene,
                thumbnail.clone(),
                SaveSlotContext {
                    script_position: Some(position),
                    script_name: Some("boot".to_string()),
                    confirmed_overwrite: false,
                    backup: true,
                    ..SaveSlotContext::default()
                },
            )
            .expect("new slot writes native by default");
        assert_eq!(first.mode, SaveWriteMode::Native);
        for name in ["data001.dat", "data001.info", "data001.thm"] {
            assert!(directory.join(name).is_file(), "{name} is written");
        }
        assert!(!directory.join("data001.luca").exists());
        assert_eq!(
            fs::read(directory.join("data001.info")).expect("info").len(),
            3632,
            "extended info follows the XXH64 variant"
        );
        let slot = manager.native_slot(1).expect("native slot reimported");
        assert_eq!(slot.container.variant, NativeVariant::Xxh64);
        assert_eq!(slot.thumbnail.as_ref().map(|thumb| thumb.canvas.width), Some(320));
        assert_eq!(slot.thumbnail.as_ref().map(|thumb| thumb.canvas.height), Some(180));
        let body = slot.decode_body().expect("encoded body decodes");
        assert_eq!(body.script_slot, position.script_slot);
        assert_eq!(body.script_offset, position.script_offset);
        let info = slot.info.as_ref().expect("new slot carries info");
        assert_eq!(info.texts.first().map(String::as_str), Some("Fixture Title"));
        assert!(native::validate_native_slot_trailer(info.trailer).is_ok());
        assert_eq!(body.history_records, 0);
        assert_eq!(body.queue_records, native::NATIVE_BODY_XXH_QUEUE_RECORDS);
        assert_eq!(
            body.unknown_fields,
            1 + native::NATIVE_BODY_XXH_QUEUE_RECORDS + 1
        );
        let core = manager.slot_state(1).expect("core state recorded");
        assert_eq!(core.state, state.snapshot());
        assert_eq!(core.scene, scene.snapshot());
        assert_eq!(core.script_position, Some(position));
        assert_eq!(core.script_name.as_deref(), Some("boot"));

        let updated_position = NativeScriptPosition {
            script_slot: 12,
            script_offset: 3456,
        };
        let overwrite = manager
            .save_slot_at(
                1,
                &state,
                &scene,
                thumbnail.clone(),
                SaveSlotContext {
                    script_position: Some(updated_position),
                    script_name: Some("boot".to_string()),
                    confirmed_overwrite: true,
                    backup: true,
                    ..SaveSlotContext::default()
                },
            )
            .expect("confirmed overwrite patches the verified fields");
        assert!(overwrite.overwritten);
        assert!(directory.join("data001.dat.bak").is_file());
        let updated = manager.native_slot(1).expect("updated slot");
        let updated_body = updated.decode_body().expect("patched body decodes");
        assert_eq!(updated_body.script_slot, updated_position.script_slot);
        assert_eq!(updated_body.script_offset, updated_position.script_offset);
        assert_eq!(updated_body.unknown_bytes, body.unknown_bytes);

        let empty = temp_dir("native-default-empty");
        let mut default_manager = SaveDataManager::load(&empty).expect("empty loads");
        default_manager
            .save_slot(2, &state, &scene, thumbnail, false, true)
            .expect("default variant writes");
        let default_slot = default_manager.native_slot(2).expect("default slot");
        assert_eq!(default_slot.container.variant, NativeVariant::Md5);
        let default_info = default_slot.info.as_ref().expect("default slot info");
        assert_eq!(
            default_info.texts.first().map(String::as_str),
            Some(native::FALLBACK_NATIVE_SLOT_TITLE)
        );
        assert!(native::validate_native_slot_trailer(default_info.trailer).is_ok());
        assert_eq!(
            fs::read(empty.join("data002.info")).expect("info").len(),
            1300,
            "compact info follows the default MD5 variant"
        );
        assert_eq!(
            default_slot.thumbnail.as_ref().map(|thumb| thumb.canvas.width),
            Some(328)
        );
        assert_eq!(
            fs::read_dir(&outside).expect("outside readable").count(),
            1,
            "writes stay below the declared directory"
        );
        let _ = fs::remove_dir_all(&directory);
        let _ = fs::remove_dir_all(&empty);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn runtime_variant_hint_selects_format_and_upgrades_legacy_slots() {
        let trailer = [2026, 12, 20, 0, 6, 0, 0, 0];
        let (state, scene) = state_and_scene();
        let thumbnail = Canvas::new(4, 3).expect("thumbnail canvas");

        // An explicit runtime hint wins over an incompatible slot already in
        // the declared directory, so new slots follow the executable's format.
        let mixed = temp_dir("hint-wins");
        let seed_body = native::encode_native_body(
            NativeVariant::Xxh64,
            NativeScriptPosition {
                script_slot: 2,
                script_offset: 11,
            },
        )
        .expect("seed body");
        native::write_slot(
            &mixed,
            &NativeSlotWrite {
                slot: 1,
                body: seed_body,
                compression: CompressionKind::Lzw,
                variant: NativeVariant::Xxh64,
                info: Some(generated_info(NativeVariant::Xxh64, "Existing Title", trailer)),
                thumbnail: Some(thumbnail.clone()),
            },
            NativeWriteOptions::default(),
        )
        .expect("seed xh64 slot writes");
        let mut hinted =
            SaveDataManager::load_with_variant_hint(&mixed, Some(NativeVariant::Md5))
                .expect("mixed manager loads");
        assert_eq!(hinted.native_variant(), Some(NativeVariant::Md5));
        hinted
            .save_slot_at(
                2,
                &state,
                &scene,
                thumbnail.clone(),
                SaveSlotContext {
                    title: Some("Existing Title".to_string()),
                    trailer: Some(trailer),
                    backup: true,
                    ..SaveSlotContext::default()
                },
            )
            .expect("new slot follows the explicit hint");
        let md5_slot = hinted.native_slot(2).expect("new md5 slot");
        assert_eq!(md5_slot.container.variant, NativeVariant::Md5);
        assert_eq!(md5_slot.info.as_ref().map(|info| info.kind), Some(NativeInfoKind::Compact));
        assert_eq!(
            md5_slot.thumbnail.as_ref().map(|thumb| (thumb.canvas.width, thumb.canvas.height)),
            Some((328, 184))
        );
        let _ = fs::remove_dir_all(&mixed);

        // Overwriting an old core MD5 skeleton under a newer-format runtime
        // upgrades it to the full current layout of the runtime variant.
        let upgraded_dir = temp_dir("hint-upgrade");
        let mut legacy = vec![0u8; 42];
        legacy[0..2].copy_from_slice(&37u16.to_le_bytes());
        legacy[22..24].copy_from_slice(&1u16.to_le_bytes());
        legacy[26..28].copy_from_slice(&2u16.to_le_bytes());
        legacy[28..31].copy_from_slice(&[0x34, 0x12, 0x00]);
        legacy[36] = 8;
        assert!(native::is_legacy_core_skeleton(NativeVariant::Md5, &legacy));
        native::write_slot(
            &upgraded_dir,
            &NativeSlotWrite {
                slot: 1,
                body: legacy,
                compression: CompressionKind::Lzw,
                variant: NativeVariant::Md5,
                info: Some(compact_info(["", "", ""], [0; 8])),
                thumbnail: None,
            },
            NativeWriteOptions::default(),
        )
        .expect("legacy slot writes");
        let mut upgrading =
            SaveDataManager::load_with_variant_hint(&upgraded_dir, Some(NativeVariant::Xxh64))
                .expect("upgrade manager loads");
        assert_eq!(upgrading.native_variant(), Some(NativeVariant::Xxh64));
        let position = NativeScriptPosition {
            script_slot: 5,
            script_offset: 0x77,
        };
        upgrading
            .save_slot_at(
                1,
                &state,
                &scene,
                thumbnail.clone(),
                SaveSlotContext {
                    script_position: Some(position),
                    confirmed_overwrite: true,
                    backup: true,
                    title: Some("Existing Title".to_string()),
                    trailer: Some(trailer),
                    ..SaveSlotContext::default()
                },
            )
            .expect("legacy slot upgrades to the runtime variant");
        let slot = upgrading.native_slot(1).expect("upgraded slot");
        assert_eq!(slot.container.variant, NativeVariant::Xxh64);
        assert_eq!(
            slot.container.raw,
            native::encode_native_body(NativeVariant::Xxh64, position)
                .expect("current xh64 body encodes")
        );
        assert!(!native::is_legacy_core_skeleton(
            NativeVariant::Xxh64,
            &slot.container.raw
        ));
        let info = slot.info.as_ref().expect("upgraded info");
        assert_eq!(info.kind, NativeInfoKind::Extended);
        assert_eq!(info.texts.first().map(String::as_str), Some("Existing Title"));
        assert_eq!(info.trailer, trailer);
        assert_eq!(
            fs::read(upgraded_dir.join("data001.info")).expect("info").len(),
            3632
        );
        assert_eq!(
            slot.thumbnail.as_ref().map(|thumb| (thumb.canvas.width, thumb.canvas.height)),
            Some((320, 180))
        );
        let _ = fs::remove_dir_all(&upgraded_dir);

        // A legal slot of the runtime variant keeps its original body and
        // metadata bytes on overwrite; only the verified script position and
        // thumbnail are updated.
        let preserved_dir = temp_dir("hint-preserve");
        let seed_position = NativeScriptPosition {
            script_slot: 3,
            script_offset: 0x123,
        };
        let seed_body = native::encode_native_body(NativeVariant::Xxh64, seed_position)
            .expect("seed body encodes");
        native::write_slot(
            &preserved_dir,
            &NativeSlotWrite {
                slot: 1,
                body: seed_body.clone(),
                compression: CompressionKind::Lzw,
                variant: NativeVariant::Xxh64,
                info: Some(generated_info(NativeVariant::Xxh64, "Existing Title", trailer)),
                thumbnail: Some(thumbnail.clone()),
            },
            NativeWriteOptions::default(),
        )
        .expect("preserve seed writes");
        let preserved_info = fs::read(preserved_dir.join("data001.info")).expect("info");
        let mut preserving =
            SaveDataManager::load_with_variant_hint(&preserved_dir, Some(NativeVariant::Xxh64))
                .expect("preserve manager loads");
        let updated_position = NativeScriptPosition {
            script_slot: 6,
            script_offset: 0x456,
        };
        preserving
            .save_slot_at(
                1,
                &state,
                &scene,
                thumbnail,
                SaveSlotContext {
                    script_position: Some(updated_position),
                    confirmed_overwrite: true,
                    backup: true,
                    title: Some("Different Title".to_string()),
                    trailer: Some([2026, 12, 21, 1, 2, 3, 4, 0]),
                    ..SaveSlotContext::default()
                },
            )
            .expect("legal slot overwrite writes");
        assert_eq!(
            fs::read(preserved_dir.join("data001.info")).expect("info"),
            preserved_info,
            "existing legal metadata bytes are preserved"
        );
        let slot = preserving.native_slot(1).expect("preserved slot");
        assert_eq!(slot.container.variant, NativeVariant::Xxh64);
        let body = slot.decode_body().expect("patched body decodes");
        assert_eq!(body.script_slot, updated_position.script_slot);
        assert_eq!(body.script_offset, updated_position.script_offset);
        assert_eq!(body.unknown_bytes, seed_body.len() - 5);
        let _ = fs::remove_dir_all(&preserved_dir);
    }

    #[test]
    fn legacy_minimal_slot_body_is_upgraded_when_overwritten() {
        let directory = temp_dir("legacy-upgrade");
        let mut legacy = vec![0u8; 42];
        legacy[0..2].copy_from_slice(&37u16.to_le_bytes());
        legacy[22..24].copy_from_slice(&1u16.to_le_bytes());
        legacy[26..28].copy_from_slice(&2u16.to_le_bytes());
        legacy[28..31].copy_from_slice(&[0x34, 0x12, 0x00]);
        legacy[36] = 8;
        assert!(native::is_legacy_core_skeleton(NativeVariant::Md5, &legacy));
        let seed = NativeSlotWrite {
            slot: 1,
            body: legacy,
            compression: CompressionKind::Lzw,
            variant: NativeVariant::Md5,
            info: Some(compact_info(
                ["", "", ""],
                [0, 0, 0, 0, 0, 0, 0, 0],
            )),
            thumbnail: None,
        };
        native::write_slot(&directory, &seed, NativeWriteOptions::default())
            .expect("legacy slot writes");
        let mut manager = SaveDataManager::load(&directory).expect("manager loads");
        let (state, scene) = state_and_scene();
        let position = NativeScriptPosition {
            script_slot: 3,
            script_offset: 0x456,
        };
        let outcome = manager
            .save_slot_at(
                1,
                &state,
                &scene,
                Canvas::new(3, 2).expect("thumbnail"),
                SaveSlotContext {
                    script_position: Some(position),
                    script_name: None,
                    confirmed_overwrite: true,
                    backup: true,
                    title: Some("Fixture Title".to_string()),
                    trailer: Some([2026, 12, 20, 0, 6, 0, 0, 0]),
                },
            )
            .expect("overwrite upgrades the legacy skeleton");
        assert!(outcome.overwritten);
        let slot = manager.native_slot(1).expect("slot reimported");
        let expected = native::encode_native_body(NativeVariant::Md5, position)
            .expect("current body encodes");
        assert_eq!(slot.container.raw, expected);
        assert!(!native::is_legacy_core_skeleton(
            NativeVariant::Md5,
            &slot.container.raw
        ));
        let info = slot.info.as_ref().expect("upgraded slot carries info");
        assert_eq!(info.texts.first().map(String::as_str), Some("Fixture Title"));
        assert_eq!(info.trailer, [2026, 12, 20, 0, 6, 0, 0, 0]);
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn manager_rejects_unconfirmed_delete_and_clear_without_writing() {
        let directory = temp_dir("unconfirmed");
        seed_native_slot(&directory, 1, b"keep-me");
        let mut manager = SaveDataManager::load(&directory).expect("manager loads");
        assert!(manager.delete_slot(1, false, true).is_err());
        assert!(manager.clear_all(false, true).is_err());
        assert!(directory.join("data001.dat").is_file());
        assert!(!manager.native_slots().is_empty());
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn manager_load_ignores_missing_directory_and_counts_bad_fallbacks() {
        let missing = std::env::temp_dir().join(format!(
            "luca-manager-missing-{}-{}",
            std::process::id(),
            AtomicU32::new(0).fetch_add(1, Ordering::Relaxed)
        ));
        let manager = SaveDataManager::load(&missing).expect("missing directory is empty");
        assert!(manager.occupancy().is_empty());

        let directory = temp_dir("bad-fallback");
        fs::write(directory.join("data007.luca"), b"not a save").expect("bad file");
        let manager = SaveDataManager::load(&directory).expect("manager loads");
        assert!(manager.occupancy().is_empty());
        assert_eq!(manager.fallback_errors, 1);
        let _ = fs::remove_dir_all(&directory);
    }

    fn tree_snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut entries: Vec<(String, Vec<u8>)> = fs::read_dir(dir)
            .expect("directory readable")
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| {
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    fs::read(entry.path()).expect("file readable"),
                )
            })
            .collect();
        entries.sort();
        entries
    }

    #[test]
    fn external_save_root_is_read_only_until_writable_configured() {
        let game_root = temp_dir("root-game");
        let declared = temp_dir("root-declared");
        let configured = temp_dir("root-configured");
        let external = temp_dir("root-external");

        let external_body = native::encode_native_body(
            NativeVariant::Xxh64,
            NativeScriptPosition {
                script_slot: 3,
                script_offset: 7,
            },
        )
        .expect("external body");
        native::write_slot(
            &external,
            &NativeSlotWrite {
                slot: 5,
                body: external_body,
                compression: CompressionKind::Lzw,
                variant: NativeVariant::Xxh64,
                info: Some(generated_info(
                    NativeVariant::Xxh64,
                    "Fixture Title",
                    [2026, 12, 20, 0, 6, 0, 0, 0],
                )),
                thumbnail: Some(Canvas::new(4, 4).expect("thumbnail")),
            },
            NativeWriteOptions::default(),
        )
        .expect("external slot writes");
        let configured_body = native::encode_native_body(
            NativeVariant::Md5,
            NativeScriptPosition {
                script_slot: 9,
                script_offset: 99,
            },
        )
        .expect("configured body");
        native::write_slot(
            &configured,
            &NativeSlotWrite {
                slot: 5,
                body: configured_body,
                compression: CompressionKind::Lzw,
                variant: NativeVariant::Md5,
                info: Some(generated_info(
                    NativeVariant::Md5,
                    "Fixture Title",
                    [2026, 12, 20, 0, 6, 0, 0, 0],
                )),
                thumbnail: None,
            },
            NativeWriteOptions::default(),
        )
        .expect("configured slot writes");
        let external_before = tree_snapshot(&external);

        let directories = crate::save::Directories {
            save_directory: declared.clone(),
            cache_directory: None,
            data_directory: None,
        };
        let env = std::env::join_paths([external.clone()]).expect("env paths");
        let plan = crate::save::resolve_save_roots(
            &directories,
            configured.to_str().expect("utf-8"),
            Some(env.as_os_str()),
            Some(&game_root),
            &crate::save::NativeSaveRootRules::default(),
        );
        assert_eq!(plan.roots.len(), 3);
        assert_eq!(plan.roots[0].path, external);
        assert_eq!(
            plan.roots[0].source,
            crate::save::SaveRootSource::Environment
        );
        assert_eq!(plan.roots[0].access, SaveRootAccess::ReadOnly);
        assert_eq!(plan.roots[1].path, configured);
        assert_eq!(plan.roots[1].access, SaveRootAccess::Writable);
        assert_eq!(plan.roots[2].path, declared);
        assert_eq!(plan.roots[2].access, SaveRootAccess::ReadOnly);
        assert_eq!(plan.writable_root, configured);
        assert!(!plan.can_write_to(&external));
        assert!(plan.can_write_to(&configured));

        // The read-only external slot shadows the writable root's slot of the
        // same number, and writes land only in the writable root.
        let mut manager = SaveDataManager::load_with_plan(&plan, None).expect("plan loads");
        assert!(manager.is_writable());
        assert_eq!(manager.read_only_slot_count(), 1);
        let slot = manager.native_slot(5).expect("external slot listed");
        assert_eq!(slot.container.variant, NativeVariant::Xxh64);
        let body = slot.decode_body().expect("body decodes");
        assert_eq!(body.script_slot, 3);
        assert_eq!(body.script_offset, 7);
        assert!(slot.thumbnail.is_some(), "external thumbnail is listed");

        let (state, scene) = state_and_scene();
        let thumbnail = Canvas::new(2, 2).expect("thumbnail");
        manager
            .save_slot(7, &state, &scene, thumbnail.clone(), false, true)
            .expect("writable root accepts new slots");
        assert!(configured.join("data007.dat").is_file());
        assert!(!declared.join("data007.dat").exists());
        assert_eq!(
            tree_snapshot(&external),
            external_before,
            "read-only source is untouched by writes"
        );

        // A read-only manager refuses every mutating operation.
        let mut read_only = SaveDataManager::load_read_only(&external).expect("read-only loads");
        assert!(!read_only.is_writable());
        assert!(read_only.read_only_slot_count() >= 1);
        assert!(read_only
            .save_slot(8, &state, &scene, thumbnail.clone(), false, true)
            .is_err());
        assert!(read_only.delete_slot(5, true, true).is_err());
        assert!(read_only.clear_all(true, true).is_err());
        assert!(read_only.persist_store().is_err());
        assert_eq!(
            tree_snapshot(&external),
            external_before,
            "read-only source rejects writes"
        );

        // Configuring the external path as the writable save_root makes it
        // writable under the normal confirmation semantics.
        let configured_plan = crate::save::resolve_save_roots(
            &directories,
            external.to_str().expect("utf-8"),
            None,
            Some(&game_root),
            &crate::save::NativeSaveRootRules::default(),
        );
        assert_eq!(configured_plan.roots.len(), 2);
        assert_eq!(configured_plan.roots[0].access, SaveRootAccess::Writable);
        assert_eq!(configured_plan.roots[1].path, declared);
        assert_eq!(configured_plan.roots[1].access, SaveRootAccess::ReadOnly);
        assert_eq!(configured_plan.writable_root, external);
        assert!(configured_plan.can_write_to(&external));
        let mut writable =
            SaveDataManager::load_with_plan(&configured_plan, None).expect("configured loads");
        assert!(writable.is_writable());
        writable
            .save_slot(8, &state, &scene, thumbnail, false, true)
            .expect("writable configured root accepts writes");
        assert!(external.join("data008.dat").is_file());
        assert_ne!(tree_snapshot(&external), external_before);

        let _ = fs::remove_dir_all(&game_root);
        let _ = fs::remove_dir_all(&declared);
        let _ = fs::remove_dir_all(&configured);
        let _ = fs::remove_dir_all(&external);
    }
}
