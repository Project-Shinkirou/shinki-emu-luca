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
//! the override deterministic. Loose movies are chosen among duplicate
//! basenames by [`MovieVariantPolicy`], with equal depths keeping the later
//! sorted path.
//!
//! Zero-length entries stay addressable as `package/entry` and report
//! [`LucaError::EmptyEntry`], but they never enter the bare-name table: a
//! placeholder in a later package must not hide a readable entry in an earlier
//! one.
//!
//! Decoded images are kept in a byte-bounded LRU keyed by the resolved
//! location, so two names for one entry share a single decode and a scene that
//! redraws its background does not pay for it twice.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{Cursor, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use crate::audio::{self, Track};
use crate::cz::cache::{CacheStats, DEFAULT_CAPACITY_BYTES, ImageCache, ImageKey};
use crate::cz::{self, Image};
use crate::error::LucaError;
use crate::exe::ExeImage;
use crate::pak::Pak;
use crate::pak::format::looks_like_script;

/// How far below the root packages are looked for. The reference work keeps
/// them at `<root>/<group>/<name>.PAK`, which is three components below the
/// game directory.
const MAX_DEPTH: usize = 4;

fn runtime_resource_component(
    from_model: impl Fn(&crate::profile_model::RuntimeModel) -> Option<&str>,
    fallback: &str,
) -> String {
    crate::profile_model::BehaviorProfile::from_env()
        .ok()
        .flatten()
        .and_then(|profile| profile.runtime_model)
        .and_then(|model| from_model(&model).map(str::to_owned))
        .unwrap_or_else(|| fallback.to_owned())
}

/// Locale patch pack directory kept beside the base resource tree.
pub(crate) fn locale_patch_dir() -> &'static str {
    static VALUE: LazyLock<String> = LazyLock::new(|| {
        runtime_resource_component(|model| model.locale_patch_subdir(), "CHSPAK")
    });
    VALUE.as_str()
}

/// Default resource subdirectory below the game root, when present.
pub(crate) fn default_resource_subdir() -> &'static str {
    static VALUE: LazyLock<String> = LazyLock::new(|| {
        runtime_resource_component(|model| model.default_resource_subdir(), "files")
    });
    VALUE.as_str()
}

/// Whether `path` is a package under the locale patch directory.
pub(crate) fn is_locale_patch_path(root: &Path, path: &Path) -> bool {
    let patch = locale_patch_dir();
    path.strip_prefix(root)
        .ok()
        .and_then(|relative| relative.components().next())
        .is_some_and(|component| {
            component
                .as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(patch)
        })
}

/// Attributes a source declares for variant selection.
///
/// Tags are opaque to the index: language identifiers and resolution values
/// mean whatever the supplied catalog and engine profile assign to them. The
/// only automatic attribute is an embedded package's PE resource language,
/// carried as its canonical decimal/name label unless the catalog maps it.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct VariantTraits {
    pub language: Option<String>,
    pub resolution: Option<(u32, u32)>,
}

/// Variant requested by the running engine profile.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VariantRequest {
    pub language: Option<String>,
    pub resolution: Option<(u32, u32)>,
}

/// Explicit token rules used to classify resource paths.
///
/// A token is one ASCII-alphanumeric run in a path below the resource root,
/// such as a directory component or a file stem segment. Matching is ASCII
/// case-insensitive. The catalog is supplied by the caller (later by the
/// engine profile); this module never guesses that a particular work's suffix
/// means a language or a screen size.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VariantCatalog {
    languages: BTreeMap<String, String>,
    resolutions: BTreeMap<String, (u32, u32)>,
}

impl VariantCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Map one path token to a language label.
    pub fn with_language(mut self, token: &str, language: impl Into<String>) -> Self {
        let key = token.to_ascii_lowercase();
        if !key.is_empty() && token.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            self.languages.insert(key, language.into());
        }
        self
    }

    /// Map one path token to an exact raster extent.
    pub fn with_resolution(mut self, token: &str, resolution: (u32, u32)) -> Self {
        let key = token.to_ascii_lowercase();
        if !key.is_empty()
            && token.bytes().all(|byte| byte.is_ascii_alphanumeric())
            && resolution.0 > 0
            && resolution.1 > 0
        {
            self.resolutions.insert(key, resolution);
        }
        self
    }

    /// Language label assigned to `relative` by the registered token rules.
    pub fn language_of(&self, relative: &str) -> Option<String> {
        self.classify(relative).language
    }

    fn classify(&self, relative: &str) -> VariantTraits {
        let mut traits = VariantTraits::default();
        for token in relative.split(|ch: char| !ch.is_ascii_alphanumeric()) {
            if token.is_empty() {
                continue;
            }
            let key = token.to_ascii_lowercase();
            if let Some(language) = self.languages.get(&key) {
                traits.language = Some(language.clone());
            }
            if let Some(resolution) = self.resolutions.get(&key) {
                traits.resolution = Some(*resolution);
            }
        }
        traits
    }

    /// Variant tags carried by `relative` under these token rules.
    pub fn traits_of(&self, relative: &str) -> VariantTraits {
        self.classify(relative)
    }

    fn map_language(&self, label: &str) -> String {
        self.languages
            .get(&label.to_ascii_lowercase())
            .cloned()
            .unwrap_or_else(|| label.to_owned())
    }

    /// Strip registered whole-token tags from an ASCII path/stem.
    pub fn logical_name(&self, name: &str) -> String {
        if !name.is_ascii() {
            return name.to_owned();
        }
        let tokens: Vec<&str> = name
            .split(|ch: char| !ch.is_ascii_alphanumeric())
            .filter(|token| !token.is_empty())
            .collect();
        let kept: Vec<&str> = tokens
            .iter()
            .copied()
            .filter(|token| {
                let key = token.to_ascii_lowercase();
                !self.languages.contains_key(&key) && !self.resolutions.contains_key(&key)
            })
            .collect();
        if kept.len() == tokens.len() {
            name.to_owned()
        } else {
            kept.join("_")
        }
    }
}

/// Audio category inferred from the package namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioWordKind {
    Music,
    Se,
    Voice,
    Other,
}

impl AudioWordKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Music => "music",
            Self::Se => "se",
            Self::Voice => "voice",
            Self::Other => "other",
        }
    }
}

/// One audio entry addressed by its script/engine word.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioWord {
    pub word: u32,
    pub package: String,
    pub name: String,
    pub kind: AudioWordKind,
}

/// Where one indexed source came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResourceOrigin {
    /// A `*.PAK` below the disk resource root.
    DiskPackage,
    /// A `PAK` resource inside the executable. `resource` and `language` are
    /// the stable resource-name and language labels.
    EmbeddedPackage { resource: String, language: String },
    /// A loose movie file below the root.
    LooseMovie,
}

/// Stable description of one source for probes and resource summaries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexedSource {
    /// Root-relative canonical label (package path without extension, or
    /// loose movie path including extension).
    pub name: String,
    pub origin: ResourceOrigin,
    pub entry_count: usize,
    /// Header `id_start` for packages; `None` for a loose movie.
    pub id_start: Option<u32>,
    pub traits: VariantTraits,
}

/// Counts describing the merged index and the variant tags it carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceSummary {
    pub packages: usize,
    pub disk_packages: usize,
    pub embedded_packages: usize,
    pub loose_movies: usize,
    pub skipped: usize,
    pub named_entries: usize,
    pub variant_languages: BTreeMap<String, usize>,
    pub variant_resolutions: BTreeMap<(u32, u32), usize>,
}

/// Deterministic image composition counts read from package metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageCompositionSummary {
    pub images: usize,
    pub base_links: usize,
    pub second_level_links: usize,
    pub multi_layer_groups: usize,
    pub max_layers: u8,
    pub layers: BTreeMap<u8, usize>,
    pub digest: u64,
}

/// Representative image words for each metadata composition shape.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImageCompositionSamples {
    /// Lowest image word carrying a base link with no second-level chain.
    pub expression: Option<u16>,
    /// Lowest image word carrying a two-level base chain.
    pub two_level: Option<u16>,
    /// Lowest image word whose group brings consecutive accompanying layers.
    pub multi_layer: Option<u16>,
}

impl ImageCompositionSummary {
    pub fn summary_line(&self) -> String {
        let layers = self
            .layers
            .iter()
            .map(|(count, images)| format!("{count}:{images}"))
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "image_composition_summary images={} base_links={} second_level_links={} multi_layer_groups={} max_layers={} layers={layers} digest={:016x}",
            self.images,
            self.base_links,
            self.second_level_links,
            self.multi_layer_groups,
            self.max_layers,
            self.digest,
        )
    }
}

/// A movie inside a package or a loose file on disk.
#[derive(Debug)]
pub enum MovieSource {
    /// Uncompressed movie entry, addressed directly in the granted archive.
    #[cfg(target_os = "emscripten")]
    Range { path: PathBuf, offset: u64, length: u32 },
    /// One entry of a package, already read.
    Packed(Vec<u8>),
    /// A loose file; the path is handed out so a decoder can stream it.
    Loose(PathBuf),
}

impl MovieSource {
    /// Read the whole movie into memory.
    pub fn read(&self) -> Result<Vec<u8>, LucaError> {
        match self {
            #[cfg(target_os = "emscripten")]
            Self::Range { path, offset, length } => {
                use std::io::{Read, Seek, SeekFrom};
                let mut file = File::open(path)?;
                file.seek(SeekFrom::Start(*offset))?;
                let mut data = vec![0; *length as usize];
                file.read_exact(&mut data)?;
                Ok(data)
            }
            Self::Packed(bytes) => Ok(bytes.clone()),
            Self::Loose(path) => Ok(fs::read(path)?),
        }
    }

    /// Path of a loose movie, `None` when the bytes came from a package.
    pub fn path(&self) -> Option<&Path> {
        match self {
            #[cfg(target_os = "emscripten")]
            Self::Range { .. } => None,
            Self::Packed(_) => None,
            Self::Loose(path) => Some(path.as_path()),
        }
    }
}

/// Which loose movie wins when several directories hold the same basename.
///
/// The sorted scan order alone would let a nested rendition shadow the one
/// closer to the resource root. The policy makes that choice explicit and
/// deterministic; equal directory depths still keep the later sorted path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MovieVariantPolicy {
    /// Prefer the movie in the directory closest to the resource root.
    #[default]
    Shallowest,
    /// Prefer the movie in the deepest directory.
    Deepest,
}

impl MovieVariantPolicy {
    fn prefer(self, candidate_depth: usize, current_depth: usize) -> bool {
        match self {
            Self::Shallowest => candidate_depth <= current_depth,
            Self::Deepest => candidate_depth >= current_depth,
        }
    }
}

/// One addressable slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Location {
    source: usize,
    entry: usize,
}

struct ScriptDirectory {
    boundaries: Vec<usize>,
    handle:u64,
}

impl ScriptDirectory {
    fn instruction_at(&self,offset:usize)->Option<usize>{
        self.boundaries.binary_search(&offset).ok()
    }
}
type ScriptDirectories = HashMap<(usize,usize),Option<Arc<ScriptDirectory>>>;

#[derive(Clone, Copy, Debug)]
enum Visual {
    Still(Location),
    Animated(Location, crate::mvt::MvtHeader),
}

/// An opened package backed either by a disk file or by copied embedded bytes.
///
/// Disk packages keep their file lazy-read; only embedded packages, whose
/// owner is the caller's executable image, are retained as bounded byte
/// buffers so the index does not borrow the `ExeImage`.
enum Package {
    Disk(Pak<File>, #[cfg(target_os = "emscripten")] PathBuf),
    Embedded(Pak<Cursor<Vec<u8>>>),
}

impl Package {
    fn header(&self) -> &crate::pak::PakHeader {
        match self {
            Self::Disk(pak, ..) => pak.header(),
            Self::Embedded(pak) => pak.header(),
        }
    }

    fn entry_count(&self) -> usize {
        match self {
            Self::Disk(pak, ..) => pak.entry_count(),
            Self::Embedded(pak) => pak.entry_count(),
        }
    }

    fn entry_name(&self, index: usize) -> Option<&str> {
        match self {
            Self::Disk(pak, ..) => pak.entry_name(index),
            Self::Embedded(pak) => pak.entry_name(index),
        }
    }

    fn entry_meta(&self, index: usize) -> Option<&crate::pak::PakEntryMeta> {
        match self {
            Self::Disk(pak, ..) => pak.entry_meta(index),
            Self::Embedded(pak) => pak.entry_meta(index),
        }
    }

    fn entry_bytes(&self, index: usize) -> Result<Vec<u8>, LucaError> {
        match self {
            Self::Disk(pak, ..) => Ok(pak.entry_bytes(index)?.into_owned()),
            Self::Embedded(pak) => Ok(pak.entry_bytes(index)?.into_owned()),
        }
    }

    /// Fill `buffer` with at most its length bytes from one entry.
    fn read_prefix(&self, index: usize, buffer: &mut [u8]) -> Result<usize, LucaError> {
        match self {
            Self::Disk(pak, ..) => read_entry_prefix(pak, index, buffer),
            Self::Embedded(pak) => read_entry_prefix(pak, index, buffer),
        }
    }

    fn metadata_fields(&self) -> &[crate::pak::PakMetaField] {
        match self {
            Self::Disk(pak, ..) => pak.metadata_fields(),
            Self::Embedded(pak) => pak.metadata_fields(),
        }
    }

    fn read_metadata_bytes(&self, offset: u32, buffer: &mut [u8]) -> Result<(), LucaError> {
        match self {
            Self::Disk(pak, ..) => pak.read_metadata_bytes(offset, buffer),
            Self::Embedded(pak) => pak.read_metadata_bytes(offset, buffer),
        }
    }
}

fn build_image_tables(pak: &Package) -> ImageTables {
    let count = pak.entry_count();
    let mut tables = ImageTables::default();
    for field in pak.metadata_fields() {
        match (field.field, field.width) {
            (1, 2) => {
                let Some(len) = count.checked_mul(2) else {
                    continue;
                };
                let mut bytes = vec![0u8; len];
                if pak.read_metadata_bytes(field.offset, &mut bytes).is_err() {
                    continue;
                }
                tables.field1 = Some(
                    bytes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|chunk| u16::from_le_bytes(*chunk))
                        .collect(),
                );
            }
            (3, 1) => {
                let mut bytes = vec![0u8; count];
                if pak.read_metadata_bytes(field.offset, &mut bytes).is_err() {
                    continue;
                }
                tables.field3 = Some(bytes);
            }
            _ => {}
        }
    }
    tables
}

fn read_entry_prefix<R: Read + Seek>(
    pak: &Pak<R>,
    index: usize,
    buffer: &mut [u8],
) -> Result<usize, LucaError> {
    let mut reader = pak.entry_reader(index)?;
    let mut filled = 0usize;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(filled)
}

/// A package or a loose movie. The variants differ only in where the bytes and
/// the entry names come from.
enum Source {
    Pak {
        name: String,
        origin: ResourceOrigin,
        traits: VariantTraits,
        font_package: bool,
        pak: Box<Package>,
    },
    Loose {
        name: String,
        path: PathBuf,
        depth: usize,
        traits: VariantTraits,
    },
}

impl Source {
    fn entry_bytes(&self, entry: usize) -> Result<Vec<u8>, LucaError> {
        match self {
            Self::Pak { pak, .. } => pak.entry_bytes(entry),
            Self::Loose { path, .. } if entry == 0 => Ok(fs::read(path)?),
            Self::Loose { .. } => Err(LucaError::NotFound),
        }
    }

    fn traits(&self) -> &VariantTraits {
        match self {
            Self::Pak { traits, .. } | Self::Loose { traits, .. } => traits,
        }
    }
}

/// Image composition facts read from the package metadata and container
/// header.
///
/// `canvas` is `[canvas_w, canvas_h, anchor_x, anchor_y]` from a padded
/// 36-byte header. `base` and `second_base` are the metadata base-chain links
/// (field 1); `layers` is the continuous accompanying layer count (field 3,
/// zero when the package has no such field).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageClass {
    pub canvas: Option<[u16; 4]>,
    pub base: Option<u16>,
    pub second_base: Option<u16>,
    pub layers: u8,
}

#[derive(Default)]
struct ImageTables {
    field1: Option<Vec<u16>>,
    field3: Option<Vec<u8>>,
}

/// Every package and loose movie below one root, addressable by name.
pub struct ResourceIndex {
    sources: Vec<Source>,
    /// `package/entry` candidates, canonical and short alike, in insertion
    /// order. The active variant request ranks candidates; ties keep the later
    /// source, preserving the override order.
    qualified: HashMap<String, Vec<Location>>,
    /// Bare entry names and their logical variant forms, in insertion order.
    bare: HashMap<String, Vec<Location>>,
    // Index only explicit language variants. General filename lookup
    // retains the package's case and exact script spelling.
    localized_visuals: HashMap<String, Vec<Location>>,
    cache: Mutex<ImageCache>,
    /// Source order and language request are immutable for this index.
    /// Keep negative hits too, so rendering never probes an absent word every frame.
    visuals: Mutex<HashMap<u16, Option<Visual>>>,
    script_dirs: Mutex<ScriptDirectories>,
    /// Cached image composition classes keyed by script image word.
    sprite_classes: Mutex<HashMap<u16, ImageClass>>,
    /// Per-package metadata tables built from the header descriptors.
    image_tables: Mutex<HashMap<usize, ImageTables>>,
    movie_policy: MovieVariantPolicy,
    request: VariantRequest,
    packages: usize,
    embedded_packages: usize,
    movies: usize,
    skipped: usize,
}

impl ResourceIndex {
    /// Scan a resource root with the default cache bound and variant policy.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, LucaError> {
        Self::open_with_options(
            root,
            DEFAULT_CAPACITY_BYTES,
            MovieVariantPolicy::default(),
            None,
            &VariantCatalog::default(),
            VariantRequest::default(),
        )
    }

    /// Scan a resource root with an explicit duplicate-movie variant policy.
    pub fn open_with_policy(
        root: impl AsRef<Path>,
        movie_policy: MovieVariantPolicy,
    ) -> Result<Self, LucaError> {
        Self::open_with_options(
            root,
            DEFAULT_CAPACITY_BYTES,
            movie_policy,
            None,
            &VariantCatalog::default(),
            VariantRequest::default(),
        )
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
        Self::open_with_options(
            root,
            capacity_bytes,
            MovieVariantPolicy::default(),
            None,
            &VariantCatalog::default(),
            VariantRequest::default(),
        )
    }

    /// Scan the disk root and merge the embedded `PAK` resources of `exe`.
    ///
    /// Embedded packages are inserted before disk packages, so an equally
    /// ranked disk resource overrides an embedded one. Their PE resource
    /// language is attached as a variant tag and their own `id_start` range is
    /// preserved for image-word lookup.
    pub fn open_with_exe(
        root: impl AsRef<Path>,
        exe: &ExeImage,
    ) -> Result<Self, LucaError> {
        Self::open_with_options(
            root,
            DEFAULT_CAPACITY_BYTES,
            MovieVariantPolicy::default(),
            Some(exe),
            &VariantCatalog::default(),
            VariantRequest::default(),
        )
    }

    /// Scan disk and embedded sources under one index and activate a variant
    /// request classified by the explicit `catalog`.
    ///
    /// `exe` is optional so callers can exercise disk or loose-file variants
    /// without an executable. Passing `None` still honors an empty request.
    pub fn open_with_variants(
        root: impl AsRef<Path>,
        exe: Option<&ExeImage>,
        catalog: &VariantCatalog,
        request: VariantRequest,
    ) -> Result<Self, LucaError> {
        Self::open_with_options(
            root,
            DEFAULT_CAPACITY_BYTES,
            MovieVariantPolicy::default(),
            exe,
            catalog,
            request,
        )
    }

    fn open_with_options(
        root: impl AsRef<Path>,
        capacity_bytes: usize,
        movie_policy: MovieVariantPolicy,
        exe: Option<&ExeImage>,
        catalog: &VariantCatalog,
        request: VariantRequest,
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
        if let Some(image)=exe {
            crate::exe::packages::Packages::image(image).filter(&mut files);
        }
        files.sort_by(|left, right| {
            is_locale_patch_path(root, left)
                .cmp(&is_locale_patch_path(root, right))
                .then_with(|| left.cmp(right))
        });

        let mut index = Self {
            sources: Vec::new(),
            qualified: HashMap::new(),
            bare: HashMap::new(),
            localized_visuals: HashMap::new(),
            cache: Mutex::new(ImageCache::new(capacity_bytes)),
            sprite_classes: Mutex::new(HashMap::new()),
            visuals: Mutex::new(HashMap::new()),
            script_dirs: Mutex::new(HashMap::new()),
            image_tables: Mutex::new(HashMap::new()),
            movie_policy,
            request,
            packages: 0,
            embedded_packages: 0,
            movies: 0,
            skipped: 0,
        };

        if let Some(exe) = exe {
            index.add_embedded_packages(exe, catalog)?;
        }
        for path in files {
            match extension(&path).as_deref() {
                Some("pak") => index.add_package(root, &path, catalog),
                Some("webm") => index.add_movie(root, &path, catalog),
                _ => {}
            }
        }

        Ok(index)
    }

    /// Number of packages that opened. Loose movies are not included.
    pub fn package_count(&self) -> usize {
        self.packages
    }

    /// Number of packages opened from disk, excluding embedded packages.
    pub fn disk_package_count(&self) -> usize {
        self.packages.saturating_sub(self.embedded_packages)
    }

    /// Number of `PAK` resources merged from the executable.
    pub fn embedded_package_count(&self) -> usize {
        self.embedded_packages
    }

    /// Number of loose movie files that were indexed.
    pub fn movie_count(&self) -> usize {
        self.movies
    }

    /// Packages that were found but could not be opened.
    pub fn skipped(&self) -> usize {
        self.skipped
    }

    /// Every readable bare entry name, sorted for deterministic discovery of
    /// engine assets by naming convention.
    pub fn named_entries(&self) -> Vec<String> {
        let mut names: Vec<String> = self.bare.keys().cloned().collect();
        names.sort();
        names
    }

    /// Resolve each numbered strip inside its own package. Empty entries,
    /// changed prefixes and gaps break runs instead of crossing into a new set.
    pub(crate) fn animation_strips(&self,package:&str,hz:u16)
        ->BTreeMap<u16,crate::scene::frames::Strip>
    {
        let mut strips=BTreeMap::new();
        for source in &self.sources {
            let Source::Pak{name,pak,..}=source else{continue;};
            if !name.rsplit('/').next().unwrap_or(name).eq_ignore_ascii_case(package) {continue;}
            let rows=(0..pak.entry_count()).filter_map(|i|{
                let entry=pak.entry_meta(i)?;
                if entry.length==0{return None;}
                let word=pak.header().id_start.checked_add(u32::try_from(i).ok()?)?;
                Some((u16::try_from(word).ok()?,entry.name.as_deref()?))
            });
            strips.extend(crate::scene::frames::discover(rows,hz));
        }
        strips
    }

    /// Readable named entries paired with their canonical package name, in
    /// source and entry order. Used by content-driven discovery such as font
    /// faces and resolution tags; loose movies are not package entries.
    pub fn package_entries(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for item in &self.sources {
            let Source::Pak { name, pak, .. } = item else {
                continue;
            };
            for entry in 0..pak.entry_count() {
                let Some(meta) = pak.entry_meta(entry) else {
                    continue;
                };
                if meta.length == 0 {
                    continue;
                }
                let Some(entry_name) = meta.name.as_deref().filter(|value| !value.is_empty())
                else {
                    continue;
                };
                out.push((name.clone(), entry_name.to_string()));
            }
        }
        out
    }

    /// Deterministic source inventory with origin and variant attributes.
    pub fn sources(&self) -> Vec<IndexedSource> {
        self.sources
            .iter()
            .enumerate()
            .map(|(source, item)| match item {
                Source::Pak {
                    name,
                    origin,
                    traits,
                    font_package: _,
                    pak,
                } => IndexedSource {
                    name: name.clone(),
                    origin: origin.clone(),
                    entry_count: pak.entry_count(),
                    id_start: Some(pak.header().id_start),
                    traits: traits.clone(),
                },
                Source::Loose {
                    name,
                    traits,
                    ..
                } => IndexedSource {
                    name: name.clone(),
                    origin: ResourceOrigin::LooseMovie,
                    entry_count: usize::from(
                        self.bare.values().flatten().any(|location| {
                            location.source == source && location.entry == 0
                        }),
                    ),
                    id_start: None,
                    traits: traits.clone(),
                },
            })
            .collect()
    }

    /// Counts by origin plus the variant tags carried by indexed sources.
    pub fn summary(&self) -> ResourceSummary {
        let mut variant_languages = BTreeMap::new();
        let mut variant_resolutions = BTreeMap::new();
        for source in &self.sources {
            if let Some(language) = &source.traits().language {
                *variant_languages.entry(language.clone()).or_insert(0) += 1;
            }
            if let Some(resolution) = source.traits().resolution {
                *variant_resolutions.entry(resolution).or_insert(0) += 1;
            }
        }
        ResourceSummary {
            packages: self.packages,
            disk_packages: self.disk_package_count(),
            embedded_packages: self.embedded_packages,
            loose_movies: self.movies,
            skipped: self.skipped,
            named_entries: self.bare.len(),
            variant_languages,
            variant_resolutions,
        }
    }

    /// Sorted candidate image words from packages image lookup can address.
    fn image_candidates(&self) -> Vec<u16> {
        let mut candidates: Vec<u16> = Vec::new();
        for item in &self.sources {
            let Source::Pak {
                name,
                origin,
                font_package,
                pak,
                ..
            } = item
            else {
                continue;
            };
            match origin {
                ResourceOrigin::DiskPackage => {
                    if !name
                        .split('/')
                        .any(|part| part.eq_ignore_ascii_case("image"))
                    {
                        continue;
                    }
                }
                ResourceOrigin::EmbeddedPackage { .. } => {
                    if *font_package {
                        continue;
                    }
                }
                ResourceOrigin::LooseMovie => continue,
            }
            let start = pak.header().id_start;
            for entry in 0..pak.entry_count() {
                if pak
                    .entry_meta(entry)
                    .is_some_and(|meta| meta.length > 0)
                    && let Ok(id) = u16::try_from(start.saturating_add(entry as u32))
                {
                    candidates.push(id);
                }
            }
        }
        candidates.sort_unstable();
        candidates.dedup();
        candidates
    }

    /// Deterministic representative image words for each composition shape.
    pub fn image_composition_samples(&self) -> ImageCompositionSamples {
        let mut samples = ImageCompositionSamples::default();
        for id in self.image_candidates() {
            if self.image_location(id).is_none() {
                continue;
            }
            let class = self.image_class(id);
            if samples.expression.is_none()
                && class.base.is_some()
                && class.second_base.is_none()
                && class.layers <= 1
            {
                samples.expression = Some(id);
            }
            if samples.two_level.is_none() && class.second_base.is_some() {
                samples.two_level = Some(id);
            }
            if samples.multi_layer.is_none()
                && class.base.is_none()
                && class.second_base.is_none()
                && class.layers > 1
            {
                let count = usize::from(class.layers).clamp(1, 6);
                let complete = (1..count).all(|offset| {
                    u32::from(id)
                        .checked_add(offset as u32)
                        .and_then(|id| u16::try_from(id).ok())
                        .is_some_and(|next| self.image_location(next).is_some())
                });
                if complete {
                    samples.multi_layer = Some(id);
                }
            }
        }
        samples
    }

    /// Deterministic image composition counts from the embedded metadata.
    pub fn image_composition_summary(&self) -> ImageCompositionSummary {
        let candidates = self.image_candidates();
        let mut images = 0usize;
        let mut base_links = 0usize;
        let mut second_level_links = 0usize;
        let mut multi_layer_groups = 0usize;
        let mut max_layers = 0u8;
        let mut layers: BTreeMap<u8, usize> = BTreeMap::new();
        let mut digest = 0xcbf2_9ce4_8422_2325u64;
        let mut mix = |byte: u8| {
            digest ^= u64::from(byte);
            digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
        };
        for id in candidates {
            if self.image_location(id).is_none() {
                continue;
            }
            let class = self.image_class(id);
            images += 1;
            if class.base.is_some() {
                base_links += 1;
            }
            if class.second_base.is_some() {
                second_level_links += 1;
            }
            if class.layers > 1 {
                multi_layer_groups += 1;
            }
            max_layers = max_layers.max(class.layers);
            *layers.entry(class.layers).or_insert(0) += 1;
            for byte in id.to_le_bytes() {
                mix(byte);
            }
            for value in [
                class.base.unwrap_or(0),
                class.second_base.unwrap_or(0),
                u16::from(class.layers),
            ] {
                for byte in value.to_le_bytes() {
                    mix(byte);
                }
            }
            if let Some(canvas) = class.canvas {
                for value in canvas {
                    for byte in value.to_le_bytes() {
                        mix(byte);
                    }
                }
            } else {
                mix(0xff);
            }
        }
        ImageCompositionSummary {
            images,
            base_links,
            second_level_links,
            multi_layer_groups,
            max_layers,
            layers,
            digest,
        }
    }

    /// Global image word (`id_start + entry index`) of a named package entry.
    ///
    /// The boot-logo plan orders resource candidates by the image words the
    /// executable carries as code immediates, so it needs the reverse mapping
    /// from a discovered name to the word scripts and engine code use.
    pub fn image_word_of(&self, name: &str) -> Option<u16> {
        let location = self.locate(name).ok()?;
        let Source::Pak { pak, .. } = self.sources.get(location.source)? else {
            return None;
        };
        let start = pak.header().id_start;
        let entry = u32::try_from(location.entry).ok()?;
        let word = start.checked_add(entry)?;
        u16::try_from(word).ok()
    }

    /// Resolve the same visual candidate as the renderer. A word can also
    /// occur in unrelated font, sound or script tables.
    pub fn qualified_name_of_word(&self,word:u16)->Option<String>{
        let (Visual::Still(slot)|Visual::Animated(slot,_))=self.visual(word)?;
        let Source::Pak{name,pak,..}=self.sources.get(slot.source)? else{return None};
        Some(format!("{name}/{}",pak.entry_name(slot.entry)?))
    }

    pub(crate) fn localized_image(&self, base:u16, suffix:&str)->Option<u16> {
        let (source,entry)=self.image_location(base)?;
        let Source::Pak{pak,..}=self.sources.get(source)? else{return None};
        let mut key=pak.entry_name(entry)?.to_ascii_lowercase();
        key.push_str(suffix);
        let candidates=self.localized_visuals.get(&key)?;
        candidates.iter().filter_map(|loc|{
            let Source::Pak{pak,traits,..}=self.sources.get(loc.source)? else{return None};
            let word=u16::try_from(pak.header().id_start.checked_add(u32::try_from(loc.entry).ok()?)?).ok()?;
            if self.image_location(word)?!=(loc.source,loc.entry){return None}
            Some(((loc.source==source,variant_score(traits,&self.request)),word))
        }).max_by_key(|(score,_)|*score).map(|(_,word)|word)
    }

    /// Resolve an audio-domain word to the package entry that carries an Ogg
    /// stream, using only a bounded prefix read.
    pub fn audio_word_of(&self, word: u32) -> Option<AudioWord> {
        let (source, entry) = self.audio_location(word)?;
        let Source::Pak { name, pak, .. } = self.sources.get(source)? else {
            return None;
        };
        let entry_name = pak.entry_name(entry).unwrap_or_default().to_owned();
        Some(AudioWord {
            word,
            package: name.clone(),
            name: entry_name,
            kind: audio_kind_of(name),
        })
    }

    /// Whether `word` lies in the image-word domain of a music or sound
    /// package. Code immediates outside these domains are ordinary constants,
    /// not audio resource references.
    pub fn is_audio_word_domain(&self, word: u32) -> bool {
        for item in &self.sources {
            let Source::Pak { name, pak, .. } = item else {
                continue;
            };
            if !matches!(audio_kind_of(name), AudioWordKind::Music | AudioWordKind::Se) {
                continue;
            }
            let start = pak.header().id_start;
            let count = pak.header().entry_count;
            if word >= start && word < start.saturating_add(count) {
                return true;
            }
        }
        false
    }

    /// Read the bytes of an audio-domain word.
    pub fn audio_bytes_of_word(&self, word: u32) -> Option<Vec<u8>> {
        let (source, entry) = self.audio_location(word)?;
        let item = self.sources.get(source)?;
        item.entry_bytes(entry).ok()
    }

    /// The same low ID can refer to both a system effect and a spoken line.
    /// An unnamed audio package is a fallback only for an unknown category.
    pub fn audio_bytes_for(&self, word: u32, kind: AudioWordKind) -> Option<Vec<u8>> {
        // SE may explicitly play a voiced asset. Resolve its own bank first
        // so overlapping UI sound IDs are never mistaken for spoken lines.
        let (source, entry) = self.audio_location_for(word, Some(kind)).or_else(|| {
            if kind == AudioWordKind::Se {
                self.audio_location_for(word, Some(AudioWordKind::Voice))
            } else {
                None
            }
        })?;
        self.sources.get(source)?.entry_bytes(entry).ok()
    }

    /// Enumerate every non-empty Ogg entry of packages in one audio category,
    /// ordered by word so list screens are deterministic.
    pub fn audio_words_of_kind(&self, kind: AudioWordKind) -> Vec<AudioWord> {
        let mut out = Vec::new();
        for item in &self.sources {
            let Source::Pak { name, pak, .. } = item else {
                continue;
            };
            if audio_kind_of(name) != kind {
                continue;
            }
            let start = pak.header().id_start;
            for entry in 0..pak.entry_count() {
                if pak.entry_meta(entry).is_none_or(|meta| meta.length == 0) {
                    continue;
                }
                let mut prefix = [0u8; 8];
                let Ok(filled) = pak.read_prefix(entry, &mut prefix) else {
                    continue;
                };
                let prefix = &prefix[..filled];
                if !(prefix.starts_with(b"OggS") || prefix.starts_with(b"OGGPAK\0")) {
                    continue;
                }
                let Ok(offset) = u32::try_from(entry) else {
                    continue;
                };
                let Some(word) = start.checked_add(offset) else {
                    continue;
                };
                out.push(AudioWord {
                    word,
                    package: name.clone(),
                    name: pak.entry_name(entry).unwrap_or_default().to_string(),
                    kind,
                });
            }
        }
        out.sort_by(|left, right| {
            left.word
                .cmp(&right.word)
                .then_with(|| left.package.cmp(&right.package))
                .then_with(|| left.name.cmp(&right.name))
        });
        out.dedup_by(|left, right| left.word == right.word);
        out
    }

    fn audio_location(&self, word: u32) -> Option<(usize, usize)> {
        self.audio_location_for(word, None)
    }

    fn audio_location_for(&self, word: u32, kind: Option<AudioWordKind>) -> Option<(usize, usize)> {
        let mut other = None;
        for (source, item) in self.sources.iter().enumerate().rev() {
            let Source::Pak { pak, name, .. } = item else {
                continue;
            };
            let start = pak.header().id_start;
            let count = pak.header().entry_count;
            if word < start || word >= start.saturating_add(count) {
                continue;
            }
            let Ok(entry) = usize::try_from(word - start) else {
                continue;
            };
            if pak.entry_meta(entry).is_none_or(|meta| meta.length == 0) {
                continue;
            }
            let mut prefix = [0u8; 8];
            let Ok(filled) = pak.read_prefix(entry, &mut prefix) else {
                continue;
            };
            let prefix = &prefix[..filled];
            if prefix.starts_with(b"OggS") || prefix.starts_with(b"OGGPAK\0") {
                let actual = audio_kind_of(name);
                if kind.is_none_or(|wanted| wanted == actual) {
                    return Some((source, entry));
                }
                if actual == AudioWordKind::Other {
                    other.get_or_insert((source, entry));
                }
            }
        }
        other
    }

    /// Size of a named image without decoding its pixel payload.
    ///
    /// Only the container header is read from the entry, so discovery can
    /// filter candidates by shape before paying for a full decode.
    pub fn image_size(&self, name: &str) -> Option<(u32, u32)> {
        let location = self.locate(name).ok()?;
        let Source::Pak { pak, .. } = self.sources.get(location.source)? else {
            return None;
        };
        if pak
            .entry_meta(location.entry)
            .is_none_or(|meta| meta.length == 0)
        {
            return None;
        }
        let mut header = [0u8; 64];
        let filled = pak.read_prefix(location.entry, &mut header).ok()?;
        let parsed = cz::CzHeader::parse(&header[..filled]).ok()?;
        if parsed.version == cz::CzVersion::Cz2 {
            // Glyph atlases reuse the size words for their grid fields.
            return None;
        }
        Some((u32::from(parsed.width), u32::from(parsed.height)))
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

    /// Locate the readable package entry behind a script-visible image word.
    fn image_location(&self, id: u16) -> Option<(usize, usize)> {
        match self.visual(id)? {
            Visual::Still(location) => Some((location.source, location.entry)),
            Visual::Animated(..) => None,
        }
    }

    fn visual(&self, id: u16) -> Option<Visual> {
        let mut cache = self.visuals.lock().unwrap_or_else(|p| p.into_inner());
        *cache.entry(id).or_insert_with(|| self.find_visual(id))
    }

    pub(crate) fn animated_header(&self, id: u16) -> Option<crate::mvt::MvtHeader> {
        match self.visual(id)? {
            Visual::Animated(_, header) => Some(header),
            Visual::Still(_) => None,
        }
    }

    pub(crate) fn animated_bytes(&self, id: u16) -> Result<Vec<u8>, LucaError> {
        let Some(Visual::Animated(location, header)) = self.visual(id) else {
            return Err(LucaError::NotFound);
        };
        if header.payload_len > 256 * 1024 * 1024 {
            return Err(LucaError::Invalid("animated layer payload exceeds budget".into()));
        }
        self.sources[location.source].entry_bytes(location.entry)
    }

    fn find_visual(&self, id: u16) -> Option<Visual> {
        let id = u32::from(id);
        let mut best: Option<(u32, Visual)> = None;
        for (source, item) in self.sources.iter().enumerate() {
            let Source::Pak {
                name,
                origin,
                traits,
                font_package,
                pak,
            } = item
            else {
                continue;
            };
            match origin {
                ResourceOrigin::DiskPackage => {
                    if !name
                        .split('/')
                        .any(|part| part.eq_ignore_ascii_case("image"))
                    {
                        continue;
                    }
                }
                ResourceOrigin::EmbeddedPackage { .. } => {
                    // A font package's CZ1/CZ2 entries are glyph atlases, not
                    // script-visible scene images, even when its numeric
                    // package domain overlaps an image package.
                    if *font_package {
                        continue;
                    }
                }
                ResourceOrigin::LooseMovie => continue,
            }
            let header = pak.header();
            let start = header.id_start;
            let count = header.entry_count;
            if id < start || id >= start.saturating_add(count) {
                continue;
            }
            let entry = match usize::try_from(id - start) {
                Ok(entry) => entry,
                Err(_) => continue,
            };
            if pak.entry_meta(entry).is_none_or(|meta| meta.length == 0) {
                continue;
            }
            let mut prefix = [0u8; 64];
            let Ok(filled) = pak.read_prefix(entry, &mut prefix) else {
                continue;
            };
            // A movie used by IMAGELOAD occupies the same word namespace as
            // a CZ image. A loose movie or an audio/font entry never does.
            let location = Location { source, entry };
            let visual = if cz::CzHeader::parse(&prefix[..filled]).is_ok() {
                Visual::Still(location)
            } else if let Ok(header) = crate::mvt::MvtHeader::parse(&prefix[..filled])
                && pak.entry_meta(entry).is_some_and(|meta| {
                    header.payload_len.checked_add(crate::mvt::HEADER_LEN as u32) == Some(meta.length)
                })
            {
                Visual::Animated(location, header)
            } else {
                continue;
            };
            let score = variant_score(traits, &self.request);
            if best.is_none_or(|(current, _)| score >= current) {
                best = Some((score, visual));
            }
        }
        best.map(|(_, visual)| visual)
    }

    /// Decode one image addressed by its script-visible image word.
    ///
    /// Packages under an `image` directory expose their entries as global ids
    /// `id_start + index`; the word in `IMAGELOAD`/`IMAGEUPDATE` is such an
    /// id. A zero-length placeholder in a later package does not hide a
    /// readable entry in an earlier one, and later readable packages override
    /// earlier ones in scan order.
    pub fn image_by_id(&self, id: u16) -> Option<Arc<Image>> {
        let (source, entry) = self.image_location(id)?;
        let item = &self.sources[source];
        let source_id = u32::try_from(source).ok()?;
        let entry_id = u32::try_from(entry).ok()?;
        let key = ImageKey::new(source_id, entry_id, ImageKey::FULL);
        if let Some(image) = self.cache().get(key) {
            return Some(image);
        }
        let bytes = item.entry_bytes(entry).ok()?;
        let image = cz::decode(&bytes).ok()?;
        Some(self.cache().insert(key, image))
    }

    /// Classify a script image word for scene layer updates from the embedded
    /// package metadata: the base chain (field 1) and accompanying layer count
    /// (field 3), plus the canvas group from the container header.
    pub fn image_class(&self, id: u16) -> ImageClass {
        if let Some(cached) = self
            .sprite_classes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&id)
            .copied()
        {
            return cached;
        }
        let fallback = ImageClass {
            canvas: None,
            base: None,
            second_base: None,
            layers: 0,
        };
        let Some((source, entry)) = self.image_location(id) else {
            return fallback;
        };
        let canvas = self.image_header(id).and_then(|header| {
            header.placement.map(|placement| {
                [
                    placement.width,
                    placement.height,
                    placement.anchor_x,
                    placement.anchor_y,
                ]
            })
        });
        let base = self
            .field1_in_source(source, entry)
            .filter(|value| *value != 0 && self.image_location(*value).is_some());
        let second_base = base
            .and_then(|base_id| self.field1_for_id(base_id))
            .filter(|value| self.image_location(*value).is_some());
        let layers = self
            .with_image_tables(source, |tables| {
                tables
                    .field3
                    .as_ref()
                    .and_then(|values| values.get(entry).copied())
            })
            .unwrap_or(0);
        let class = ImageClass {
            canvas,
            base,
            second_base,
            layers,
        };
        self.sprite_classes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, class);
        class
    }

    /// Read and parse the 64-byte container header of one image word.
    fn image_header(&self, id: u16) -> Option<cz::CzHeader> {
        let (source, entry) = self.image_location(id)?;
        let Source::Pak { pak, .. } = self.sources.get(source)? else {
            return None;
        };
        let mut header = [0u8; 64];
        let filled = pak.read_prefix(entry, &mut header).ok()?;
        cz::CzHeader::parse(&header[..filled]).ok()
    }

    fn field1_in_source(&self, source: usize, entry: usize) -> Option<u16> {
        self.with_image_tables(source, |tables| {
            tables
                .field1
                .as_ref()
                .and_then(|values| values.get(entry).copied())
        })
    }

    fn field1_for_id(&self, id: u16) -> Option<u16> {
        let (source, entry) = self.image_location(id)?;
        self.field1_in_source(source, entry)
            .filter(|value| *value != 0)
    }

    fn with_image_tables<R>(&self, source: usize, f: impl FnOnce(&ImageTables) -> R) -> R {
        let mut tables = self
            .image_tables
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tables.entry(source).or_insert_with(|| {
            match self.sources.get(source) {
                Some(Source::Pak { pak, .. }) => build_image_tables(pak),
                _ => ImageTables::default(),
            }
        });
        let built = tables.get(&source).expect("table inserted above");
        f(built)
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
        let (bytes, _) = self.read_named(name)?;
        audio::open_owned(bytes)
    }

    /// Read a script entry.
    ///
    /// Decoding arrives with the virtual machine; until then the bytes are
    /// checked to be an instruction chain, so a caller does not receive a
    /// string table or a metric table under a script name.
    pub fn script(&self, name: &str) -> Result<Vec<u8>, LucaError> {
        let (bytes, _) = self.read_named(name)?;
        let length = u32::try_from(bytes.len())
            .map_err(|_| LucaError::Invalid("script entry exceeds 4 GiB".to_string()))?;
        if !looks_like_script(&bytes, length) {
            return Err(LucaError::Invalid(format!("{name} is not a script")));
        }
        Ok(bytes)
    }

    /// 1-based entry index of a script name in its package, when resolvable.
    pub fn script_slot(&self, name: &str) -> Option<u32> {
        let location = self.locate(name).ok()?;
        u32::try_from(location.entry).ok()?.checked_add(1)
    }

    /// Resolve a 1-based package entry index and byte offset back to a script
    /// name. Candidate package entries are checked against the decoder and an
    /// instruction boundary at `offset`, preferring the same later-package
    /// override order used for name lookups.
    pub fn script_name_for_slot(&self, slot: u32, offset: u32) -> Option<String> {
        let index = usize::try_from(slot.checked_sub(1)?).ok()?;
        let offset = usize::try_from(offset).ok()?;
        for source in (0..self.sources.len()).rev() {
            let Source::Pak { pak, .. } = &self.sources[source] else {
                continue;
            };
            if index >= pak.entry_count()
                || pak
                    .entry_meta(index)
                    .is_none_or(|meta| meta.length == 0)
            {
                continue;
            }
            let Some(name) = pak.entry_name(index).filter(|name| !name.is_empty()) else {
                continue;
            };
            let Ok(location) = self.locate(name) else {
                continue;
            };
            if location.entry != index {
                continue;
            }
            let Some(decoded) = self.decoded_script_at(location) else {
                continue;
            };
            if decoded.instruction_at(offset).is_none() {
                continue;
            }
            return Some(name.to_owned());
        }
        None
    }

    /// Whether a script name resolves to a decodable entry and the saved
    /// position matches its 1-based slot (when nonzero) and instruction
    /// boundary (when a position is supplied).
    pub fn script_position_valid(
        &self,
        name: &str,
        position: Option<crate::save::native::NativeScriptPosition>,
    ) -> bool {
        let Ok(location) = self.locate(name) else {
            return false;
        };
        let Some(decoded) = self.decoded_script_at(location) else {
            return false;
        };
        let Some(position) = position else {
            return decoded.instruction_at(0).is_some();
        };
        if position.script_slot != 0
            && u32::try_from(location.entry)
                .ok()
                .and_then(|entry| entry.checked_add(1))
                != Some(position.script_slot)
        {
            return false;
        }
        usize::try_from(position.script_offset)
            .ok()
            .and_then(|offset| decoded.instruction_at(offset))
            .is_some()
    }

    /// Native frame reconstruction repeatedly asks for the same caller.
    /// Check the format prefix before reading a candidate. Image, video
    /// and audio packs reuse the same slot numbers as scripts.
    fn decoded_script_at(&self, location: Location) -> Option<Arc<ScriptDirectory>> {
        let mut cache=self.script_dirs.lock().unwrap_or_else(|e|e.into_inner());
        cache.entry((location.source,location.entry)).or_insert_with(|| {
            let Source::Pak{pak,..}=self.sources.get(location.source)? else{return None;};
            let n=pak.entry_meta(location.entry)?.length;
            let mut head=[0;4];
            if n<4 || pak.read_prefix(location.entry,&mut head).ok()?!=4 ||
                crate::pak::format::EntryFormat::from_magic(&head).is_some(){return None;}
            let bytes=pak.entry_bytes(location.entry).ok()?;
            if !looks_like_script(&bytes,n){return None;}
            let script=crate::script::decode(&bytes).ok()?;
            Some(Arc::new(ScriptDirectory{
                boundaries:script.instructions().iter().map(|row|row.pos).collect(),
                handle:crate::save::native::xxh64(&bytes,0),
            }))
        }).clone()
    }

    pub(crate) fn script_handle(&self,slot:u32)->Option<u64>{
        let name=self.script_name_for_slot(slot,0)?;
        self.decoded_script_at(self.locate(&name).ok()?).map(|meta|meta.handle)
    }

    /// Read the raw bytes of any named entry without format checks.
    ///
    /// Used for entries outside the script/audio/image namespaces, such as
    /// the font metric tables carried by `FONT__INFO`.
    pub fn entry_bytes(&self, name: &str) -> Result<Vec<u8>, LucaError> {
        Ok(self.read_named(name)?.0)
    }

    /// Locate a movie. Packed entries are read here; loose files keep a path so
    /// a video decoder can stream instead of buffering the whole film.
    pub fn movie(&self, name: &str) -> Result<MovieSource, LucaError> {
        let location = self.locate(name)?;
        match &self.sources[location.source] {
            Source::Loose { .. } => Ok(MovieSource::Loose(self.loose_path(location.source)?)),
            Source::Pak { pak, .. } => {
                #[cfg(target_os = "emscripten")]
                if let Package::Disk(file, path) = pak.as_ref() {
                    let entry = file.entry_meta(location.entry).ok_or(LucaError::NotFound)?;
                    return Ok(MovieSource::Range {
                        path: path.clone(), offset: entry.offset, length: entry.length,
                    });
                }
                pak.entry_bytes(location.entry).map(MovieSource::Packed)
            }
        }
    }

    fn loose_path(&self, source: usize) -> Result<PathBuf, LucaError> {
        match self.sources.get(source) {
            Some(Source::Loose { path, .. }) => Ok(path.clone()),
            _ => Err(LucaError::NotFound),
        }
    }

    /// Which kind of source the active variant resolution selects for `name`.
    pub fn origin_of(&self, name: &str) -> Result<ResourceOrigin, LucaError> {
        let location = self.locate(name)?;
        match &self.sources[location.source] {
            Source::Pak { origin, .. } => Ok(origin.clone()),
            Source::Loose { .. } => Ok(ResourceOrigin::LooseMovie),
        }
    }

    fn read_named(&self, name: &str) -> Result<(Vec<u8>, Location), LucaError> {
        let location = self.locate(name)?;
        let bytes = self.sources[location.source].entry_bytes(location.entry)?;
        Ok((bytes, location))
    }

    /// Resolve `package/entry`, `alias/entry` or `entry`.
    ///
    /// A qualified name that misses falls back to the bare entry name; the
    /// package part is then treated as advisory rather than fatal.
    fn locate(&self, name: &str) -> Result<Location, LucaError> {
        if let Some(location) = self
            .qualified
            .get(name)
            .and_then(|candidates| self.pick(candidates))
        {
            return Ok(location);
        }
        if let Some((_, entry)) = name.rsplit_once('/')
            && let Some(location) = self
                .bare
                .get(entry)
                .and_then(|candidates| self.pick(candidates))
        {
            return Ok(location);
        }
        self.bare
            .get(name)
            .and_then(|candidates| self.pick(candidates))
            .ok_or(LucaError::NotFound)
    }

    /// Rank one candidate list. Variant match quality dominates; equal scores
    /// keep the later-source override, except that duplicate loose movies
    /// still follow [`MovieVariantPolicy`].
    fn pick(&self, candidates: &[Location]) -> Option<Location> {
        let mut chosen: Option<(u32, Location)> = None;
        for &candidate in candidates {
            let score = variant_score(self.sources[candidate.source].traits(), &self.request);
            let replace = match chosen {
                None => true,
                Some((current_score, _)) if score > current_score => true,
                Some((current_score, current)) if score == current_score => {
                    match (&self.sources[current.source], &self.sources[candidate.source]) {
                        (
                            Source::Loose {
                                depth: old_depth, ..
                            },
                            Source::Loose {
                                depth: new_depth, ..
                            },
                        ) => self.movie_policy.prefer(*new_depth, *old_depth),
                        _ => true,
                    }
                }
                Some(_) => false,
            };
            if replace {
                chosen = Some((score, candidate));
            }
        }
        chosen.map(|(_, location)| location)
    }

    fn add_package(&mut self, root: &Path, path: &Path, catalog: &VariantCatalog) {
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
        let traits = catalog.classify(&canonical);
        let package_keys = package_keys(&canonical, &alias, catalog);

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
        let font_package = carries_font_metrics(&pak, &entries);

        let source = self.sources.len();
        self.sources.push(Source::Pak {
            name: canonical.clone(),
            origin: ResourceOrigin::DiskPackage,
            traits,
            font_package,
            pak: Box::new(Package::Disk(pak, #[cfg(target_os = "emscripten")] path.to_owned())),
        });
        self.packages += 1;
        self.add_names(source, &package_keys, entries, catalog);
    }

    fn add_embedded_packages(
        &mut self,
        exe: &ExeImage,
        catalog: &VariantCatalog,
    ) -> Result<(), LucaError> {
        for package in exe.embedded_packages()? {
            let bytes = package.bytes(exe)?.to_vec();
            let len = u64::try_from(bytes.len()).map_err(|_| {
                LucaError::Invalid("embedded package length does not fit u64".to_string())
            })?;
            let pak = Pak::from_reader(Cursor::new(bytes), len)?;
            let resource = package.entry.name.label();
            let language_label = package.entry.language.label();
            let language = catalog.map_language(&language_label);
            let canonical = format!("exe:PAK:{resource}@{language_label}");
            let traits = VariantTraits {
                language: Some(language),
                resolution: None,
            };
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
            let font_package = carries_font_metrics(&pak, &entries);
            let source = self.sources.len();
            self.sources.push(Source::Pak {
                name: canonical.clone(),
                origin: ResourceOrigin::EmbeddedPackage {
                    resource,
                    language: language_label,
                },
                traits,
                font_package,
                pak: Box::new(Package::Embedded(pak)),
            });
            self.packages += 1;
            self.embedded_packages += 1;
            self.add_names(source, &[canonical], entries, catalog);
        }
        Ok(())
    }

    fn add_movie(&mut self, root: &Path, path: &Path, catalog: &VariantCatalog) {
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
        // name follows the configured duplicate policy. Directory depth is the
        // number of components between the root and the movie's directory.
        let directory = path.parent().unwrap_or(root);
        let depth = directory
            .strip_prefix(root)
            .map(|relative| {
                relative
                    .components()
                    .filter(|component| matches!(component, std::path::Component::Normal(_)))
                    .count()
            })
            .unwrap_or(0);
        let canonical = relative_name(root, directory, false);
        let label = relative_name(root, path, false);
        let traits = catalog.classify(&relative_name(root, path, true));
        let source = self.sources.len();
        self.sources.push(Source::Loose {
            name: label,
            path: path.to_path_buf(),
            depth,
            traits,
        });
        self.movies += 1;

        let location = Location { source, entry: 0 };
        let package_forms = name_forms(&canonical, catalog);
        let entry_forms = name_forms(&name, catalog);
        let mut keys = Vec::new();
        for package in &package_forms {
            for entry in &entry_forms {
                push_unique(&mut keys, join_key(package, entry));
            }
        }
        for key in keys {
            push_candidate(&mut self.qualified, key, location);
        }
        if readable {
            for entry in entry_forms {
                push_candidate(&mut self.bare, entry, location);
            }
        }
    }

    fn add_names(
        &mut self,
        source: usize,
        package_keys: &[String],
        entries: Vec<(usize, String, bool)>,
        catalog: &VariantCatalog,
    ) {
        for (entry, name, readable) in entries {
            let location = Location { source, entry };
            if readable && let Some(key) = localized_key(&name) {
                push_candidate(&mut self.localized_visuals,key,location);
            }
            let entry_forms = name_forms(&name, catalog);
            let mut keys = Vec::new();
            for package in package_keys {
                for entry_name in &entry_forms {
                    push_unique(&mut keys, join_key(package, entry_name));
                }
            }
            for key in keys {
                push_candidate(&mut self.qualified, key, location);
            }
            if readable {
                for entry_name in entry_forms {
                    push_candidate(&mut self.bare, entry_name, location);
                }
            }
        }
    }
}

fn localized_key(name:&str)->Option<String>{
    let mut key=name.to_ascii_lowercase();
    if !key.ends_with("en") && !key.ends_with("zc") {return None}
    let start=key.len()-2;
    let separators=key[..start].bytes().rev().take_while(|&v|v==b'_').count();
    if separators>=start || separators>3 {return None}
    key.replace_range(start-separators..start,"");
    Some(key)
}

#[cfg(test)]
#[test]
fn localized_suffixes_are_bounded_and_ascii_case_insensitive(){
    for name in ["ItemZC","item_zc","ITEM__zc","Item___Zc"] {
        assert_eq!(localized_key(name).as_deref(),Some("itemzc"));
    }
    assert_eq!(localized_key("配色_A__en").as_deref(),Some("配色_aen"));
    for name in ["__en","menu","name____zc","zc","icon_en_2"] {
        assert_eq!(localized_key(name),None);
    }
}

fn audio_kind_of(package: &str) -> AudioWordKind {
    let lower = package.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();
    if tokens.iter().any(|token| token.strip_prefix("voice")
        .is_some_and(|suffix| suffix.bytes().all(|b| b.is_ascii_digit()))) {
        AudioWordKind::Voice
    } else if tokens.iter().any(|token| *token == "music" || *token == "bgm") {
        AudioWordKind::Music
    } else if tokens.iter().any(|token| {
        *token == "se" || *token == "sound" || token.ends_with("se") && token.len() > 2
    }) {
        AudioWordKind::Se
    } else {
        AudioWordKind::Other
    }
}

fn variant_score(traits: &VariantTraits, request: &VariantRequest) -> u32 {
    let mut score = 0u32;
    if let Some(wanted) = request.language.as_deref() {
        score += match traits.language.as_deref() {
            Some(actual) if actual == wanted => 2,
            None => 1,
            Some(_) => 0,
        };
    }
    if let Some(wanted) = request.resolution {
        score += match traits.resolution {
            Some(actual) if actual == wanted => 2,
            None => 1,
            Some(_) => 0,
        };
    }
    score
}

fn is_metrics_name(name: &str) -> bool {
    name.strip_prefix("info").is_some_and(|digits| {
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
    })
}

fn has_metrics_shape(prefix: &[u8], length: u32) -> bool {
    let [a, b, c, d, e, f, g, h] = prefix else {
        return false;
    };
    let size = u16::from_le_bytes([*a, *b]);
    let glyphs = u16::from_le_bytes([*g, *h]);
    let _ = (c, d, e, f);
    size > 0
        && glyphs > 0
        && usize::try_from(length).is_ok_and(|length| {
            length
                == 8usize
                    .saturating_add(usize::from(glyphs).saturating_mul(3))
                    .saturating_add(4 * 65536)
        })
}

/// Font packages are recognised from content shape, not their directory:
/// at least one `info<size>` entry declares the recorded metrics length.
fn carries_font_metrics<R: Read + Seek>(
    pak: &Pak<R>,
    entries: &[(usize, String, bool)],
) -> bool {
    entries.iter().any(|(entry, name, readable)| {
        if !*readable || !is_metrics_name(name) {
            return false;
        }
        let Some(meta) = pak.entry_meta(*entry) else {
            return false;
        };
        let mut prefix = [0u8; 8];
        read_entry_prefix(pak, *entry, &mut prefix)
            .is_ok_and(|filled| has_metrics_shape(&prefix[..filled], meta.length))
    })
}

fn name_forms(name: &str, catalog: &VariantCatalog) -> Vec<String> {
    let mut forms = vec![name.to_owned()];
    // Strip per path component so directory separators survive.
    let logical = if name.contains('/') && name.is_ascii() && !name.starts_with("exe:") {
        name.split('/')
            .map(|part| catalog.logical_name(part))
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("/")
    } else {
        catalog.logical_name(name)
    };
    if !logical.is_empty() && logical != name {
        forms.push(logical);
    }
    forms
}

fn package_keys(canonical: &str, alias: &str, catalog: &VariantCatalog) -> Vec<String> {
    let mut keys = Vec::new();
    for name in [canonical, alias] {
        for form in name_forms(name, catalog) {
            push_unique(&mut keys, form);
        }
    }
    keys
}

fn push_unique(values: &mut Vec<String>, value: String) {
    if !values.contains(&value) {
        values.push(value);
    }
}

fn push_candidate(map: &mut HashMap<String, Vec<Location>>, key: String, location: Location) {
    let candidates = map.entry(key).or_default();
    if candidates.last().copied() != Some(location) {
        candidates.push(location);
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




pub(crate) mod vfs;
