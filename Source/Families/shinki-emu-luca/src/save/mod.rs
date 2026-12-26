//! Own save format and declared save/cache directory resolution.
//!
//! A session writes saves, including their PNG thumbnails, only below one
//! resolved save directory and cache files only below the host-declared cache
//! directory. Configuration may name an absolute `save_root` or a path
//! relative to the game root; relative paths are bounded to the game root so
//! `..` cannot leave it. Without an explicit root the host data directory is
//! used, namespaced by core and game, and finally the original game's generic
//! local save roots (next to the executable, under the per-user application
//! data engine directory, and the game's own recorded `savedata` directory).
//! When no explicit external override is set, a bounded name-agnostic scan of
//! the per-user application data directory also accepts redirected save
//! directories whose slots pass the original metadata/container validation
//! and carry the runtime title; every discovered root stays read-only.

pub mod format;
pub mod continuation;
pub mod manager;
pub mod native;
pub mod system;

pub use format::SaveFile;

use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::error::LucaError;

/// Namespace below the host data directory (filesDir) for this core.
const DATA_NAMESPACE: &str = "luca";
/// Directory name recorded for the original game's saves.
const GAME_SAVE_DIRECTORY: &str = "savedata";
/// Environment override naming an explicit external native save root.
pub const NATIVE_SAVEDATA_ENV: &str = "SHINKI_LUCA_NATIVE_SAVEDATA";
/// Directory levels below the application data base visited by the bounded
/// redirected-root scan.
const NATIVE_APPDATA_SCAN_DEPTH: usize = 3;
/// Upper bound on directories inspected by one redirected-root scan.
const NATIVE_APPDATA_SCAN_DIRECTORIES: usize = 4096;
/// Upper bound on redirected roots accepted from one scan.
const NATIVE_APPDATA_SCAN_ROOTS: usize = 16;

/// Whether a resolved save root may be modified by the core.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveRootAccess {
    ReadOnly,
    Writable,
}

impl SaveRootAccess {
    pub const fn label(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::Writable => "writable",
        }
    }
}

/// Where a resolved save root came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveRootSource {
    Environment,
    Configured,
    Declared,
    ExecutableSavedata,
    AppDataSavedata,
    GameSavedata,
    AppDataScanned,
}

impl SaveRootSource {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Environment => "env",
            Self::Configured => "config",
            Self::Declared => "default",
            Self::ExecutableSavedata => "exe_savedata",
            Self::AppDataSavedata => "appdata_savedata",
            Self::GameSavedata => "game_savedata",
            Self::AppDataScanned => "appdata_scan",
        }
    }
}

/// Runtime facts that derive the original engine's generic local save roots.
///
/// `engine_namespace` and `title` come from the executable profile and running
/// configuration; `executable_directory` is the directory holding the parsed
/// executable and `appdata_directory` is the per-user application data base.
/// Each derived root is only added when the derived directory exists.
/// `scan_appdata` enables the bounded content scan for redirected save
/// directories below the application data base; the scan is skipped whenever
/// an explicit environment override is set.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NativeSaveRootRules {
    pub executable_directory: Option<PathBuf>,
    pub appdata_directory: Option<PathBuf>,
    pub engine_namespace: Option<String>,
    pub title: Option<String>,
    pub scan_appdata: bool,
}

/// Resolve the runtime title used by the original engine for its per-user
/// save directory and new slot metadata: configured `gamename` first, then the
/// executable's version resource title.
pub fn runtime_native_save_title(
    config: &crate::config::GlobalConfig,
    engine: Option<&crate::exe::EngineProfile>,
) -> Option<String> {
    if let Some(engine) = engine
        && let Some(value) = engine.native_save_title()
        && !value.is_empty()
    {
        return Some(value.to_owned());
    }
    if let Some(value) = config.extra.get("gamename")
        && !value.is_empty()
    {
        return Some(value.clone());
    }
    engine
        .and_then(|engine| engine.product_name())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Host per-user application data directory when the host exposes one.
pub fn host_appdata_directory() -> Option<PathBuf> {
    let raw = std::env::var_os("APPDATA")?;
    if raw.is_empty() {
        return None;
    }
    absolute_path(Path::new(&raw)).ok()
}

/// One resolved save root in priority order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveRoot {
    pub path: PathBuf,
    pub source: SaveRootSource,
    pub access: SaveRootAccess,
}

/// Priority resolution of native save roots.
///
/// `roots` holds the active discovery roots at the highest configured
/// priority (environment override, then configured `save_root`, then the
/// declared default directory). `writable_root` is the single directory new
/// saves may be written to: the configured `save_root` when valid, otherwise
/// the declared default directory. An explicit external root stays read-only
/// until it is configured as the writable root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveRootPlan {
    pub roots: Vec<SaveRoot>,
    pub writable_root: PathBuf,
    pub invalid_config: usize,
    pub invalid_environment: usize,
    pub invalid_native: usize,
}

impl SaveRootPlan {
    pub fn read_only_roots(&self) -> Vec<&SaveRoot> {
        self.roots
            .iter()
            .filter(|root| root.access == SaveRootAccess::ReadOnly)
            .collect()
    }

    pub fn can_write_to(&self, path: &Path) -> bool {
        same_path(path, &self.writable_root)
            && self
                .roots
                .iter()
                .filter(|root| same_path(&root.path, path))
                .all(|root| root.access == SaveRootAccess::Writable)
    }
}

/// Validate a configured `save_root` text value. Empty means unset.
pub fn validate_save_root(value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Ok(());
    }
    if value.contains('\0') {
        return Err("save_root contains a NUL byte".to_string());
    }
    let path = Path::new(value);
    let mut normal = 0usize;
    for component in path.components() {
        match component {
            Component::ParentDir => {
                return Err("save_root must not contain parent components".to_string());
            }
            Component::Normal(name) if !name.is_empty() => normal += 1,
            Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
            Component::Normal(_) => {}
        }
    }
    if normal == 0 {
        return Err("save_root is empty".to_string());
    }
    Ok(())
}

fn resolve_configured_save_root(
    value: &str,
    game_root: Option<&Path>,
) -> Result<Option<PathBuf>, ()> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    validate_save_root(value).map_err(|_| ())?;
    let path = Path::new(value);
    if path.is_absolute() {
        absolute_path(path).map(Some).map_err(|_| ())
    } else {
        let root = game_root.ok_or(())?;
        contained_path(root, path).map(Some).map_err(|_| ())
    }
}

/// Resolve native save roots with the generic priority: explicit environment
/// override, configured `save_root`, the declared default directory, the
/// original engine's generic local roots (savedata next to the executable,
/// then the per-user application data `<engine>/<title>/savedata`), and
/// finally the game root's `savedata` directory. Every root stays read-only
/// unless it is the writable root.
pub fn resolve_save_roots(
    directories: &Directories,
    config_save_root: &str,
    environment: Option<&OsStr>,
    game_root: Option<&Path>,
    native_rules: &NativeSaveRootRules,
) -> SaveRootPlan {
    let mut invalid_config = 0usize;
    let configured = match resolve_configured_save_root(config_save_root, game_root) {
        Ok(value) => value,
        Err(()) => {
            invalid_config += 1;
            None
        }
    };
    let writable_root = configured
        .clone()
        .unwrap_or_else(|| directories.save_directory.clone());

    let mut invalid_environment = 0usize;
    let mut environment_roots: Vec<PathBuf> = Vec::new();
    if let Some(environment) = environment {
        let mut parsed: Vec<PathBuf> = Vec::new();
        for path in std::env::split_paths(environment) {
            if path.as_os_str().is_empty() {
                continue;
            }
            if !path.is_absolute() {
                invalid_environment += 1;
                continue;
            }
            match absolute_path(&path) {
                Ok(normalized) => parsed.push(normalized),
                Err(_) => invalid_environment += 1,
            }
        }
        parsed.sort();
        for path in parsed {
            if !environment_roots
                .iter()
                .any(|existing| same_path(existing, &path))
            {
                environment_roots.push(path);
            }
        }
    }

    let mut roots: Vec<SaveRoot> = Vec::new();
    let mut push_root = |path: PathBuf, source: SaveRootSource, force_read_only: bool| {
        if roots.iter().any(|root| same_path(&root.path, &path)) {
            return;
        }
        let access = if !force_read_only && same_path(&path, &writable_root) {
            SaveRootAccess::Writable
        } else {
            SaveRootAccess::ReadOnly
        };
        roots.push(SaveRoot {
            path,
            source,
            access,
        });
    };
    for path in environment_roots {
        let force_read_only = !same_path(&path, &writable_root);
        push_root(path, SaveRootSource::Environment, force_read_only);
    }
    if let Some(path) = configured {
        push_root(path, SaveRootSource::Configured, false);
    }
    if fs::symlink_metadata(&directories.save_directory).is_ok()
        || same_path(&directories.save_directory, &writable_root)
    {
        push_root(
            directories.save_directory.clone(),
            SaveRootSource::Declared,
            false,
        );
    }
    let mut invalid_native = 0usize;
    if let Some(directory) = native_rules.executable_directory.as_deref() {
        match absolute_path(directory) {
            Ok(directory) => {
                let executable_savedata = directory.join(GAME_SAVE_DIRECTORY);
                if fs::symlink_metadata(&executable_savedata).is_ok() {
                    push_root(
                        executable_savedata,
                        SaveRootSource::ExecutableSavedata,
                        false,
                    );
                }
            }
            Err(_) => invalid_native = invalid_native.saturating_add(1),
        }
    }
    let appdata = match native_rules.appdata_directory.as_deref() {
        Some(directory) => match absolute_path(directory) {
            Ok(directory) => Some(directory),
            Err(_) => {
                invalid_native = invalid_native.saturating_add(1);
                None
            }
        },
        None => None,
    };
    let engine_namespace = match native_rules.engine_namespace.as_deref() {
        Some(value) => match native_path_component(value) {
            Some(component) => Some(component),
            None => {
                invalid_native = invalid_native.saturating_add(1);
                None
            }
        },
        None => None,
    };
    let title = match native_rules.title.as_deref() {
        Some(value) => match native_path_component(value) {
            Some(component) => Some(component),
            None => {
                invalid_native = invalid_native.saturating_add(1);
                None
            }
        },
        None => None,
    };
    if let (Some(appdata_directory), Some(engine_namespace), Some(title)) =
        (appdata.as_deref(), engine_namespace, title)
    {
        let vendor = appdata_directory.join(engine_namespace);
        let exact = vendor.join(title).join(GAME_SAVE_DIRECTORY);
        if fs::symlink_metadata(&exact).is_ok() {
            push_root(exact, SaveRootSource::AppDataSavedata, false);
        } else if let Ok(entries) = fs::read_dir(&vendor) {
            let mut matched = Vec::new();
            for entry in entries.flatten() {
                if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    continue;
                }
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if !title_equivalent(name, title) {
                    continue;
                }
                let savedata = entry.path().join(GAME_SAVE_DIRECTORY);
                if fs::symlink_metadata(&savedata).is_ok() {
                    matched.push(savedata);
                }
            }
            matched.sort();
            for savedata in matched {
                push_root(savedata, SaveRootSource::AppDataSavedata, false);
            }
        }
    }
    if let Some(game_root) = game_root {
        let game_savedata = game_root.join(GAME_SAVE_DIRECTORY);
        if fs::symlink_metadata(&game_savedata).is_ok() {
            push_root(game_savedata, SaveRootSource::GameSavedata, false);
        }
    }
    let explicit_environment = environment.is_some_and(|value| !value.is_empty());
    if native_rules.scan_appdata
        && !explicit_environment
        && let (Some(appdata_directory), Some(title)) = (appdata.as_deref(), title)
    {
        for path in scan_appdata_native_roots(appdata_directory, title) {
            push_root(path, SaveRootSource::AppDataScanned, true);
        }
    }
    SaveRootPlan {
        roots,
        writable_root,
        invalid_config,
        invalid_environment,
        invalid_native,
    }
}

/// A derived original-root component must be one plain directory name.
fn native_path_component(value: &str) -> Option<&str> {
    if value.is_empty() || value.len() > 240 || value.trim().is_empty() {
        return None;
    }
    if value == "." || value == ".." {
        return None;
    }
    if value.chars().all(|ch| ch == '.') {
        return None;
    }
    if value.ends_with('.') || value.ends_with(' ') {
        return None;
    }
    if value.chars().any(|ch| {
        ch.is_control() || matches!(ch, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
    }) {
        return None;
    }
    Some(value)
}

/// Bounded, name-agnostic scan for redirected original save directories below
/// the per-user application data base.
///
/// Only a directory that directly holds a native slot whose metadata parses
/// under a recorded layout, whose title matches `title` and whose container
/// passes its recorded digest is accepted; directory, vendor and account names
/// are never inspected. The walk is breadth-first in sorted name order, never
/// follows symbolic links and stops at fixed depth, directory and candidate
/// bounds, so repeated runs over the same tree return the same sorted paths.
fn scan_appdata_native_roots(appdata: &Path, title: &str) -> Vec<PathBuf> {
    use std::collections::VecDeque;

    let mut found: Vec<PathBuf> = Vec::new();
    let mut visited = 0usize;
    let mut pending: VecDeque<(PathBuf, usize)> = VecDeque::new();
    pending.push_back((appdata.to_path_buf(), 0));
    while let Some((directory, depth)) = pending.pop_front() {
        if visited >= NATIVE_APPDATA_SCAN_DIRECTORIES || found.len() >= NATIVE_APPDATA_SCAN_ROOTS {
            break;
        }
        visited = visited.saturating_add(1);
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        let mut children: Vec<String> = Vec::new();
        let mut has_slot_metadata = false;
        for (index, entry) in entries.flatten().enumerate() {
            if index >= crate::save::native::MAX_NATIVE_SCAN_ENTRIES {
                break;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if kind.is_dir() {
                children.push(name);
            } else if kind.is_file() && crate::save::native::is_native_slot_metadata(&name) {
                has_slot_metadata = true;
            }
        }
        if has_slot_metadata
            && crate::save::native::directory_matches_slot_title(&directory, title)
        {
            found.push(directory.clone());
        }
        if depth < NATIVE_APPDATA_SCAN_DEPTH {
            children.sort();
            for child in children {
                pending.push_back((directory.join(child), depth + 1));
            }
        }
    }
    found.sort();
    found
}

/// Compare the runtime title with an existing per-user directory name or slot
/// title while ignoring whitespace and case, because the title resource and
/// the original runtime title can differ only in spacing.
pub(crate) fn title_equivalent(candidate: &str, expected: &str) -> bool {
    let normalize = |text: &str| -> String {
        text.chars()
            .filter(|ch| !ch.is_whitespace())
            .flat_map(char::to_lowercase)
            .collect()
    };
    let candidate = normalize(candidate);
    let expected = normalize(expected);
    !expected.is_empty() && candidate == expected
}

/// Canonical comparison used to recognize an explicit root declared as the
/// writable one.
pub fn same_path(left: &Path, right: &Path) -> bool {
    let key = |path: &Path| {
        std::fs::canonicalize(path).unwrap_or_else(|_| {
            absolute_path(path).unwrap_or_else(|_| path.to_path_buf())
        })
    };
    let left = key(left);
    let right = key(right);
    if cfg!(windows) {
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    } else {
        left == right
    }
}

/// Directories a session is allowed to write into.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Directories {
    /// Where save containers and their thumbnails are written.
    pub save_directory: PathBuf,
    /// Host-declared disposable cache directory, when supplied.
    pub cache_directory: Option<PathBuf>,
    /// Host-declared persistent data directory, when supplied.
    pub data_directory: Option<PathBuf>,
}

impl Directories {
    /// Resolve a save file path relative to the declared save directory.
    pub fn save_path(&self, relative: &Path) -> Result<PathBuf, LucaError> {
        contained_path(&self.save_directory, relative)
    }

    /// Resolve a cache file path relative to the declared cache directory.
    /// Returns `Ok(None)` when the host declared no cache directory.
    pub fn cache_path(&self, relative: &Path) -> Result<Option<PathBuf>, LucaError> {
        match &self.cache_directory {
            Some(root) => contained_path(root, relative).map(Some),
            None => Ok(None),
        }
    }
}

/// Resolve the declared session directories.
///
/// An empty `save_root` selects the host data directory (namespaced by core
/// and game) when supplied, otherwise the game's `savedata` directory. A
/// relative `save_root` is resolved inside `game_root` and rejected when it
/// would leave it; an absolute one is used as-is after normalization.
pub fn resolve_directories(
    save_root: &str,
    game_root: &Path,
    game_id: &str,
    cache_directory: Option<PathBuf>,
    data_directory: Option<PathBuf>,
) -> Result<Directories, LucaError> {
    let save_directory = if save_root.is_empty() {
        match &data_directory {
            Some(data) => {
                let relative = Path::new(DATA_NAMESPACE).join(game_id);
                contained_path(data, &relative)?
            }
            None => contained_path(game_root, Path::new(GAME_SAVE_DIRECTORY))?,
        }
    } else {
        let configured = Path::new(save_root);
        if configured.is_absolute() {
            absolute_path(configured)?
        } else {
            contained_path(game_root, configured)?
        }
    };
    Ok(Directories {
        save_directory,
        cache_directory,
        data_directory,
    })
}

/// Join `relative` onto `root` only when every component is a plain name, so
/// the result cannot leave `root`.
pub fn contained_path(root: &Path, relative: &Path) -> Result<PathBuf, LucaError> {
    let mut components = 0usize;
    for component in relative.components() {
        match component {
            Component::Normal(name) if !name.is_empty() => components += 1,
            _ => {
                return Err(LucaError::Invalid(format!(
                    "path {relative:?} must be relative to its declared root"
                )));
            }
        }
    }
    if components == 0 {
        return Err(LucaError::Invalid("relative path is empty".to_string()));
    }
    let candidate = root.join(relative);
    if !candidate.starts_with(root) {
        return Err(LucaError::Invalid(format!(
            "path {candidate:?} leaves its declared root"
        )));
    }
    Ok(candidate)
}

/// Normalize an absolute root by dropping `.` and rejecting `..`.
fn absolute_path(path: &Path) -> Result<PathBuf, LucaError> {
    if !path.is_absolute() {
        return Err(LucaError::Invalid(format!(
            "path {path:?} must be absolute"
        )));
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::Normal(name) => normalized.push(name),
            Component::ParentDir => {
                return Err(LucaError::Invalid(format!(
                    "path {path:?} must not contain parent components"
                )));
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(LucaError::Invalid(format!("path {path:?} is empty")));
    }
    Ok(normalized)
}



