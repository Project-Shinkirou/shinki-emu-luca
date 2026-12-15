//! Own save format and declared save/cache directory resolution.
//!
//! A session writes saves, including their PNG thumbnails, only below one
//! resolved save directory and cache files only below the host-declared cache
//! directory. Configuration may name an absolute `save_root` or a path
//! relative to the game root; relative paths are bounded to the game root so
//! `..` cannot leave it. Without an explicit root the host data directory is
//! used, namespaced by core and game, and finally the game's own recorded
//! `savedata` directory.

pub mod format;

pub use format::SaveFile;

use std::path::{Component, Path, PathBuf};

use crate::error::LucaError;

/// Namespace below the host data directory (filesDir) for this core.
const DATA_NAMESPACE: &str = "luca";
/// Directory name recorded for the original game's saves.
const GAME_SAVE_DIRECTORY: &str = "savedata";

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
}
