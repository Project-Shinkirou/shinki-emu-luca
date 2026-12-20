//! Strict parity policy on top of the resource request trace.
//!
//! In strict mode every missing resource, derived fallback, configuration
//! fallback or script miss recorded by the trace becomes a parity violation.
//! Violations keep only the phase, purpose, category and a hash of the
//! logical request name, never host paths or resource contents. Non-strict
//! mode records counts in the trace only and never produces violations.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use shinki_emu_abi as abi;

use crate::audio::output::AudioDevice;
use crate::config::GlobalConfig;
use crate::error::LucaError;
use crate::exe::EngineProfile;
use crate::oracle::trace::{self, TraceEntry, TraceKind, TraceOutcome, TraceSummary};
use crate::profile::{AudioWordKind, ResourceIndex};
use crate::scene::canvas::Canvas;
use crate::scene::capture::frame_hash;
use crate::session::{RuntimePhase, RuntimeWait, Session};
use crate::vm::exec::Clock;

/// Most violations retained in a bundle; counters and categories keep counting.
pub const MAX_PARITY_VIOLATIONS: usize = 65_536;
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const REPORT_DIGEST_TAG: &[u8] = b"luca-parity-report-v1\n";
const DETAIL_DIGEST_TAG: &[u8] = b"luca-parity-violation-v1\n";
const MAX_TOKEN_BYTES: usize = 48;

/// Exit code of the parity probe when no violation was recorded.
pub const PARITY_EXIT_OK: u8 = 0;
/// Exit code of the parity probe when at least one violation was recorded.
pub const PARITY_EXIT_VIOLATION: u8 = 3;

/// Strictness selection for parity recording. Strict is always opt-in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParityPolicy {
    strict: bool,
}

impl Default for ParityPolicy {
    fn default() -> Self {
        Self::permissive()
    }
}

impl ParityPolicy {
    pub const fn strict() -> Self {
        Self { strict: true }
    }

    pub const fn permissive() -> Self {
        Self { strict: false }
    }

    /// Strict when `SHINKI_LUCA_PARITY_STRICT` is a truthy value.
    pub fn from_env() -> Self {
        let enabled = std::env::var("SHINKI_LUCA_PARITY_STRICT")
            .ok()
            .is_some_and(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "on" | "yes"
                )
            });
        if enabled {
            Self::strict()
        } else {
            Self::permissive()
        }
    }

    pub const fn is_strict(self) -> bool {
        self.strict
    }

    /// Convert a traced request into a violation when strict mode applies.
    pub fn violation_for_trace(&self, entry: &TraceEntry) -> Option<ParityViolation> {
        if !self.strict {
            return None;
        }
        violation_for_request(
            &current_phase(),
            &entry.purpose,
            entry.kind,
            &entry.requested,
            entry.outcome,
        )
    }
}

/// One strict-mode gate failure. `detail_hash` hashes the logical request
/// name so the report never carries host paths or resource contents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParityViolation {
    pub phase: String,
    pub purpose: String,
    pub category: String,
    pub detail_hash: String,
}

impl ParityViolation {
    fn new(phase: &str, purpose: &str, category: String, detail: &str) -> Self {
        Self {
            phase: sanitize_token(phase, "trace"),
            purpose: sanitize_token(purpose, "resource"),
            detail_hash: detail_hash(&category, detail),
            category,
        }
    }
}

/// Deterministic summary of a parity run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParityReport {
    pub requests: usize,
    pub violations: usize,
    pub categories: BTreeMap<String, usize>,
    pub digest: u64,
}

impl ParityReport {
    pub fn digest_hex(&self) -> String {
        format!("{:016x}", self.digest)
    }

    pub fn categories_line(&self) -> String {
        let parts: Vec<String> = self
            .categories
            .iter()
            .map(|(category, count)| format!("{category}={count}"))
            .collect();
        parts.join(",")
    }

    pub fn summary_line(&self) -> String {
        format!(
            "parity_report requests={} violations={} categories={} digest={}",
            self.requests,
            self.violations,
            self.categories_line(),
            self.digest_hex()
        )
    }

    pub fn exit_code(&self) -> u8 {
        if self.violations == 0 {
            PARITY_EXIT_OK
        } else {
            PARITY_EXIT_VIOLATION
        }
    }
}

/// Trace summary plus violations and report of one run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParityBundle {
    pub trace: TraceSummary,
    pub violations: Vec<ParityViolation>,
    pub report: ParityReport,
}

impl ParityBundle {
    pub fn exit_code(&self) -> u8 {
        self.report.exit_code()
    }

    /// Deterministic text bundle; identical inputs render identical bytes.
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str(&self.trace.summary_line());
        out.push('\n');
        out.push_str(&self.report.summary_line());
        out.push('\n');
        for violation in &self.violations {
            out.push_str(&format!(
                "violation phase={} purpose={} category={} detail_hash={}\n",
                violation.phase,
                violation.purpose,
                violation.category,
                violation.detail_hash
            ));
        }
        out
    }

    pub fn as_bytes(&self) -> Vec<u8> {
        self.render().into_bytes()
    }
}

struct ViolationLog {
    entries: Vec<ParityViolation>,
    total: usize,
    categories: BTreeMap<String, usize>,
}

impl ViolationLog {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            total: 0,
            categories: BTreeMap::new(),
        }
    }
}

static STRICT: AtomicBool = AtomicBool::new(false);
static LOG: OnceLock<Mutex<ViolationLog>> = OnceLock::new();

fn global_lock() -> &'static Mutex<ViolationLog> {
    LOG.get_or_init(|| Mutex::new(ViolationLog::new()))
}

/// Enable strict parity recording for the process and reset earlier state.
/// Trace recording is enabled too because strict mode builds on the trace.
pub fn enable_global_strict() {
    if !trace::global_enabled() {
        trace::enable_global();
    }
    let mut log = global_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *log = ViolationLog::new();
    STRICT.store(true, Ordering::Release);
}

/// Disable strict parity recording; later requests are not violations.
pub fn disable_global() {
    STRICT.store(false, Ordering::Release);
}

/// Enable strict parity recording when the environment selects strict mode.
pub fn enable_global_from_env() -> bool {
    if ParityPolicy::from_env().is_strict() {
        enable_global_strict();
        true
    } else {
        false
    }
}

pub fn strict_enabled() -> bool {
    STRICT.load(Ordering::Relaxed)
}

fn push_violation(violation: ParityViolation) {
    let mut log = global_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    log.total = log.total.saturating_add(1);
    *log.categories.entry(violation.category.clone()).or_insert(0) += 1;
    if log.entries.len() < MAX_PARITY_VIOLATIONS {
        log.entries.push(violation);
    }
}

/// Record a traced request as a violation when strict mode is active.
pub fn record_trace_request(
    purpose: &str,
    kind: TraceKind,
    requested: &str,
    outcome: TraceOutcome,
) {
    if !strict_enabled() {
        return;
    }
    if let Some(violation) = violation_for_request(
        &current_phase(),
        purpose,
        kind,
        &trace::sanitize_requested(requested),
        outcome,
    ) {
        push_violation(violation);
    }
}

/// Record an explicit violation outside trace recording (e.g. script
/// fallbacks). `detail` is hashed and never stored in clear text.
pub fn record_violation(purpose: &str, category: &str, detail: &str) {
    if !strict_enabled() {
        return;
    }
    let category = sanitize_token(category, "fallback");
    let violation = ParityViolation::new(&current_phase(), purpose, category, detail);
    push_violation(violation);
}

pub fn global_violation_count() -> usize {
    if !strict_enabled() {
        return 0;
    }
    global_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .total
}

pub fn global_categories() -> BTreeMap<String, usize> {
    if !strict_enabled() {
        return BTreeMap::new();
    }
    global_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .categories
        .clone()
}

/// Deterministic bundle of the current trace summary and strict violations.
pub fn global_bundle() -> ParityBundle {
    let trace_summary = trace::global_summary();
    let (violations, total, categories) = if strict_enabled() {
        let log = global_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (log.entries.clone(), log.total, log.categories.clone())
    } else {
        (Vec::new(), 0, BTreeMap::new())
    };
    let report = build_report(&trace_summary, &violations, total, categories);
    ParityBundle {
        trace: trace_summary,
        violations,
        report,
    }
}

fn build_report(
    trace_summary: &TraceSummary,
    violations: &[ParityViolation],
    total: usize,
    categories: BTreeMap<String, usize>,
) -> ParityReport {
    let mut digest = FNV_OFFSET;
    fnv_update(&mut digest, REPORT_DIGEST_TAG);
    fnv_update(&mut digest, trace_summary.summary_line().as_bytes());
    fnv_update(&mut digest, b"\n");
    fnv_update(&mut digest, total.to_string().as_bytes());
    fnv_update(&mut digest, b"\n");
    for violation in violations {
        for part in [
            violation.phase.as_str(),
            violation.purpose.as_str(),
            violation.category.as_str(),
            violation.detail_hash.as_str(),
        ] {
            fnv_update(&mut digest, part.as_bytes());
            fnv_update(&mut digest, &[0x1f]);
        }
        fnv_update(&mut digest, b"\n");
    }
    ParityReport {
        requests: trace_summary.requests,
        violations: total,
        categories,
        digest,
    }
}

fn violation_for_request(
    phase: &str,
    purpose: &str,
    kind: TraceKind,
    requested: &str,
    outcome: TraceOutcome,
) -> Option<ParityViolation> {
    let prefix = match outcome {
        TraceOutcome::Missing | TraceOutcome::EmptySlot => "missing",
        TraceOutcome::DerivedFallback => "fallback",
        TraceOutcome::QualifiedHit
        | TraceOutcome::BareHit
        | TraceOutcome::ByIdHit
        | TraceOutcome::Rejected => return None,
    };
    let category = format!("{prefix}_{}", sanitize_token(purpose, "resource"));
    let detail = format!(
        "{}:{}:{}",
        kind.as_str(),
        outcome.as_str(),
        trace::sanitize_requested(requested)
    );
    Some(ParityViolation::new(phase, purpose, category, &detail))
}

fn detail_hash(category: &str, detail: &str) -> String {
    let mut digest = FNV_OFFSET;
    fnv_update(&mut digest, DETAIL_DIGEST_TAG);
    fnv_update(&mut digest, category.as_bytes());
    fnv_update(&mut digest, &[0x1f]);
    fnv_update(&mut digest, detail.as_bytes());
    format!("{digest:016x}")
}

fn fnv_update(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= u64::from(*byte);
        *hash = hash.wrapping_mul(FNV_PRIME);
    }
}

fn sanitize_token(raw: &str, fallback: &str) -> String {
    let mut out = String::new();
    for ch in raw.trim().chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || lower == '_' {
            out.push(lower);
        } else {
            out.push('_');
        }
        if out.len() >= MAX_TOKEN_BYTES {
            break;
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

thread_local! {
    static PHASE_STACK: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

struct PhaseGuard;

impl Drop for PhaseGuard {
    fn drop(&mut self) {
        PHASE_STACK.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}

/// Run a closure with the current phase label (e.g. the probe flow name).
pub fn with_phase<R>(phase: &str, body: impl FnOnce() -> R) -> R {
    PHASE_STACK.with(|stack| {
        stack
            .borrow_mut()
            .push(sanitize_token(phase, "trace"))
    });
    let _guard = PhaseGuard;
    body()
}

pub fn current_phase() -> String {
    PHASE_STACK.with(|stack| {
        stack
            .borrow()
            .last()
            .cloned()
            .unwrap_or_else(|| "trace".to_string())
    })
}

/// Run one discovery or session flow for trace/parity probes under the
/// matching purpose scopes. Kept here so probes and library tests share the
/// same flow logic.
#[allow(clippy::too_many_arguments)]
pub fn run_flow(
    flow: &str,
    root: &Path,
    resources: &Arc<Mutex<ResourceIndex>>,
    engine: Option<&EngineProfile>,
    config: &GlobalConfig,
    names: &[String],
    width: u32,
    height: u32,
) -> Result<(), LucaError> {
    if matches!(flow, "start" | "message") {
        return run_session_flow(flow, root, resources, engine);
    }
    let index_guard = resources
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let index = &*index_guard;
    match flow {
        "boot" | "logo" => {
            let purpose: &'static str = if flow == "boot" { "boot" } else { "logo" };
            let plan = trace::with_purpose(purpose, || {
                crate::ui::boot_logo::discover_with_names(index, names, engine, width, height)
            });
            crate::ui::trace_boot_diagnostics(purpose, &plan.diagnostics);
        }
        "title" | "background" => {
            let purpose: &'static str = if flow == "title" {
                "title"
            } else {
                "background"
            };
            let discovery = trace::with_purpose(purpose, || {
                crate::ui::title::discover_with_names_layout(
                    index,
                    names,
                    width,
                    height,
                    engine,
                    &config.layout,
                )
            });
            crate::ui::trace_title_diagnostics(purpose, &discovery.diagnostics);
        }
        "menu" => {
            let plan = trace::with_purpose("menu", || {
                crate::ui::message_win::discover_with_names(index, names, config, engine)
            });
            crate::ui::trace_menu_diagnostics("menu", &plan.diagnostics);
        }
        "hud" => {
            let plan = trace::with_purpose("hud", || {
                crate::ui::hud::discover_with_names(index, names, config, engine)
            });
            crate::ui::trace_hud_diagnostics("hud", &plan.diagnostics);
        }
        "select" => {
            let plan = trace::with_purpose("select", || {
                crate::ui::select::discover_with_names(index, names, config, engine)
            });
            crate::ui::trace_select_diagnostics("select", &plan.diagnostics);
        }
        "backlog" => {
            let plan = trace::with_purpose("backlog", || {
                crate::ui::backlog::discover_with_names(index, names, config, engine)
            });
            crate::ui::trace_backlog_diagnostics("backlog", &plan.diagnostics);
        }
        "options" => {
            let plan = trace::with_purpose("options", || {
                crate::ui::options::discover_with_names(index, names, config, engine)
            });
            crate::ui::trace_options_diagnostics("options", &plan.diagnostics);
        }
        "save_load" => {
            let plan = trace::with_purpose("save_load", || {
                crate::ui::save_load::discover_with_names(index, names, config, engine)
            });
            crate::ui::trace_save_load_diagnostics("save_load", &plan.diagnostics);
            let declared = crate::save::Directories {
                save_directory: root.join("savedata"),
                cache_directory: None,
                data_directory: None,
            };
            let environment = std::env::var_os(crate::save::NATIVE_SAVEDATA_ENV);
            let root_plan = crate::save::resolve_save_roots(
                &declared,
                &config.save_root,
                environment.as_deref(),
                None,
                &crate::save::NativeSaveRootRules::default(),
            );
            let _ = crate::save::manager::summarize_save_roots(&root_plan, Some(&plan), config);
        }
        "gallery" => {
            let plan = trace::with_purpose("gallery", || {
                crate::ui::gallery::discover_with_names(index, names, config, engine)
            });
            crate::ui::trace_gallery_diagnostics("gallery", &plan.diagnostics);
        }
        "voice_music" => {
            let plan = trace::with_purpose("voice_music", || {
                crate::ui::voice_music::discover_with_names(index, names, config, engine)
            });
            crate::ui::trace_voice_music_diagnostics("voice_music", &plan);
        }
        "system_menu" => {
            let plan = trace::with_purpose("system_menu", || {
                crate::ui::system_menu::discover_with_names(index, names, config, engine)
            });
            crate::ui::trace_system_menu_diagnostics("system_menu", &plan.diagnostics);
        }
        "font" => {
            let _ = trace::with_purpose("font", || config.body_font(index));
        }
        "audio" => {
            let words = trace::with_purpose("audio", || {
                let mut words = index.audio_words_of_kind(AudioWordKind::Music);
                words.extend(index.audio_words_of_kind(AudioWordKind::Se));
                words
            });
            trace::with_purpose("audio", || {
                for word in words.iter().take(4) {
                    let _ = index.audio_bytes_of_word(word.word);
                }
            });
        }
        "script" => {
            let packages = crate::discovery::discover_script_packages(root);
            let mut sampled = 0usize;
            trace::with_purpose("script", || {
                for (package, entry) in index.package_entries() {
                    if sampled >= 4 {
                        break;
                    }
                    let lower = package.to_ascii_lowercase();
                    let is_script = packages.iter().any(|found| {
                        lower.ends_with(&found.label.to_ascii_lowercase())
                            || lower.contains(&found.label.to_ascii_lowercase())
                    });
                    if !is_script {
                        continue;
                    }
                    let qualified = format!("{package}/{entry}");
                    let _ = index.script(&qualified);
                    sampled += 1;
                }
            });
        }
        "discovery" => {
            let _ = trace::with_purpose("discovery", || {
                GlobalConfig::engine_defaults(engine, index)
            });
            let _ = trace::with_purpose("discovery", || config.select_ui_names(index));
        }
        other => {
            return Err(LucaError::Invalid(format!("unsupported flow '{other}'")));
        }
    }
    Ok(())
}

const FLOW_SESSION_EPOCH: u64 = 1;
const FLOW_FRAME_MICROS: u64 = 16_667;
const FLOW_TITLE_STEP_MICROS: u64 = 100_000;
const MAX_FRONTEND_FRAMES: usize = 600;
const MAX_MESSAGE_FRAMES: usize = 4096;
const START_PROGRESS_FRAMES: usize = 8;

/// Deterministic progress summary of one session flow run.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FlowProgress {
    frames: usize,
    records: usize,
    digest: u64,
}

struct FlowClock(Arc<AtomicU64>);

impl Clock for FlowClock {
    fn now_micros(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
}

struct FlowDriver {
    clock: Arc<AtomicU64>,
    now: u64,
    frames: usize,
    digest: u64,
}

impl FlowDriver {
    fn new(clock: Arc<AtomicU64>) -> Self {
        Self {
            clock,
            now: 0,
            frames: 0,
            digest: FNV_OFFSET,
        }
    }

    fn tick_at(&mut self, session: &Session, target: u64) -> Result<(), LucaError> {
        self.now = target.max(self.now.saturating_add(1));
        self.clock.store(self.now, Ordering::Release);
        let surface = session
            .frame(abi::FrameIdentity::default())
            .map_err(|_| LucaError::Invalid("session flow frame failed".to_string()))?;
        let width = surface.info.raster.width;
        let height = surface.info.raster.height;
        let lease = unsafe { abi::CpuFrame::adopt(surface, FLOW_SESSION_EPOCH) }
            .map_err(|_| LucaError::Invalid("session flow frame lease rejected".to_string()))?;
        let canvas = Canvas {
            width,
            height,
            pixels: lease.pixels().to_vec(),
        };
        drop(lease);
        session.release_frame();
        let hash = frame_hash(&canvas);
        self.frames += 1;
        for byte in hash.to_le_bytes() {
            self.digest ^= u64::from(byte);
            self.digest = self.digest.wrapping_mul(FNV_PRIME);
        }
        Ok(())
    }

    fn press(&self, session: &Session, key: &'static str) -> Result<(), LucaError> {
        let event = abi::InputEvent {
            kind: abi::INPUT_KEY,
            pressed: 1,
            repeat: 0,
            button: 0,
            physical_key: abi::Bytes::from_static(key.as_bytes()),
            logical_key: abi::Bytes::from_static(key.as_bytes()),
            x: 0.0,
            y: 0.0,
            displayed: abi::FrameIdentity::default(),
            window: abi::WindowState {
                drawable_width: 1920,
                drawable_height: 1080,
                scale_factor: 1.0,
                focused: 1,
                suspended: 0,
            },
        };
        session
            .input(&[event])
            .map_err(|_| LucaError::Invalid("session flow input was rejected".to_string()))
    }

    fn wait_target(&self, diagnostics: &crate::session::RuntimeDiagnostics) -> u64 {
        let next = self.now.saturating_add(FLOW_FRAME_MICROS);
        diagnostics
            .outcomes
            .last_wait_until_micros
            .filter(|until| *until > next)
            .unwrap_or(next)
            .max(self.now.saturating_add(FLOW_FRAME_MICROS))
    }
}

fn run_session_flow(
    flow: &str,
    root: &Path,
    resources: &Arc<Mutex<ResourceIndex>>,
    engine: Option<&EngineProfile>,
) -> Result<(), LucaError> {
    let profile = crate::discovery::resolve_script_profile(engine, root);
    let boot = crate::discovery::discover_boot_script(root, &profile)
        .script
        .ok_or_else(|| {
            LucaError::Invalid("no boot script discovered for session flow".to_string())
        })?;
    let clock = Arc::new(AtomicU64::new(0));
    let session = Session::with_clock_and_audio(
        FLOW_SESSION_EPOCH,
        FlowClock(Arc::clone(&clock)),
        AudioDevice::Null,
    );
    trace::with_purpose("discovery", || {
        session.attach_boot_script_with_engine(Arc::clone(resources), boot, profile, engine);
    });
    let mut driver = FlowDriver::new(clock);
    let result = drive_session_flow(flow, &session, &mut driver);
    let _ = session.close();
    result.map(|_| ())
}

fn drive_session_flow(
    flow: &str,
    session: &Session,
    driver: &mut FlowDriver,
) -> Result<FlowProgress, LucaError> {
    let mut diagnostics = session.diagnostics();
    if diagnostics.phase == RuntimePhase::Boot {
        driver.tick_at(session, driver.now.saturating_add(FLOW_FRAME_MICROS))?;
        diagnostics = session.diagnostics();
        let mut frontend_frames = 0usize;
        while diagnostics.phase == RuntimePhase::Boot {
            if frontend_frames >= MAX_FRONTEND_FRAMES {
                return Err(LucaError::Invalid(
                    "boot flow did not finish within the frame bound".to_string(),
                ));
            }
            frontend_frames += 1;
            driver.press(session, "Enter")?;
            driver.tick_at(session, driver.now.saturating_add(FLOW_FRAME_MICROS))?;
            diagnostics = session.diagnostics();
        }
    }
    if diagnostics.phase == RuntimePhase::Title {
        driver.press(session, "Enter")?;
        let mut frontend_frames = 0usize;
        while diagnostics.phase == RuntimePhase::Title && !diagnostics.script_done {
            if frontend_frames >= MAX_FRONTEND_FRAMES {
                return Err(LucaError::Invalid(
                    "title flow did not hand over to the scenario".to_string(),
                ));
            }
            frontend_frames += 1;
            driver.tick_at(session, driver.now.saturating_add(FLOW_TITLE_STEP_MICROS))?;
            diagnostics = session.diagnostics();
        }
    }
    if diagnostics.phase != RuntimePhase::Scenario {
        return Err(LucaError::Invalid(format!(
            "flow '{flow}' did not reach the scenario"
        )));
    }
    if flow == "start" {
        for _ in 0..START_PROGRESS_FRAMES {
            let target = driver.wait_target(&diagnostics);
            driver.tick_at(session, target)?;
            diagnostics = session.diagnostics();
            if diagnostics.records > 0 || diagnostics.script_done {
                break;
            }
        }
        if diagnostics.records == 0 {
            return Err(LucaError::Invalid(
                "start flow made no VM progress".to_string(),
            ));
        }
    } else {
        let mut steps = 0usize;
        while !(diagnostics.waiting == RuntimeWait::Message && diagnostics.message_visible) {
            if diagnostics.script_done {
                return Err(LucaError::Invalid(
                    "message flow ended before a message became visible".to_string(),
                ));
            }
            if steps >= MAX_MESSAGE_FRAMES {
                return Err(LucaError::Invalid(
                    "message flow did not reach a message within the frame bound".to_string(),
                ));
            }
            steps += 1;
            let target = driver.wait_target(&diagnostics);
            driver.tick_at(session, target)?;
            diagnostics = session.diagnostics();
        }
    }
    Ok(FlowProgress {
        frames: driver.frames,
        records: diagnostics.records,
        digest: driver.digest,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::GlobalConfig;
    use crate::fixtures::{
        Instr, PakEntry, PakPlan, build_pak, cz0_pixels, message_instruction, metrics_table,
        rects_cz0, script,
    };
    use crate::oracle::trace;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicU64;

    fn global_guard() -> std::sync::MutexGuard<'static, ()> {
        crate::oracle::GLOBAL_ORACLE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "luca-parity-{}-{}-{tag}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |value| value.as_nanos())
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("parity root");
        root
    }

    fn write_package(root: &Path, relative: &str, id_start: u32, entries: Vec<PakEntry>) {
        let bytes = build_pak(&PakPlan {
            flags: 0x0103_0603,
            block_size: 256,
            id_start,
            subdir: None,
            entries,
        });
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("package parent");
        }
        fs::write(path, bytes).expect("package written");
    }

    fn solid(width: u16, height: u16, rgba: [u8; 4]) -> Vec<u8> {
        cz0_pixels(width, height, move |_, _| rgba)
    }

    fn select_sheet() -> Vec<u8> {
        let palette = [
            [220u8, 220, 240, 255],
            [20u8, 40, 90, 255],
            [240u8, 200, 60, 255],
        ];
        let mut rects = Vec::new();
        for (state, color) in palette.iter().enumerate() {
            let y0 = 5 + state as u16 * 50;
            rects.push((20u16, 300u16, y0, y0 + 40, *color));
        }
        rects_cz0(320, 150, &rects)
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum FixturePart {
        Complete,
        Asset,
        Font,
        Select,
        SaveSlot,
    }

    fn write_fixture(root: &Path, part: FixturePart) {
        let mut images = Vec::new();
        if part != FixturePart::Asset {
            images.push(PakEntry::new(
                "options_bg",
                solid(320, 180, [30, 60, 90, 255]),
            ));
        }
        if part != FixturePart::SaveSlot {
            images.push(PakEntry::new(
                "save_blank",
                solid(320, 180, [40, 50, 70, 255]),
            ));
        }
        if !images.is_empty() {
            write_package(root, "ui/game.PAK", 10, images);
        }
        if part != FixturePart::Select {
            write_package(
                root,
                "parts/select.PAK",
                1000,
                vec![PakEntry::new("SELECT_640", select_sheet())],
            );
        }
        if part != FixturePart::Font {
            write_package(
                root,
                "font/font.PAK",
                4500,
                vec![
                    PakEntry::new("info16", metrics_table(16, &[[0, 16, 0]; 4], &[], &[])),
                    PakEntry::new(
                        "gothic16",
                        cz0_pixels(34, 35, |x, y| {
                            if (x + y) % 5 == 0 {
                                [250, 250, 250, 255]
                            } else {
                                [250, 250, 250, 0]
                            }
                        }),
                    ),
                ],
            );
        }
    }

    fn run_fixture(part: FixturePart, strict: bool) -> ParityBundle {
        let root = temp_root(match part {
            FixturePart::Complete => "complete",
            FixturePart::Asset => "asset",
            FixturePart::Font => "font",
            FixturePart::Select => "select",
            FixturePart::SaveSlot => "slot",
        });
        write_fixture(&root, part);
        let index = ResourceIndex::open(&root).expect("synthetic parity index");
        let resources = Arc::new(Mutex::new(index));
        let config = GlobalConfig::with_frame(640, 360);
        trace::enable_global();
        if strict {
            enable_global_strict();
        } else {
            disable_global();
        }
        let result = (|| -> Result<(), LucaError> {
            let names = {
                let index = resources
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                trace::with_purpose("discovery", || config.select_ui_names(&index))
            };
            for flow in ["select", "options", "save_load", "font"] {
                with_phase(flow, || {
                    run_flow(flow, &root, &resources, None, &config, &names, 640, 360)
                })?;
            }
            Ok(())
        })();
        let bundle = global_bundle();
        trace::disable_global();
        disable_global();
        let _ = fs::remove_dir_all(&root);
        result.expect("parity flow runs");
        bundle
    }

    #[test]
    fn strict_mode_rejects_any_fallback_or_missing_resource() {
        let _guard = global_guard();
        let category = |outcome: TraceOutcome, kind: TraceKind, requested: &str| {
            let entry = TraceEntry {
                purpose: "select".to_string(),
                kind,
                requested: requested.to_string(),
                outcome,
                source: None,
            };
            ParityPolicy::strict()
                .violation_for_trace(&entry)
                .map(|violation| violation.category)
        };
        assert_eq!(
            category(TraceOutcome::Missing, TraceKind::Image, "select:sheet").as_deref(),
            Some("missing_select")
        );
        assert_eq!(
            category(TraceOutcome::EmptySlot, TraceKind::Image, "cg/blank").as_deref(),
            Some("missing_select")
        );
        assert_eq!(
            category(TraceOutcome::DerivedFallback, TraceKind::Discovery, "select:geometry")
                .as_deref(),
            Some("fallback_select")
        );
        assert!(category(TraceOutcome::QualifiedHit, TraceKind::Image, "select:sheet").is_none());
        assert!(category(TraceOutcome::Rejected, TraceKind::Image, "bad").is_none());
        let entry = TraceEntry {
            purpose: "script".to_string(),
            kind: TraceKind::Script,
            requested: "missing_script".to_string(),
            outcome: TraceOutcome::Missing,
            source: None,
        };
        assert!(
            ParityPolicy::permissive()
                .violation_for_trace(&entry)
                .is_none(),
            "non-strict mode only counts in the trace"
        );
        assert!(
            ParityPolicy::strict()
                .violation_for_trace(&entry)
                .is_some()
        );

        let observed = run_fixture(FixturePart::Select, false);
        assert_eq!(observed.report.violations, 0);
        assert_eq!(observed.exit_code(), PARITY_EXIT_OK);
        assert!(
            observed.report.summary_line().contains("violations=0"),
            "non-strict mode keeps counting only"
        );
        assert!(observed.trace.missing > 0 || observed.trace.fallbacks > 0);

        let strict_bundle = run_fixture(FixturePart::Select, true);
        assert!(strict_bundle.report.violations > 0);
        assert_eq!(strict_bundle.exit_code(), PARITY_EXIT_VIOLATION);
        assert!(strict_bundle.report.categories.contains_key("missing_select"));
    }

    #[test]
    fn parity_bundle_is_zero_for_complete_fixture_and_fails_per_missing_part() {
        let _guard = global_guard();
        let complete = run_fixture(FixturePart::Complete, true);
        assert_eq!(complete.report.violations, 0);
        assert!(complete.violations.is_empty());
        assert!(complete.report.categories.is_empty());
        assert!(complete.trace.requests > 0);
        assert_eq!(complete.exit_code(), PARITY_EXIT_OK);
        let line = complete.report.summary_line();
        assert!(line.starts_with(&format!(
            "parity_report requests={} violations=0 categories= digest=",
            complete.trace.requests
        )));
        assert_eq!(line.split("digest=").nth(1).map(str::len), Some(16));

        let first_bundle = complete.as_bytes();
        let second_bundle = run_fixture(FixturePart::Complete, true).as_bytes();
        assert_eq!(first_bundle, second_bundle, "same input yields identical bytes");

        for (part, expected) in [
            (FixturePart::Asset, "missing_options"),
            (FixturePart::Font, "missing_font"),
            (FixturePart::Select, "missing_select"),
            (FixturePart::SaveSlot, "missing_save_load"),
        ] {
            let bundle = run_fixture(part, true);
            assert!(
                bundle.report.categories.contains_key(expected),
                "expected {expected} in {:?}",
                bundle.report.categories
            );
            assert_eq!(bundle.exit_code(), PARITY_EXIT_VIOLATION);
            let again = run_fixture(part, true);
            assert_eq!(bundle.as_bytes(), again.as_bytes());
        }
    }

    fn write_session_fixture(root: &Path) {
        write_package(
            root,
            "image/UI.PAK",
            10,
            vec![PakEntry::new("p1", solid(320, 180, [20, 30, 40, 255]))],
        );
        write_package(
            root,
            "font/font.PAK",
            4500,
            vec![
                PakEntry::new("info16", metrics_table(16, &[[0, 16, 0]; 4], &[], &[])),
                PakEntry::new(
                    "gothic16",
                    cz0_pixels(34, 35, |x, y| {
                        if (x + y) % 5 == 0 {
                            [250, 250, 250, 255]
                        } else {
                            [250, 250, 250, 0]
                        }
                    }),
                ),
            ],
        );
        let body = script(&[
            Instr::new(26, 0, Vec::new()),
            Instr::new(27, 0, Vec::new()),
            Instr::new(55, 0, vec![0, 0, 10, 0]),
            Instr::new(72, 0, vec![0x2c, 0x01]),
            Instr::new(124, 0, vec![1, 0, 0xff, 0xff]),
            Instr::new(107, 0, vec![0, 0, 0, 0, 0x2c, 0x01, 0]),
            Instr::new(113, 0, vec![0, 0, 0, 0, 0]),
            message_instruction(["fixture line", "", ""], 0),
            Instr::new(25, 0, Vec::new()),
        ]);
        write_package(root, "SCRIPT.PAK", 1, vec![PakEntry::new("boot", body)]);
    }

    fn run_fixture_session_flow(root: &Path, flow: &str) -> (FlowProgress, String, usize) {
        let index = ResourceIndex::open(root).expect("synthetic session index");
        let resources = Arc::new(Mutex::new(index));
        let profile = crate::script::profile::ScriptProfile::default();
        let boot = crate::discovery::discover_boot_script(root, &profile)
            .script
            .expect("synthetic boot script");
        let clock = Arc::new(AtomicU64::new(0));
        let session = Session::with_clock_and_audio(
            FLOW_SESSION_EPOCH,
            FlowClock(Arc::clone(&clock)),
            AudioDevice::Null,
        );
        session.attach_boot_script_with_engine(Arc::clone(&resources), boot, profile, None);
        trace::enable_global();
        enable_global_strict();
        let mut driver = FlowDriver::new(clock);
        let progress = drive_session_flow(flow, &session, &mut driver)
            .expect("synthetic session flow progresses");
        let bundle = global_bundle();
        trace::disable_global();
        disable_global();
        let _ = session.close();
        (progress, bundle.trace.summary_line(), bundle.report.violations)
    }

    #[test]
    fn new_game_flow_makes_progress_under_strict_trace() {
        let _guard = global_guard();
        let root = temp_root("session-flow");
        write_session_fixture(&root);
        for flow in ["start", "message"] {
            let first = run_fixture_session_flow(&root, flow);
            let second = run_fixture_session_flow(&root, flow);
            assert!(first.0.frames > 0, "{flow} publishes frames");
            assert!(first.0.records > 0, "{flow} advances the VM");
            assert_eq!(
                first.2, 0,
                "{flow} records no strict violations (trace: {})",
                first.1
            );
            assert!(
                first.1.starts_with("trace_summary requests=")
                    && !first.1.starts_with("trace_summary requests=0 "),
                "{flow} traces runtime resource requests: {}",
                first.1
            );
            assert_eq!(first.0, second.0, "{flow} frame digest is deterministic");
            assert_eq!(first.1, second.1, "{flow} trace summary is deterministic");
        }
        let _ = fs::remove_dir_all(&root);
    }
}
