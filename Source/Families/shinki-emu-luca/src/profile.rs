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
use std::sync::{Arc, Mutex, MutexGuard};

use crate::audio::{self, Track};
use crate::cz::cache::{CacheStats, DEFAULT_CAPACITY_BYTES, ImageCache, ImageKey};
use crate::cz::{self, Image};
use crate::error::LucaError;
use crate::exe::ExeImage;
use crate::oracle::trace::{self, TraceKind, TraceOutcome};
use crate::pak::Pak;
use crate::pak::format::looks_like_script;

/// How far below the root packages are looked for. The reference work keeps
/// them at `<root>/<group>/<name>.PAK`, which is three components below the
/// game directory.
const MAX_DEPTH: usize = 4;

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
    Other,
}

impl AudioWordKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Music => "music",
            Self::Se => "se",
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

enum ImageSlot {
    Absent,
    Empty,
    Present,
}

/// An opened package backed either by a disk file or by copied embedded bytes.
///
/// Disk packages keep their file lazy-read; only embedded packages, whose
/// owner is the caller's executable image, are retained as bounded byte
/// buffers so the index does not borrow the `ExeImage`.
enum Package {
    Disk(Pak<File>),
    Embedded(Pak<Cursor<Vec<u8>>>),
}

impl Package {
    fn header(&self) -> &crate::pak::PakHeader {
        match self {
            Self::Disk(pak) => pak.header(),
            Self::Embedded(pak) => pak.header(),
        }
    }

    fn entry_count(&self) -> usize {
        match self {
            Self::Disk(pak) => pak.entry_count(),
            Self::Embedded(pak) => pak.entry_count(),
        }
    }

    fn entry_name(&self, index: usize) -> Option<&str> {
        match self {
            Self::Disk(pak) => pak.entry_name(index),
            Self::Embedded(pak) => pak.entry_name(index),
        }
    }

    fn entry_meta(&self, index: usize) -> Option<&crate::pak::PakEntryMeta> {
        match self {
            Self::Disk(pak) => pak.entry_meta(index),
            Self::Embedded(pak) => pak.entry_meta(index),
        }
    }

    fn entry_bytes(&self, index: usize) -> Result<Vec<u8>, LucaError> {
        match self {
            Self::Disk(pak) => Ok(pak.entry_bytes(index)?.into_owned()),
            Self::Embedded(pak) => Ok(pak.entry_bytes(index)?.into_owned()),
        }
    }

    /// Fill `buffer` with at most its length bytes from one entry.
    fn read_prefix(&self, index: usize, buffer: &mut [u8]) -> Result<usize, LucaError> {
        match self {
            Self::Disk(pak) => read_entry_prefix(pak, index, buffer),
            Self::Embedded(pak) => read_entry_prefix(pak, index, buffer),
        }
    }

    fn metadata_fields(&self) -> &[crate::pak::PakMetaField] {
        match self {
            Self::Disk(pak) => pak.metadata_fields(),
            Self::Embedded(pak) => pak.metadata_fields(),
        }
    }

    fn read_metadata_bytes(&self, offset: u32, buffer: &mut [u8]) -> Result<(), LucaError> {
        match self {
            Self::Disk(pak) => pak.read_metadata_bytes(offset, buffer),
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
    cache: Mutex<ImageCache>,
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
        files.sort();

        let mut index = Self {
            sources: Vec::new(),
            qualified: HashMap::new(),
            bare: HashMap::new(),
            cache: Mutex::new(ImageCache::new(capacity_bytes)),
            sprite_classes: Mutex::new(HashMap::new()),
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

    /// Qualified name of the readable package entry addressed by an image
    /// word, or `None` when no named package entry occupies that word.
    pub fn qualified_name_of_word(&self, word: u16) -> Option<String> {
        let word = u32::from(word);
        for item in &self.sources {
            let Source::Pak { name, pak, .. } = item else {
                continue;
            };
            let start = pak.header().id_start;
            if word < start {
                continue;
            }
            let Ok(entry) = usize::try_from(word - start) else {
                continue;
            };
            if entry >= pak.entry_count()
                || pak.entry_meta(entry).is_none_or(|meta| meta.length == 0)
            {
                continue;
            }
            let Some(entry_name) = pak.entry_name(entry) else {
                continue;
            };
            return Some(format!("{name}/{entry_name}"));
        }
        None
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
            if audio_kind_of(name) == AudioWordKind::Other {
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
        let requested = format!("id:{word}");
        let Some((source, entry)) = self.audio_location(word) else {
            self.trace_outcome(TraceKind::Audio, &requested, TraceOutcome::Missing, None);
            return None;
        };
        let item = self.sources.get(source)?;
        let location = Location { source, entry };
        match item.entry_bytes(entry) {
            Ok(bytes) => {
                self.trace_hit(TraceKind::Audio, &requested, TraceOutcome::ByIdHit, &location);
                Some(bytes)
            }
            Err(error) => {
                let outcome = match error {
                    crate::error::LucaError::EmptyEntry => TraceOutcome::EmptySlot,
                    _ => TraceOutcome::Rejected,
                };
                self.trace_hit(TraceKind::Audio, &requested, outcome, &location);
                None
            }
        }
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
        for (source, item) in self.sources.iter().enumerate() {
            let Source::Pak { pak, .. } = item else {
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
                return Some((source, entry));
            }
        }
        None
    }

    /// Size of a named image without decoding its pixel payload.
    ///
    /// Only the container header is read from the entry, so discovery can
    /// filter candidates by shape before paying for a full decode.
    pub fn image_size(&self, name: &str) -> Option<(u32, u32)> {
        let (location, outcome) = match self.locate_with_outcome(name) {
            Ok(found) => found,
            Err(error) => {
                self.trace_lookup_error(TraceKind::Image, name, &error);
                return None;
            }
        };
        let Some(Source::Pak { pak, .. }) = self.sources.get(location.source) else {
            self.trace_outcome(TraceKind::Image, name, TraceOutcome::Rejected, None);
            return None;
        };
        if pak
            .entry_meta(location.entry)
            .is_none_or(|meta| meta.length == 0)
        {
            self.trace_hit(TraceKind::Image, name, TraceOutcome::EmptySlot, &location);
            return None;
        }
        let mut header = [0u8; 64];
        let Ok(filled) = pak.read_prefix(location.entry, &mut header) else {
            self.trace_hit(TraceKind::Image, name, TraceOutcome::Rejected, &location);
            return None;
        };
        let Ok(parsed) = cz::CzHeader::parse(&header[..filled]) else {
            self.trace_hit(TraceKind::Image, name, TraceOutcome::Rejected, &location);
            return None;
        };
        if parsed.version == cz::CzVersion::Cz2 {
            // Glyph atlases reuse the size words for their grid fields.
            self.trace_hit(TraceKind::Image, name, TraceOutcome::Rejected, &location);
            return None;
        }
        self.trace_hit(TraceKind::Image, name, outcome, &location);
        Some((u32::from(parsed.width), u32::from(parsed.height)))
    }

    /// Decode a `CZ#` image, reusing an earlier decode of the same entry.
    ///
    /// The result is shared rather than copied: a scene layer can hold the
    /// pixels for as long as it draws them without the cache clone costing the
    /// image again.
    pub fn image(&self, name: &str) -> Result<Arc<Image>, LucaError> {
        let (location, outcome) = match self.locate_with_outcome(name) {
            Ok(found) => found,
            Err(error) => {
                self.trace_lookup_error(TraceKind::Image, name, &error);
                return Err(error);
            }
        };
        let key = ImageKey::new(
            u32::try_from(location.source)
                .map_err(|_| LucaError::Invalid("too many packages".to_string()))?,
            u32::try_from(location.entry)
                .map_err(|_| LucaError::Invalid("too many entries".to_string()))?,
            ImageKey::FULL,
        );

        if let Some(image) = self.cache().get(key) {
            self.trace_hit(TraceKind::Image, name, outcome, &location);
            return Ok(image);
        }

        let bytes = match self.sources[location.source].entry_bytes(location.entry) {
            Ok(bytes) => bytes,
            Err(error) => {
                let outcome = match error {
                    LucaError::EmptyEntry => TraceOutcome::EmptySlot,
                    _ => TraceOutcome::Rejected,
                };
                self.trace_hit(TraceKind::Image, name, outcome, &location);
                return Err(error);
            }
        };
        let image = match cz::decode(&bytes) {
            Ok(image) => image,
            Err(error) => {
                self.trace_hit(TraceKind::Image, name, TraceOutcome::Rejected, &location);
                return Err(error);
            }
        };
        self.trace_hit(TraceKind::Image, name, outcome, &location);
        Ok(self.cache().insert(key, image))
    }

    /// Locate the readable package entry behind a script-visible image word.
    fn image_location(&self, id: u16) -> Option<(usize, usize)> {
        let id = u32::from(id);
        let mut best: Option<(u32, usize, usize)> = None;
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
            // Embedded packages can carry non-image resources in an id range
            // that overlaps an image domain. Only a parseable CZ header is an
            // image candidate for a script image word.
            if cz::CzHeader::parse(&prefix[..filled]).is_err() {
                continue;
            }
            let score = variant_score(traits, &self.request);
            if best.is_none_or(|(current, _, _)| score >= current) {
                best = Some((score, source, entry));
            }
        }
        best.map(|(_, source, entry)| (source, entry))
    }

    /// Decode one image addressed by its script-visible image word.
    ///
    /// Packages under an `image` directory expose their entries as global ids
    /// `id_start + index`; the word in `IMAGELOAD`/`IMAGEUPDATE` is such an
    /// id. A zero-length placeholder in a later package does not hide a
    /// readable entry in an earlier one, and later readable packages override
    /// earlier ones in scan order.
    pub fn image_by_id(&self, id: u16) -> Option<Arc<Image>> {
        let requested = format!("id:{id}");
        let Some((source, entry)) = self.image_location(id) else {
            let outcome = match self.image_id_slot(id) {
                ImageSlot::Empty => TraceOutcome::EmptySlot,
                ImageSlot::Present => TraceOutcome::Rejected,
                ImageSlot::Absent => TraceOutcome::Missing,
            };
            self.trace_outcome(TraceKind::Image, &requested, outcome, None);
            return None;
        };
        let item = &self.sources[source];
        let location = Location { source, entry };
        let (Ok(source_id), Ok(entry_id)) =
            (u32::try_from(source), u32::try_from(entry))
        else {
            self.trace_outcome(TraceKind::Image, &requested, TraceOutcome::Rejected, None);
            return None;
        };
        let key = ImageKey::new(source_id, entry_id, ImageKey::FULL);
        if let Some(image) = self.cache().get(key) {
            self.trace_hit(TraceKind::Image, &requested, TraceOutcome::ByIdHit, &location);
            return Some(image);
        }
        let bytes = match item.entry_bytes(entry) {
            Ok(bytes) => bytes,
            Err(error) => {
                let outcome = match error {
                    LucaError::EmptyEntry => TraceOutcome::EmptySlot,
                    _ => TraceOutcome::Rejected,
                };
                self.trace_hit(TraceKind::Image, &requested, outcome, &location);
                return None;
            }
        };
        let image = match cz::decode(&bytes) {
            Ok(image) => image,
            Err(_) => {
                self.trace_hit(TraceKind::Image, &requested, TraceOutcome::Rejected, &location);
                return None;
            }
        };
        self.trace_hit(TraceKind::Image, &requested, TraceOutcome::ByIdHit, &location);
        Some(self.cache().insert(key, image))
    }

    /// Whether an image word falls into an image package range and, if so,
    /// whether that slot stores any bytes.
    fn image_id_slot(&self, id: u16) -> ImageSlot {
        let id = u32::from(id);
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
            let header = pak.header();
            if id < header.id_start || id >= header.id_start.saturating_add(header.entry_count) {
                continue;
            }
            let Ok(entry) = usize::try_from(id - header.id_start) else {
                continue;
            };
            if pak
                .entry_meta(entry)
                .is_some_and(|meta| meta.length > 0)
            {
                return ImageSlot::Present;
            }
            return ImageSlot::Empty;
        }
        ImageSlot::Absent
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
        let (bytes, location, outcome) = self.read_traced(TraceKind::Audio, name)?;
        match audio::open_owned(bytes) {
            Ok(track) => {
                self.trace_hit(TraceKind::Audio, name, outcome, &location);
                Ok(track)
            }
            Err(error) => {
                self.trace_hit(TraceKind::Audio, name, TraceOutcome::Rejected, &location);
                Err(error)
            }
        }
    }

    /// Read a script entry.
    ///
    /// Decoding arrives with the virtual machine; until then the bytes are
    /// checked to be an instruction chain, so a caller does not receive a
    /// string table or a metric table under a script name.
    pub fn script(&self, name: &str) -> Result<Vec<u8>, LucaError> {
        let (bytes, location, outcome) = self.read_traced(TraceKind::Script, name)?;
        let length = match u32::try_from(bytes.len()) {
            Ok(length) => length,
            Err(_) => {
                self.trace_hit(TraceKind::Script, name, TraceOutcome::Rejected, &location);
                return Err(LucaError::Invalid("script entry exceeds 4 GiB".to_string()));
            }
        };
        if !looks_like_script(&bytes, length) {
            self.trace_hit(TraceKind::Script, name, TraceOutcome::Rejected, &location);
            return Err(LucaError::Invalid(format!("{name} is not a script")));
        }
        self.trace_hit(TraceKind::Script, name, outcome, &location);
        Ok(bytes)
    }

    /// 1-based entry index of a script name in its package, when resolvable.
    pub fn script_slot(&self, name: &str) -> Option<u32> {
        let (location, _) = self.locate_with_outcome(name).ok()?;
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
            let Ok((location, _)) = self.locate_with_outcome(name) else {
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
        let Ok((location, _)) = self.locate_with_outcome(name) else {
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

    fn decoded_script_at(&self, location: Location) -> Option<crate::script::Script> {
        let bytes = self.sources.get(location.source)?.entry_bytes(location.entry).ok()?;
        let length = u32::try_from(bytes.len()).ok()?;
        if !looks_like_script(&bytes, length) {
            return None;
        }
        crate::script::decode(&bytes).ok()
    }

    /// Read the raw bytes of any named entry without format checks.
    ///
    /// Used for entries outside the script/audio/image namespaces, such as
    /// the font metric tables carried by `FONT__INFO`.
    pub fn entry_bytes(&self, name: &str) -> Result<Vec<u8>, LucaError> {
        let (bytes, location, outcome) = self.read_traced(TraceKind::Entry, name)?;
        self.trace_hit(TraceKind::Entry, name, outcome, &location);
        Ok(bytes)
    }

    /// Locate a movie. Packed entries are read here; loose files keep a path so
    /// a video decoder can stream instead of buffering the whole film.
    pub fn movie(&self, name: &str) -> Result<MovieSource, LucaError> {
        let (location, outcome) = match self.locate_with_outcome(name) {
            Ok(found) => found,
            Err(error) => {
                self.trace_lookup_error(TraceKind::Movie, name, &error);
                return Err(error);
            }
        };
        match &self.sources[location.source] {
            Source::Loose { .. } => {
                self.trace_hit(TraceKind::Movie, name, outcome, &location);
                Ok(MovieSource::Loose(self.loose_path(location.source)?))
            }
            Source::Pak { .. } => match self.sources[location.source].entry_bytes(location.entry) {
                Ok(bytes) => {
                    self.trace_hit(TraceKind::Movie, name, outcome, &location);
                    Ok(MovieSource::Packed(bytes))
                }
                Err(error) => {
                    let outcome = match error {
                        LucaError::EmptyEntry => TraceOutcome::EmptySlot,
                        _ => TraceOutcome::Rejected,
                    };
                    self.trace_hit(TraceKind::Movie, name, outcome, &location);
                    Err(error)
                }
            },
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

    fn read_traced(
        &self,
        kind: TraceKind,
        name: &str,
    ) -> Result<(Vec<u8>, Location, TraceOutcome), LucaError> {
        let (location, outcome) = match self.locate_with_outcome(name) {
            Ok(found) => found,
            Err(error) => {
                self.trace_lookup_error(kind, name, &error);
                return Err(error);
            }
        };
        match self.sources[location.source].entry_bytes(location.entry) {
            Ok(bytes) => Ok((bytes, location, outcome)),
            Err(error) => {
                let outcome = match error {
                    LucaError::EmptyEntry => TraceOutcome::EmptySlot,
                    _ => TraceOutcome::Rejected,
                };
                self.trace_hit(kind, name, outcome, &location);
                Err(error)
            }
        }
    }

    fn source_label(&self, location: &Location) -> String {
        match self.sources.get(location.source) {
            Some(Source::Pak { name, origin, .. }) => match origin {
                ResourceOrigin::DiskPackage => format!("disk:{name}"),
                ResourceOrigin::EmbeddedPackage { .. } => format!("embedded:{name}"),
                ResourceOrigin::LooseMovie => format!("pak:{name}"),
            },
            Some(Source::Loose { name, .. }) => format!("loose:{name}"),
            None => "unknown".to_string(),
        }
    }

    fn trace_lookup_error(&self, kind: TraceKind, name: &str, error: &LucaError) {
        if !trace::global_enabled() {
            return;
        }
        let outcome = match error {
            LucaError::NotFound if !trace::is_logical_name(name) => TraceOutcome::Rejected,
            LucaError::NotFound => TraceOutcome::Missing,
            LucaError::EmptyEntry => TraceOutcome::EmptySlot,
            _ => TraceOutcome::Rejected,
        };
        trace::record_in_purpose(kind, name, outcome, None);
    }

    fn trace_outcome(
        &self,
        kind: TraceKind,
        requested: &str,
        outcome: TraceOutcome,
        source: Option<&str>,
    ) {
        if !trace::global_enabled() {
            return;
        }
        trace::record_in_purpose(kind, requested, outcome, source);
    }

    fn trace_hit(
        &self,
        kind: TraceKind,
        requested: &str,
        outcome: TraceOutcome,
        location: &Location,
    ) {
        if !trace::global_enabled() {
            return;
        }
        let source = self.source_label(location);
        trace::record_in_purpose(kind, requested, outcome, Some(&source));
    }

    /// Resolve `package/entry`, `alias/entry` or `entry`.
    ///
    /// A qualified name that misses falls back to the bare entry name; the
    /// package part is then treated as advisory rather than fatal.
    fn locate(&self, name: &str) -> Result<Location, LucaError> {
        self.locate_with_outcome(name).map(|(location, _)| location)
    }

    fn locate_with_outcome(&self, name: &str) -> Result<(Location, TraceOutcome), LucaError> {
        if let Some(location) = self
            .qualified
            .get(name)
            .and_then(|candidates| self.pick(candidates))
        {
            return Ok((location, TraceOutcome::QualifiedHit));
        }
        if let Some((_, entry)) = name.rsplit_once('/')
            && let Some(location) = self
                .bare
                .get(entry)
                .and_then(|candidates| self.pick(candidates))
        {
            return Ok((location, TraceOutcome::BareHit));
        }
        self.bare
            .get(name)
            .and_then(|candidates| self.pick(candidates))
            .map(|location| (location, TraceOutcome::BareHit))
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
            pak: Box::new(Package::Disk(pak)),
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

fn audio_kind_of(package: &str) -> AudioWordKind {
    let lower = package.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();
    if tokens.iter().any(|token| *token == "music" || *token == "bgm") {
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;
    use crate::exe::ResourceId;
    use crate::fixtures::{
        CzKind, PakEntry, PakPlan, PePlan, PeResource, build_pak, build_pe,
        cz_header,
    };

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
        package_at(0, entries)
    }

    fn package_at(id_start: u32, entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
        build_pak(&PakPlan {
            flags: 0x080b_0601,
            block_size: 256,
            id_start,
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

    fn exe_with_packages(packages: Vec<(u32, u16, Vec<u8>)>) -> ExeImage {
        ExeImage::parse(build_pe(&PePlan {
            pe32_plus: true,
            machine: 0x8664,
            image_base: 0x0000_0001_4000_0000,
            rdata: Vec::new(),
            resources: packages
                .into_iter()
                .map(|(resource, language, data)| PeResource {
                    kind: ResourceId::Name("PAK".to_string()),
                    name: ResourceId::Id(resource),
                    language,
                    data,
                })
                .collect(),
        }))
        .expect("synthetic executable parses")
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

    /// A nested rendition must not silently replace the movie nearer the root;
    /// the policy chooses between them while each qualified path stays exact.
    #[test]
    fn duplicate_loose_movies_follow_the_variant_policy() {
        let temp = TempRoot::new("movie-variants");
        temp.write("movie/clip.webm", b"shallow");
        temp.write("movie/nested/clip.webm", b"nested");
        temp.write("movie/only.webm", b"unique");

        let shallow = ResourceIndex::open(&temp.0).expect("default index opens");
        assert_eq!(shallow.movie_count(), 3);
        let picked = shallow.movie("clip").expect("bare movie resolves");
        assert_eq!(picked.read().expect("movie reads"), b"shallow");
        let nested = shallow
            .movie("movie/nested/clip")
            .expect("qualified nested movie resolves");
        assert_eq!(nested.read().expect("movie reads"), b"nested");
        assert_eq!(
            shallow.movie("movie/only").expect("unique movie").read().unwrap(),
            b"unique"
        );

        let deep = ResourceIndex::open_with_policy(&temp.0, MovieVariantPolicy::Deepest)
            .expect("deep policy index opens");
        let picked = deep.movie("clip").expect("bare movie resolves");
        assert_eq!(picked.read().expect("movie reads"), b"nested");
        assert_eq!(
            deep.movie("movie/clip").expect("qualified shallow movie").read().unwrap(),
            b"shallow"
        );
    }

    /// Image words are global ids `id_start + index`; packages may start their
    /// domains far apart, so two packages with different bases must both
    /// resolve without one masking the other.
    #[test]
    fn image_words_resolve_across_id_start_domains() {
        let temp = TempRoot::new("image-ids");
        temp.write(
            "image/one.PAK",
            &package_at(1, &[("first", image(0x11)), ("second", image(0x12))]),
        );
        temp.write(
            "image/two.PAK",
            &package_at(60_001, &[("only", image(0x22))]),
        );

        let index = ResourceIndex::open(&temp.0).expect("index opens");
        assert_eq!(index.image_by_id(1).expect("low base").pixels[0], 0x11);
        assert_eq!(index.image_by_id(2).expect("low next").pixels[0], 0x12);
        assert_eq!(index.image_by_id(60_001).expect("high base").pixels[0], 0x22);
        assert!(index.image_by_id(3).is_none());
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

    /// Disk and embedded packages are two origins inside one namespace. A
    /// disk entry overrides an embedded duplicate when both are equally
    /// ranked, while unique embedded names, qualified embedded names and the
    /// embedded package's own id domain remain reachable.
    #[test]
    fn embedded_and_disk_assets_resolve_through_one_index() {
        let temp = TempRoot::new("embedded-disk");
        temp.write(
            "image/overlay.PAK",
            &package(&[("shared", image(0x50)), ("disk_only", image(0x51))]),
        );
        let embedded = package_at(
            500,
            &[
                ("shared", image(0x40)),
                ("embedded_only", image(0x41)),
                ("notes", b"embedded-only-bytes".to_vec()),
            ],
        );
        let exe = exe_with_packages(vec![(134, 1041, embedded)]);

        let index = ResourceIndex::open_with_exe(&temp.0, &exe).expect("merged index");
        assert_eq!(index.package_count(), 2);
        assert_eq!(index.disk_package_count(), 1);
        assert_eq!(index.embedded_package_count(), 1);
        assert_eq!(index.skipped(), 0);

        let summary = index.summary();
        assert_eq!(summary.packages, 2);
        assert_eq!(summary.disk_packages, 1);
        assert_eq!(summary.embedded_packages, 1);
        assert_eq!(summary.loose_movies, 0);
        assert_eq!(summary.variant_languages.get("1041"), Some(&1));

        let sources = index.sources();
        assert_eq!(sources.len(), 2);
        assert_eq!(
            sources[0].origin,
            ResourceOrigin::EmbeddedPackage {
                resource: "134".to_string(),
                language: "1041".to_string(),
            }
        );
        assert_eq!(sources[0].id_start, Some(500));
        assert_eq!(sources[0].entry_count, 3);
        assert_eq!(sources[1].origin, ResourceOrigin::DiskPackage);

        // Default ranking: the later disk source overrides an embedded name.
        assert_eq!(index.image("shared").expect("disk duplicate").pixels[0], 0x50);
        assert_eq!(
            index
                .origin_of("shared")
                .expect("disk source wins the tie"),
            ResourceOrigin::DiskPackage
        );
        // Each origin still contributes entries the other does not hold.
        assert_eq!(
            index.image("embedded_only").expect("embedded-only entry").pixels[0],
            0x41
        );
        assert_eq!(index.image("disk_only").expect("disk-only entry").pixels[0], 0x51);
        assert_eq!(
            index
                .entry_bytes("embedded_only")
                .expect("embedded entry bytes"),
            image(0x41)
        );
        assert_eq!(
            index
                .entry_bytes("exe:PAK:134@1041/notes")
                .expect("qualified embedded text"),
            b"embedded-only-bytes"
        );
        // An embedded image word uses its own id_start domain.
        assert_eq!(index.image_by_id(0).expect("disk id 0").pixels[0], 0x50);
        assert_eq!(index.image_by_id(1).expect("disk id 1").pixels[0], 0x51);
        assert_eq!(index.image_by_id(500).expect("embedded id 500").pixels[0], 0x40);
        assert_eq!(index.image_by_id(501).expect("embedded id 501").pixels[0], 0x41);
        assert!(index.image_by_id(502).is_none(), "non-image embedded entry is skipped");
        assert!(index.image_by_id(499).is_none());
        assert!(index.image_by_id(503).is_none());

        // The qualified embedded name addresses the embedded package even when
        // its bare entry name is overridden by disk.
        assert_eq!(
            index
                .image("exe:PAK:134@1041/shared")
                .expect("qualified embedded duplicate")
                .pixels[0],
            0x40
        );
    }

    /// The resource language carried by an embedded package participates in
    /// the same selection as disk variants; the catalog can name that tag.
    #[test]
    fn embedded_language_variants_select_their_resource_language() {
        let temp = TempRoot::new("embedded-language");
        let first = package(&[("title", image(0x61))]);
        let second = package(&[("title", image(0x62))]);
        let exe = exe_with_packages(vec![
            (134, 1033, first),
            (134, 1041, second),
        ]);
        let catalog = VariantCatalog::new()
            .with_language("1033", "en")
            .with_language("1041", "ja");

        let english = ResourceIndex::open_with_variants(
            &temp.0,
            Some(&exe),
            &catalog,
            VariantRequest {
                language: Some("en".to_string()),
                resolution: None,
            },
        )
        .expect("English selection");
        assert_eq!(english.summary().embedded_packages, 2);
        assert_eq!(english.summary().variant_languages.get("en"), Some(&1));
        assert_eq!(english.summary().variant_languages.get("ja"), Some(&1));
        assert_eq!(english.image("title").expect("English title").pixels[0], 0x61);
        assert_eq!(
            english
                .origin_of("title")
                .expect("embedded origin"),
            ResourceOrigin::EmbeddedPackage {
                resource: "134".to_string(),
                language: "1033".to_string(),
            }
        );

        let japanese = ResourceIndex::open_with_variants(
            &temp.0,
            Some(&exe),
            &catalog,
            VariantRequest {
                language: Some("ja".to_string()),
                resolution: None,
            },
        )
        .expect("Japanese selection");
        assert_eq!(japanese.image("title").expect("Japanese title").pixels[0], 0x62);
        assert_eq!(
            japanese
                .entry_bytes("exe:PAK:134@1033/title")
                .expect("exact language-qualified embedded entry")
                .as_slice(),
            image(0x61).as_slice()
        );
    }

    /// A four-way language × resolution matrix is classified only by tokens
    /// registered in the explicit catalog. Matching both dimensions wins,
    /// and a missing desired dimension allows the remaining axis to decide.
    #[test]
    fn language_and_resolution_variants_follow_the_explicit_catalog() {
        let temp = TempRoot::new("language-resolution");
        for (language, directory, resolution, value) in [
            ("en", "720p", "en-720", 0x71u8),
            ("en", "1080p", "en-1080", 0x72),
            ("ja", "720p", "ja-720", 0x73),
            ("ja", "1080p", "ja-1080", 0x74),
        ] {
            temp.write(
                &format!("skin/{language}/{directory}/UI.PAK"),
                &package_at(
                    0,
                    &[(resolution, image(value)), ("label", image(value))],
                ),
            );
        }
        temp.write("movie/clip_en_720p.webm", b"en-720p");
        temp.write("movie/clip_en_1080p.webm", b"en-1080p");
        temp.write("movie/clip_ja_720p.webm", b"ja-720p");
        temp.write("movie/clip_ja_1080p.webm", b"ja-1080p");

        let catalog = VariantCatalog::new()
            .with_language("en", "en")
            .with_language("ja", "ja")
            .with_resolution("720p", (1280, 720))
            .with_resolution("1080p", (1920, 1080));
        let cases = [
            ("en", (1280, 720), 0x71, "en-720p"),
            ("en", (1920, 1080), 0x72, "en-1080p"),
            ("ja", (1280, 720), 0x73, "ja-720p"),
            ("ja", (1920, 1080), 0x74, "ja-1080p"),
        ];
        for (language, resolution, value, movie) in cases {
            let index = ResourceIndex::open_with_variants(
                &temp.0,
                None,
                &catalog,
                VariantRequest {
                    language: Some(language.to_string()),
                    resolution: Some(resolution),
                },
            )
            .expect("variant index opens");
            let summary = index.summary();
            assert_eq!(summary.disk_packages, 4);
            assert_eq!(summary.loose_movies, 4);
            assert_eq!(summary.variant_languages.get("en"), Some(&4));
            assert_eq!(summary.variant_languages.get("ja"), Some(&4));
            assert_eq!(summary.variant_resolutions.get(&(1280, 720)), Some(&4));
            assert_eq!(summary.variant_resolutions.get(&(1920, 1080)), Some(&4));

            // Bare, short-package and film-stem logical names all route
            // through the same selection.
            assert_eq!(
                index.image("ui/label").expect("logical package alias").pixels[0],
                value
            );
            assert_eq!(
                index.image("label").expect("logical bare label").pixels[0],
                value
            );
            assert_eq!(
                index
                    .movie("clip")
                    .expect("logical loose movie")
                    .read()
                    .expect("movie reads"),
                movie.as_bytes()
            );
            assert_eq!(
                index.origin_of("clip").expect("loose origin"),
                ResourceOrigin::LooseMovie
            );
        }

        // A request naming only one axis still ranks candidates on that axis
        // and leaves the unspecified axis deterministic.
        let language_only = ResourceIndex::open_with_variants(
            &temp.0,
            None,
            &catalog,
            VariantRequest {
                language: Some("ja".to_string()),
                resolution: None,
            },
        )
        .expect("language-only selection");
        let chosen = language_only.image("label").expect("chosen label");
        assert!(
            [0x73, 0x74].contains(&chosen.pixels[0]),
            "language-only selection must stay within the requested language"
        );
        assert_eq!(
            language_only
                .movie("clip")
                .expect("language-only movie")
                .read()
                .unwrap(),
            b"ja-720p"
        );
    }

    /// Font packages in resolution-specific game subdirectories are indexed
    /// from disk and their metric entry names resolve to the package selected
    /// by the profile's requested resolution.
    #[test]
    fn font_packages_in_game_directories_follow_the_resolution_variant() {
        let temp = TempRoot::new("font-resolution");
        temp.write(
            "fonts/720p/FONT.PAK",
            &package(&[
                ("info16", b"small-metrics".to_vec()),
                ("info24", b"small-metrics-24".to_vec()),
            ]),
        );
        temp.write(
            "fonts/1080p/FONT.PAK",
            &package(&[
                ("info16", b"large-metrics".to_vec()),
                ("info24", b"large-metrics-24".to_vec()),
            ]),
        );
        let catalog = VariantCatalog::new()
            .with_resolution("720p", (1280, 720))
            .with_resolution("1080p", (1920, 1080));
        let high = ResourceIndex::open_with_variants(
            &temp.0,
            None,
            &catalog,
            VariantRequest {
                language: None,
                resolution: Some((1920, 1080)),
            },
        )
        .expect("high-resolution index");
        assert_eq!(high.entry_bytes("info16").unwrap(), b"large-metrics");
        assert_eq!(high.entry_bytes("info24").unwrap(), b"large-metrics-24");
        assert_eq!(high.entry_bytes("fonts/1080p/FONT/info16").unwrap(), b"large-metrics");
        assert!(high.named_entries().iter().any(|name| name == "info16"));
        assert!(high.named_entries().iter().any(|name| name == "info24"));

        let low = ResourceIndex::open_with_variants(
            &temp.0,
            None,
            &catalog,
            VariantRequest {
                language: None,
                resolution: Some((1280, 720)),
            },
        )
        .expect("low-resolution index");
        assert_eq!(low.entry_bytes("info16").unwrap(), b"small-metrics");
        assert_eq!(low.entry_bytes("info24").unwrap(), b"small-metrics-24");
    }

    /// Metadata drives background and character-expression composition:
    /// the two-level base chain, continuous sub-layers, expression refreshes,
    /// canvas placement, opacity and clipping all follow the package tables
    /// and container headers, while malformed metadata is rejected.
    #[test]
    fn background_and_expression_diff_layers_follow_reference_render() {
        use std::collections::HashMap;

        use crate::fixtures::{Instr, build_pak_with_metadata, script as encode_script};
        use crate::scene::{self, ImageInfo, ImageRole, LayerId, Scene};
        use crate::script;

        fn placed_cz0(
            width: u16,
            height: u16,
            placement: [u16; 6],
            color: [u8; 4],
        ) -> Vec<u8> {
            let [left, top, canvas_width, canvas_height, anchor_x, anchor_y] = placement;
            let mut out = vec![0u8; 36];
            out[0..4].copy_from_slice(b"CZ0\0");
            out[4..8].copy_from_slice(&36u32.to_le_bytes());
            out[8..10].copy_from_slice(&width.to_le_bytes());
            out[10..12].copy_from_slice(&height.to_le_bytes());
            out[12..14].copy_from_slice(&32u16.to_le_bytes());
            out[16..18].copy_from_slice(&left.to_le_bytes());
            out[18..20].copy_from_slice(&top.to_le_bytes());
            out[24..26].copy_from_slice(&canvas_width.to_le_bytes());
            out[26..28].copy_from_slice(&canvas_height.to_le_bytes());
            out[28..30].copy_from_slice(&anchor_x.to_le_bytes());
            out[30..32].copy_from_slice(&anchor_y.to_le_bytes());
            for _ in 0..usize::from(width) * usize::from(height) {
                out.extend_from_slice(&color);
            }
            out
        }

        fn single(opcode: u8, params: Vec<u8>) -> script::OwnedInstruction {
            let bytes = encode_script(&[Instr::new(opcode, 0, params)]);
            script::decode(&bytes)
                .expect("single instruction decodes")
                .instructions()[0]
                .clone()
        }

        fn imageload_long(layer: u16, image: u16, x: f32, y: f32) -> script::OwnedInstruction {
            let mut body = Vec::new();
            body.extend_from_slice(&layer.to_le_bytes());
            body.extend_from_slice(&image.to_le_bytes());
            body.extend_from_slice(&0u16.to_le_bytes());
            body.extend_from_slice(&x.to_le_bytes());
            body.extend_from_slice(&y.to_le_bytes());
            body.extend_from_slice(&0u16.to_le_bytes());
            single(scene::IMAGELOAD, body)
        }

        fn imageupdate(layer: u16, image: u16) -> script::OwnedInstruction {
            let mut body = Vec::new();
            body.extend_from_slice(&layer.to_le_bytes());
            body.extend_from_slice(&image.to_le_bytes());
            single(scene::IMAGEUPDATE, body)
        }

        const START: u16 = 100;
        const COUNT: usize = 24;
        let index_of = |id: u16| usize::from(id - START);
        let mut images: Vec<Vec<u8>> = (0..COUNT)
            .map(|_| placed_cz0(1, 1, [0, 0, 8, 8, 2, 2], [9, 9, 9, 255]))
            .collect();
        let overrides: [(u16, Vec<u8>); 12] = [
            (100, placed_cz0(4, 4, [0, 0, 8, 8, 2, 2], [255, 0, 0, 255])),
            (101, placed_cz0(2, 2, [2, 0, 8, 8, 2, 2], [0, 255, 0, 255])),
            (102, placed_cz0(1, 1, [0, 3, 8, 8, 2, 2], [0, 0, 255, 255])),
            (104, placed_cz0(2, 2, [2, 2, 8, 8, 2, 2], [255, 0, 255, 255])),
            (105, placed_cz0(2, 2, [1, 1, 8, 8, 2, 2], [255, 255, 0, 255])),
            (106, placed_cz0(1, 1, [0, 0, 8, 8, 2, 2], [0, 255, 255, 255])),
            (110, placed_cz0(2, 2, [0, 0, 8, 8, 2, 2], [255, 0, 0, 255])),
            (111, placed_cz0(2, 2, [0, 0, 8, 8, 2, 2], [0, 255, 0, 255])),
            (112, placed_cz0(2, 2, [0, 0, 8, 8, 2, 2], [0, 0, 255, 255])),
            (120, placed_cz0(2, 2, [0, 0, 8, 8, 0, 0], [40, 40, 40, 255])),
            (121, placed_cz0(1, 1, [0, 0, 8, 8, 0, 0], [200, 0, 0, 255])),
            (122, placed_cz0(1, 1, [1, 0, 8, 8, 0, 0], [0, 200, 0, 255])),
        ];
        for (id, bytes) in overrides {
            images[index_of(id)] = bytes;
        }
        let mut field1 = [0u16; COUNT];
        let mut field3 = [0u8; COUNT];
        field1[index_of(102)] = 101;
        field1[index_of(101)] = 100;
        field3[index_of(102)] = 3;
        field1[index_of(104)] = 105;
        field1[index_of(106)] = 105;
        field3[index_of(110)] = 3;
        field1[index_of(121)] = 120;
        field1[index_of(122)] = 120;

        let entries: Vec<_> = images
            .iter()
            .enumerate()
            .map(|(i, bytes)| {
                crate::fixtures::PakEntry::new(format!("entry{i}"), bytes.clone())
            })
            .collect();
        let plan = PakPlan {
            flags: 0x0000_0700,
            block_size: 256,
            id_start: u32::from(START),
            subdir: None,
            entries,
        };
        let field1_bytes: Vec<u8> = field1.iter().flat_map(|v| v.to_le_bytes()).collect();
        let pak = build_pak_with_metadata(
            &plan,
            &[(3, 1, field3.to_vec()), (1, 2, field1_bytes.clone())],
        );
        let temp = TempRoot::new("metadata-compose");
        temp.write("image/TEST.PAK", &pak);
        let index = ResourceIndex::open(&temp.0).expect("metadata index opens");
        let info = |image: u16| {
            let class = index.image_class(image);
            ImageInfo {
                role: if class.base.is_some() {
                    ImageRole::Overlay
                } else {
                    ImageRole::Base
                },
                canvas: class.canvas,
                default_base: None,
                base: class.base,
                second_base: class.second_base,
                layers: Some(class.layers),
            }
        };
        let class = index.image_class(102);
        assert_eq!(class.base, Some(101));
        assert_eq!(class.second_base, Some(100));
        assert_eq!(class.layers, 3);
        let textures: HashMap<u16, Arc<Image>> = (START..START + COUNT as u16)
            .filter_map(|id| index.image_by_id(id).map(|image| (id, image)))
            .collect();

        let expression = LayerId::new(1);
        let mut scene = Scene::new();
        scene::apply_at_with_info(
            &imageload_long(expression.raw(), 104, 10.0, 10.0),
            &mut scene,
            0,
            &info,
        )
        .expect("expression load applies");
        assert_eq!(
            scene.layer(expression).expect("layer").sub_images,
            vec![105, 104]
        );
        assert_eq!(
            scene.texture_requests(),
            vec![
                scene::TextureRequest {
                    layer: expression,
                    image: 105,
                },
                scene::TextureRequest {
                    layer: expression,
                    image: 104,
                },
            ]
        );
        let (canvas, stats) = scene::render(&scene, 16, 16, &textures).expect("canvas allocates");
        assert_eq!((stats.drawn, stats.missing), (1, 0));
        assert_eq!(canvas.pixel(9, 9), Some([255, 255, 0, 255]), "base body drawn");
        assert_eq!(
            canvas.pixel(10, 10),
            Some([255, 0, 255, 255]),
            "expression patch composited over the base"
        );
        assert_eq!(canvas.pixel(8, 8), Some([0, 0, 0, 0]));

        scene::apply_at_with_info(&imageupdate(expression.raw(), 106), &mut scene, 0, &info)
            .expect("expression update applies");
        assert_eq!(
            scene.layer(expression).expect("layer").sub_images,
            vec![105, 106]
        );
        let (canvas, _) = scene::render(&scene, 16, 16, &textures).expect("canvas allocates");
        assert_eq!(canvas.pixel(8, 8), Some([0, 255, 255, 255]), "new patch visible");
        assert_eq!(
            canvas.pixel(10, 10),
            Some([255, 255, 0, 255]),
            "old patch removed and base kept"
        );
        assert_eq!(canvas.pixel(11, 10), Some([0, 0, 0, 0]));

        let (clipped, clipped_stats) =
            scene::render(&scene, 10, 10, &textures).expect("clipped canvas allocates");
        assert_eq!((clipped_stats.drawn, clipped_stats.missing), (1, 0));
        assert_eq!(clipped.pixel(8, 8), Some([0, 255, 255, 255]));
        assert_eq!(clipped.pixel(10, 10), None, "out-of-canvas clips");

        scene.layer_mut(expression).expect("layer").opacity = 0.5;
        let (faded, _) = scene::render(&scene, 16, 16, &textures).expect("canvas allocates");
        assert_eq!(faded.pixel(8, 8), Some([0, 255, 255, 128]));
        scene.layer_mut(expression).expect("layer").opacity = 1.0;

        let background = LayerId::new(2);
        let mut composed = Scene::new();
        scene::apply_at_with_info(
            &imageload_long(background.raw(), 102, 10.0, 10.0),
            &mut composed,
            0,
            &info,
        )
        .expect("two-level load applies");
        assert_eq!(
            composed.layer(background).expect("layer").sub_images,
            vec![100, 101, 102]
        );
        let (canvas, _) = scene::render(&composed, 16, 16, &textures).expect("canvas allocates");
        assert_eq!(canvas.pixel(8, 8), Some([255, 0, 0, 255]), "outer base");
        assert_eq!(canvas.pixel(10, 8), Some([0, 255, 0, 255]), "middle base over outer");
        assert_eq!(canvas.pixel(8, 11), Some([0, 0, 255, 255]), "inner image over bases");
        assert_eq!(canvas.pixel(9, 11), Some([255, 0, 0, 255]));

        let multi = LayerId::new(3);
        let mut stacked = Scene::new();
        scene::apply_at_with_info(
            &imageload_long(multi.raw(), 110, 4.0, 4.0),
            &mut stacked,
            0,
            &info,
        )
        .expect("multi-layer load applies");
        assert_eq!(
            stacked.layer(multi).expect("layer").sub_images,
            vec![110, 111, 112]
        );
        let (canvas, _) = scene::render(&stacked, 8, 8, &textures).expect("canvas allocates");
        assert_eq!(canvas.pixel(2, 2), Some([0, 0, 255, 255]), "last sub-layer draws on top");

        let switch = LayerId::new(4);
        let mut diff = Scene::new();
        let load = single(
            scene::IMAGELOAD,
            [switch.raw().to_le_bytes(), 121u16.to_le_bytes()]
                .into_iter()
                .flatten()
                .collect(),
        );
        scene::apply_at_with_info(&load, &mut diff, 0, &info).expect("expression base loads");
        assert_eq!(diff.layer(switch).expect("layer").sub_images, vec![120, 121]);
        let (canvas, _) = scene::render(&diff, 4, 4, &textures).expect("canvas allocates");
        assert_eq!(canvas.pixel(0, 0), Some([200, 0, 0, 255]));
        assert_eq!(canvas.pixel(1, 1), Some([40, 40, 40, 255]));
        scene::apply_at_with_info(&imageupdate(switch.raw(), 122), &mut diff, 0, &info)
            .expect("expression switches");
        assert_eq!(diff.layer(switch).expect("layer").sub_images, vec![120, 122]);
        let (canvas, _) = scene::render(&diff, 4, 4, &textures).expect("canvas allocates");
        assert_eq!(canvas.pixel(0, 0), Some([40, 40, 40, 255]), "old expression cleared");
        assert_eq!(canvas.pixel(1, 0), Some([0, 200, 0, 255]), "new expression drawn");

        let parsed = Pak::from_reader(std::io::Cursor::new(pak.clone()), pak.len() as u64)
            .expect("metadata package parses");
        assert_eq!(parsed.metadata_fields().len(), 2);
        let mut out_of_bounds = [0u8; 4];
        assert!(parsed.read_metadata_bytes(0, &mut out_of_bounds).is_err());
        assert!(
            parsed
                .read_metadata_bytes(u32::MAX - 2, &mut out_of_bounds)
                .is_err()
        );
        let mut bad_offset = pak.clone();
        bad_offset[36..40].copy_from_slice(&0u32.to_le_bytes());
        let bad = Pak::from_reader(
            std::io::Cursor::new(bad_offset.clone()),
            bad_offset.len() as u64,
        )
        .expect("malformed metadata does not reject the package");
        assert!(bad.metadata_fields().is_empty());
        let mut bad_width = pak.clone();
        bad_width[35] = 3;
        let bad = Pak::from_reader(
            std::io::Cursor::new(bad_width.clone()),
            bad_width.len() as u64,
        )
        .expect("malformed width does not reject the package");
        assert!(bad.metadata_fields().is_empty());

        let bad_temp = TempRoot::new("metadata-corrupt");
        bad_temp.write("image/BAD.PAK", &bad_offset);
        let bad_index = ResourceIndex::open(&bad_temp.0).expect("corrupt metadata index opens");
        let bad_class = bad_index.image_class(104);
        assert_eq!(bad_class.base, None);
        assert_eq!(bad_class.second_base, None);
        assert_eq!(bad_class.layers, 0);
        assert!(bad_index.image_by_id(104).is_some(), "image still decodes");

        let mut dangling = pak.clone();
        let parsed = Pak::from_reader(
            std::io::Cursor::new(dangling.clone()),
            dangling.len() as u64,
        )
        .expect("package parses");
        let field1_offset = parsed
            .metadata_fields()
            .iter()
            .find(|field| field.field == 1)
            .expect("field 1 descriptor")
            .offset as usize;
        let at = field1_offset + index_of(104) * 2;
        dangling[at..at + 2].copy_from_slice(&60000u16.to_le_bytes());
        let dangling_temp = TempRoot::new("metadata-dangling");
        dangling_temp.write("image/DANGLING.PAK", &dangling);
        let dangling_index =
            ResourceIndex::open(&dangling_temp.0).expect("dangling metadata index opens");
        let dangling_class = dangling_index.image_class(104);
        assert_eq!(dangling_class.base, None, "out-of-range base link rejected");
        assert_eq!(dangling_class.layers, 0);
    }
}
