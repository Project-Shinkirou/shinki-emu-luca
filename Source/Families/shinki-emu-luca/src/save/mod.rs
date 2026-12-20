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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;
    use crate::scene::{Canvas, Scene};
    use crate::vm::state::State;

    fn temp_root(tag: &str) -> PathBuf {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "luca-save-paths-{}-{}-{tag}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temp root");
        path
    }

    #[test]
    fn save_paths_stay_inside_declared_root() {
        let game_root = temp_root("game");
        let data_root = temp_root("data");
        let cache_root = temp_root("cache");
        let explicit = temp_root("explicit");

        // Without an explicit root or host data directory the game's recorded
        // savedata directory is used, bounded to the game root.
        let fallback = resolve_directories("", &game_root, "game", None, None)
            .expect("fallback resolves");
        assert_eq!(fallback.save_directory, game_root.join("savedata"));
        assert!(fallback.save_directory.starts_with(&game_root));
        assert_eq!(
            fallback
                .cache_path(Path::new("thumbnails/keep.bin"))
                .expect("cache lookup"),
            None
        );

        // A host data directory is namespaced by core and game; cache files
        // stay below the declared cache directory.
        let hosted = resolve_directories(
            "",
            &game_root,
            "game",
            Some(cache_root.clone()),
            Some(data_root.clone()),
        )
        .expect("host directories resolve");
        assert_eq!(hosted.save_directory, data_root.join("luca").join("game"));
        assert!(hosted.save_directory.starts_with(&data_root));
        let cache = hosted
            .cache_path(Path::new("images/tile.bin"))
            .expect("cache path")
            .expect("cache directory is declared");
        assert_eq!(cache, cache_root.join("images").join("tile.bin"));
        assert!(cache.starts_with(&cache_root));
        assert!(hosted.cache_path(Path::new("../escape")).is_err());

        // An explicit absolute save_root replaces the host directory.
        let configured = resolve_directories(
            explicit.to_str().expect("utf-8"),
            &game_root,
            "game",
            None,
            Some(data_root.clone()),
        )
        .expect("explicit root resolves");
        assert_eq!(configured.save_directory, explicit);

        // A relative save_root stays inside the game root; escapes are rejected.
        let relative = resolve_directories("saves/luca", &game_root, "game", None, None)
            .expect("relative root resolves");
        assert_eq!(
            relative.save_directory,
            game_root.join("saves").join("luca")
        );
        assert!(relative.save_directory.starts_with(&game_root));
        for escape in ["../escape", "saves/../../escape", "/escape"] {
            assert!(
                resolve_directories(escape, &game_root, "game", None, None).is_err(),
                "{escape} must not resolve"
            );
        }
        for escape in ["../escape", "a/../../b", "/absolute", ".", ""] {
            assert!(
                contained_path(&game_root, Path::new(escape)).is_err(),
                "{escape:?} must not be contained"
            );
        }

        // A save container and its thumbnail land only below the declared root.
        let mut state = State::with_seed(1);
        state.set_int(7, 5);
        let scene = Scene::new();
        let thumbnail = Canvas::new(2, 2).expect("thumbnail canvas");
        let save = SaveFile::capture(&state, &scene, thumbnail);
        let path = fallback
            .save_path(Path::new("slot-01.luca"))
            .expect("save path stays inside the declared root");
        assert!(path.starts_with(&fallback.save_directory));
        assert!(path.starts_with(&game_root));
        let directory = path.parent().expect("save path has a directory");
        let written = save.write(directory, "slot-01").expect("save writes");
        assert_eq!(written, path);
        assert_eq!(SaveFile::read(&written).expect("save reads"), save);

        let _ = fs::remove_dir_all(&game_root);
        let _ = fs::remove_dir_all(&data_root);
        let _ = fs::remove_dir_all(&cache_root);
        let _ = fs::remove_dir_all(&explicit);
    }

    #[test]
    fn save_roots_follow_priority_between_env_config_and_declared() {
        let game_root = temp_root("root-game");
        let declared = temp_root("root-declared");
        let configured = temp_root("root-configured");
        let external = temp_root("root-external");
        let directories = Directories {
            save_directory: declared.clone(),
            cache_directory: None,
            data_directory: None,
        };

        let default_plan = resolve_save_roots(
            &directories,
            "",
            None,
            Some(&game_root),
            &NativeSaveRootRules::default(),
        );
        assert_eq!(default_plan.roots.len(), 1);
        assert_eq!(default_plan.roots[0].path, declared);
        assert_eq!(default_plan.roots[0].source, SaveRootSource::Declared);
        assert_eq!(default_plan.roots[0].access, SaveRootAccess::Writable);
        assert_eq!(default_plan.writable_root, declared);
        assert_eq!(default_plan.invalid_config, 0);
        assert_eq!(default_plan.invalid_environment, 0);

        let configured_plan = resolve_save_roots(
            &directories,
            configured.to_str().expect("utf-8"),
            None,
            Some(&game_root),
            &NativeSaveRootRules::default(),
        );
        assert_eq!(configured_plan.roots.len(), 2);
        assert_eq!(configured_plan.roots[0].path, configured);
        assert_eq!(configured_plan.roots[0].source, SaveRootSource::Configured);
        assert_eq!(configured_plan.roots[0].access, SaveRootAccess::Writable);
        assert_eq!(configured_plan.roots[1].path, declared);
        assert_eq!(configured_plan.roots[1].source, SaveRootSource::Declared);
        assert_eq!(configured_plan.roots[1].access, SaveRootAccess::ReadOnly);
        assert_eq!(configured_plan.writable_root, configured);

        let env = std::env::join_paths([external.clone()]).expect("env paths");
        let environment_plan = resolve_save_roots(
            &directories,
            configured.to_str().expect("utf-8"),
            Some(env.as_os_str()),
            Some(&game_root),
            &NativeSaveRootRules::default(),
        );
        assert_eq!(environment_plan.roots.len(), 3);
        assert_eq!(environment_plan.roots[0].path, external);
        assert_eq!(environment_plan.roots[0].source, SaveRootSource::Environment);
        assert_eq!(environment_plan.roots[0].access, SaveRootAccess::ReadOnly);
        assert_eq!(environment_plan.roots[1].path, configured);
        assert_eq!(environment_plan.roots[1].access, SaveRootAccess::Writable);
        assert_eq!(environment_plan.roots[2].path, declared);
        assert_eq!(environment_plan.roots[2].access, SaveRootAccess::ReadOnly);
        assert_eq!(environment_plan.writable_root, configured);
        assert!(!environment_plan.can_write_to(&external));
        assert!(environment_plan.can_write_to(&configured));

        let same_path_env = std::env::join_paths([configured.clone()]).expect("env paths");
        let same_plan = resolve_save_roots(
            &directories,
            configured.to_str().expect("utf-8"),
            Some(same_path_env.as_os_str()),
            Some(&game_root),
            &NativeSaveRootRules::default(),
        );
        assert_eq!(same_plan.roots.len(), 2);
        assert_eq!(same_plan.roots[0].access, SaveRootAccess::Writable);
        assert!(same_plan.can_write_to(&configured));

        // A game-root savedata directory is an additional lower-priority
        // discovery layer even when another root is configured.
        let game_savedata = game_root.join("savedata");
        fs::create_dir_all(&game_savedata).expect("game savedata");
        let layered = resolve_save_roots(
            &directories,
            configured.to_str().expect("utf-8"),
            Some(env.as_os_str()),
            Some(&game_root),
            &NativeSaveRootRules::default(),
        );
        assert_eq!(layered.roots.len(), 4);
        assert_eq!(layered.roots[3].path, game_savedata);
        assert_eq!(layered.roots[3].source, SaveRootSource::GameSavedata);
        assert_eq!(layered.roots[3].access, SaveRootAccess::ReadOnly);

        let invalid_plan = resolve_save_roots(
            &directories,
            "../escape",
            Some(OsStr::new("relative/root")),
            Some(&game_root),
            &NativeSaveRootRules::default(),
        );
        assert_eq!(invalid_plan.invalid_config, 1);
        assert_eq!(invalid_plan.invalid_environment, 1);
        assert_eq!(invalid_plan.roots.len(), 2);
        assert_eq!(invalid_plan.roots[0].path, declared);
        assert_eq!(invalid_plan.roots[1].source, SaveRootSource::GameSavedata);
        assert_eq!(invalid_plan.writable_root, declared);

        let _ = fs::remove_dir_all(&game_root);
        let _ = fs::remove_dir_all(&declared);
        let _ = fs::remove_dir_all(&configured);
        let _ = fs::remove_dir_all(&external);
    }

    #[test]
    fn native_save_root_discovery_follows_reference_and_config() {
        use crate::config::GlobalConfig;
        use crate::save::manager::SaveDataManager;

        let base = temp_root("native-discovery");
        let game_root = base.join("game");
        let executable_dir = base.join("exe");
        let appdata = base.join("appdata");
        let declared = base.join("declared");
        let configured = base.join("configured");
        let external = base.join("external");
        for directory in [
            &game_root,
            &executable_dir,
            &appdata,
            &declared,
            &configured,
            &external,
        ] {
            fs::create_dir_all(directory).expect("fixture directory");
        }
        let executable_savedata = executable_dir.join("savedata");
        let game_savedata = game_root.join("savedata");
        fs::create_dir_all(&executable_savedata).expect("executable savedata");
        fs::create_dir_all(&game_savedata).expect("game savedata");
        let engine_namespace = "FixtureVendor";
        let runtime_title = "FixtureTitle";
        let directory_title = "Fixture Title";
        let appdata_savedata = appdata
            .join(engine_namespace)
            .join(directory_title)
            .join("savedata");
        fs::create_dir_all(&appdata_savedata).expect("appdata savedata");
        let unrelated = appdata
            .join(engine_namespace)
            .join("Unrelated")
            .join("savedata");
        fs::create_dir_all(&unrelated).expect("unrelated appdata savedata");

        let directories = Directories {
            save_directory: declared.clone(),
            cache_directory: None,
            data_directory: None,
        };
        let rules = NativeSaveRootRules {
            executable_directory: Some(executable_dir.clone()),
            appdata_directory: Some(appdata.clone()),
            engine_namespace: Some(engine_namespace.to_string()),
            title: Some(runtime_title.to_string()),
            scan_appdata: false,
        };

        // Without env/config, the declared root is writable and the original
        // generic local roots are discovered read-only; the per-user title
        // directory matches by normalised title without work constants.
        let local_plan = resolve_save_roots(
            &directories,
            "",
            None,
            Some(&game_root),
            &rules,
        );
        assert_eq!(
            local_plan
                .roots
                .iter()
                .map(|root| root.source)
                .collect::<Vec<_>>(),
            vec![
                SaveRootSource::Declared,
                SaveRootSource::ExecutableSavedata,
                SaveRootSource::AppDataSavedata,
                SaveRootSource::GameSavedata,
            ]
        );
        assert_eq!(local_plan.roots[0].access, SaveRootAccess::Writable);
        assert_eq!(local_plan.roots[1].path, executable_savedata);
        assert_eq!(local_plan.roots[1].access, SaveRootAccess::ReadOnly);
        assert_eq!(local_plan.roots[2].path, appdata_savedata);
        assert_eq!(local_plan.roots[2].access, SaveRootAccess::ReadOnly);
        assert_eq!(local_plan.roots[3].path, game_savedata);
        assert_eq!(local_plan.roots[3].access, SaveRootAccess::ReadOnly);
        assert!(!local_plan.roots.iter().any(|root| root.path == unrelated));
        assert_eq!(local_plan.invalid_native, 0);
        assert_eq!(local_plan.writable_root, declared);

        let environment =
            std::env::join_paths([external.clone()]).expect("environment paths");
        let plan = resolve_save_roots(
            &directories,
            configured.to_str().expect("utf-8"),
            Some(environment.as_os_str()),
            Some(&game_root),
            &rules,
        );
        assert_eq!(
            plan.roots
                .iter()
                .map(|root| root.source)
                .collect::<Vec<_>>(),
            vec![
                SaveRootSource::Environment,
                SaveRootSource::Configured,
                SaveRootSource::Declared,
                SaveRootSource::ExecutableSavedata,
                SaveRootSource::AppDataSavedata,
                SaveRootSource::GameSavedata,
            ]
        );
        assert_eq!(plan.roots[0].access, SaveRootAccess::ReadOnly);
        assert_eq!(plan.roots[1].access, SaveRootAccess::Writable);
        for root in &plan.roots[2..] {
            assert_eq!(root.access, SaveRootAccess::ReadOnly);
            assert!(!plan.can_write_to(&root.path));
        }
        assert!(plan.can_write_to(&configured));
        assert_eq!(plan.writable_root, configured);
        assert_eq!(plan.invalid_config, 0);
        assert_eq!(plan.invalid_environment, 0);
        assert_eq!(plan.invalid_native, 0);

        // An executable directory equal to the game root deduplicates with the
        // game savedata layer and keeps the higher-priority source.
        let dedup_rules = NativeSaveRootRules {
            executable_directory: Some(game_root.clone()),
            ..rules.clone()
        };
        let dedup_plan = resolve_save_roots(
            &directories,
            "",
            None,
            Some(&game_root),
            &dedup_rules,
        );
        let native_layers: Vec<&SaveRoot> = dedup_plan
            .roots
            .iter()
            .filter(|root| {
                matches!(
                    root.source,
                    SaveRootSource::ExecutableSavedata | SaveRootSource::GameSavedata
                )
            })
            .collect();
        assert_eq!(native_layers.len(), 1);
        assert_eq!(native_layers[0].path, game_savedata);
        assert_eq!(native_layers[0].source, SaveRootSource::ExecutableSavedata);

        // Invalid derived components and relative executable directories are
        // counted and skipped; missing native roots are simply absent.
        let invalid_rules = NativeSaveRootRules {
            executable_directory: Some(PathBuf::from("relative/exe")),
            appdata_directory: Some(base.join("missing-appdata")),
            engine_namespace: Some("../Bad".to_string()),
            title: Some("Bad/Title".to_string()),
            scan_appdata: false,
        };
        let invalid_plan = resolve_save_roots(
            &directories,
            "",
            None,
            Some(&game_root),
            &invalid_rules,
        );
        assert_eq!(invalid_plan.invalid_native, 3);
        assert!(!invalid_plan.roots.iter().any(|root| matches!(
            root.source,
            SaveRootSource::ExecutableSavedata | SaveRootSource::AppDataSavedata
        )));

        // Writes land only in the configured writable root; read-only original
        // and external roots reject mutation and stay unchanged.
        let entry_names = |directory: &Path| -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(directory)
                .expect("directory readable")
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        let before = [
            entry_names(&external),
            entry_names(&executable_savedata),
            entry_names(&appdata_savedata),
            entry_names(&game_savedata),
        ];
        let mut state = State::with_seed(1);
        state.set_int(7, 5);
        let scene = Scene::new();
        let thumbnail = Canvas::new(2, 2).expect("thumbnail canvas");
        let mut manager = SaveDataManager::load_with_plan(&plan, None).expect("plan loads");
        manager
            .save_slot(5, &state, &scene, thumbnail.clone(), false, true)
            .expect("writable root accepts the save");
        assert!(configured.join("data005.dat").is_file());
        assert!(!declared.join("data005.dat").exists());
        let after = [
            entry_names(&external),
            entry_names(&executable_savedata),
            entry_names(&appdata_savedata),
            entry_names(&game_savedata),
        ];
        assert_eq!(before, after, "read-only roots are untouched by writes");
        let mut read_only =
            SaveDataManager::load_read_only(&appdata_savedata).expect("read-only loads");
        assert!(!read_only.is_writable());
        assert!(read_only
            .save_slot(6, &state, &scene, thumbnail, false, true)
            .is_err());
        assert_eq!(
            entry_names(&appdata_savedata),
            before[2],
            "read-only root rejects writes"
        );
        assert_eq!(plan.roots[2].source, SaveRootSource::Declared);
        assert!(!plan.can_write_to(&plan.roots[2].path));

        // The configured save_root round-trips through global configuration and
        // drives the same root plan priority.
        let configured_text = configured.to_string_lossy().into_owned();
        let mut config = GlobalConfig::with_frame(640, 360);
        let issues =
            config.read_text(&format!("save_root={configured_text}\nunknown.key=kept\n"));
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(config.save_root, configured_text);
        let written = config.write_text();
        assert!(
            written
                .lines()
                .any(|line| line == format!("save_root={configured_text}")),
            "configured save_root is persisted"
        );
        let mut reread = GlobalConfig::with_frame(640, 360);
        let issues = reread.read_text(&written);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(reread.save_root, configured_text);
        assert_eq!(reread.extra, config.extra);
        let configured_plan = resolve_save_roots(
            &directories,
            &reread.save_root,
            None,
            Some(&game_root),
            &rules,
        );
        assert_eq!(
            configured_plan.roots[0].source,
            SaveRootSource::Configured
        );
        assert_eq!(configured_plan.roots[0].access, SaveRootAccess::Writable);
        assert!(configured_plan.can_write_to(&configured));

        // Redirected save directories below the application data base are
        // discovered by content, not by name: a directory is accepted only
        // when it directly holds a native slot whose metadata title matches
        // the runtime title and whose container passes its recorded digest.
        let write_fixture_slot = |directory: &Path, slot: u32, title: &str| {
            use crate::save::native::{
                CompressionKind, NativeScriptPosition, NativeSlotWrite, NativeVariant,
                NativeWriteOptions, default_info_for_variant, encode_native_body, write_slot,
            };
            write_slot(
                directory,
                &NativeSlotWrite {
                    slot,
                    body: encode_native_body(
                        NativeVariant::Xxh64,
                        NativeScriptPosition {
                            script_slot: 1,
                            script_offset: 24,
                        },
                    )
                    .expect("fixture body"),
                    compression: CompressionKind::Raw,
                    variant: NativeVariant::Xxh64,
                    info: Some(
                        default_info_for_variant(
                            NativeVariant::Xxh64,
                            title,
                            [2026, 12, 20, 0, 6, 0, 0, 0],
                        )
                        .expect("fixture info"),
                    ),
                    thumbnail: None,
                },
                NativeWriteOptions::default(),
            )
            .expect("fixture slot writes");
        };
        let redirected = appdata
            .join("FixtureVendor")
            .join("Account0")
            .join("remote");
        fs::create_dir_all(&redirected).expect("redirected fixture");
        write_fixture_slot(&redirected, 5, "Fixture Title");
        // One level below the scan depth is not visited.
        let too_deep = redirected.join("nested");
        fs::create_dir_all(&too_deep).expect("deep fixture");
        write_fixture_slot(&too_deep, 6, runtime_title);
        // A different title and a damaged container are both rejected.
        let other_title = appdata
            .join("FixtureVendor")
            .join("Account1")
            .join("remote");
        fs::create_dir_all(&other_title).expect("other title fixture");
        write_fixture_slot(&other_title, 5, "Unrelated Title");
        let damaged = appdata
            .join("FixtureVendor")
            .join("Account2")
            .join("remote");
        fs::create_dir_all(&damaged).expect("damaged fixture");
        write_fixture_slot(&damaged, 5, runtime_title);
        let damaged_dat = damaged.join("data005.dat");
        let mut bytes = fs::read(&damaged_dat).expect("damaged container readable");
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        fs::write(&damaged_dat, &bytes).expect("damaged container written");

        let scan_rules = NativeSaveRootRules {
            scan_appdata: true,
            ..rules.clone()
        };
        let scan_plan = resolve_save_roots(
            &directories,
            "",
            None,
            Some(&game_root),
            &scan_rules,
        );
        assert_eq!(
            scan_plan
                .roots
                .iter()
                .map(|root| root.source)
                .collect::<Vec<_>>(),
            vec![
                SaveRootSource::Declared,
                SaveRootSource::ExecutableSavedata,
                SaveRootSource::AppDataSavedata,
                SaveRootSource::GameSavedata,
                SaveRootSource::AppDataScanned,
            ]
        );
        assert_eq!(scan_plan.roots[4].path, redirected);
        assert_eq!(scan_plan.roots[4].access, SaveRootAccess::ReadOnly);
        assert!(!scan_plan.can_write_to(&redirected));
        assert_eq!(scan_plan.invalid_native, 0);
        assert!(!scan_plan.roots.iter().any(|root| {
            root.path == too_deep || root.path == other_title || root.path == damaged
        }));
        let repeat_plan = resolve_save_roots(
            &directories,
            "",
            None,
            Some(&game_root),
            &scan_rules,
        );
        assert_eq!(scan_plan.roots, repeat_plan.roots, "scan discovery is deterministic");

        let redirected_before = entry_names(&redirected);
        let scan_thumbnail = Canvas::new(2, 2).expect("thumbnail canvas");
        let mut scan_manager =
            SaveDataManager::load_with_plan(&scan_plan, None).expect("scan plan loads");
        assert!(scan_manager.occupancy().contains(&5));
        assert!(!scan_manager.occupancy().contains(&6));
        assert_eq!(scan_manager.read_only_slot_count(), 1);
        scan_manager
            .save_slot(7, &state, &scene, scan_thumbnail.clone(), false, true)
            .expect("only the writable root accepts the save");
        assert!(declared.join("data007.dat").is_file());
        assert!(!redirected.join("data007.dat").exists());
        assert_eq!(
            entry_names(&redirected),
            redirected_before,
            "scanned root stays read-only"
        );
        assert!(SaveDataManager::load_read_only(&redirected)
            .expect("scanned root loads read-only")
            .save_slot(8, &state, &scene, scan_thumbnail, false, true)
            .is_err());

        // An explicit environment override replaces the heuristic scan, while
        // an empty value leaves scanning enabled.
        let explicit_plan = resolve_save_roots(
            &directories,
            "",
            Some(environment.as_os_str()),
            Some(&game_root),
            &scan_rules,
        );
        assert!(!explicit_plan
            .roots
            .iter()
            .any(|root| root.source == SaveRootSource::AppDataScanned));
        let empty_environment = OsStr::new("");
        let empty_plan = resolve_save_roots(
            &directories,
            "",
            Some(empty_environment),
            Some(&game_root),
            &scan_rules,
        );
        assert!(empty_plan
            .roots
            .iter()
            .any(|root| root.source == SaveRootSource::AppDataScanned));

        let _ = fs::remove_dir_all(&base);
    }
}
