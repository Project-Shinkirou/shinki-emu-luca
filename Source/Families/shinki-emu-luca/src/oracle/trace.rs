//! Bounded resource request trace for oracle parity evidence.
//!
//! A trace records what the core asked for, why, where it came from and
//! whether the request hit an index entry, fell back to derived behaviour,
//! missed the index or was rejected. Recording is disabled by default so the
//! normal resource path does no allocation and keeps its existing behaviour.
//! When disabled the summary stays empty (all counts zero, digest zero).

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

/// Number of trace records retained by default.
pub const DEFAULT_TRACE_CAPACITY: usize = 65_536;
/// Longest logical request name or source label kept in a record.
const MAX_NAME_BYTES: usize = 256;
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const DIGEST_TAG: &[u8] = b"luca-resource-trace-v1\n";

/// Category of a recorded resource request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TraceKind {
    Image,
    Audio,
    Script,
    Movie,
    Entry,
    Font,
    Discovery,
}

impl TraceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Audio => "audio",
            Self::Script => "script",
            Self::Movie => "movie",
            Self::Entry => "entry",
            Self::Font => "font",
            Self::Discovery => "discovery",
        }
    }
}

/// Result of one resource request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TraceOutcome {
    QualifiedHit,
    BareHit,
    ByIdHit,
    EmptySlot,
    DerivedFallback,
    Missing,
    Rejected,
}

impl TraceOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::QualifiedHit => "qualified_hit",
            Self::BareHit => "bare_hit",
            Self::ByIdHit => "by_id_hit",
            Self::EmptySlot => "empty_slot",
            Self::DerivedFallback => "derived_fallback",
            Self::Missing => "missing",
            Self::Rejected => "rejected",
        }
    }
}

/// One recorded request. Names and sources are normalized to logical labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceEntry {
    pub purpose: String,
    pub kind: TraceKind,
    pub requested: String,
    pub outcome: TraceOutcome,
    pub source: Option<String>,
}

/// Counters plus deterministic digest of an entire request sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TraceSummary {
    pub requests: usize,
    pub hits: usize,
    pub fallbacks: usize,
    pub missing: usize,
    pub rejected: usize,
    pub dropped: usize,
    /// FNV-1a of the recorded request sequence; zero when tracing is off.
    pub digest: u64,
}

impl TraceSummary {
    pub fn digest_hex(&self) -> String {
        format!("{:016x}", self.digest)
    }

    /// Deterministic one-line summary consumed by probes and diagnostics.
    pub fn summary_line(&self) -> String {
        format!(
            "trace_summary requests={} hits={} fallbacks={} missing={} rejected={} dropped={} digest={}",
            self.requests,
            self.hits,
            self.fallbacks,
            self.missing,
            self.rejected,
            self.dropped,
            self.digest_hex()
        )
    }
}

/// Bounded trace buffer: oldest records are dropped first once full.
#[derive(Debug, Clone)]
pub struct ResourceTrace {
    capacity: usize,
    entries: VecDeque<TraceEntry>,
    summary: TraceSummary,
    digest: u64,
}

impl Default for ResourceTrace {
    fn default() -> Self {
        Self::new()
    }
}

impl ResourceTrace {
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_TRACE_CAPACITY)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        let mut digest = FNV_OFFSET;
        fnv_update(&mut digest, DIGEST_TAG);
        Self {
            capacity,
            entries: VecDeque::new(),
            summary: TraceSummary::default(),
            digest,
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> impl Iterator<Item = &TraceEntry> {
        self.entries.iter()
    }

    pub fn summary(&self) -> TraceSummary {
        TraceSummary {
            digest: self.digest,
            ..self.summary
        }
    }

    pub fn summary_line(&self) -> String {
        self.summary().summary_line()
    }

    /// Record one request, normalizing names before they reach the buffer.
    pub fn record(
        &mut self,
        purpose: &str,
        kind: TraceKind,
        requested: &str,
        outcome: TraceOutcome,
        source: Option<&str>,
    ) {
        let purpose = sanitize_label(purpose);
        let requested = sanitize_requested(requested);
        let source = source.map(sanitize_source);
        let entry = TraceEntry {
            purpose,
            kind,
            requested,
            outcome,
            source,
        };
        self.summary.requests = self.summary.requests.saturating_add(1);
        match outcome {
            TraceOutcome::QualifiedHit | TraceOutcome::BareHit | TraceOutcome::ByIdHit => {
                self.summary.hits = self.summary.hits.saturating_add(1);
            }
            TraceOutcome::DerivedFallback => {
                self.summary.fallbacks = self.summary.fallbacks.saturating_add(1);
            }
            TraceOutcome::Missing | TraceOutcome::EmptySlot => {
                self.summary.missing = self.summary.missing.saturating_add(1);
            }
            TraceOutcome::Rejected => {
                self.summary.rejected = self.summary.rejected.saturating_add(1);
            }
        }
        fnv_update(&mut self.digest, entry.purpose.as_bytes());
        fnv_update(&mut self.digest, &[0x1f]);
        fnv_update(&mut self.digest, entry.kind.as_str().as_bytes());
        fnv_update(&mut self.digest, &[0x1f]);
        fnv_update(&mut self.digest, entry.requested.as_bytes());
        fnv_update(&mut self.digest, &[0x1f]);
        fnv_update(&mut self.digest, entry.outcome.as_str().as_bytes());
        fnv_update(&mut self.digest, &[0x1f]);
        if let Some(source) = &entry.source {
            fnv_update(&mut self.digest, source.as_bytes());
        }
        fnv_update(&mut self.digest, b"\n");

        if self.capacity == 0 {
            self.summary.dropped = self.summary.dropped.saturating_add(1);
            return;
        }
        while self.entries.len() >= self.capacity {
            self.entries.pop_front();
            self.summary.dropped = self.summary.dropped.saturating_add(1);
        }
        self.entries.push_back(entry);
    }
}

fn fnv_update(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= u64::from(*byte);
        *hash = hash.wrapping_mul(FNV_PRIME);
    }
}

fn truncate_utf8(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

fn sanitize_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "<empty>".to_string();
    }
    truncate_utf8(trimmed, MAX_NAME_BYTES)
}

/// Keep only a logical entry name: never an absolute path, drive prefix or
/// parent traversal. A path-shaped request is reduced to its final name.
pub fn sanitize_requested(raw: &str) -> String {
    let normalized = raw.replace('\\', "/");
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return "<empty>".to_string();
    }
    let has_drive = trimmed.as_bytes().get(1) == Some(&b':');
    let path_like = trimmed.starts_with('/')
        || has_drive
        || trimmed.split('/').any(|part| part == "..");
    let logical = if path_like {
        trimmed
            .rsplit('/')
            .find(|part| !part.is_empty() && *part != "." && *part != "..")
            .unwrap_or("<empty>")
    } else {
        trimmed
    };
    truncate_utf8(logical, MAX_NAME_BYTES)
}

fn sanitize_source(raw: &str) -> String {
    let normalized = raw.replace('\\', "/");
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return "<empty>".to_string();
    }
    let has_drive = trimmed.as_bytes().get(1) == Some(&b':') && !trimmed.contains(":PAK:");
    let path_like = trimmed.starts_with('/')
        || trimmed.starts_with("//")
        || has_drive
        || trimmed.split('/').any(|part| part == "..");
    let logical = if path_like {
        trimmed
            .rsplit('/')
            .find(|part| !part.is_empty() && *part != "." && *part != "..")
            .unwrap_or("<empty>")
    } else {
        trimmed
    };
    truncate_utf8(logical, MAX_NAME_BYTES)
}

/// Whether a caller-supplied name is a plain logical name. Names that look
/// like host paths are still looked up unchanged but recorded as rejected
/// when the lookup misses.
pub fn is_logical_name(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let normalized = trimmed.replace('\\', "/");
    !(normalized.starts_with('/')
        || normalized.as_bytes().get(1) == Some(&b':')
        || normalized.split('/').any(|part| part == ".."))
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static GLOBAL: OnceLock<Mutex<ResourceTrace>> = OnceLock::new();

// Unit tests run in parallel threads of one process; only the thread that
// enabled the global trace should observe and extend it there.
#[cfg(test)]
thread_local! {
    static TEST_THREAD_ENABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn set_test_thread_enabled(enabled: bool) {
    TEST_THREAD_ENABLED.with(|flag| flag.set(enabled));
}

fn global_lock() -> &'static Mutex<ResourceTrace> {
    GLOBAL.get_or_init(|| Mutex::new(ResourceTrace::new()))
}

/// Enable the process-wide trace with the default bounded capacity.
pub fn enable_global() {
    enable_global_with_capacity(DEFAULT_TRACE_CAPACITY);
}

/// Enable the process-wide trace, resetting earlier records.
pub fn enable_global_with_capacity(capacity: usize) {
    let mut trace = global_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *trace = ResourceTrace::with_capacity(capacity);
    ENABLED.store(true, Ordering::Release);
    #[cfg(test)]
    set_test_thread_enabled(true);
}

/// Disable the process-wide trace; later requests are not recorded.
pub fn disable_global() {
    ENABLED.store(false, Ordering::Release);
    #[cfg(test)]
    set_test_thread_enabled(false);
}

pub fn global_enabled() -> bool {
    let enabled = ENABLED.load(Ordering::Relaxed);
    #[cfg(test)]
    {
        enabled && TEST_THREAD_ENABLED.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        enabled
    }
}

/// Snapshot of the process-wide trace, or an empty summary when disabled.
pub fn global_summary() -> TraceSummary {
    if !global_enabled() {
        return TraceSummary::default();
    }
    global_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .summary()
}

pub fn global_summary_line() -> String {
    global_summary().summary_line()
}

/// Snapshot of the retained records while the trace is enabled.
pub fn global_snapshot() -> Option<ResourceTrace> {
    if !global_enabled() {
        return None;
    }
    Some(
        global_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone(),
    )
}

/// Record one request into the process-wide trace when it is enabled.
pub fn record(
    purpose: &str,
    kind: TraceKind,
    requested: &str,
    outcome: TraceOutcome,
    source: Option<&str>,
) {
    if !global_enabled() {
        return;
    }
    global_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .record(purpose, kind, requested, outcome, source);
    crate::oracle::parity::record_trace_request(purpose, kind, requested, outcome);
}

pub fn record_missing(purpose: &'static str, kind: TraceKind, requested: &str) {
    record(purpose, kind, requested, TraceOutcome::Missing, None);
}

pub fn record_fallback(purpose: &'static str, kind: TraceKind, requested: &str) {
    record(purpose, kind, requested, TraceOutcome::DerivedFallback, None);
}

thread_local! {
    static PURPOSE_STACK: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
}

struct PurposeGuard;

impl Drop for PurposeGuard {
    fn drop(&mut self) {
        PURPOSE_STACK.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}

/// Run a closure with the given purpose label on the current thread.
pub fn with_purpose<R>(purpose: &'static str, body: impl FnOnce() -> R) -> R {
    PURPOSE_STACK.with(|stack| stack.borrow_mut().push(purpose));
    let _guard = PurposeGuard;
    body()
}

/// Purpose label of the innermost active scope, or `resource`.
pub fn current_purpose() -> &'static str {
    PURPOSE_STACK.with(|stack| {
        stack
            .borrow()
            .last()
            .copied()
            .unwrap_or("resource")
    })
}

/// Record a request under the current purpose scope.
pub fn record_in_purpose(
    kind: TraceKind,
    requested: &str,
    outcome: TraceOutcome,
    source: Option<&str>,
) {
    if !global_enabled() {
        return;
    }
    record(current_purpose(), kind, requested, outcome, source);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn global_guard() -> std::sync::MutexGuard<'static, ()> {
        crate::oracle::GLOBAL_ORACLE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn trace_with(capacity: usize) -> ResourceTrace {
        let mut trace = ResourceTrace::with_capacity(capacity);
        trace.record(
            "boot",
            TraceKind::Image,
            "skin/logo",
            TraceOutcome::QualifiedHit,
            Some("disk:skin/shared.PAK"),
        );
        trace.record(
            "title",
            TraceKind::Image,
            "title_bg",
            TraceOutcome::BareHit,
            Some("disk:skin/shared.PAK"),
        );
        trace.record(
            "script",
            TraceKind::Image,
            "id:17",
            TraceOutcome::ByIdHit,
            Some("disk:image/cg.PAK"),
        );
        trace.record(
            "gallery",
            TraceKind::Image,
            "cg/blank",
            TraceOutcome::EmptySlot,
            Some("disk:image/cg.PAK"),
        );
        trace.record(
            "hud",
            TraceKind::Discovery,
            "hud:geometry",
            TraceOutcome::DerivedFallback,
            None,
        );
        trace.record(
            "options",
            TraceKind::Entry,
            "missing_entry",
            TraceOutcome::Missing,
            None,
        );
        trace.record(
            "script",
            TraceKind::Script,
            "broken",
            TraceOutcome::Rejected,
            Some("disk:script/SCRIPT.PAK"),
        );
        trace
    }

    #[test]
    fn resource_trace_records_fallback_and_missing_without_unbounded_growth() {
        let trace = trace_with(4);
        let summary = trace.summary();
        assert_eq!(summary.requests, 7);
        assert_eq!(summary.hits, 3);
        assert_eq!(summary.fallbacks, 1);
        assert_eq!(summary.missing, 2, "empty_slot and missing both count as missing");
        assert_eq!(summary.rejected, 1);
        assert_eq!(summary.dropped, 3);
        assert_eq!(trace.len(), 4);
        assert!(trace.entries().any(|entry| entry.outcome == TraceOutcome::DerivedFallback));
        assert!(trace.entries().any(|entry| entry.outcome == TraceOutcome::Missing));
        assert!(trace.entries().any(|entry| entry.outcome == TraceOutcome::Rejected));
        let line = trace.summary_line();
        assert!(line.starts_with("trace_summary requests=7 hits=3 fallbacks=1 missing=2 rejected=1 dropped=3 digest="));
        assert_eq!(line.split("digest=").nth(1).map(str::len), Some(16));
    }

    #[test]
    fn resource_trace_summary_is_deterministic_and_has_no_absolute_paths() {
        let first = trace_with(DEFAULT_TRACE_CAPACITY);
        let second = trace_with(DEFAULT_TRACE_CAPACITY);
        assert_eq!(first.summary_line(), second.summary_line());
        assert_eq!(first.summary(), second.summary());

        let mut hostile = ResourceTrace::new();
        let drive_path = format!("{}{}", "C:", "\\Games\\Some Work\\files\\image\\UI.PAK");
        let network_path = format!("{}{}", "\\\\server\\share", "\\image\\UI.PAK");
        hostile.record(
            "discovery",
            TraceKind::Image,
            &drive_path,
            TraceOutcome::Missing,
            Some(&network_path),
        );
        hostile.record(
            "discovery",
            TraceKind::Image,
            "../../secret/entry",
            TraceOutcome::Rejected,
            Some("/abs/package.PAK"),
        );
        for entry in hostile.entries() {
            assert!(!entry.requested.contains('/') && !entry.requested.contains('\\'));
            assert!(!entry.requested.contains(':'));
            let source = entry.source.clone().unwrap_or_default();
            assert!(!source.starts_with('/') && !source.contains('\\') && !source.contains("C:"));
        }
        assert_eq!(
            hostile.entries().next().map(|entry| entry.requested.as_str()),
            Some("UI.PAK")
        );
        // Same logical sequence yields the same digest and dropped count.
        let mut left = ResourceTrace::with_capacity(2);
        let mut right = ResourceTrace::with_capacity(2);
        for trace in [&mut left, &mut right] {
            trace.record("boot", TraceKind::Image, "a", TraceOutcome::BareHit, None);
            trace.record("boot", TraceKind::Image, "b", TraceOutcome::Missing, None);
            trace.record("boot", TraceKind::Image, "c", TraceOutcome::DerivedFallback, None);
        }
        assert_eq!(left.summary_line(), right.summary_line());
        assert_eq!(left.summary().dropped, 1);
        assert_eq!(left.len(), 2);
    }

    #[test]
    fn disabled_global_trace_has_empty_summary() {
        let _guard = global_guard();
        disable_global();
        assert!(!global_enabled());
        assert_eq!(global_summary(), TraceSummary::default());
        assert!(global_summary_line().contains("requests=0"));
        assert!(global_summary_line().ends_with("digest=0000000000000000"));
    }

    #[test]
    fn resource_index_and_ui_discovery_are_traced_on_synthetic_fixture() {
        let _guard = global_guard();
        use crate::fixtures::{PakEntry, PakPlan, build_pak, cz0_pixels};
        use crate::profile::ResourceIndex;

        let root = std::env::temp_dir().join(format!(
            "luca-trace-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |value| value.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("image")).expect("temp root");
        let pak = build_pak(&PakPlan {
            flags: 0x0103_0603,
            block_size: 256,
            id_start: 10,
            subdir: None,
            entries: vec![
                PakEntry::new("t102hero", cz0_pixels(16, 16, |_, _| [10, 20, 30, 255])),
                PakEntry::new("t102blank", Vec::new()),
                PakEntry::new("t102note", vec![1, 2, 3]),
            ],
        });
        std::fs::write(root.join("image").join("UI.PAK"), pak).expect("package");
        let index = ResourceIndex::open(&root).expect("synthetic index");

        enable_global();
        with_purpose("t102", || {
            let _ = index.image("image/UI/t102hero");
            let _ = index.image("t102hero");
            let _ = index.image_by_id(10);
            let _ = index.image_by_id(11);
            let _ = index.image_by_id(99);
            let _ = index.image("t102absent");
            let _ = index.image("t102note");
            let _ = index.image("/abs/t102hero");
        });
        let config = crate::config::GlobalConfig::with_frame(320, 180);
        let _ = crate::ui::UiPack::load_with_config(&index, &config, None);
        let summary = global_summary();
        let snapshot = global_snapshot().expect("enabled trace has records");
        disable_global();

        assert_eq!(snapshot.capacity(), DEFAULT_TRACE_CAPACITY);
        assert!(snapshot.len() <= snapshot.capacity());
        let mut outcomes = std::collections::HashSet::new();
        for entry in snapshot.entries() {
            if entry.purpose == "t102" {
                outcomes.insert(entry.outcome);
            }
            let requested = entry.requested.clone();
            assert!(!requested.starts_with('/'));
            assert!(!requested.contains('\\'));
            assert!(!requested.contains(".."));
        }
        assert!(outcomes.contains(&TraceOutcome::QualifiedHit));
        assert!(outcomes.contains(&TraceOutcome::BareHit));
        assert!(outcomes.contains(&TraceOutcome::ByIdHit));
        assert!(outcomes.contains(&TraceOutcome::EmptySlot));
        assert!(outcomes.contains(&TraceOutcome::Missing));
        assert!(outcomes.contains(&TraceOutcome::Rejected));
        assert!(
            snapshot
                .entries()
                .any(|entry| entry.outcome == TraceOutcome::DerivedFallback)
        );
        assert!(summary.fallbacks >= 1);
        assert!(summary.missing >= 2);
        assert!(summary.rejected >= 2);
        let _ = std::fs::remove_dir_all(&root);
    }
}
