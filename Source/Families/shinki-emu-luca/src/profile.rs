//! Resource roots and the two-level `package/entry` namespace.
//!
//! A resource root holds `*.PAK` packages, plus loose movie files (the only
//! recorded video format outside a package). Every named entry is reachable as
//! `package/entry`; a bare `entry` name still resolves, in which case a later
//! package overrides an earlier one that stores the same name. A qualified name
//! whose package does not hold that entry falls back to the bare name, so a
//! script that omits the package keeps working.
//!
//! Package names are the path below the root with the extension removed and
//! `/` separators (`image/BGCG`), and the last component is accepted as an
//! alias (`BGCG`). Scan order is the sorted relative path, which is what makes
//! the override deterministic.
//!
//! Zero-length entries stay addressable as `package/entry` and report
//! [`LucaError::EmptyEntry`], but they never enter the bare-name table: a
//! placeholder in a later package must not hide a readable entry in an earlier
//! one.
//!
//! Decoded images are kept in a byte-bounded LRU keyed by the resolved
//! location, so two names for one entry share a single decode and a scene that
//! redraws its background does not pay for it twice.

use std::collections::HashMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::audio::{self, Track};
use crate::cz::cache::{CacheStats, DEFAULT_CAPACITY_BYTES, ImageCache, ImageKey};
use crate::cz::{self, Image};
use crate::error::LucaError;
use crate::pak::Pak;
use crate::pak::format::looks_like_script;

/// How far below the root packages are looked for. The reference work keeps
/// them at `<root>/<group>/<name>.PAK`, which is three components below the
/// game directory.
const MAX_DEPTH: usize = 4;

/// A movie inside a package or a loose file on disk.
#[derive(Debug)]
pub enum MovieSource {
    /// One entry of a package, already read.
    Packed(Vec<u8>),
    /// A loose file; the path is handed out so a decoder can stream it.
    Loose(PathBuf),
}

impl MovieSource {
    /// Read the whole movie into memory.
    pub fn read(&self) -> Result<Vec<u8>, LucaError> {
        match self {
            Self::Packed(bytes) => Ok(bytes.clone()),
            Self::Loose(path) => Ok(fs::read(path)?),
        }
    }

    /// Path of a loose movie, `None` when the bytes came from a package.
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::Packed(_) => None,
            Self::Loose(path) => Some(path.as_path()),
        }
    }
}

/// One addressable slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Location {
    source: usize,
    entry: usize,
}

/// A package or a loose movie. The variants differ only in where the bytes and
/// the entry names come from.
enum Source {
    Pak(Pak<File>),
    Loose { path: PathBuf },
}

impl Source {
    fn entry_bytes(&self, entry: usize) -> Result<Vec<u8>, LucaError> {
        match self {
            Self::Pak(pak) => Ok(pak.entry_bytes(entry)?.into_owned()),
            Self::Loose { path } if entry == 0 => Ok(fs::read(path)?),
            Self::Loose { .. } => Err(LucaError::NotFound),
        }
    }
}

/// Every package and loose movie below one root, addressable by name.
pub struct ResourceIndex {
    sources: Vec<Source>,
    /// `package/entry` keys, canonical and short alike.
    qualified: HashMap<String, Location>,
    /// Bare entry names; the later source wins.
    bare: HashMap<String, Location>,
    cache: Mutex<ImageCache>,
    packages: usize,
    movies: usize,
    skipped: usize,
}

impl ResourceIndex {
    /// Scan a resource root with the default cache bound.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, LucaError> {
        Self::open_with_cache(root, DEFAULT_CAPACITY_BYTES)
    }

    /// Scan a resource root, retaining at most `capacity_bytes` of decoded
    /// pixels.
    ///
    /// A package that fails to open is counted in [`Self::skipped`] instead of
    /// failing the whole index: one damaged container must not make every
    /// other resource unreachable. A root that is not a directory is an error,
    /// because that is a configuration mistake rather than damaged data.
    pub fn open_with_cache(
        root: impl AsRef<Path>,
        capacity_bytes: usize,
    ) -> Result<Self, LucaError> {
        let root = root.as_ref();
        if !root.is_dir() {
            return Err(LucaError::Invalid(format!(
                "resource root {} is not a directory",
                root.display()
            )));
        }

        let mut files = Vec::new();
        collect_files(root, root, 0, &mut files)?;
        files.sort();

        let mut index = Self {
            sources: Vec::new(),
            qualified: HashMap::new(),
            bare: HashMap::new(),
            cache: Mutex::new(ImageCache::new(capacity_bytes)),
            packages: 0,
            movies: 0,
            skipped: 0,
        };

        for path in files {
            match extension(&path).as_deref() {
                Some("pak") => index.add_package(root, &path),
                Some("webm") => index.add_movie(root, &path),
                _ => {}
            }
        }

        Ok(index)
    }

    /// Number of packages that opened. Loose movies are not included.
    pub fn package_count(&self) -> usize {
        self.packages
    }

    /// Number of loose movie files that were indexed.
    pub fn movie_count(&self) -> usize {
        self.movies
    }

    /// Packages that were found but could not be opened.
    pub fn skipped(&self) -> usize {
        self.skipped
    }

    /// Decode a `CZ#` image, reusing an earlier decode of the same entry.
    ///
    /// The result is shared rather than copied: a scene layer can hold the
    /// pixels for as long as it draws them without the cache clone costing the
    /// image again.
    pub fn image(&self, name: &str) -> Result<Arc<Image>, LucaError> {
        let location = self.locate(name)?;
        let key = ImageKey::new(
            u32::try_from(location.source)
                .map_err(|_| LucaError::Invalid("too many packages".to_string()))?,
            u32::try_from(location.entry)
                .map_err(|_| LucaError::Invalid("too many entries".to_string()))?,
            ImageKey::FULL,
        );

        if let Some(image) = self.cache().get(key) {
            return Ok(image);
        }

        let bytes = self.sources[location.source].entry_bytes(location.entry)?;
        let image = cz::decode(&bytes)?;
        Ok(self.cache().insert(key, image))
    }

    /// Number of decoded images the cache retains.
    pub fn cached_images(&self) -> usize {
        self.cache().len()
    }

    pub fn cache_stats(&self) -> CacheStats {
        self.cache().stats()
    }

    /// A panic while updating the cache leaves no invariant broken, so a
    /// poisoned lock is recovered instead of turning every later request into
    /// a panic.
    fn cache(&self) -> MutexGuard<'_, ImageCache> {
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Open an Ogg Vorbis stream.
    pub fn audio(&self, name: &str) -> Result<Track, LucaError> {
        let bytes = self.read(name)?;
        audio::open_owned(bytes)
    }

    /// Read a script entry.
    ///
    /// Decoding arrives with the virtual machine; until then the bytes are
    /// checked to be an instruction chain, so a caller does not receive a
    /// string table or a metric table under a script name.
    pub fn script(&self, name: &str) -> Result<Vec<u8>, LucaError> {
        let bytes = self.read(name)?;
        let length = u32::try_from(bytes.len())
            .map_err(|_| LucaError::Invalid("script entry exceeds 4 GiB".to_string()))?;
        if !looks_like_script(&bytes, length) {
            return Err(LucaError::Invalid(format!("{name} is not a script")));
        }
        Ok(bytes)
    }

    /// Locate a movie. Packed entries are read here; loose files keep a path so
    /// a video decoder can stream instead of buffering the whole film.
    pub fn movie(&self, name: &str) -> Result<MovieSource, LucaError> {
        let location = self.locate(name)?;
        match &self.sources[location.source] {
            Source::Loose { path } => Ok(MovieSource::Loose(path.clone())),
            Source::Pak(_) => Ok(MovieSource::Packed(self.read(name)?)),
        }
    }

    fn read(&self, name: &str) -> Result<Vec<u8>, LucaError> {
        let location = self.locate(name)?;
        self.sources[location.source].entry_bytes(location.entry)
    }

    /// Resolve `package/entry`, `alias/entry` or `entry`.
    ///
    /// A qualified name that misses falls back to the bare entry name; the
    /// package part is then treated as advisory rather than fatal.
    fn locate(&self, name: &str) -> Result<Location, LucaError> {
        if let Some(location) = self.qualified.get(name) {
            return Ok(*location);
        }
        if let Some((_, entry)) = name.rsplit_once('/')
            && let Some(location) = self.bare.get(entry)
        {
            return Ok(*location);
        }
        self.bare.get(name).copied().ok_or(LucaError::NotFound)
    }

    fn add_package(&mut self, root: &Path, path: &Path) {
        let pak = match Pak::open(path) {
            Ok(pak) => pak,
            Err(_) => {
                self.skipped += 1;
                return;
            }
        };

        let canonical = relative_name(root, path, true);
        let alias = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();

        // Names are collected before the package is moved into `sources`, and
        // only names that decode as UTF-8 are addressable.
        let mut entries = Vec::new();
        for entry in 0..pak.entry_count() {
            let Some(meta) = pak.entry_meta(entry) else {
                continue;
            };
            let Some(name) = meta.name.as_deref().filter(|name| !name.is_empty()) else {
                continue;
            };
            entries.push((entry, name.to_string(), meta.length > 0));
        }

        let source = self.sources.len();
        self.sources.push(Source::Pak(pak));
        self.packages += 1;
        self.add_names(source, &canonical, &alias, entries);
    }

    fn add_movie(&mut self, root: &Path, path: &Path) {
        let Some(name) = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty())
        else {
            self.skipped += 1;
            return;
        };
        let readable = fs::metadata(path).is_ok_and(|meta| meta.len() > 0);

        // A loose movie is its own source with one entry named after the file,
        // so `movie/OP00` and `movie2/OP00` stay distinguishable while the bare
        // name follows the same later-wins rule as packages.
        let directory = path.parent().unwrap_or(root);
        let canonical = relative_name(root, directory, false);
        let source = self.sources.len();
        self.sources.push(Source::Loose {
            path: path.to_path_buf(),
        });
        self.movies += 1;
        self.add_names(source, &canonical, &canonical, vec![(0, name, readable)]);
    }

    fn add_names(
        &mut self,
        source: usize,
        canonical: &str,
        alias: &str,
        entries: Vec<(usize, String, bool)>,
    ) {
        for (entry, name, readable) in entries {
            let location = Location { source, entry };
            self.qualified.insert(join_key(canonical, &name), location);
            if alias != canonical {
                self.qualified.insert(join_key(alias, &name), location);
            }
            if readable {
                self.bare.insert(name, location);
            }
        }
    }
}

fn join_key(package: &str, entry: &str) -> String {
    if package.is_empty() {
        entry.to_string()
    } else {
        format!("{package}/{entry}")
    }
}

/// Path below `root` with `/` separators. When `stem` is set the extension of
/// the last component is dropped.
fn relative_name(root: &Path, path: &Path, stem: bool) -> String {
    let relative = path.strip_prefix(root).unwrap_or(path);
    let mut parts: Vec<String> = relative
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if stem
        && let Some(last) = parts.last_mut()
    {
        let without_extension = Path::new(last.as_str())
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned());
        if let Some(name) = without_extension {
            *last = name;
        }
    }
    parts.join("/")
}

fn extension(path: &Path) -> Option<String> {
    path.extension()
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
}

/// Collect packages and loose movies below `dir`, never following symlinks.
fn collect_files(
    root: &Path,
    dir: &Path,
    depth: usize,
    out: &mut Vec<PathBuf>,
) -> Result<(), LucaError> {
    if depth > MAX_DEPTH {
        return Ok(());
    }
    let mut children = Vec::new();
    for entry in fs::read_dir(dir)? {
        children.push(entry?);
    }
    children.sort_by_key(|entry| entry.file_name());

    for child in children {
        let file_type = child.file_type()?;
        let path = child.path();
        if file_type.is_dir() {
            collect_files(root, &path, depth + 1, out)?;
        } else if file_type.is_file()
            && path.starts_with(root)
            && let Some("pak" | "webm") = extension(&path).as_deref()
        {
            out.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;
    use crate::fixtures::{CzKind, PakEntry, PakPlan, build_pak, cz_header};

    /// Directory that removes itself; it keeps the file handles of the index,
    /// so the index must be declared after the root to drop first.
    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "luca-index-{}-{}-{tag}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("temp root");
            Self(path)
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

    fn package(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
        build_pak(&PakPlan {
            flags: 0x080b_0601,
            block_size: 256,
            id_start: 0,
            subdir: None,
            entries: entries
                .iter()
                .map(|(name, data)| PakEntry::new(*name, data.clone()))
                .collect(),
        })
    }

    /// An uncompressed 32-bit image, the smallest container the decoder
    /// accepts, filled with `value` so two packages stay distinguishable.
    fn image(value: u8) -> Vec<u8> {
        let mut bytes = cz_header(CzKind::Cz0, 2, 2);
        bytes[12..14].copy_from_slice(&32u16.to_le_bytes());
        bytes.extend(std::iter::repeat_n(value, 2 * 2 * 4));
        bytes
    }

    #[test]
    fn index_resolves_override_and_missing() {
        let temp = TempRoot::new("override");
        temp.write(
            "image/early.PAK",
            &package(&[("bg", image(0x10)), ("only_early", image(0x20))]),
        );
        temp.write(
            "image/late.PAK",
            &package(&[("bg", image(0x30)), ("ghost", Vec::new())]),
        );
        temp.write("movie/op.webm", b"\x1a\x45\xdf\xa3payload");
        temp.write("image/broken.PAK", b"not a package");

        let index = ResourceIndex::open(&temp.0).expect("index opens");
        assert_eq!(index.package_count(), 2);
        assert_eq!(index.movie_count(), 1);
        assert_eq!(index.skipped(), 1, "the damaged container is counted");

        // Canonical and short package names address the same entry.
        let early = index.image("image/early/bg").expect("canonical name");
        assert_eq!(early.pixels[0], 0x10);
        let short = index.image("early/bg").expect("short name");
        assert_eq!(short.pixels[0], 0x10);

        // The bare name follows the sorted scan order, so the later package
        // overrides the earlier one.
        let latest = index.image("bg").expect("bare name");
        assert_eq!(latest.pixels[0], 0x30);
        let qualified = index.image("late/bg").expect("qualified override");
        assert_eq!(qualified.pixels[0], 0x30);

        // An unknown package falls back to the bare entry instead of failing.
        let fallback = index.image("unknown/bg").expect("fallback to bare name");
        assert_eq!(fallback.pixels[0], 0x30);

        assert_eq!(
            index
                .image("image/early/only_early")
                .expect("only in early")
                .pixels[0],
            0x20
        );

        // A zero-length slot stays addressable but never shadows a real entry.
        assert!(matches!(
            index.image("image/late/ghost"),
            Err(LucaError::EmptyEntry)
        ));
        assert!(matches!(index.image("ghost"), Err(LucaError::NotFound)));

        assert!(matches!(index.image("missing"), Err(LucaError::NotFound)));
        assert!(matches!(index.audio("missing"), Err(LucaError::NotFound)));
        assert!(matches!(index.script("missing"), Err(LucaError::NotFound)));
        assert!(matches!(
            index.movie("movie/missing"),
            Err(LucaError::NotFound)
        ));

        // An image is not a script and must not be handed out as one.
        assert!(matches!(
            index.script("image/early/bg"),
            Err(LucaError::Invalid(_))
        ));

        match index.movie("movie/op").expect("loose movie") {
            MovieSource::Loose(path) => {
                assert!(path.ends_with(Path::new("movie").join("op.webm")));
                assert_eq!(fs::read(path).expect("movie reads").len(), 11);
            }
            MovieSource::Packed(_) => panic!("a loose movie keeps its path"),
        }
        assert!(matches!(
            index.movie("op").expect("bare movie name"),
            MovieSource::Loose(_)
        ));
    }

    /// Two names for one entry must share one decode, and a different entry
    /// must not be served from that slot. A cache keyed by the requested name
    /// instead of the resolved location would decode the same image twice.
    #[test]
    fn aliases_share_one_decode() {
        let temp = TempRoot::new("cache");
        temp.write(
            "image/pack.PAK",
            &package(&[("bg", image(0x10)), ("other", image(0x20))]),
        );

        let index = ResourceIndex::open(&temp.0).expect("index opens");
        let first = index.image("pack/bg").expect("short name");
        let second = index.image("image/pack/bg").expect("canonical name");
        assert!(Arc::ptr_eq(&first, &second), "aliases reuse the decode");
        assert_eq!(index.cached_images(), 1);
        assert_eq!(index.cache_stats().hits, 1);

        let other = index.image("pack/other").expect("other entry");
        assert!(!Arc::ptr_eq(&first, &other));
        assert_eq!(other.pixels[0], 0x20);
        assert_eq!(index.cached_images(), 2);
    }

    /// A capacity below one image must not retain it, but must still answer
    /// the request: the cache is an optimisation, not a gate.
    #[test]
    fn an_image_above_the_capacity_is_still_returned() {
        let temp = TempRoot::new("small-cache");
        temp.write("image/pack.PAK", &package(&[("bg", image(0x10))]));

        let index = ResourceIndex::open_with_cache(&temp.0, 8).expect("index opens");
        let image = index.image("pack/bg").expect("decode still happens");
        assert_eq!(image.pixels[0], 0x10);
        assert_eq!(index.cached_images(), 0);
        assert_eq!(index.cache_stats().oversized, 1);
    }
}
