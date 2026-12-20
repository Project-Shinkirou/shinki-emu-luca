//! Resource request parity diff between a startup log and the core trace.
//!
//! Oracle requests come from the normalized startup log (image opens and
//! preloads); core requests come from the bounded resource trace of a strict
//! parity run. Requests are aligned by normalized logical or package entry
//! names, then partitioned into matched, not requested, unexpected, missing in
//! index and wrong package/variant categories. Reports keep counts, at most
//! 32 entry names per category and a deterministic digest.

use std::collections::{BTreeMap, BTreeSet};

use crate::oracle::startup_log::{StartupLog, StartupRecordKind};
use crate::oracle::trace::{ResourceTrace, TraceKind, TraceOutcome};
use crate::profile::ResourceIndex;

/// Most entry names printed per category.
pub const MAX_DIFF_ENTRIES: usize = 32;
/// Cap on distinct names hashed per category to bound memory on large inputs.
const MAX_TRACKED_NAMES: usize = 4096;
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const DIGEST_TAG: &[u8] = b"luca-parity-diff-v1\n";

/// Exit code when no expected digest was supplied or it matches.
pub const PARITY_DIFF_EXIT_OK: u8 = 0;
/// Exit code when `--expect-digest` does not match the computed digest.
pub const PARITY_DIFF_EXIT_MISMATCH: u8 = 3;

pub const CATEGORY_NOT_REQUESTED: &str = "oracle_requested_core_not_requested";
pub const CATEGORY_UNEXPECTED: &str = "core_requested_oracle_not_requested";
pub const CATEGORY_MISSING_IN_INDEX: &str = "oracle_requested_missing_in_index";
pub const CATEGORY_WRONG_VARIANT: &str = "wrong_variant_or_package";
pub const CATEGORY_FALLBACK_VIOLATIONS: &str = "fallback_violations";

/// One classified category: total count plus at most 32 sorted entry names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffCategory {
    pub count: usize,
    pub entries: Vec<String>,
    all: Vec<String>,
}

impl DiffCategory {
    fn from_names(count: usize, names: BTreeSet<String>) -> Self {
        let all: Vec<String> = names.into_iter().take(MAX_TRACKED_NAMES).collect();
        let entries = all.iter().take(MAX_DIFF_ENTRIES).cloned().collect();
        Self {
            count,
            entries,
            all,
        }
    }
}

/// Deterministic diff report for one startup log and core run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParityDiffReport {
    pub oracle: usize,
    pub core: usize,
    pub matched: usize,
    pub not_requested: DiffCategory,
    pub unexpected: DiffCategory,
    pub missing_in_index: DiffCategory,
    pub wrong_variant: DiffCategory,
    pub violations: usize,
    pub fallback_violations: DiffCategory,
    pub digest: u64,
}

impl ParityDiffReport {
    pub fn digest_hex(&self) -> String {
        format!("{:016x}", self.digest)
    }

    pub fn summary_line(&self) -> String {
        format!(
            "parity_diff_summary oracle={} core={} matched={} not_requested={} unexpected={} missing_in_index={} wrong_variant={} violations={} digest={}",
            self.oracle,
            self.core,
            self.matched,
            self.not_requested.count,
            self.unexpected.count,
            self.missing_in_index.count,
            self.wrong_variant.count,
            self.violations,
            self.digest_hex()
        )
    }

    pub fn matches_digest(&self, expected: &str) -> bool {
        self.digest_hex().eq_ignore_ascii_case(expected.trim())
    }

    /// Deterministic text: summary first, then each category with its names.
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str(&self.summary_line());
        out.push('\n');
        for (label, category) in [
            (CATEGORY_NOT_REQUESTED, &self.not_requested),
            (CATEGORY_UNEXPECTED, &self.unexpected),
            (CATEGORY_MISSING_IN_INDEX, &self.missing_in_index),
            (CATEGORY_WRONG_VARIANT, &self.wrong_variant),
            (CATEGORY_FALLBACK_VIOLATIONS, &self.fallback_violations),
        ] {
            out.push_str(&format!("category {label} count={}\n", category.count));
            for entry in &category.entries {
                out.push_str(&format!("entry {label} name={entry}\n"));
            }
        }
        out
    }

    pub fn as_bytes(&self) -> Vec<u8> {
        self.render().into_bytes()
    }
}

#[derive(Default)]
struct OracleRequest {
    names: BTreeSet<String>,
    package: Option<String>,
    entry: Option<String>,
}

#[derive(Default)]
struct AlignmentState {
    matched: bool,
    consistent: bool,
    mismatched: bool,
}

struct CoreRequest {
    full: String,
    bare: String,
    hit_packages: BTreeSet<String>,
}

/// Diff startup-log requests against a core trace and strict violation count.
pub fn diff(
    log: &StartupLog,
    trace: &ResourceTrace,
    index: &ResourceIndex,
    violations: usize,
) -> ParityDiffReport {
    let oracle_items = collect_oracle_requests(log, index);
    let core_requests = collect_core_requests(trace);
    let (bare_index, pair_index) = index_presence(index);

    let mut name_to_oracle: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (key, item) in &oracle_items {
        for name in &item.names {
            name_to_oracle
                .entry(name.clone())
                .or_default()
                .insert(key.clone());
        }
    }

    let mut states: BTreeMap<String, AlignmentState> = BTreeMap::new();
    let mut unexpected_names = BTreeSet::new();
    for request in core_requests.values() {
        let mut aligned_keys: BTreeSet<String> = BTreeSet::new();
        for candidate in [request.full.as_str(), request.bare.as_str()] {
            if let Some(keys) = name_to_oracle.get(candidate) {
                aligned_keys.extend(keys.iter().cloned());
            }
        }
        if aligned_keys.is_empty() {
            unexpected_names.insert(request.full.clone());
            continue;
        }
        for key in aligned_keys {
            let Some(item) = oracle_items.get(&key) else {
                continue;
            };
            let state = states.entry(key).or_default();
            state.matched = true;
            if let Some(oracle_package) = &item.package {
                let matches_package = request.hit_packages.is_empty()
                    || request
                        .hit_packages
                        .contains(&safe_token(oracle_package));
                if matches_package {
                    state.consistent = true;
                } else {
                    state.mismatched = true;
                }
            } else {
                state.consistent = true;
            }
        }
    }

    let mut matched = 0usize;
    let mut not_requested_names = BTreeSet::new();
    let mut missing_in_index_names = BTreeSet::new();
    let mut wrong_variant_names = BTreeSet::new();
    for (key, item) in &oracle_items {
        if !in_index(item, &bare_index, &pair_index) {
            missing_in_index_names.insert(key.clone());
            continue;
        }
        let state = states.get(key);
        match state {
            Some(state) if state.matched && state.mismatched && !state.consistent => {
                wrong_variant_names.insert(key.clone());
            }
            Some(state) if state.matched => {
                matched += 1;
            }
            _ => {
                not_requested_names.insert(key.clone());
            }
        }
    }

    let mut violation_names = BTreeSet::new();
    for entry in trace.entries() {
        if matches!(
            entry.outcome,
            TraceOutcome::Missing | TraceOutcome::EmptySlot | TraceOutcome::DerivedFallback
        ) {
            violation_names.insert(safe_token(&normalize(&entry.requested)));
        }
    }

    let not_requested =
        DiffCategory::from_names(not_requested_names.len(), not_requested_names);
    let unexpected = DiffCategory::from_names(unexpected_names.len(), unexpected_names);
    let missing_in_index =
        DiffCategory::from_names(missing_in_index_names.len(), missing_in_index_names);
    let wrong_variant =
        DiffCategory::from_names(wrong_variant_names.len(), wrong_variant_names);
    let fallback_violations = DiffCategory::from_names(violations, violation_names);

    let oracle = oracle_items.len();
    let core = core_requests.len();
    let categories = [
        (CATEGORY_NOT_REQUESTED, &not_requested),
        (CATEGORY_UNEXPECTED, &unexpected),
        (CATEGORY_MISSING_IN_INDEX, &missing_in_index),
        (CATEGORY_WRONG_VARIANT, &wrong_variant),
        (CATEGORY_FALLBACK_VIOLATIONS, &fallback_violations),
    ];
    let digest = compute_digest(
        oracle,
        core,
        matched,
        &not_requested,
        &unexpected,
        &missing_in_index,
        &wrong_variant,
        violations,
        &categories,
    );
    ParityDiffReport {
        oracle,
        core,
        matched,
        not_requested,
        unexpected,
        missing_in_index,
        wrong_variant,
        violations,
        fallback_violations,
        digest,
    }
}

fn collect_oracle_requests(
    log: &StartupLog,
    index: &ResourceIndex,
) -> BTreeMap<String, OracleRequest> {
    let mut packages: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (package, entry) in index.package_entries() {
        packages
            .entry(package_key(&package))
            .or_default()
            .push(entry);
    }
    let mut items: BTreeMap<String, OracleRequest> = BTreeMap::new();
    let mut insert = |key: String,
                      names: BTreeSet<String>,
                      package: Option<String>,
                      entry: Option<String>| {
        let key = safe_token(&key);
        let item = items.entry(key).or_default();
        item.names.extend(names);
        if item.package.is_none() {
            item.package = package;
        }
        if item.entry.is_none() {
            item.entry = entry;
        }
    };
    for record in &log.records {
        match record.kind {
            StartupRecordKind::Image => {
                let Some(package) = record
                    .package
                    .as_deref()
                    .map(package_key)
                    .filter(|name| name != "<empty>")
                else {
                    // A lone logical open is a failed lookup or an engine
                    // surface id, not a package resource request.
                    continue;
                };
                let Some(entry) = record
                    .entry
                    .as_deref()
                    .map(normalize)
                    .filter(|name| !name.is_empty())
                else {
                    continue;
                };
                let logical = record
                    .logical
                    .as_deref()
                    .map(normalize)
                    .filter(|name| !name.is_empty());
                let key = logical.unwrap_or_else(|| format!("{package}/{entry}"));
                let mut names = BTreeSet::new();
                names.insert(safe_token(&format!("{package}/{entry}")));
                names.insert(safe_token(&entry));
                insert(key, names, Some(package), Some(entry));
            }
            StartupRecordKind::Preload => {
                let Some(package) = record.package.as_deref() else {
                    continue;
                };
                let Some(entry) = record.entry.as_deref() else {
                    continue;
                };
                let package = package_key(package);
                let entry = normalize(entry);
                if package == "<empty>" || entry.is_empty() {
                    continue;
                }
                if let Some((start, end)) = entry
                    .split_once('～')
                    .or_else(|| entry.split_once('~'))
                {
                    let expanded = packages.get(&package).and_then(|entries| {
                        let start = entries
                            .iter()
                            .position(|name| normalize(name) == start.trim())?;
                        let end = entries
                            .iter()
                            .position(|name| normalize(name) == end.trim())?;
                        if start > end {
                            return None;
                        }
                        let span = &entries[start..=end];
                        if let Some(expected) = record
                            .value
                            .as_deref()
                            .and_then(|value| {
                                value.split_whitespace().find_map(|token| {
                                    token
                                        .strip_prefix("files=")
                                        .and_then(|count| count.parse::<usize>().ok())
                                })
                            })
                            && expected != span.len()
                        {
                            return None;
                        }
                        Some(span.to_vec())
                    });
                    if let Some(expanded) = expanded {
                        for entry in expanded {
                            let entry = normalize(&entry);
                            let mut names = BTreeSet::new();
                            names.insert(safe_token(&format!("{package}/{entry}")));
                            names.insert(safe_token(&entry));
                            insert(
                                format!("{package}/{entry}"),
                                names,
                                Some(package.clone()),
                                Some(entry),
                            );
                        }
                        continue;
                    }
                }
                let key = format!("{package}/{entry}");
                let mut names = BTreeSet::new();
                names.insert(safe_token(&key));
                names.insert(safe_token(&entry));
                insert(key, names, Some(package), Some(entry));
            }
            StartupRecordKind::Package | StartupRecordKind::Task | StartupRecordKind::Constant => {
                continue;
            }
        }
    }
    items
}

fn collect_core_requests(trace: &ResourceTrace) -> BTreeMap<String, CoreRequest> {
    let mut requests: BTreeMap<String, CoreRequest> = BTreeMap::new();
    for entry in trace.entries() {
        if entry.kind == TraceKind::Discovery || is_diagnostic_marker(&entry.requested) {
            continue;
        }
        let full = safe_token(&normalize(&entry.requested));
        if full == "<empty>" {
            continue;
        }
        let bare = safe_token(normalized_basename(&full));
        let request = requests
            .entry(full.clone())
            .or_insert_with(|| CoreRequest {
                full: full.clone(),
                bare,
                hit_packages: BTreeSet::new(),
            });
        if matches!(
            entry.outcome,
            TraceOutcome::QualifiedHit | TraceOutcome::BareHit | TraceOutcome::ByIdHit
        ) && let Some(source) = &entry.source
            && let Some(package) = source_package(source)
        {
            request.hit_packages.insert(package);
        }
    }
    requests
}

fn index_presence(index: &ResourceIndex) -> (BTreeSet<String>, BTreeSet<(String, String)>) {
    let mut names = BTreeSet::new();
    for name in index.named_entries() {
        let normalized = safe_token(&normalize(&name));
        if normalized != "<empty>" {
            names.insert(normalized);
        }
    }
    let mut pairs = BTreeSet::new();
    for (package, entry) in index.package_entries() {
        let package = package_key(&package);
        let entry = safe_token(&normalize(&entry));
        if package != "<empty>" && entry != "<empty>" {
            pairs.insert((package, entry));
        }
    }
    (names, pairs)
}

fn in_index(
    item: &OracleRequest,
    bare_names: &BTreeSet<String>,
    pairs: &BTreeSet<(String, String)>,
) -> bool {
    if let (Some(package), Some(entry)) = (&item.package, &item.entry) {
        return pairs.contains(&(safe_token(package), safe_token(entry)));
    }
    item.names.iter().any(|name| {
        let bare = safe_token(normalized_basename(name));
        bare_names.contains(name) || bare_names.contains(&bare)
    })
}

fn source_package(source: &str) -> Option<String> {
    if let Some(rest) = source.strip_prefix("disk:") {
        let package = package_key(rest);
        return (package != "<empty>").then_some(package);
    }
    if let Some(rest) = source.strip_prefix("embedded:") {
        let name = normalize(rest);
        return (!name.is_empty()).then(|| safe_token(&name));
    }
    None
}

fn package_key(raw: &str) -> String {
    let normalized = normalize(raw);
    let base = normalized_basename(&normalized);
    let stem = base.strip_suffix(".pak").unwrap_or(base);
    safe_token(stem)
}

fn is_diagnostic_marker(raw: &str) -> bool {
    let Some((prefix, _)) = raw.trim().split_once(':') else {
        return false;
    };
    matches!(
        prefix,
        "boot"
            | "title"
            | "menu"
            | "hud"
            | "select"
            | "backlog"
            | "options"
            | "save_load"
            | "gallery"
            | "voice_music"
            | "system_menu"
            | "font"
            | "audio"
            | "script"
            | "discovery"
    )
}

fn normalize(raw: &str) -> String {
    raw.trim().replace('\\', "/").to_ascii_lowercase()
}

fn normalized_basename(raw: &str) -> &str {
    raw.rsplit('/').next().unwrap_or(raw)
}

fn safe_token(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            out.push('_');
        } else {
            out.push(ch);
        }
        if out.len() >= 256 {
            break;
        }
    }
    if out.is_empty() {
        "<empty>".to_string()
    } else {
        out
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_digest(
    oracle: usize,
    core: usize,
    matched: usize,
    not_requested: &DiffCategory,
    unexpected: &DiffCategory,
    missing_in_index: &DiffCategory,
    wrong_variant: &DiffCategory,
    violations: usize,
    categories: &[(&str, &DiffCategory)],
) -> u64 {
    let mut digest = FNV_OFFSET;
    fnv_update(&mut digest, DIGEST_TAG);
    let counts = format!(
        "oracle={oracle}\ncore={core}\nmatched={matched}\nnot_requested={}\nunexpected={}\nmissing_in_index={}\nwrong_variant={}\nviolations={violations}\n",
        not_requested.count,
        unexpected.count,
        missing_in_index.count,
        wrong_variant.count
    );
    fnv_update(&mut digest, counts.as_bytes());
    for (label, category) in categories {
        fnv_update(&mut digest, label.as_bytes());
        fnv_update(&mut digest, &[0x1f]);
        fnv_update(&mut digest, category.count.to_string().as_bytes());
        fnv_update(&mut digest, &[0x1f]);
        for name in &category.all {
            fnv_update(&mut digest, name.as_bytes());
            fnv_update(&mut digest, &[0x1f]);
        }
        fnv_update(&mut digest, b"\n");
    }
    digest
}

fn fnv_update(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= u64::from(*byte);
        *hash = hash.wrapping_mul(FNV_PRIME);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::GlobalConfig;
    use crate::fixtures::{PakEntry, PakPlan, build_pak, cz0_pixels};
    use crate::oracle::parity;
    use crate::oracle::{startup_log, trace};
    use std::fs;
    use std::path::{Path, PathBuf};

    fn global_guard() -> std::sync::MutexGuard<'static, ()> {
        crate::oracle::GLOBAL_ORACLE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "luca-diff-{}-{}-{tag}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |value| value.as_nanos())
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("diff root");
        root
    }

    fn solid(width: u16, height: u16) -> Vec<u8> {
        cz0_pixels(width, height, |_, _| [30, 60, 90, 255])
    }

    fn write_package(root: &Path, relative: &str, entries: Vec<PakEntry>) {
        let bytes = build_pak(&PakPlan {
            flags: 0x0103_0603,
            block_size: 256,
            id_start: 10,
            subdir: None,
            entries,
        });
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("package parent");
        }
        fs::write(path, bytes).expect("package written");
    }

    fn write_fixture(root: &Path, extra_hidden: usize) {
        let mut ui_entries = vec![
            PakEntry::new("options_bg", solid(320, 180)),
            PakEntry::new("options_bg2", solid(320, 180)),
            PakEntry::new("options_preview", solid(320, 180)),
            PakEntry::new("hidden_entry", solid(320, 180)),
        ];
        for index in 0..extra_hidden {
            ui_entries.push(PakEntry::new(
                format!("hidden_extra_{index:02}"),
                solid(8, 8),
            ));
        }
        write_package(root, "ui/game.PAK", ui_entries);
        write_package(
            root,
            "legacy.PAK",
            vec![
                PakEntry::new("options_bg2", solid(320, 180)),
                PakEntry::new("options_bg", solid(320, 180)),
            ],
        );
    }

    fn synthetic_log(extra_hidden: usize) -> String {
        let mut log = String::new();
        log.push_str("Load game.PAK (4 files)\r\n");
        log.push_str("cImage::Open options_bg\r\n");
        log.push_str("cImage::Open game.PAK/options_bg\r\n");
        log.push_str("cImage::Open options_bg2\r\n");
        log.push_str("cImage::Open legacy.PAK/options_bg2\r\n");
        log.push_str("cImage::Open hidden_entry\r\n");
        log.push_str("cImage::Open game.PAK/hidden_entry\r\n");
        log.push_str("cImage::Open ghost_entry\r\n");
        log.push_str("cImage::Open game.PAK/ghost_entry\r\n");
        for index in 0..extra_hidden {
            log.push_str(&format!("cImage::Open hidden_extra_{index:02}\r\n"));
            log.push_str(&format!(
                "cImage::Open game.PAK/hidden_extra_{index:02}\r\n"
            ));
        }
        log
    }

    fn run_diff(tag: &str, extra_hidden: usize) -> ParityDiffReport {
        let root = temp_root(tag);
        write_fixture(&root, extra_hidden);
        let index = ResourceIndex::open(&root).expect("synthetic diff index");
        let resources = std::sync::Arc::new(std::sync::Mutex::new(index));
        let config = GlobalConfig::with_frame(640, 360);
        trace::enable_global();
        parity::enable_global_strict();
        let result = (|| -> Result<(), crate::LucaError> {
            let names = {
                let index = resources
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                trace::with_purpose("discovery", || config.select_ui_names(&index))
            };
            for flow in ["options", "select"] {
                parity::with_phase(flow, || {
                    parity::run_flow(flow, &root, &resources, None, &config, &names, 640, 360)
                })?;
            }
            Ok(())
        })();
        let trace_snapshot = trace::global_snapshot().expect("trace enabled");
        let bundle = parity::global_bundle();
        trace::disable_global();
        parity::disable_global();
        let log = startup_log::parse(synthetic_log(extra_hidden).as_bytes());
        let report = {
            let index = resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            diff(&log, &trace_snapshot, &index, bundle.report.violations)
        };
        let _ = fs::remove_dir_all(&root);
        result.expect("diff flows run");
        report
    }

    #[test]
    fn parity_diff_classifies_all_five_categories() {
        let _guard = global_guard();
        let report = run_diff("five", 0);
        assert_eq!(report.oracle, 4);
        assert_eq!(report.matched, 1);
        assert_eq!(report.not_requested.count, 1);
        assert_eq!(
            report.not_requested.entries,
            vec!["hidden_entry".to_string()]
        );
        assert_eq!(report.unexpected.count, 1);
        assert_eq!(
            report.unexpected.entries,
            vec!["options_preview".to_string()]
        );
        assert_eq!(report.missing_in_index.count, 1);
        assert_eq!(
            report.missing_in_index.entries,
            vec!["ghost_entry".to_string()]
        );
        assert_eq!(report.wrong_variant.count, 1);
        assert_eq!(
            report.wrong_variant.entries,
            vec!["options_bg2".to_string()]
        );
        assert!(report.violations > 0);
        assert_eq!(report.fallback_violations.count, report.violations);
        assert!(!report.fallback_violations.entries.is_empty());
        let line = report.summary_line();
        assert!(line.starts_with(
            "parity_diff_summary oracle=4 core=3 matched=1 not_requested=1 unexpected=1 missing_in_index=1 wrong_variant=1 violations="
        ));
        assert_eq!(line.split("digest=").nth(1).map(str::len), Some(16));
        assert!(report.render().contains("category oracle_requested_core_not_requested count=1"));
        assert!(report.render().contains("entry wrong_variant_or_package name=options_bg2"));
    }

    #[test]
    fn parity_diff_reports_both_missing_and_unexpected_requests() {
        let _guard = global_guard();
        let first = run_diff("antifault-a", 0);
        let second = run_diff("antifault-b", 0);
        assert!(first.not_requested.count > 0);
        assert!(first.unexpected.count > 0);
        assert!(!first.not_requested.entries.is_empty());
        assert!(!first.unexpected.entries.is_empty());
        assert_eq!(first.render(), second.render());
        assert_eq!(first.as_bytes(), second.as_bytes());
        assert_eq!(first.digest, second.digest);
    }

    #[test]
    fn parity_diff_caps_category_entries_and_is_deterministic() {
        let _guard = global_guard();
        let report = run_diff("cap", 40);
        assert_eq!(report.not_requested.count, 41);
        assert_eq!(report.not_requested.entries.len(), MAX_DIFF_ENTRIES);
        assert!(report.not_requested.entries.iter().all(|name| name.starts_with("hidden_")));
        assert_eq!(report.not_requested.entries[0], "hidden_entry");
        let again = run_diff("cap-again", 40);
        assert_eq!(report.render(), again.render());
        assert_eq!(report.digest, again.digest);
        assert_eq!(report.as_bytes(), again.as_bytes());
    }

    #[test]
    fn preload_ranges_expand_and_unresolved_logical_opens_are_ignored() {
        let _guard = global_guard();
        let root = temp_root("range");
        write_package(
            &root,
            "font/FONT.PAK",
            vec![
                PakEntry::new("info16", solid(8, 8)),
                PakEntry::new("info17", solid(8, 8)),
                PakEntry::new("info18", solid(8, 8)),
            ],
        );
        let index = ResourceIndex::open(&root).expect("range index");
        let log = startup_log::parse(
            b"PreLoad2 FONT.PAK/info16\xef\xbd\x9einfo18 10KB 3 files\r\n\
              cImage::Open 65001\r\n\
              cImage::Open PARTS/WINFRAME2\r\n",
        );
        let items = collect_oracle_requests(&log, &index);
        assert_eq!(items.len(), 3);
        let (bare, pairs) = index_presence(&index);
        for key in ["font/info16", "font/info17", "font/info18"] {
            let item = items.get(key).expect("expanded range entry");
            assert!(in_index(item, &bare, &pairs), "{key} resolves in the index");
        }
        assert!(!items.keys().any(|key| key.contains("65001")));
        assert!(!items.keys().any(|key| key.contains("winframe2")));

        let mismatched = startup_log::parse(
            b"PreLoad2 FONT.PAK/info16\xef\xbd\x9einfo18 10KB 2 files\r\n",
        );
        let kept = collect_oracle_requests(&mismatched, &index);
        assert_eq!(kept.len(), 1);
        let item = kept.values().next().expect("unexpanded range");
        assert!(!in_index(item, &bare, &pairs));
        let _ = fs::remove_dir_all(&root);
    }

    fn menu_sheet(rgba: [u8; 4]) -> Vec<u8> {
        let mut pixels = vec![[0u8; 4]; 320 * 40];
        for y in 8..20u16 {
            for range in [20..60u16, 130..175u16, 250..292u16] {
                for x in range {
                    pixels[y as usize * 320 + x as usize] = rgba;
                }
            }
        }
        cz0_pixels(320, 40, move |x, y| {
            pixels[y as usize * 320 + x as usize]
        })
    }

    #[test]
    fn title_font_options_resolution_matches_oracle_manifest() {
        use crate::config::TextConfig;
        use crate::exe::EngineProfile;
        use crate::fixtures::metrics_table;
        use crate::scene::canvas::Canvas;
        use crate::text::render::FontFace;
        use crate::ui::UiPack;

        let _guard = global_guard();
        let root = temp_root("oracle-resolution");
        write_package(
            &root,
            "image/skin.PAK",
            vec![
                PakEntry::new("title_bg_alpha", solid(640, 360)),
                PakEntry::new(
                    "title_bg_zebra",
                    cz0_pixels(640, 360, |_, _| [12, 34, 56, 255]),
                ),
                PakEntry::new("logo_small", solid(80, 32)),
                PakEntry::new(
                    "demo_logo1a",
                    cz0_pixels(240, 64, |_, _| [240, 240, 240, 255]),
                ),
                PakEntry::new(
                    "demo_logo1b",
                    cz0_pixels(236, 62, |_, _| [250, 250, 250, 255]),
                ),
                PakEntry::new("title_menu1", menu_sheet([240, 240, 248, 255])),
                PakEntry::new("title_menu1b", menu_sheet([40, 70, 130, 255])),
                PakEntry::new(
                    "title_menu1b_glow",
                    menu_sheet([255, 255, 255, 90]),
                ),
                PakEntry::new("options_bg", solid(320, 180)),
                PakEntry::new("options_tab", solid(320, 40)),
                PakEntry::new("options_tab_en", solid(320, 40)),
                PakEntry::new("options_tab2", solid(320, 40)),
                PakEntry::new("OPTIONS_PARTS_1280", solid(64, 32)),
                PakEntry::new("OPTIONS_PARTS_1920", solid(96, 48)),
                PakEntry::new("OPTIONS_PICT_PREVIEW_1920", solid(160, 40)),
                PakEntry::new("CHECK_1920", solid(24, 16)),
            ],
        );
        let table = metrics_table(16, &[[0, 17, 0]; 4], &[], &[]);
        let write_font_package = |relative: &str, entries: Vec<PakEntry>| {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().expect("parent")).expect("parent");
            let bytes = build_pak(&PakPlan {
                flags: 0x0103_0603,
                block_size: 256,
                id_start: 1,
                subdir: None,
                entries,
            });
            fs::write(path, bytes).expect("font package");
        };
        write_font_package(
            "aa_fontzc/FONTZC_GOTHIC.PAK",
            vec![
                PakEntry::new("info16", table.clone()),
                PakEntry::new(
                    "FONTZC_GOTHIC16",
                    cz0_pixels(34, 35, |_, _| [255, 0, 0, 0]),
                ),
            ],
        );
        write_font_package(
            "zz_font/FONT_GOTHIC.PAK",
            vec![
                PakEntry::new("info16", table),
                PakEntry::new(
                    "FONT_GOTHIC16",
                    cz0_pixels(51, 35, |_, _| [0, 0, 255, 255]),
                ),
            ],
        );
        let index = ResourceIndex::open(&root).expect("index");
        let word = |name: &str| index.image_word_of(name).expect("image word");
        let profile = EngineProfile::fixture_title_gallery_profile(
            &[
                word("title_bg_zebra"),
                word("title_bg_alpha"),
                word("logo_small"),
                word("demo_logo1a"),
                word("demo_logo1b"),
                word("title_menu1"),
                word("title_menu1b"),
                word("title_menu1b_glow"),
            ],
            &[],
            &["PARTS/OPTIONS_BG", "PARTS/OPTIONS_TAB", "PARTS/OPTIONS_TAB2"],
        );
        let config = GlobalConfig::with_frame(1920, 1080);
        let ui = UiPack::load_with_config(&index, &config, Some(&profile));

        let title = ui.title.as_ref().expect("title screen");
        assert_eq!(title.background_id, Some(word("title_bg_zebra")));
        assert_eq!(title.logo.as_ref().expect("logo").image.width, 240);
        assert_eq!(title.logo_glow.as_ref().expect("logo glow").image.width, 236);
        assert!(title.menu_selected.is_some());
        assert!(!title.menu.as_ref().expect("menu").selection_box);
        assert!(title.menu_glow.is_some());
        assert!(ui.body_font.is_some());

        let text = TextConfig::default();
        let native = FontFace::load_body_for_language(&index, &text, 1080, None, Some("ja"))
            .expect("native face");
        let variant = FontFace::load_body_for_language(&index, &text, 1080, None, Some("zc"))
            .expect("variant face");
        let mut native_canvas = Canvas::new(64, 64).expect("canvas");
        let mut variant_canvas = Canvas::new(64, 64).expect("canvas");
        native.draw_text(&mut native_canvas, "A", 4, 4, [255, 255, 255], 1.0);
        variant.draw_text(&mut variant_canvas, "A", 4, 4, [255, 255, 255], 1.0);
        assert!(native_canvas.has_visible_pixel());
        assert!(!variant_canvas.has_visible_pixel());

        let options = ui.options.summary(&config);
        assert!(options.contains("family=options"));
        assert!(options.contains("background=320x180"));
        assert!(options.contains("tabs=2"));
        assert!(options.contains("parts=96x48"));
        assert!(options.contains("preview=160x40"));
        assert!(options.contains("check=24x16"));
        assert!(options.contains("missing=false fallback=false"));

        let manifest = startup_log::parse(
            b"cImage::Open title_bg_zebra\r\n\
              cImage::Open skin.PAK/title_bg_zebra\r\n\
              cImage::Open 65001\r\n\
              cImage::Open PARTS/WINFRAME2\r\n\
              PreLoad2 FONT_GOTHIC.PAK/info16\xef\xbd\x9eFONT_GOTHIC16 2KB 2 files\r\n\
              cImage::Open demo_logo1a\r\n\
              cImage::Open skin.PAK/demo_logo1a\r\n",
        );
        let report = diff(&manifest, &trace::ResourceTrace::new(), &index, 0);
        assert_eq!(report.oracle, 4);
        assert_eq!(report.missing_in_index.count, 0);
        assert_eq!(report.fallback_violations.count, 0);
        let _ = fs::remove_dir_all(&root);
    }
}
