//! Resource-driven discovery of the boot script.
//!
//! A script package is recognised by its contents rather than its file name:
//! most sampled entries must decode as instruction chains. Selection among the
//! candidates is decided by configuration, language tokens and the engine
//! profile's own package references before falling back to the deterministic
//! scan order (the later path wins, matching how the resource index resolves
//! duplicate entry names).
//!
//! Inside the selected package the boot entry is chosen by its engine naming
//! structure and verified by the script references: named entries are ordered
//! lexicographically, a startup-prologue record is required when present, and
//! cross-script `JUMP`/`FARCALL` names are resolved against the script packages.
//! An explicit configuration can name the entry by name or `#index`. Missing
//! or unreadable candidates are counted and returned as a [`BootFailure`], never
//! panic.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::error::LucaError;
use crate::exe::{EngineProfile, ExeImage};
use crate::pak::Pak;
use crate::pak::format::EntryFormat;
use crate::profile::VariantCatalog;
use crate::script::opcode::{Sem, Table};
use crate::script::profile::{ScriptLayout, ScriptProfile};
use crate::script::{self, Script};
use crate::vm::message::{Decoded as MessageDecoded, EventKind as MessageEvent, decode_with};
use crate::vm::state::{fixed_body, split_expression};

/// Depth below the resource root explored for packages.
const MAX_DEPTH: usize = 4;
/// Entries sampled from the front of a package to classify it.
const SAMPLE_ENTRIES: usize = 64;
/// Decodable scripts that prove a package carries scripts.
const SCRIPT_EVIDENCE: usize = 8;
/// Largest entry decoded during discovery; larger payloads are media.
const MAX_DISCOVERY_ENTRY_BYTES: u32 = 8 * 1024 * 1024;
/// Instructions inspected for the startup prologue record.
const STARTUP_WINDOW: usize = 8;
/// Script entries sampled to infer the message text slot layout.
const LAYOUT_SAMPLE_ENTRIES: usize = 16;
/// Message records sampled to infer the message text slot layout.
const LAYOUT_SAMPLE_MESSAGES: usize = 64;

/// Counters describing how the boot script was discovered.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BootDiagnostics {
    pub packages_scanned: usize,
    pub script_packages: usize,
    pub skipped_packages: usize,
    pub scripts_decoded: usize,
    pub startup_candidates: usize,
    pub references_resolved: usize,
    pub references_unresolved: usize,
    pub profile_reference_packages: usize,
    pub language_tagged_packages: usize,
    pub language_match_packages: usize,
}

/// How the script package was selected among the candidates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackageReason {
    /// Named by [`BootConfig::package`].
    Config,
    /// Matched the requested language label exactly.
    Language,
    /// Referenced by the executable's package file names.
    ExeReference,
    /// Deterministic scan order fallback (all axes unmarked or absent).
    DeterministicOrder,
}

impl PackageReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Language => "language",
            Self::ExeReference => "exe_reference",
            Self::DeterministicOrder => "deterministic_order",
        }
    }
}

/// How the boot entry was selected inside the package.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryReason {
    /// Named by [`BootConfig::entry`] as a name or `#index`.
    Config,
    /// Startup-prologue candidate with all references resolved.
    StartupResolved,
    /// Startup-prologue candidate whose references were not all resolved.
    StartupFallback,
    /// First decodable script when no startup candidate was present.
    DecodableFallback,
}

impl EntryReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::StartupResolved => "startup_resolved",
            Self::StartupFallback => "startup_fallback",
            Self::DecodableFallback => "decodable_fallback",
        }
    }
}

/// Why no boot script could be selected. All variants are recoverable
/// outcomes carrying diagnostics, not panics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BootFailure {
    MissingRoot,
    NoScriptPackages,
    PackageNotFound,
    LanguageNotFound,
    EntryNotFound,
    EntryNotDecodable,
    NoDecodableEntry,
    ResourcesUnavailable,
}

impl BootFailure {
    pub fn code(&self) -> &'static str {
        match self {
            Self::MissingRoot => "missing-root",
            Self::NoScriptPackages => "no-script-packages",
            Self::PackageNotFound => "package-not-found",
            Self::LanguageNotFound => "language-not-found",
            Self::EntryNotFound => "entry-not-found",
            Self::EntryNotDecodable => "entry-not-decodable",
            Self::NoDecodableEntry => "no-decodable-entry",
            Self::ResourcesUnavailable => "resources-unavailable",
        }
    }
}

impl fmt::Display for BootFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

/// Caller-supplied selection rules for the boot script.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BootConfig {
    /// Requested language label; package paths are tagged through `catalog`.
    pub language: Option<String>,
    /// Explicit package override: relative label, short name or file name.
    pub package: Option<String>,
    /// Explicit entry override: entry name, or `#N` for the zero-based index.
    pub entry: Option<String>,
    /// Token rules mapping path tokens to language labels.
    pub catalog: VariantCatalog,
}

impl BootConfig {
    pub fn with_language(mut self, language: impl Into<String>) -> Self {
        self.language = Some(language.into());
        self
    }

    pub fn with_package(mut self, package: impl Into<String>) -> Self {
        self.package = Some(package.into());
        self
    }

    pub fn with_entry(mut self, entry: impl Into<String>) -> Self {
        self.entry = Some(entry.into());
        self
    }

    pub fn with_catalog(mut self, catalog: VariantCatalog) -> Self {
        self.catalog = catalog;
        self
    }
}

/// Result of boot discovery, including counters for missing pieces.
#[derive(Clone, Debug)]
pub struct BootDiscovery {
    pub script: Option<BootScript>,
    pub diagnostics: BootDiagnostics,
    /// Failure category when no script was selected.
    pub failure: Option<BootFailure>,
    /// How the selected package was chosen.
    pub package_reason: Option<PackageReason>,
    /// How the selected entry was chosen.
    pub entry_reason: Option<EntryReason>,
    /// Language label tagged on the selected package, when any.
    pub language: Option<String>,
}

impl BootDiscovery {
    /// Convert to a result, returning the recoverable failure category.
    pub fn into_result(self) -> Result<BootScript, BootFailure> {
        match self.script {
            Some(script) => Ok(script),
            None => Err(self.failure.unwrap_or(BootFailure::NoDecodableEntry)),
        }
    }
}

fn failed(failure: BootFailure, diagnostics: BootDiagnostics) -> BootDiscovery {
    BootDiscovery {
        script: None,
        diagnostics,
        failure: Some(failure),
        package_reason: None,
        entry_reason: None,
        language: None,
    }
}

pub fn discover_engine_image(game_root: &Path) -> Option<(PathBuf, ExeImage)> {
    let entries = fs::read_dir(game_root).ok()?;
    let mut executables = Vec::new();
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if !kind.is_file() {
            continue;
        }
        let path = entry.path();
        let is_exe = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"));
        let is_uninstall = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.to_ascii_lowercase().contains("uninstall"));
        if is_exe && !is_uninstall {
            executables.push(path);
        }
    }
    executables.sort();
    let mut fallback = None;
    for path in executables {
        let Ok(image) = ExeImage::open(&path) else {
            continue;
        };
        let Ok(profile) = EngineProfile::from_exe(&image) else {
            continue;
        };
        if profile.opcodes().is_some() {
            return Some((path, image));
        }
        if fallback.is_none() {
            fallback = Some((path, image));
        }
    }
    fallback
}

/// Executable profile read from the first executable directly below
/// `game_root`.
///
/// Candidates are sorted top-level `*.exe` files, skipping names containing
/// `uninstall`; the first image whose profile carries an opcode table wins,
/// otherwise the first parseable profile is returned.
pub fn discover_engine_profile(game_root: &Path) -> Option<EngineProfile> {
    let (_, image) = discover_engine_image(game_root)?;
    EngineProfile::from_exe(&image).ok()
}

/// Resolve the script profile for `root`: an explicit `SHINKI_LUCA_PROFILE`
/// wins, otherwise the executable's own mnemonic table is used with the
/// message text slot layout inferred from script packages below `root`.
pub fn resolve_script_profile(engine: Option<&EngineProfile>, root: &Path) -> ScriptProfile {
    if let Ok(Some(profile)) = ScriptProfile::try_from_env() {
        return profile;
    }
    let Some(table) = engine.and_then(|profile| profile.opcode_table()) else {
        return ScriptProfile::default();
    };
    let layout = infer_text_layout(&table, root);
    ScriptProfile::new(table, layout)
}

fn infer_text_layout(table: &Table, root: &Path) -> ScriptLayout {
    let multilingual = ScriptProfile::new(table.clone(), ScriptLayout::MULTILINGUAL);
    let mut entries = 0usize;
    let mut messages = 0usize;
    let mut multilingual_messages = 0usize;
    'packages: for package in discover_script_packages(root) {
        let Ok(pak) = Pak::open(&package.path) else {
            continue;
        };
        for index in 0..pak.entry_count() {
            if entries >= LAYOUT_SAMPLE_ENTRIES || messages >= LAYOUT_SAMPLE_MESSAGES {
                break 'packages;
            }
            let Some(meta) = pak.entry_meta(index) else {
                continue;
            };
            if meta.length == 0 || meta.length > MAX_DISCOVERY_ENTRY_BYTES {
                continue;
            }
            let mut head = [0u8; 8];
            let filled = read_prefix(&pak, index, &mut head);
            if EntryFormat::from_magic(&head[..filled]).is_some() {
                continue;
            }
            entries += 1;
            let Ok(bytes) = pak.entry_bytes(index) else {
                continue;
            };
            let Ok(decoded) = script::decode(&bytes) else {
                continue;
            };
            for instruction in decoded.instructions() {
                if multilingual.semantic(instruction.opcode) != Some(Sem::Message) {
                    continue;
                }
                messages += 1;
                if matches!(
                    decode_with(instruction, &multilingual),
                    Ok(MessageDecoded::Event(MessageEvent::Message(_)))
                ) {
                    multilingual_messages += 1;
                }
                if messages >= LAYOUT_SAMPLE_MESSAGES {
                    break 'packages;
                }
            }
        }
    }
    if messages == 0 || multilingual_messages * 2 >= messages {
        ScriptLayout::MULTILINGUAL
    } else {
        ScriptLayout::SINGLE
    }
}

/// The decoded scenario entry script.
#[derive(Clone, Debug)]
pub struct BootScript {
    /// Package label relative to the resource root, extension removed.
    pub package: String,
    /// Entry index inside the package.
    pub entry: usize,
    /// Entry name, or an empty string for an unnamed entry.
    pub name: String,
    pub script: Script,
}

struct ScriptPackage {
    path: PathBuf,
    label: String,
    names: HashSet<String>,
}

/// A package located below a resource root, with its root-relative label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageRef {
    pub path: PathBuf,
    pub label: String,
}

/// Entry location of a candidate glyph metrics table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetricsRef {
    pub path: PathBuf,
    pub entry: usize,
}

/// Packages below `root` whose sampled entries decode as instruction chains,
/// sorted by relative path.
///
/// The classification keys on entry contents, never on package or entry names;
/// the later package in the returned order wins when duplicate entry names are
/// resolved, matching the resource index.
pub fn discover_script_packages(root: &Path) -> Vec<PackageRef> {
    let Ok(files) = collect_package_files(root) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for path in files {
        if let Ok(Some(package)) = classify_package(&path, root) {
            found.push(PackageRef {
                path: package.path,
                label: package.label,
            });
        }
    }
    found
}

/// Entries below `root` whose header declares a glyph metrics table.
///
/// The header length check (`HEADER_LEN + RECORD_LEN * n + TAIL_BYTES`) is the
/// layout recorded in the format fact base, so the scan never loads image or
/// audio payloads; only the eight header bytes of a candidate are read.
pub fn discover_metrics_entries(root: &Path) -> Vec<MetricsRef> {
    use crate::font::metrics::{HEADER_LEN, RECORD_LEN, TAIL_BYTES};

    let Ok(files) = collect_package_files(root) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    let mut header = [0u8; HEADER_LEN];
    for path in files {
        let Ok(pak) = Pak::open(&path) else {
            continue;
        };
        for index in 0..pak.entry_count() {
            let Some(meta) = pak.entry_meta(index) else {
                continue;
            };
            if meta.length < HEADER_LEN as u32 {
                continue;
            }
            let filled = read_prefix(&pak, index, &mut header);
            if filled < HEADER_LEN {
                continue;
            }
            let size = u16::from_le_bytes([header[0], header[1]]);
            let count = usize::from(u16::from_le_bytes([header[6], header[7]]));
            if size == 0 || count == 0 {
                continue;
            }
            let expected = HEADER_LEN + RECORD_LEN * count + TAIL_BYTES;
            if meta.length as usize != expected {
                continue;
            }
            found.push(MetricsRef {
                path: path.clone(),
                entry: index,
            });
        }
    }
    found
}

struct Candidate {
    package: ScriptPackage,
    relative: String,
    language: Option<String>,
    language_score: u8,
    reference_match: bool,
}

/// Locate the boot script below `root` using `profile` for opcode semantics.
pub fn discover_boot_script(root: &Path, profile: &ScriptProfile) -> BootDiscovery {
    discover_boot_script_with(root, profile, None, &BootConfig::default())
}

/// Locate the boot script below `root` with an explicit engine profile and
/// selection configuration.
///
/// Selection order: explicit `package` override; else exact language token
/// match (unlabeled packages score as generic fallbacks, mismatched labels are
/// excluded); then the executable's own package references; then the later
/// relative path in the sorted scan. Inside the selected package an explicit
/// `entry` name or `#index` override wins; otherwise startup-prologue candidates
/// with resolved references, then startup candidates, then the first decodable
/// script.
pub fn discover_boot_script_with(
    root: &Path,
    profile: &ScriptProfile,
    engine: Option<&EngineProfile>,
    config: &BootConfig,
) -> BootDiscovery {
    let mut diagnostics = BootDiagnostics::default();
    let files = match collect_package_files(root) {
        Ok(files) => files,
        Err(_) => return failed(BootFailure::MissingRoot, diagnostics),
    };
    let mut packages = Vec::new();
    for path in files {
        diagnostics.packages_scanned += 1;
        match classify_package(&path, root) {
            Ok(Some(package)) => {
                diagnostics.script_packages += 1;
                packages.push(package);
            }
            Ok(None) => {}
            Err(_) => diagnostics.skipped_packages += 1,
        }
    }
    if packages.is_empty() {
        return failed(BootFailure::NoScriptPackages, diagnostics);
    }

    let known: HashSet<String> = packages
        .iter()
        .flat_map(|package| package.names.iter().cloned())
        .collect();
    let references: HashSet<String> = engine
        .map(|profile| {
            profile
                .package_references()
                .iter()
                .map(|name| name.to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();
    let requested_language = config
        .language
        .as_deref()
        .filter(|language| !language.is_empty());
    let explicit_package = config
        .package
        .as_deref()
        .filter(|package| !package.is_empty());

    let mut candidates: Vec<Candidate> = packages
        .into_iter()
        .map(|package| {
            let relative = package
                .path
                .strip_prefix(root)
                .unwrap_or(&package.path)
                .to_string_lossy()
                .replace('\\', "/");
            let language = config.catalog.language_of(&relative);
            let file_name = package
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            let reference_match = !references.is_empty() && references.contains(&file_name);
            Candidate {
                package,
                relative,
                language,
                language_score: 0,
                reference_match,
            }
        })
        .collect();
    for candidate in &candidates {
        if candidate.language.is_some() {
            diagnostics.language_tagged_packages += 1;
        }
        if candidate.reference_match {
            diagnostics.profile_reference_packages += 1;
        }
    }

    if let Some(wanted) = explicit_package {
        candidates.retain(|candidate| {
            package_matches(&candidate.package, &candidate.relative, wanted)
        });
        if candidates.is_empty() {
            return failed(BootFailure::PackageNotFound, diagnostics);
        }
    } else if let Some(language) = requested_language {
        for candidate in &mut candidates {
            candidate.language_score = match &candidate.language {
                Some(label) if label.eq_ignore_ascii_case(language) => 2,
                Some(_) => 0,
                None => 1,
            };
            if candidate.language_score == 2 {
                diagnostics.language_match_packages += 1;
            }
        }
        if candidates.iter().all(|candidate| candidate.language_score == 0) {
            return failed(BootFailure::LanguageNotFound, diagnostics);
        }
        candidates.retain(|candidate| candidate.language_score > 0);
    }

    candidates.sort_by(|left, right| {
        let left_key = (
            left.language_score,
            left.reference_match,
            &left.package.label,
            &left.package.path,
        );
        let right_key = (
            right.language_score,
            right.reference_match,
            &right.package.label,
            &right.package.path,
        );
        right_key.cmp(&left_key)
    });

    let entry_config = config.entry.as_deref().filter(|entry| !entry.is_empty());
    for candidate in &candidates {
        match select_boot_entry(
            &candidate.package.path,
            &candidate.package.label,
            &known,
            profile,
            entry_config,
            &mut diagnostics,
        ) {
            Ok(Some((script, entry_reason))) => {
                let package_reason = if explicit_package.is_some() {
                    PackageReason::Config
                } else if candidate.language_score == 2 {
                    PackageReason::Language
                } else if candidate.reference_match {
                    PackageReason::ExeReference
                } else {
                    PackageReason::DeterministicOrder
                };
                return BootDiscovery {
                    script: Some(script),
                    diagnostics,
                    failure: None,
                    package_reason: Some(package_reason),
                    entry_reason: Some(entry_reason),
                    language: candidate.language.clone(),
                };
            }
            Ok(None) => continue,
            Err(failure) => {
                if entry_config.is_some() {
                    return failed(failure, diagnostics);
                }
            }
        }
    }
    failed(
        if entry_config.is_some() {
            BootFailure::EntryNotFound
        } else {
            BootFailure::NoDecodableEntry
        },
        diagnostics,
    )
}

fn package_matches(package: &ScriptPackage, relative: &str, wanted: &str) -> bool {
    let wanted = wanted.to_ascii_lowercase();
    let label = package.label.to_ascii_lowercase();
    if label == wanted
        || label.rsplit('/').next() == Some(wanted.as_str())
        || relative.to_ascii_lowercase() == wanted
    {
        return true;
    }
    let file_name = package
        .path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if file_name == wanted {
        return true;
    }
    package
        .path
        .file_stem()
        .and_then(|name| name.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case(&wanted))
}

fn classify_package(path: &Path, root: &Path) -> Result<Option<ScriptPackage>, LucaError> {
    let pak = Pak::open(path)?;
    let sample = pak.entry_count().min(SAMPLE_ENTRIES);
    if sample == 0 {
        return Ok(None);
    }

    let mut sampled = 0usize;
    let mut scripts = 0usize;
    for index in 0..sample {
        sampled += 1;
        let Some(meta) = pak.entry_meta(index) else {
            continue;
        };
        if meta.length == 0 || meta.length > MAX_DISCOVERY_ENTRY_BYTES {
            continue;
        }
        let mut head = [0u8; 8];
        let filled = read_prefix(&pak, index, &mut head);
        if EntryFormat::from_magic(&head[..filled]).is_some() {
            continue;
        }
        let Ok(bytes) = pak.entry_bytes(index) else {
            continue;
        };
        if script::decode(&bytes).is_ok() {
            scripts += 1;
            if scripts >= SCRIPT_EVIDENCE {
                break;
            }
        }
    }

    if scripts == 0 || scripts * 4 < sampled {
        return Ok(None);
    }

    let mut names = HashSet::new();
    for index in 0..pak.entry_count() {
        if let Some(name) = pak.entry_name(index).filter(|name| !name.is_empty()) {
            names.insert(name.to_owned());
        }
    }
    Ok(Some(ScriptPackage {
        path: path.to_path_buf(),
        label: package_label(root, path),
        names,
    }))
}

fn select_boot_entry(
    path: &Path,
    package: &str,
    known: &HashSet<String>,
    profile: &ScriptProfile,
    entry_config: Option<&str>,
    diagnostics: &mut BootDiagnostics,
) -> Result<Option<(BootScript, EntryReason)>, BootFailure> {
    let Ok(pak) = Pak::open(path) else {
        return Ok(None);
    };
    if let Some(spec) = entry_config {
        let index = if let Some(rest) = spec.strip_prefix('#') {
            match rest.parse::<usize>() {
                Ok(index) if index < pak.entry_count() => index,
                _ => return Ok(None),
            }
        } else {
            match (0..pak.entry_count()).find(|index| {
                pak.entry_name(*index)
                    .filter(|name| !name.is_empty())
                    .is_some_and(|name| name == spec)
            }) {
                Some(index) => index,
                None => return Ok(None),
            }
        };
        let name = pak
            .entry_name(index)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_default();
        let Some(meta) = pak.entry_meta(index) else {
            return Err(BootFailure::EntryNotDecodable);
        };
        if meta.length == 0 || meta.length > MAX_DISCOVERY_ENTRY_BYTES {
            return Err(BootFailure::EntryNotDecodable);
        }
        let Ok(bytes) = pak.entry_bytes(index) else {
            return Err(BootFailure::EntryNotDecodable);
        };
        if let Some(head) = bytes.get(..bytes.len().min(4))
            && EntryFormat::from_magic(head).is_some()
        {
            return Err(BootFailure::EntryNotDecodable);
        }
        let Ok(decoded) = script::decode(&bytes) else {
            return Err(BootFailure::EntryNotDecodable);
        };
        account_script(&decoded, known, profile, diagnostics);
        return Ok(Some((
            BootScript {
                package: package.to_owned(),
                entry: index,
                name,
                script: decoded,
            },
            EntryReason::Config,
        )));
    }

    let mut entries: Vec<(usize, Option<String>)> = (0..pak.entry_count())
        .map(|index| {
            let name = pak
                .entry_name(index)
                .filter(|name| !name.is_empty())
                .map(str::to_owned);
            (index, name)
        })
        .filter(|(index, _)| {
            pak.entry_meta(*index)
                .is_some_and(|meta| meta.length > 0 && meta.length <= MAX_DISCOVERY_ENTRY_BYTES)
        })
        .collect();
    entries.sort_by(|(a_index, a_name), (b_index, b_name)| match (a_name, b_name) {
        (Some(a), Some(b)) => a.cmp(b).then(a_index.cmp(b_index)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => a_index.cmp(b_index),
    });

    let mut startup_fallback: Option<BootScript> = None;
    let mut any_fallback: Option<BootScript> = None;

    for (index, name) in entries {
        let Ok(bytes) = pak.entry_bytes(index) else {
            continue;
        };
        if let Some(head) = bytes.get(..bytes.len().min(4))
            && EntryFormat::from_magic(head).is_some()
        {
            continue;
        }
        let Ok(decoded) = script::decode(&bytes) else {
            continue;
        };
        let (startup, unresolved) = account_script(&decoded, known, profile, diagnostics);

        let boot = BootScript {
            package: package.to_owned(),
            entry: index,
            name: name.unwrap_or_default(),
            script: decoded,
        };
        if startup && unresolved == 0 {
            return Ok(Some((boot, EntryReason::StartupResolved)));
        }
        if startup && startup_fallback.is_none() {
            startup_fallback = Some(boot);
        } else if any_fallback.is_none() {
            any_fallback = Some(boot);
        }
    }

    if let Some(boot) = startup_fallback {
        return Ok(Some((boot, EntryReason::StartupFallback)));
    }
    if let Some(boot) = any_fallback {
        return Ok(Some((boot, EntryReason::DecodableFallback)));
    }
    Ok(None)
}

fn account_script(
    decoded: &Script,
    known: &HashSet<String>,
    profile: &ScriptProfile,
    diagnostics: &mut BootDiagnostics,
) -> (bool, usize) {
    diagnostics.scripts_decoded += 1;
    let startup = decoded
        .instructions()
        .iter()
        .take(STARTUP_WINDOW)
        .any(|instruction| profile.semantic(instruction.opcode) == Some(Sem::StartupBegin));
    if startup {
        diagnostics.startup_candidates += 1;
    }
    let references = referenced_names(decoded, profile);
    let mut unresolved = 0usize;
    let mut resolved = 0usize;
    for reference in &references {
        if known.contains(reference) {
            resolved += 1;
        } else {
            unresolved += 1;
        }
    }
    diagnostics.references_resolved += resolved;
    diagnostics.references_unresolved += unresolved;
    (startup, unresolved)
}

fn referenced_names(decoded: &Script, profile: &ScriptProfile) -> HashSet<String> {
    let mut names = HashSet::new();
    for instruction in decoded.instructions() {
        let Some(semantic) = profile.semantic(instruction.opcode) else {
            continue;
        };
        let expression = match semantic {
            Sem::Jump => fixed_body(instruction)
                .ok()
                .and_then(|body| split_expression(body).ok().flatten())
                .map(|(text, _)| text),
            Sem::Farcall => fixed_body(instruction)
                .ok()
                .and_then(|body| body.get(2..))
                .and_then(|body| split_expression(body).ok().flatten())
                .map(|(text, _)| text),
            _ => None,
        };
        if let Some(text) = expression
            && let Ok(name) = std::str::from_utf8(text)
            && !name.is_empty()
        {
            names.insert(name.to_owned());
        }
    }
    names
}

fn read_prefix(pak: &Pak<File>, index: usize, buffer: &mut [u8]) -> usize {
    let Ok(mut reader) = pak.entry_reader(index) else {
        return 0;
    };
    let mut filled = 0usize;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) | Err(_) => break,
            Ok(read) => filled += read,
        }
    }
    filled
}

fn package_label(root: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(root).unwrap_or(path);
    let mut parts: Vec<String> = relative
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if let Some(last) = parts.last_mut()
        && let Some(stem) = Path::new(last.as_str()).file_stem()
    {
        *last = stem.to_string_lossy().into_owned();
    }
    parts.join("/")
}

fn collect_package_files(root: &Path) -> Result<Vec<PathBuf>, LucaError> {
    if !root.is_dir() {
        return Err(LucaError::NotFound);
    }
    let mut files = Vec::new();
    collect_below(root, root, 0, &mut files)?;
    files.sort();
    Ok(files)
}

fn collect_below(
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
        let Ok(file_type) = child.file_type() else {
            continue;
        };
        let path = child.path();
        if file_type.is_dir() {
            collect_below(root, &path, depth + 1, out)?;
        } else if file_type.is_file()
            && path.starts_with(root)
            && path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("pak"))
        {
            out.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{Instr, PakEntry, PakPlan, build_pak, script};

    fn temp_root(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "luca-discovery-{}-{}-{tag}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |value| value.as_nanos())
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temp root");
        path
    }

    fn boot_body() -> Vec<u8> {
        script(&[
            Instr::new(26, 0, Vec::new()),
            Instr::new(27, 0, Vec::new()),
            Instr::new(25, 0, Vec::new()),
        ])
    }

    fn jump_body(name: &str, startup: bool) -> Vec<u8> {
        let mut params = Vec::new();
        let len = i16::try_from(name.len()).expect("short name");
        params.extend_from_slice(&(-len).to_le_bytes());
        params.extend_from_slice(name.as_bytes());
        params.push(0);
        params.extend_from_slice(&0u32.to_le_bytes());
        let mut instructions = Vec::new();
        if startup {
            instructions.push(Instr::new(26, 0, Vec::new()));
        }
        instructions.push(Instr::new(21, 0, params));
        instructions.push(Instr::new(25, 0, Vec::new()));
        script(&instructions)
    }

    fn write_package(root: &Path, relative: &str, entries: &[(&str, Vec<u8>)]) {
        let bytes = build_pak(&PakPlan {
            flags: 0x080b_0601,
            block_size: 256,
            id_start: 1,
            subdir: None,
            entries: entries
                .iter()
                .map(|(name, data)| PakEntry::new(*name, data.clone()))
                .collect(),
        });
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent");
        }
        fs::write(path, bytes).expect("write package");
    }

    #[test]
    fn boot_package_and_entry_follow_package_names_and_script_data() {
        let root = temp_root("candidates");
        let profile = ScriptProfile::default();
        write_package(
            &root,
            "alpha/letters.PAK",
            &[
                ("a001_main", boot_body()),
                ("a999_sub", jump_body("a001_main", false)),
            ],
        );
        write_package(
            &root,
            "beta/story.PAK",
            &[
                ("a002_old", jump_body("a001_main", false)),
                ("z_boot", boot_body()),
                ("z_tail", jump_body("z_boot", false)),
            ],
        );
        let discovery = discover_boot_script(&root, &profile);
        let boot = discovery.script.expect("boot script discovered");
        assert_eq!(boot.package, "beta/story");
        assert_eq!(boot.name, "z_boot");
        assert_eq!(boot.entry, 1);
        assert_eq!(discovery.diagnostics.script_packages, 2);
        assert_eq!(discovery.diagnostics.references_unresolved, 0);

        // An earlier unresolved reference is skipped in favour of the
        // resolved startup entry.
        let other = temp_root("other");
        write_package(
            &other,
            "first/story.PAK",
            &[
                ("a000_broken_ref", jump_body("missing_target", true)),
                ("b001_boot", boot_body()),
            ],
        );
        let discovery = discover_boot_script(&other, &profile);
        let boot = discovery.script.expect("fallback entry to resolved boot");
        assert_eq!(boot.package, "first/story");
        assert_eq!(boot.name, "b001_boot");
        assert!(discovery.diagnostics.references_unresolved > 0);

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&other);
    }

    /// Guards the gated suite against work-specific constants: the discovery
    /// helpers it relies on must find script packages and metric tables from
    /// contents under two unrelated directory/name configurations.
    #[test]
    fn gated_suite_verifies_either_reference_without_work_specific_constants() {
        use crate::fixtures::metrics_table;
        use crate::font::metrics::MetricsTable;

        fn table(size: u16) -> Vec<u8> {
            let records = [[0, size as u8, 0], [0, size as u8 + 4, 0]];
            metrics_table(size, &records, &[(0x3042, 0), (b'A' as u16, 1)], &[])
        }

        // Configuration one: flat package names, one script package, one table.
        let one = temp_root("suite-one");
        write_package(
            &one,
            "alpha.PAK",
            &[
                ("info20", table(20)),
                ("art", b"CZ4\0\x10\0\0\0".to_vec()),
            ],
        );
        write_package(
            &one,
            "flow.PAK",
            &[("boot", boot_body()), ("leaf", boot_body())],
        );
        let scripts = discover_script_packages(&one);
        assert_eq!(scripts.len(), 1);
        assert_eq!(scripts[0].label, "flow");
        let metrics = discover_metrics_entries(&one);
        assert_eq!(metrics.len(), 1);
        let pak = Pak::open(&metrics[0].path).expect("metrics package opens");
        let parsed = MetricsTable::parse(&pak.entry_bytes(metrics[0].entry).expect("entry reads"))
            .expect("metrics table parses");
        assert_eq!(parsed.size(), 20);

        // Configuration two: nested names, two tables in one package, and a
        // second script package whose later path wins.
        let two = temp_root("suite-two");
        write_package(
            &two,
            "assets/pack-a.PAK",
            &[("first", table(30)), ("second", table(40))],
        );
        write_package(
            &two,
            "story/main.PAK",
            &[("entry", boot_body()), ("other", boot_body())],
        );
        write_package(
            &two,
            "story/zeta.PAK",
            &[("entry", boot_body()), ("other", boot_body())],
        );
        write_package(
            &two,
            "media/x.PAK",
            &[("picture", b"CZ1\0\x1c\0\0\0".to_vec())],
        );
        let scripts = discover_script_packages(&two);
        let labels: Vec<&str> = scripts.iter().map(|package| package.label.as_str()).collect();
        assert_eq!(labels, ["story/main", "story/zeta"]);
        let metrics = discover_metrics_entries(&two);
        assert_eq!(metrics.len(), 2);
        let pak = Pak::open(&metrics[0].path).expect("metrics package opens");
        let mut sizes: Vec<u16> = metrics
            .iter()
            .map(|entry| {
                MetricsTable::parse(&pak.entry_bytes(entry.entry).expect("entry reads"))
                    .expect("metrics table parses")
                    .size()
            })
            .collect();
        sizes.sort_unstable();
        assert_eq!(sizes, [30, 40]);

        let _ = fs::remove_dir_all(&one);
        let _ = fs::remove_dir_all(&two);
    }

    fn engine_with_references(names: &[&str]) -> EngineProfile {
        let mut rdata = Vec::new();
        for name in names {
            rdata.extend_from_slice(name.as_bytes());
            rdata.push(0);
        }
        let bytes = crate::fixtures::build_pe(&crate::fixtures::PePlan {
            pe32_plus: true,
            machine: 0x8664,
            image_base: 0x0000_0001_4000_0000,
            rdata,
            resources: Vec::new(),
        });
        let image = ExeImage::parse(bytes).expect("synthetic executable parses");
        EngineProfile::from_exe(&image).expect("profile reads")
    }

    #[test]
    fn engine_references_and_language_tokens_choose_script_packages() {
        let root = temp_root("engine-selection");
        let profile = ScriptProfile::default();
        write_package(
            &root,
            "flow/first.PAK",
            &[("unused", vec![0u8; 4]), ("x_entry", boot_body())],
        );
        write_package(
            &root,
            "flow/second.PAK",
            &[("a_entry", boot_body())],
        );
        // Without hints the later relative path wins deterministically.
        let plain = discover_boot_script(&root, &profile);
        assert_eq!(plain.package_reason, Some(PackageReason::DeterministicOrder));
        assert_eq!(plain.script.expect("boot").package, "flow/second");
        // An executable package reference selects the earlier package.
        let engine = engine_with_references(&["other/FIRST.PAK", "*.PAK", "%s.PAK"]);
        assert_eq!(engine.package_references(), ["FIRST.PAK"]);
        let referenced =
            discover_boot_script_with(&root, &profile, Some(&engine), &BootConfig::default());
        let boot = referenced.script.expect("reference selects package");
        assert_eq!(boot.package, "flow/first");
        assert_eq!(boot.entry, 1);
        assert_eq!(boot.name, "x_entry");
        assert_eq!(referenced.package_reason, Some(PackageReason::ExeReference));
        assert_eq!(referenced.entry_reason, Some(EntryReason::StartupResolved));
        assert_eq!(referenced.diagnostics.profile_reference_packages, 1);
        let _ = fs::remove_dir_all(&root);

        // Language tokens select among packages; an unregistered request is a
        // clean failure instead of a silent fallback to a mismatched package.
        let language_root = temp_root("language-selection");
        write_package(
            &language_root,
            "story/ja.PAK",
            &[("a_entry", boot_body())],
        );
        write_package(
            &language_root,
            "story/en.PAK",
            &[
                ("a_first", boot_body()),
                ("b_second", boot_body()),
                ("c_third", boot_body()),
            ],
        );
        let catalog = VariantCatalog::new()
            .with_language("en", "en")
            .with_language("ja", "ja");
        let config = BootConfig::default()
            .with_language("en")
            .with_catalog(catalog.clone());
        let selected =
            discover_boot_script_with(&language_root, &profile, None, &config);
        let boot = selected.script.expect("language selects package");
        assert_eq!(boot.package, "story/en");
        assert_eq!(selected.package_reason, Some(PackageReason::Language));
        assert_eq!(selected.language.as_deref(), Some("en"));
        assert_eq!(selected.diagnostics.language_tagged_packages, 2);
        assert_eq!(selected.diagnostics.language_match_packages, 1);

        let unmatched = discover_boot_script_with(
            &language_root,
            &profile,
            None,
            &BootConfig::default()
                .with_language("fr")
                .with_catalog(catalog.clone()),
        );
        assert_eq!(unmatched.failure, Some(BootFailure::LanguageNotFound));
        assert!(unmatched.script.is_none());

        // Explicit configuration names package and entry by name or `#index`.
        let by_name = discover_boot_script_with(
            &language_root,
            &profile,
            None,
            &BootConfig::default()
                .with_package("story/ja.PAK")
                .with_entry("a_entry"),
        );
        let boot = by_name.script.expect("configured name");
        assert_eq!(boot.package, "story/ja");
        assert_eq!(boot.name, "a_entry");
        assert_eq!(by_name.package_reason, Some(PackageReason::Config));
        assert_eq!(by_name.entry_reason, Some(EntryReason::Config));

        let by_index = discover_boot_script_with(
            &language_root,
            &profile,
            None,
            &BootConfig::default()
                .with_package("en")
                .with_entry("#2"),
        );
        let boot = by_index.script.expect("configured index");
        assert_eq!(boot.package, "story/en");
        assert_eq!(boot.entry, 2);
        assert_eq!(boot.name, "c_third");
        assert_eq!(by_index.entry_reason, Some(EntryReason::Config));
        let _ = fs::remove_dir_all(&language_root);
    }

    #[test]
    fn missing_boot_selection_reports_recoverable_failures() {
        let root = temp_root("missing-selection");
        let profile = ScriptProfile::default();
        write_package(
            &root,
            "flow.PAK",
            &[
                ("a_entry", boot_body()),
                ("image", b"CZ4\0\x10\0\0\0".to_vec()),
            ],
        );
        let missing_package = discover_boot_script_with(
            &root,
            &profile,
            None,
            &BootConfig::default().with_package("absent"),
        );
        assert_eq!(missing_package.failure, Some(BootFailure::PackageNotFound));
        assert_eq!(missing_package.into_result().unwrap_err(), BootFailure::PackageNotFound);

        let missing_entry = discover_boot_script_with(
            &root,
            &profile,
            None,
            &BootConfig::default().with_entry("absent"),
        );
        assert_eq!(missing_entry.failure, Some(BootFailure::EntryNotFound));
        assert!(missing_entry.script.is_none());

        let missing_index = discover_boot_script_with(
            &root,
            &profile,
            None,
            &BootConfig::default().with_entry("#9"),
        );
        assert_eq!(missing_index.failure, Some(BootFailure::EntryNotFound));

        let media_entry = discover_boot_script_with(
            &root,
            &profile,
            None,
            &BootConfig::default().with_entry("#1"),
        );
        assert_eq!(media_entry.failure, Some(BootFailure::EntryNotDecodable));

        let absent_root = root.join("not-there");
        let missing_root = discover_boot_script(&absent_root, &profile);
        assert_eq!(missing_root.failure, Some(BootFailure::MissingRoot));
        let _ = fs::remove_dir_all(&root);
    }
}
