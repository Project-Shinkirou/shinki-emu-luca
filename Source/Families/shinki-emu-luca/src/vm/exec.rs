//! Control-flow execution for decoded scripts.
//!
//! Branches keep their target as a 32-bit byte offset into the script entry.
//! The reference packages resolve every recorded branch this way: `GOTO` stores
//! the offset alone, `IFN`/`IFY` prefix it with a condition expression,
//! `GOSUB` prefixes it with one reserved word, `JUMP` names another script and
//! optionally carries an offset, and `FARCALL` carries a reserved word, a script
//! name and an offset. The names and numbers come from `tasks/LUCA-SPEC.md`
//! §4.4 and §4.6.
//!
//! `GOSUB` and `FARCALL` push a frame on one shared return stack; the reference
//! subroutines end in `FARRETURN` even when they were entered with `GOSUB`, so
//! `RETURN` and `FARRETURN` both pop the most recent frame.
//!
//! `ONGOTO` is absent from the multilingual reference, so that layout
//! (expression, `u16` path count and `u32` offsets) is a working hypothesis
//! exercised by synthetic fixtures; another recorded engine variant follows
//! the selector with six-byte entries (a reserved word and one `u32` offset
//! each), indexed by the selector value.
//!
//! # Suspension and the host clock
//!
//! [`Vm::step`] executes a bounded number of records and can suspend at three
//! kinds of records:
//!
//! - clock waits with recorded forms (`WAIT`, `WAIT_TIME`) suspend until the
//!   injected [`Clock`] reaches the deadline; repeated calls with a clock
//!   before the deadline return the same [`StepOutcome::Waiting`] without
//!   moving the PC,
//! - scan-model waits (`WAIT_COUNT`, `COUNTER_WAIT`, `BGM_WAIT_*`, `SE_WAIT*`)
//!   use [`WaitScanState`](crate::vm::state::WaitScanState) and carry no
//!   guessed wall-clock deadline; they remain waiting until the scan state or
//!   skip cleanup resolves them,
//! - `TASK` yields to the host once and resumes at the next record on the next
//!   call.
//!
//! `FFSTOP` reads one signed byte and mutates the wait/skip state without
//! suspending: the next record runs in the same step.
//!
//! The VM never reads a wall clock and never sleeps; `run` uses an internal
//! immediate clock so bulk execution advances past waits deterministically.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::error::LucaError;
use crate::oracle::behavior_trace::TraceSink;
use crate::profile::MovieSource;
use crate::scene;
use crate::script::opcode::Sem;
use crate::script::profile::ScriptProfile;
use crate::script::{self, OwnedInstruction, Script};
use crate::vm::audio::{self, AudioCommand};
use crate::vm::flag;
use crate::vm::message::{self, Decoded, Event, EventKind};
use crate::vm::movie::{self, MovieCommand};
use crate::vm::state::{
    Applied, State, WAIT_STATE_BLOCKED, WaitScanReport, WaitScanState, auto_skip_cleanup,
    decode_utf16, fixed_body, fixed_words, scan_wait_frame, split_expression,
};

/// Assumed rate of the `WAIT` operand, which the reference uses in values whose
/// peaks are 30, 60, 90, 120 and 180 (`tasks/LUCA-SPEC.md` §4.8). The unit is a
/// hypothesis until a runtime sample confirms it.
pub const WAIT_TICKS_PER_SECOND: u64 = 60;
/// Sentinel deadline for scan-model waits: no operand-to-clock conversion is
/// performed; resolution comes from the wait/scan state or skip cleanup.
const SCAN_WAIT_NO_DEADLINE: u64 = u64::MAX;

/// Monotonic host clock consulted by [`Vm::step`].
///
/// The VM never calls a system clock or sleeps: the host injects a clock, calls
/// `step`, and advances the clock between calls. Times are microseconds.
pub trait Clock {
    fn now_micros(&self) -> u64;
}

/// Clock frozen at zero, used until the host injects one.
struct FrozenClock;

impl Clock for FrozenClock {
    fn now_micros(&self) -> u64 {
        0
    }
}

/// Clock used by [`Vm::run`]: every deadline is already reached, so bulk
/// execution never waits and never reads real time.
struct ImmediateClock;

impl Clock for ImmediateClock {
    fn now_micros(&self) -> u64 {
        u64::MAX
    }
}

/// Why [`Vm::step`] returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepOutcome {
    /// The active script reached `END`.
    Ended,
    /// `budget` records were executed and the script can continue.
    BudgetExhausted,
    /// A wait suspended the script. Call `step` again once the injected clock
    /// reaches `until_micros`.
    Waiting { until_micros: u64 },
    /// `WAIT_TEXTFEED` suspended the script; the host resumes it with
    /// [`Vm::finish_textfeed`] once the visible text feed is idle.
    TextFeed,
    /// A `TASK` record suspended the script; the next `step` resumes at the
    /// following record.
    Task { id: u16 },
    /// Retained for host compatibility; `FFSTOP` now advances without yield.
    FastForwardStop { value: u8 },
    /// A `MESSAGE` record suspended the script in host-blocking mode; repeated
    /// calls return this until the host calls [`Vm::acknowledge`].
    Message,
    /// A `SELECT` record suspended the script in host-blocking mode; repeated
    /// calls return this until the host calls [`Vm::acknowledge`].
    Select,
}

/// What suspended the active script, kept across `step` calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Suspended {
    Wait { until_micros: u64, skippable: bool },
    Effect { mask: u32 },
    Movie,
    TextFeed,
    Task { id: u16 },
    Message,
    Select,
}

/// Result of preparing one record before its action is applied.
enum Outcome {
    Advance,
    Jump(u32),
    Call { target: u32, aux: u16 },
    FarCall {
        name: String,
        target: u32,
        aux: u16,
        args: Vec<i32>,
    },
    JumpScript { name: String, target: u32 },
    Return,
    End,
    Suspend(Suspended, StepOutcome),
}

/// One instruction visited by [`Vm::run`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    /// Stable package slot across repeated calls and restored stacks.
    pub script_slot:u32,
    /// Identity of the script the instruction belongs to. The top-level script
    /// is zero; each script loaded by a call or jump receives the next number.
    pub script: u32,
    /// Byte offset inside the script entry.
    pub pos: usize,
    pub opcode: u8,
}

/// How a script run stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunOutcome {
    /// Execution reached an `END` record.
    Ended,
}

/// Public snapshot of one active caller frame for A native saves.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VmScriptFrame {
    pub slot: u32,
    pub name: String,
    pub return_offset: u32,
    pub aux: u16,
    pub build_time: u32,
    pub handle: u64,
}

/// Saved caller state for one active call.
struct Frame {
    id: u32,
    name: String,
    script: Arc<Script>,
    index: usize,
    slot: u32,
    aux: u16,
    build_time: u32,
    handle: u64,
}

/// The script currently executing.
struct Active {
    id: u32,
    name: String,
    script: Arc<Script>,
    index: usize,
    slot: u32,
}

/// The action of one decoded record after its operands were read.
enum Action {
    Advance,
    Jump(u32),
    Call { target: u32, aux: u16 },
    FarCall {
        name: String,
        target: u32,
        aux: u16,
        args: Vec<i32>,
    },
    JumpScript { name: String, target: u32 },
    Return,
    End,
}

type Loader = Box<dyn FnMut(&str) -> Result<Vec<u8>, LucaError> + Send>;
type ScriptSlotResolver = Box<dyn Fn(&str) -> Option<u32> + Send>;
type ScriptMetadataResolver = Box<dyn Fn(u32) -> (u32, u64) + Send>;
type MovieLoader = Box<dyn FnMut(&str) -> Result<MovieSource, LucaError> + Send>;
type ImageRoleLookup = Box<dyn Fn(u16) -> bool + Send>;
type ImageInfoLookup = Box<dyn Fn(u16) -> scene::ImageInfo + Send>;

/// A script interpreter that owns variable state, the return stack and the
/// trace of visited records.
pub struct Vm {
    profile: ScriptProfile,
    state: State,
    scene: scene::Scene,
    movie: scene::movie::MovieStage,
    frames: Vec<Frame>,
    active: Option<Active>,
    trace: Vec<Step>,
    events: Vec<Event>,
    last_voice_id: u16,
    next_script_id: u32,
    unresolved_conditions: usize,
    unrecorded: usize,
    unrecorded_by_opcode: BTreeMap<u8, usize>,
    unrecorded_reasons: BTreeMap<&'static str, usize>,
    unimplemented: BTreeMap<u8, usize>,
    clock: Box<dyn Clock + Send>,
    loader: Option<Loader>,
    script_slots: Option<ScriptSlotResolver>,
    script_metadata: Option<ScriptMetadataResolver>,
    movie_loader: Option<MovieLoader>,
    image_role: Option<ImageRoleLookup>,
    image_info: Option<ImageInfoLookup>,
    /// Explicit wait/scan state shared by the lookup scanner and wait handlers.
    wait_scan: WaitScanState,
    effect_channels: u32,
    suspended: Option<Suspended>,
    /// When set, `MESSAGE` and `SELECT` suspend until the host acknowledges
    /// them, matching the interactive engine instead of bulk execution.
    host_blocking: bool,
    /// When set, `TASK` stays suspended until the host completes it through
    /// [`Vm::finish_pending_task`].
    task_blocking: bool,
    /// Latest `TASK` operand framed for the host scheduler.
    pending_task: Option<crate::task::TaskRequest>,
    behavior_trace: Option<TraceSink>,
}

impl Vm {
    /// Interpreter sharing the given variable state.
    pub fn new(state: State) -> Self {
        Self {
            profile: ScriptProfile::default(),
            state,
            scene: scene::Scene::new(),
            movie: scene::movie::MovieStage::new(),
            frames: Vec::new(),
            active: None,
            trace: Vec::new(),
            events: Vec::new(),
            last_voice_id: 0,
            next_script_id: 0,
            unresolved_conditions: 0,
            unrecorded: 0,
            unrecorded_by_opcode: BTreeMap::new(),
            unrecorded_reasons: BTreeMap::new(),
            unimplemented: BTreeMap::new(),
            clock: Box::new(FrozenClock),
            loader: None,
            script_slots: None,
            script_metadata: None,
            movie_loader: None,
            image_role: None,
            image_info: None,
            wait_scan: WaitScanState::default(),
            effect_channels: 0,
            suspended: None,
            host_blocking: false,
            task_blocking: false,
            pending_task: None,
            behavior_trace: None,
        }
    }

    /// Attach an optional behavior trace sink for scene operation events.
    pub fn set_trace_sink(&mut self, trace: Option<TraceSink>) {
        self.behavior_trace = trace;
    }

    /// Use the given engine profile for opcode and operand interpretation.
    pub fn set_profile(&mut self, profile: ScriptProfile) {
        self.profile = profile;
    }

    pub fn profile(&self) -> &ScriptProfile {
        &self.profile
    }

    /// Suspend on `MESSAGE` and `SELECT` until [`Vm::acknowledge`] is called.
    ///
    /// The default is `false`, which keeps bulk drivers such as the script
    /// report running through messages; the interactive session enables it.
    pub fn set_host_blocking(&mut self, enabled: bool) {
        self.host_blocking = enabled;
    }

    /// Whether `MESSAGE` and `SELECT` currently suspend execution.
    pub fn host_blocking(&self) -> bool {
        self.host_blocking
    }

    /// Suspend on `TASK` until [`Vm::finish_pending_task`] completes it.
    ///
    /// The default is `false`, which keeps the recorded yield-once behaviour
    /// for bulk drivers; the host scheduler enables it.
    pub fn set_task_blocking(&mut self, enabled: bool) {
        self.task_blocking = enabled;
    }

    pub fn task_blocking(&self) -> bool {
        self.task_blocking
    }

    /// Framed operand of the `TASK` the VM is currently suspended on.
    pub fn pending_task(&self) -> Option<&crate::task::TaskRequest> {
        self.pending_task.as_ref()
    }

    /// Called only after both a real handler and a configured compatibility
    /// binding have been ruled out. Never count an ignored task as covered.
    pub(crate) fn mark_missing_task(&mut self, name:Option<&str>) {
        let Some(active) = &self.active else {return};
        let Some(row) = active.script.instructions().get(active.index) else {return};
        let reason = self.state.tables.extension
            .and_then(|extension| extension.placeholder(name?))
            .unwrap_or("unimplemented host task");
        count_unrecorded(&mut self.unrecorded, &mut self.unrecorded_by_opcode,
            &mut self.unrecorded_reasons, row.opcode, reason);
        if let Some(trace) = self.behavior_trace.as_ref() {
            trace.emit("task_unresolved", None, None, serde_json::json!({
                "script_slot":active.slot,"offset":row.pos,
                "task_id":self.pending_task().map(|r| r.id), "reason":reason
            }));
        }
    }

    /// Inspect a modal task's immediate result dispatch without advancing
    /// the program counter or executing any of the candidate branches.
    pub(crate) fn task_destinations(&self) -> Vec<i32> {
        let Some(active) = self.active.as_ref() else { return Vec::new() };
        let Some(variable) = self.pending_task().and_then(|r| r.result_variable()) else {
            return Vec::new();
        };
        super::dispatch::destinations(&active.script, &self.profile, active.index, variable)
    }

    /// Write the host task result into its declared result variable (unless
    /// the word is the no-writeback sentinel) and resume past the `TASK`.
    pub fn finish_pending_task(&mut self, result: Option<i32>) -> Result<(), LucaError> {
        let Some(request) = self.pending_task.take() else {
            return Err(LucaError::Invalid(
                "no task is suspended".to_string(),
            ));
        };
        if let (Some(value), Some(variable)) = (result, request.result_variable()) {
            self.state.set_int(variable, value);
        }
        if matches!(self.suspended, Some(Suspended::Task { .. })) {
            self.suspended = None;
            self.advance_active()?;
        }
        Ok(())
    }

    fn pop_caller(&mut self) -> bool {
        let Some(frame) = self.frames.pop() else {return false};
        self.active = Some(Active {
            id:frame.id, name:frame.name, script:frame.script, index:frame.index, slot:frame.slot,
        });
        true
    }

    /// Dismiss a modal subprogram at its suspended TASK. Never advance into
    /// a path requiring a selection, or synthesize the missing selection.
    pub(crate) fn dismiss_task(&mut self) -> Result<(), LucaError> {
        if self.pending_task.is_none() || !matches!(self.suspended,Some(Suspended::Task { .. }))
            || self.active.is_none() || !self.pop_caller() {
            return Err(LucaError::Invalid("no suspended modal caller".into()))
        }
        self.pending_task=None;
        self.suspended=None;
        Ok(())
    }

    /// Resume the script after a suspended `MESSAGE` or `SELECT`.
    ///
    /// Advances past the suspended record once and clears the suspension, so
    /// the next [`Vm::step`] resumes at the following record. Any other
    /// suspension returns an error instead of moving the script pointer.
    pub fn acknowledge(&mut self) -> Result<(), LucaError> {
        match self.suspended {
            Some(Suspended::Message) | Some(Suspended::Select) => {
                self.suspended = None;
                self.advance_active()
            }
            _ => Err(LucaError::Invalid(
                "no message or selection is suspended".to_string(),
            )),
        }
    }

    /// Resume a script suspended on `WAIT_TEXTFEED`.
    pub fn finish_textfeed(&mut self) -> Result<(), LucaError> {
        match self.suspended {
            Some(Suspended::TextFeed) => {
                self.suspended = None;
                self.advance_active()
            }
            _ => Err(LucaError::Invalid(
                "no text feed wait is suspended".to_string(),
            )),
        }
    }

    /// Advance past the current skippable clock wait early.
    ///
    /// Returns `false` when the script is not suspended on a skippable wait,
    /// so message, selection, task and audio waits keep their own barriers.
    pub fn skip_wait(&mut self) -> bool {
        match self.suspended {
            Some(Suspended::Wait { skippable: true, .. }) => {
                self.suspended = None;
                self.wait_scan.clear_wait();
                self.scene.finish_tweens();
                self.advance_active().is_ok()
            }
            _ => false,
        }
    }

    /// Whether the script is suspended on a skippable clock wait.
    pub fn waiting_on_skippable_wait(&self) -> bool {
        matches!(
            self.suspended,
            Some(Suspended::Wait {
                skippable: true,
                ..
            })
        )
    }

    /// Semantic slot of an opcode under the active profile.
    pub fn semantic(&self, opcode: u8) -> Option<Sem> {
        self.profile.semantic(opcode)
    }

    /// Explicit wait/scan state recorded by the dossier §1.5 VM fields.
    pub fn wait_scan(&self) -> &WaitScanState {
        &self.wait_scan
    }

    /// Mutable wait/scan state for session synchronization and tests.
    pub fn wait_scan_mut(&mut self) -> &mut WaitScanState {
        &mut self.wait_scan
    }

    /// Update the channel-specific wait condition at the audio submission
    /// boundary. The older scan model also reads the aggregate flag.
    pub fn set_effect_channels(&mut self, mask: u32) {
        self.effect_channels = mask;
        self.wait_scan.se_active = mask != 0;
    }

    /// Synchronize the auto/skip reading modes before a frame-level cleanup.
    pub fn set_auto_skip_modes(&mut self, auto: bool, skip: bool) {
        self.wait_scan.auto_active = auto;
        self.wait_scan.skip_active = skip;
        if let Some(id) = self.state.tables.live_skip {
            self.state.set_int(id, i32::from(skip));
        }
    }

    /// Run the frame-level wait scanner at the active instruction without
    /// moving the PC. Returns `None` when no script is active.
    pub fn scan_wait_current(&mut self) -> Option<WaitScanReport> {
        let active = self.active.as_ref()?;
        Some(scan_wait_frame(
            active.script.instructions(),
            active.index,
            &self.profile,
            &mut self.wait_scan,
        ))
    }

    /// Clear auto/skip only when the instruction immediately before the
    /// `LOG_END` at `log_end_pos` is a `WAIT` or `WAIT_COUNT` record.
    pub fn auto_skip_cleanup_before_log_end(
        &mut self,
        script_id: u32,
        log_end_pos: usize,
    ) -> bool {
        let Some(active) = self.active.as_ref() else {
            return false;
        };
        if active.id != script_id {
            return false;
        }
        let Some(log_end_index) = active.script.instruction_at(log_end_pos) else {
            return false;
        };
        let Some(wait_index) = log_end_index.checked_sub(1) else {
            return false;
        };
        // This notification can be delivered after a later prompt or
        // task suspended. Only the wait adjacent to LOG_END may be cleared.
        let at_wait=active.index==wait_index;
        let cleared = auto_skip_cleanup(
            active.script.instructions(),
            wait_index,
            &self.profile,
            &mut self.wait_scan,
        );
        if cleared && at_wait && matches!(self.suspended,Some(Suspended::Wait{..})) {
            self.suspended = None;
        }
        cleared
    }

    /// Interpreter with a fresh state whose random sequence comes from `seed`.
    pub fn with_seed(seed: u64) -> Self {
        Self::new(State::with_seed(seed))
    }

    /// Interpreter that starts with the given host clock.
    pub fn with_clock<C>(state: State, clock: C) -> Self
    where
        C: Clock + Send + 'static,
    {
        let mut vm = Self::new(state);
        vm.set_clock(clock);
        vm
    }

    /// Replace the host clock consulted by [`Vm::step`].
    pub fn set_clock<C>(&mut self, clock: C)
    where
        C: Clock + Send + 'static,
    {
        self.clock = Box::new(clock);
    }

    /// Register the source used by [`Vm::step`] to resolve a script name
    /// carried by `JUMP` or `FARCALL`.
    pub fn set_loader<F>(&mut self, loader: F)
    where
        F: FnMut(&str) -> Result<Vec<u8>, LucaError> + Send + 'static,
    {
        self.loader = Some(Box::new(loader));
    }

    /// Resolve the 1-based script entry index of a loaded script name.
    pub fn set_script_slot_resolver<F>(&mut self, resolver: F)
    where
        F: Fn(&str) -> Option<u32> + Send + 'static,
    {
        self.script_slots = Some(Box::new(resolver));
    }

    /// Resolve `(build_time, script_handle)` metadata for a 1-based script slot.
    pub fn set_script_metadata_resolver<F>(&mut self, resolver: F)
    where
        F: Fn(u32) -> (u32, u64) + Send + 'static,
    {
        self.script_metadata = Some(Box::new(resolver));
    }

    fn frame_metadata(&self, slot: u32) -> (u32, u64) {
        self.script_metadata
            .as_ref()
            .map(|resolver| resolver(slot))
            .unwrap_or((0, 0))
    }

    /// Register the source used to resolve a movie name carried by `MOVIE`.
    pub fn set_movie_loader<F>(&mut self, loader: F)
    where
        F: FnMut(&str) -> Result<MovieSource, LucaError> + Send + 'static,
    {
        self.movie_loader = Some(Box::new(loader));
    }

    /// Register a classifier that reports whether an image word is a full
    /// sprite base (`true`) or a partial expression overlay (`false`).
    /// Without one every image is treated as a base.
    pub fn set_image_role<F>(&mut self, classifier: F)
    where
        F: Fn(u16) -> bool + Send + 'static,
    {
        self.image_role = Some(Box::new(classifier));
    }

    /// Register a resolver that classifies image words and reports their
    /// canvas group and default figure base. Takes precedence over
    /// [`Vm::set_image_role`].
    pub fn set_image_info<F>(&mut self, resolver: F)
    where
        F: Fn(u16) -> scene::ImageInfo + Send + 'static,
    {
        self.image_info = Some(Box::new(resolver));
    }

    /// Movie playback stage fed by `MOVIE` records.
    pub fn movie(&self) -> &scene::movie::MovieStage {
        &self.movie
    }

    pub fn movie_mut(&mut self) -> &mut scene::movie::MovieStage {
        &mut self.movie
    }

    pub(crate) fn movie_wait(&self) -> bool {
        matches!(self.suspended, Some(Suspended::Movie))
    }

    pub(crate) fn skip_movie(&mut self) -> Result<(), LucaError> {
        if self.movie_wait() {
            self.movie.stop();
            self.suspended = None;
            self.wait_scan.clear_wait();
            self.advance_active()?;
        }
        Ok(())
    }

    pub fn state(&self) -> &State {
        &self.state
    }

    pub fn state_mut(&mut self) -> &mut State {
        &mut self.state
    }

    /// Scene layers updated by scene instructions of the current session.
    pub fn scene(&self) -> &scene::Scene {
        &self.scene
    }

    pub fn scene_mut(&mut self) -> &mut scene::Scene {
        &mut self.scene
    }

    /// Records visited during the current script session.
    pub fn trace(&self) -> &[Step] {
        &self.trace
    }

    /// Message, selection and log instructions executed in the current
    /// script session, in execution order.
    pub fn events(&self) -> &[Event] {
        &self.events
    }

    /// The `MESSAGE` events of the current session.
    pub fn messages(&self) -> impl Iterator<Item = &message::Message> + '_ {
        self.events.iter().filter_map(|event| match &event.kind {
            EventKind::Message(message) => Some(message),
            _ => None,
        })
    }

    /// The audio commands executed in the current session, interleaved with
    /// the other events by [`Vm::events`].
    pub fn audio_commands(&self) -> impl Iterator<Item = &AudioCommand> + '_ {
        self.events.iter().filter_map(|event| match &event.kind {
            EventKind::Audio(command) => Some(command),
            _ => None,
        })
    }

    /// The `MOVIE` commands executed in the current session.
    pub fn movie_commands(&self) -> impl Iterator<Item = &MovieCommand> + '_ {
        self.events.iter().filter_map(|event| match &event.kind {
            EventKind::Movie(command) => Some(command),
            _ => None,
        })
    }

    /// Conditions that could not be evaluated because they call an engine
    /// function; those branches fall through.
    pub fn unresolved_conditions(&self) -> usize {
        self.unresolved_conditions
    }

    /// Records whose operand form is not recorded: variable instructions and
    /// wait-family instructions that fell back to a default duration.
    pub fn unrecorded(&self) -> usize {
        self.unrecorded
    }

    /// The same unrecorded total broken down by engine opcode number.
    pub fn unrecorded_by_opcode(&self) -> &BTreeMap<u8, usize> {
        &self.unrecorded_by_opcode
    }

    /// Unrecorded total grouped by the decoder's static fallback reason.
    pub fn unrecorded_reasons(&self) -> &BTreeMap<&'static str, usize> {
        &self.unrecorded_reasons
    }

    /// Number of times an opcode not handled by this layer was executed, keyed
    /// by opcode. Execution continues after the record.
    pub fn unimplemented(&self) -> &BTreeMap<u8, usize> {
        &self.unimplemented
    }

    /// Prepare `script` for [`Vm::step`]: reset the return stack, trace and
    /// suspension, then start at its first record. Variable state persists.
    pub fn begin(&mut self, name: &str, script: Script) {
        self.begin_at(0, name, script);
    }

    /// Like [`Vm::begin`] while also recording the 1-based script entry index
    /// carried by the original save body.
    pub fn begin_at(&mut self, script_slot: u32, name: &str, script: Script) {
        self.frames.clear();
        self.trace.clear();
        self.events.clear();
        self.last_voice_id = 0;
        self.suspended = None;
        self.pending_task = None;
        self.wait_scan = WaitScanState::default();
        let id = self.allocate_script_id();
        self.active = Some(Active {
            id,
            name: name.to_owned(),
            script: Arc::new(script),
            index: 0,
            slot: script_slot,
        });
    }

    /// The resume point must still decode as the same prompt. Checking a
    /// record boundary alone would also admit an unrelated control command.
    pub(crate) fn at_prompt(&self, choice: bool) -> bool {
        let Some(active) = self.active.as_ref() else { return false };
        let Some(row) = active.script.instructions().get(active.index) else {return false;};
        matches!((choice, message::decode_with(row, &self.profile)),
            (true, Ok(Decoded::Event(EventKind::Select(_))))
            | (false, Ok(Decoded::Event(EventKind::Message(_)))))
    }

    /// Verified script position of the active record, when a script is active.
    pub fn script_position(&self) -> Option<crate::save::native::NativeScriptPosition> {
        let active = self.active.as_ref()?;
        let offset = active
            .script
            .instructions()
            .get(active.index)
            .map_or(0, |instruction| instruction.pos);
        Some(crate::save::native::NativeScriptPosition {
            script_slot: active.slot,
            script_offset: u32::try_from(offset).unwrap_or(0),
        })
    }

    pub fn script_name(&self) -> Option<String> {
        self.active.as_ref().map(|active| active.name.clone())
    }

    /// Capture the active caller stack in outer-to-inner order for native
    /// A-save frame slots.
    pub fn return_stack(&self) -> Vec<VmScriptFrame> {
        self.frames
            .iter()
            .map(|frame| {
                let offset = frame
                    .script
                    .instructions()
                    .get(frame.index)
                    .map_or(frame.script.len(), |instruction| instruction.pos);
                VmScriptFrame {
                    slot: frame.slot,
                    name: frame.name.clone(),
                    return_offset: u32::try_from(offset).unwrap_or(0),
                    aux: frame.aux,
                    build_time: frame.build_time,
                    handle: frame.handle,
                }
            })
            .collect()
    }

    /// Restore the caller stack after [`Vm::restore_snapshot`]. Each frame
    /// reloads its script by name and resolves the saved return offset.
    pub fn restore_return_stack(&mut self, frames: &[VmScriptFrame]) -> Result<(), LucaError> {
        if frames.len() > 8 {
            return Err(LucaError::Invalid(
                "return stack exceeds the eight recorded frame slots".to_string(),
            ));
        }
        let mut restored = Vec::with_capacity(frames.len());
        let mut next_id = self.next_script_id;
        for frame in frames {
            if frame.slot!=0 && self.script_slots.as_ref().is_some_and(|resolve|resolve(&frame.name)!=Some(frame.slot)) {
                return Err(LucaError::Invalid("saved caller name and slot differ".into()));
            }
            if frame.slot!=0 && self.script_metadata.is_some() {
                let (time,handle)=self.frame_metadata(frame.slot);
                if (frame.build_time!=0 && time!=frame.build_time) || (frame.handle!=0 && handle!=frame.handle) {
                    return Err(LucaError::Invalid("saved caller script changed".into()));
                }
            }
            let bytes = match self.loader.as_mut() {
                Some(loader) => loader(&frame.name)?,
                None => return Err(LucaError::NotFound),
            };
            let decoded = script::decode(&bytes)?;
            let index = resolve_target(&decoded, frame.return_offset)?;
            let id = next_id;
            next_id = next_id.wrapping_add(1);
            restored.push(Frame {
                id,
                name: frame.name.clone(),
                script: Arc::new(decoded),
                index,
                slot: frame.slot,
                aux: frame.aux,
                build_time: frame.build_time,
                handle: frame.handle,
            });
        }
        self.frames = restored;
        self.next_script_id = next_id;
        Ok(())
    }

    /// Restore a core snapshot into the running interpreter. The script
    /// position is re-opened by name; an empty name leaves the VM suspended
    /// without an active script.
    pub fn restore_snapshot(
        &mut self,
        state: State,
        scene: scene::Scene,
        script_name: Option<&str>,
        position: Option<crate::save::native::NativeScriptPosition>,
    ) -> Result<(), LucaError> {
        // Decode and validate the entire target before replacing any live
        // state. A failed load leaves the caller at the old suspension.
        let active = if let Some(name) = script_name.filter(|name| !name.is_empty()) {
            let bytes = self.loader.as_mut().ok_or(LucaError::NotFound)?(name)?;
            let decoded = script::decode(&bytes)?;
            let (slot, index) = match position {
                Some(position) => (
                    position.script_slot,
                    resolve_target(&decoded, position.script_offset)?,
                ),
                None => (0, 0),
            };
            Some(Active {
                id: self.allocate_script_id(),
                name: name.to_owned(),
                script: Arc::new(decoded),
                index,
                slot,
            })
        } else {
            None
        };
        let mut state = state;
        state.bind_tables(Arc::clone(&self.state.tables));
        let mut scene = scene;
        scene.resume_at(self.clock.now_micros());
        self.active = active;
        self.state = state;
        self.scene = scene;
        self.frames.clear();
        self.trace.clear();
        self.events.clear();
        self.movie = Default::default();
        self.last_voice_id = 0;
        self.suspended = None;
        self.pending_task = None;
        self.wait_scan = WaitScanState::default();
        Ok(())
    }

    /// Execute at most `budget` records of the active script.
    ///
    /// A clock wait suspends the script and returns [`StepOutcome::Waiting`];
    /// repeated calls before the deadline return the same outcome without
    /// moving the record pointer. `TASK` returns its yield once and resumes at
    /// the following record on the next call; `FFSTOP` does not suspend. The VM
    /// never sleeps or reads real time: the injected [`Clock`] alone decides
    /// when a wait ends.
    pub fn step(&mut self, budget: usize) -> Result<StepOutcome, LucaError> {
        let mut stored = self.loader.take();
        let result = {
            let mut load = |name: &str| match stored.as_mut() {
                Some(loader) => loader(name),
                None => Err(LucaError::NotFound),
            };
            self.step_core(budget, &mut load)
        };
        self.loader = stored;
        result
    }

    fn step_core<F>(&mut self, budget: usize, loader: &mut F) -> Result<StepOutcome, LucaError>
    where
        F: FnMut(&str) -> Result<Vec<u8>, LucaError>,
    {
        if budget == 0 {
            return Ok(StepOutcome::BudgetExhausted);
        }

        let mut executed = 0usize;
        loop {
            let now_micros = self.clock.now_micros();
            self.scene.sample(now_micros);
            if !self.movie_wait() {
                self.movie.poll();
            }
            if let Some(suspended) = self.suspended.take() {
                match suspended {
                    Suspended::Movie => {
                        if self.movie.advance(now_micros)? {
                            self.suspended = Some(suspended);
                            return Ok(StepOutcome::Waiting { until_micros: SCAN_WAIT_NO_DEADLINE });
                        }
                        self.movie.stop();
                        self.wait_scan.clear_wait();
                        self.advance_active()?;
                    }
                    Suspended::Effect { mask } => {
                        if self.effect_channels & mask != 0 {
                            self.suspended = Some(suspended);
                            return Ok(StepOutcome::Waiting { until_micros: SCAN_WAIT_NO_DEADLINE });
                        }
                        self.wait_scan.clear_wait();
                        self.advance_active()?;
                    }
                    Suspended::Wait {
                        until_micros,
                        skippable,
                    } => {
                        if self.clock.now_micros() < until_micros {
                            self.suspended = Some(Suspended::Wait {
                                until_micros,
                                skippable,
                            });
                            return Ok(StepOutcome::Waiting { until_micros });
                        }
                        self.wait_scan.clear_wait();
                        self.advance_active()?;
                    }
                    Suspended::TextFeed => {
                        self.suspended = Some(Suspended::TextFeed);
                        return Ok(StepOutcome::TextFeed);
                    }
                    Suspended::Task { id } => {
                        if self.task_blocking && self.pending_task.is_some() {
                            self.suspended = Some(Suspended::Task { id });
                            return Ok(StepOutcome::Task { id });
                        }
                        self.pending_task = None;
                        self.advance_active()?;
                    }
                    Suspended::Message => {
                        self.suspended = Some(Suspended::Message);
                        return Ok(StepOutcome::Message);
                    }
                    Suspended::Select => {
                        self.suspended = Some(Suspended::Select);
                        return Ok(StepOutcome::Select);
                    }
                }
            }

            if executed >= budget {
                return Ok(StepOutcome::BudgetExhausted);
            }

            let outcome = self.prepare_one()?;
            executed += 1;
            match outcome {
                Outcome::Suspend(suspended, step_outcome) => {
                    self.suspended = Some(suspended);
                    return Ok(step_outcome);
                }
                outcome => {
                    if let Some(step_outcome) = self.apply_outcome(outcome, loader)? {
                        return Ok(step_outcome);
                    }
                }
            }
        }
    }

    /// Run `script` from its first record until `END` or a failing instruction.
    ///
    /// This is the bulk driver: waits are advanced past immediately and yield
    /// records are resumed at once, so no real time is involved. `loader`
    /// resolves a script name carried by `JUMP` or `FARCALL` to the raw entry
    /// bytes, which are decoded on demand. Variable state persists across the
    /// run; the return stack and trace start empty. `name` only identifies the
    /// top-level script in error diagnostics.
    pub fn run<F>(
        &mut self,
        name: &str,
        script: Script,
        loader: &mut F,
    ) -> Result<RunOutcome, LucaError>
    where
        F: FnMut(&str) -> Result<Vec<u8>, LucaError>,
    {
        self.begin(name, script);
        let saved_clock = std::mem::replace(&mut self.clock, Box::new(ImmediateClock));
        let result = loop {
            match self.step_core(usize::MAX, loader) {
                Ok(StepOutcome::Ended) => break Ok(RunOutcome::Ended),
                Ok(StepOutcome::TextFeed) => {
                    if self.finish_textfeed().is_err() {
                        break Ok(RunOutcome::Ended);
                    }
                }
                Ok(_) => {}
                Err(error) => break Err(error),
            }
        };
        self.clock = saved_clock;
        result
    }

    fn allocate_script_id(&mut self) -> u32 {
        let id = self.next_script_id;
        self.next_script_id = self.next_script_id.wrapping_add(1);
        id
    }

    fn advance_active(&mut self) -> Result<(), LucaError> {
        let active = self
            .active
            .as_mut()
            .ok_or_else(|| LucaError::Invalid("no active script".to_string()))?;
        active.index += 1;
        Ok(())
    }

    fn current_script(&self) -> Result<Arc<Script>, LucaError> {
        self.active
            .as_ref()
            .map(|active| Arc::clone(&active.script))
            .ok_or_else(|| LucaError::Invalid("no active script".to_string()))
    }

    fn prepare_one(&mut self) -> Result<Outcome, LucaError> {
        let Vm {
            profile,
            state,
            scene,
            movie,
            active,
            trace,
            events,
            last_voice_id,
            unresolved_conditions,
            unrecorded,
            unrecorded_by_opcode,
            unrecorded_reasons,
            unimplemented,
            clock,
            movie_loader,
            image_role,
            image_info,
            wait_scan,
            host_blocking,
            pending_task,
            behavior_trace,
            ..
        } = self;
        let active = active
            .as_ref()
            .ok_or_else(|| LucaError::Invalid("no active script".to_string()))?;
        let Some(instruction) = active.script.instructions().get(active.index) else {
            return Err(LucaError::Invalid(format!(
                "script {:?} ran past its last instruction at offset {}",
                active.name,
                active.script.len()
            )));
        };
        trace.push(Step {
            script_slot:active.slot,
            script: active.id,
            pos: instruction.pos,
            opcode: instruction.opcode,
        });

        let script_slot = u16::try_from(active.slot).unwrap_or(0);
        let flag_tag = if profile.semantic(instruction.opcode)==Some(Sem::Select)
            && !profile.is_second_recorded_variant()
        {
            fixed_body(instruction)?.get(6..8)
                .map(|b|u16::from_le_bytes([b[0],b[1]]))
                .filter(|&tag|tag>>14==1 && state.tables.contains_tag(script_slot,tag))
        } else if matches!(instruction.flag, 2 | 3) {
            instruction.params.get(2..4)
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .filter(|&tag| state.tables.contains_tag(script_slot, tag))
        } else {
            None
        };
        if let Some(trace_sink) = behavior_trace.as_ref() {
            trace_sink.emit(
                "vm_step",
                None,
                None,
                serde_json::json!({
                    "phase": "exec",
                    "script": active.id,
                    "script_slot": script_slot,
                    "script_offset": instruction.pos,
                    "opcode": instruction.opcode,
                    "wait_state": wait_scan.wait_state,
                    "wait_flag": wait_scan.wait_flag,
                }),
            );
        }
        let semantic = profile.semantic(instruction.opcode);
        if semantic == Some(Sem::LogPause) {
            wait_scan.continue_bit = false;
        }
        match state.apply_with_script_slot(instruction, profile, script_slot)? {
            Applied::Handled => return Ok(Outcome::Advance),
            Applied::Unrecorded(reason) => {
                count_unrecorded(
                    unrecorded,
                    unrecorded_by_opcode,
                    unrecorded_reasons,
                    instruction.opcode,
                    reason,
                );
                return Ok(Outcome::Advance);
            }
            Applied::NotHandled => {}
        }

        let now_micros = clock.now_micros();
        if !profile.is_second_recorded_variant() {
            match semantic {
                Some(Sem::CustomMove | Sem::McShake | Sem::ShakeList) => {
                    let body=fixed_body(instruction)?;
                    let reason=match body {
                        [lo,hi,a,b] if semantic==Some(Sem::CustomMove) => {
                            let preset=u16::from_le_bytes([*a,*b]);
                            let layer=scene::LayerId::from_bytes(*lo,*hi);
                            if let Some(program)=state.tables.motion_programs.get(&preset){
                                scene.motion.start(layer,preset,program);
                                Some("CUSTOMMOVE candidate binding, native selector not proven")
                            } else {
                                let curve=state.tables.motion_presets.get(&preset);
                                (!scene.motion.pose(layer,preset,curve)).then_some("CUSTOMMOVE preset curve is not bound")
                            }
                        }
                        [lo,hi,0,0,a,b,c,d] if semantic==Some(Sem::ShakeList) => {
                            let list=u16::from_le_bytes([*a,*b]);
                            let ticks=u16::from_le_bytes([*c,*d]);
                            let layer=scene::LayerId::from_bytes(*lo,*hi);
                            let values=state.tables.shakes.get(&list).map(Vec::as_slice).unwrap_or_default();
                            (!scene.motion.shake(layer,values,ticks)).then_some("SHAKELIST references an absent path")
                        }
                        [lo,hi,fields @ ..] if semantic==Some(Sem::McShake) && fields.len()==10 => {
                            let layer=scene::LayerId::from_bytes(*lo,*hi);
                            let params=std::array::from_fn(|i|i16::from_le_bytes([fields[i*2],fields[i*2+1]]));
                            scene.motion.mc_parameters.insert(layer,params);
                            Some("MCSHAKE parameters recorded, waveform not established")
                        }
                        _=>Some("unrecorded motion layout"),
                    };
                    if let Some(reason)=reason {
                        count_unrecorded(unrecorded,unrecorded_by_opcode,unrecorded_reasons,
                            instruction.opcode,reason);
                    }
                    return Ok(Outcome::Advance);
                }
                Some(Sem::Scissor) if state.tables.scissor_first.is_some() => {
                    if let [group, slot, lo, hi] = fixed_body(instruction)? {
                        let id = scene::LayerId::from_bytes(*group, *slot);
                        let index = u16::from_le_bytes([*lo, *hi]);
                        let geometry = index.checked_sub(state.tables.scissor_first.unwrap_or(0))
                            .and_then(|n| state.tables.triangles.get(&n));
                        if let (Some(parent), Some(triangles)) = (scene.backdrop_mut(id), geometry) {
                            parent.triangles.clone_from(triangles);
                            parent.rect = [0; 4];
                        } else {
                            count_unrecorded(unrecorded, unrecorded_by_opcode, unrecorded_reasons,
                                instruction.opcode, "unbound scissor triangle list");
                        }
                        return Ok(Outcome::Advance);
                    }
                }
                Some(Sem::Stop) => {
                    if let [group, slot] = fixed_body(instruction)? {
                        let id = scene::LayerId::from_bytes(*group,*slot);
                        scene.sample(now_micros);
                        scene.stop_motion(id);
                    }
                }
                _ => {}
            }
        }
        let info = |image: u16| match image_info.as_ref() {
            Some(resolve) => resolve(image),
            None => match image_role.as_ref() {
                Some(is_base) if !is_base(image) => {
                    scene::ImageInfo::from_role(scene::ImageRole::Overlay)
                }
                _ => scene::ImageInfo::from_role(scene::ImageRole::Base),
            },
        };
        match scene::apply_at_with_info_and_profile(
            instruction,
            scene,
            now_micros,
            &info,
            profile,
        )? {
            scene::Decoded::NotHandled => {}
            scene::Decoded::Unrecorded(reason) | scene::Decoded::Degraded(reason) => {
                count_unrecorded(
                    unrecorded,
                    unrecorded_by_opcode,
                    unrecorded_reasons,
                    instruction.opcode,
                    reason,
                );
                return Ok(Outcome::Advance);
            }
            scene::Decoded::Applied => {
                if matches!(semantic,Some(Sem::ImageLoad | Sem::ImageUpdate))
                    && let [group, slot, ..]=fixed_body(instruction)?
                {
                    let id=scene::LayerId::from_bytes(*group,*slot);
                    if let Some(image)=scene.layer(id).and_then(|l|l.image)
                        && let Some(strip)=state.tables.strips.get(&image)
                    {
                        scene.cycles.start(id,*strip);
                    }
                }
                if semantic == Some(Sem::Mask)
                    && let Some(source_group) = state.tables.mask_source_group
                    && let [group, slot, ..] = fixed_body(instruction)?
                    && let Some(layer) = scene.layer_mut(scene::LayerId::from_bytes(*group, *slot))
                {
                    layer.mask = layer.mask_enabled.then_some(
                        scene::LayerId::from_bytes(source_group, layer.mask_id)
                    );
                }
                if semantic == Some(Sem::Draw) {
                    if let Some(draw) = scene.draw() {
                        wait_scan.continue_bit = draw.ctrl != 0;
                    }
                } else if semantic == Some(Sem::Wipe) {
                    wait_scan.continue_bit = false;
                }
                if let Some(trace) = behavior_trace.as_ref() {
                    trace.emit(
                        "scene_op",
                        None,
                        None,
                        serde_json::json!({
                            "script": active.id,
                            "pos": instruction.pos,
                            "opcode": instruction.opcode,
                            "script_slot": script_slot,
                        }),
                    );
                }
                // `INIT` also emits its control event through the flag layer.
                // The second recorded variant's empty-body INIT is a recorded
                // no-op, so it must not reach the flag layer's two-byte check.
                if semantic != Some(Sem::Init) || fixed_body(instruction)?.is_empty() {
                    return Ok(Outcome::Advance);
                }
            }
        }

        if semantic == Some(Sem::Task) {
            let body = fixed_body(instruction)?;
            if profile.is_second_recorded_variant() && body.len() >= 2 {
                let index = i16::from_le_bytes([body[0], body[1]]);
                if index <= 0 {
                    return Ok(Outcome::Advance);
                }
            }
            let request = crate::task::TaskRequest::from_body(body);
            let (id, recorded) = (request.id, request.has_id);
            if !recorded {
                count_unrecorded(
                    unrecorded,
                    unrecorded_by_opcode,
                    unrecorded_reasons,
                    instruction.opcode,
                    "TASK operand carries no recorded task id",
                );
            }
            *pending_task = Some(request);
            return Ok(Outcome::Suspend(
                Suspended::Task { id },
                StepOutcome::Task { id },
            ));
        }
        if semantic == Some(Sem::Ffstop) {
            // B `0x1401344B6` / A case 52 (`0x14022FD4F`): read one signed
            // byte and mutate the skip/wait globals, then continue normally.
            // It is not a host yield; the record's PC was already advanced by
            // the decoder, so the next record executes in the same frame.
            let body = fixed_body(instruction)?;
            let value = body.first().copied().unwrap_or(0) as i8;
            if body.len() != 1 {
                count_unrecorded(
                    unrecorded,
                    unrecorded_by_opcode,
                    unrecorded_reasons,
                    instruction.opcode,
                    "FFSTOP operand is not a recorded one-byte value",
                );
            }
            wait_scan.apply_ffstop(value);
            return Ok(Outcome::Advance);
        }
        if semantic == Some(Sem::MessageWait) && *host_blocking {
            let body = fixed_body(instruction)?;
            match body {
                [] => {}
                [a, b, c, d] => {
                    let first = i16::from_le_bytes([*a, *b]);
                    let second = i16::from_le_bytes([*c, *d]);
                    wait_scan.wait_timer_ticks = u32::try_from(first.max(0)).unwrap_or(0);
                    wait_scan.wait_phase = i32::from(second);
                }
                _ => count_unrecorded(
                    unrecorded,
                    unrecorded_by_opcode,
                    unrecorded_reasons,
                    instruction.opcode,
                    "MESSAGE_WAIT requires zero or two i16 operands",
                ),
            }
            events.push(Event {
                script: active.id,
                script_slot: active.slot,
                flag_tag,
                pos: instruction.pos,
                kind: EventKind::MessageWait,
            });
            return Ok(Outcome::Suspend(Suspended::Message, StepOutcome::Message));
        }
        if semantic == Some(Sem::WaitTextfeed) {
            let body = fixed_body(instruction)?;
            if !body.is_empty() {
                count_unrecorded(
                    unrecorded,
                    unrecorded_by_opcode,
                    unrecorded_reasons,
                    instruction.opcode,
                    "wait uses a fallback duration for an unrecorded operand form",
                );
            }
            return Ok(Outcome::Suspend(
                Suspended::TextFeed,
                StepOutcome::TextFeed,
            ));
        }
        if semantic == Some(Sem::WaitCount) {
            let report = scan_wait_frame(
                active.script.instructions(),
                active.index,
                profile,
                wait_scan,
            );
            let parsed = parse_wait(instruction, semantic)?;
            if !parsed.recorded {
                count_unrecorded(
                    unrecorded,
                    unrecorded_by_opcode,
                    unrecorded_reasons,
                    instruction.opcode,
                    "WAIT_COUNT uses a fallback operand form",
                );
            }
            if wait_scan.skip_active {
                return Ok(Outcome::Advance);
            }
            if !report.wait_flag && wait_scan.wait_state != WAIT_STATE_BLOCKED {
                return Ok(Outcome::Advance);
            }
            // The negative phase has an explicit count and no counter
            // selector. Keep phase-indexed waits on the existing scan path.
            if parsed.flags == -1 && parsed.duration > 0 && !profile.is_second_recorded_variant() {
                let until_micros = now_micros.saturating_add(wait_micros(parsed.ticks));
                wait_scan.wait_timer_ticks = parsed.duration as u32;
                wait_scan.wait_phase = -1;
                return Ok(Outcome::Suspend(
                    Suspended::Wait { until_micros, skippable: true },
                    StepOutcome::Waiting { until_micros },
                ));
            }
            // T29 follow-up: WAIT_COUNT has no timer; arg1 is stored and the
            // wait remains armed by the scan state until the guard clears.
            wait_scan.wait_timer_ticks = 0;
            wait_scan.wait_phase = i32::from(parsed.flags);
            return Ok(Outcome::Suspend(
                Suspended::Wait {
                    until_micros: SCAN_WAIT_NO_DEADLINE,
                    skippable: true,
                },
                StepOutcome::Waiting {
                    until_micros: SCAN_WAIT_NO_DEADLINE,
                },
            ));
        }
        if semantic == Some(Sem::WaitBskip) {
            if wait_scan.skip_active {
                return Ok(Outcome::Advance);
            }
            let body = fixed_body(instruction)?;
            let arg0 = if body.len() >= 2 {
                i16::from_le_bytes([body[0], body[1]])
            } else {
                0
            };
            let arg1 = if body.len() >= 4 {
                i16::from_le_bytes([body[2], body[3]])
            } else {
                0
            };
            wait_scan.bskip_active = arg0 != 0;
            wait_scan.wait_phase = i32::from(arg1);
            return Ok(Outcome::Advance);
        }
        if semantic == Some(Sem::SeWait) && *host_blocking && !profile.is_second_recorded_variant() {
            let channel = fixed_body(instruction)?.first().copied().unwrap_or(u8::MAX);
            let mask = match crate::vm::audio::decode_se_channel(channel) {
                crate::vm::audio::SeChannel::Fixed(index) => 1u32 << index,
                crate::vm::audio::SeChannel::Auto => u32::MAX,
                crate::vm::audio::SeChannel::Invalid(_) => {
                    count_unrecorded(unrecorded, unrecorded_by_opcode, unrecorded_reasons,
                        instruction.opcode, "invalid SE_WAIT channel");
                    return Ok(Outcome::Advance);
                }
            };
            // Always yield once so an SE earlier in the same batch reaches
            // the mixer before we decide whether the channel is idle.
            wait_scan.block();
            return Ok(Outcome::Suspend(
                Suspended::Effect { mask },
                StepOutcome::Waiting { until_micros: SCAN_WAIT_NO_DEADLINE },
            ));
        }
        if is_scan_wait(semantic) {
            let report = scan_wait_frame(
                active.script.instructions(),
                active.index,
                profile,
                wait_scan,
            );
            if !report.wait_flag && wait_scan.wait_state != WAIT_STATE_BLOCKED {
                return Ok(Outcome::Advance);
            }
            if wait_scan.wait_state != WAIT_STATE_BLOCKED {
                wait_scan.block();
            }
            return Ok(Outcome::Suspend(
                Suspended::Wait {
                    until_micros: SCAN_WAIT_NO_DEADLINE,
                    skippable: false,
                },
                StepOutcome::Waiting {
                    until_micros: SCAN_WAIT_NO_DEADLINE,
                },
            ));
        }
        if is_clock_wait(semantic) {
            let parsed = parse_wait(instruction, semantic)?;
            if !parsed.recorded {
                count_unrecorded(
                    unrecorded,
                    unrecorded_by_opcode,
                    unrecorded_reasons,
                    instruction.opcode,
                    "wait uses a fallback duration for an unrecorded operand form",
                );
            }
            if semantic == Some(Sem::WaitTime) && wait_scan.skip_active {
                return Ok(Outcome::Advance);
            }
            if semantic == Some(Sem::WaitTime)
                && parsed.duration == 0
                && profile.is_second_recorded_variant()
            {
                // T22 B: duration 0 stores the reference timestamp and
                // returns true without suspending.
                return Ok(Outcome::Advance);
            }
            let _ = (parsed._arg3, parsed._arg4);
            let duration_micros = parsed.micros.unwrap_or_else(|| wait_micros(parsed.ticks));
            let mut until_micros = clock.now_micros().saturating_add(duration_micros);
            if semantic == Some(Sem::Wait) && parsed.duration == -1 {
                until_micros=until_micros.max(now_micros.saturating_add(scene.motion.remaining()));
                for tween in scene.tweens() {
                    until_micros = until_micros.max(tween.end_micros());
                }
                if let Some(t) = scene.transition() {
                    until_micros = until_micros.max(t.end_micros());
                }
            }
            if semantic == Some(Sem::Wait) && fixed_body(instruction)?.is_empty()
                && !profile.is_second_recorded_variant()
                && let Some(transition) = scene.transition()
            {
                until_micros = until_micros.max(transition.end_micros());
            }
            let skippable = matches!(semantic, Some(Sem::Wait | Sem::WaitTime));
            if let Some(semantic) = semantic {
                if semantic == Sem::Wait && parsed.duration >= 0 {
                    wait_scan.wait_timer_ticks =
                        parsed.ticks.min(u64::from(u32::MAX)) as u32;
                    wait_scan.wait_phase = i32::from(parsed.flags);
                    wait_scan.bskip_active = false;
                } else if semantic == Sem::WaitTime {
                    wait_scan.wait_phase = i32::from(parsed.flags);
                }
            }
            return Ok(Outcome::Suspend(
                Suspended::Wait {
                    until_micros,
                    skippable,
                },
                StepOutcome::Waiting { until_micros },
            ));
        }
        match message::decode_with(instruction, profile)? {
            Decoded::NotHandled => {}
            Decoded::Unrecorded(reason) => {
                count_unrecorded(
                    unrecorded,
                    unrecorded_by_opcode,
                    unrecorded_reasons,
                    instruction.opcode,
                    reason,
                );
                return Ok(Outcome::Advance);
            }
            Decoded::Event(kind) => {
                let blocking = match &kind {
                    EventKind::Message(message) => {
                        *last_voice_id = message.voice_id;
                        *host_blocking
                    }
                    EventKind::Select(_) => *host_blocking,
                    _ => false,
                };
                events.push(Event {
                    script: active.id,
                    script_slot: active.slot,
                    flag_tag,
                    pos: instruction.pos,
                    kind,
                });
                if blocking {
                    return Ok(match events.last().map(|event| &event.kind) {
                        Some(EventKind::Select(_)) => Outcome::Suspend(
                            Suspended::Select,
                            StepOutcome::Select,
                        ),
                        _ => Outcome::Suspend(
                            Suspended::Message,
                            StepOutcome::Message,
                        ),
                    });
                }
                return Ok(Outcome::Advance);
            }
        }
        match audio::decode_with(instruction, *last_voice_id, profile)? {
            audio::Decoded::NotHandled => {}
            audio::Decoded::Unrecorded(reason) => {
                count_unrecorded(
                    unrecorded,
                    unrecorded_by_opcode,
                    unrecorded_reasons,
                    instruction.opcode,
                    reason,
                );
                return Ok(Outcome::Advance);
            }
            audio::Decoded::Command(command) => {
                events.push(Event {
                    script: active.id,
                    script_slot: active.slot,
                    flag_tag,
                    pos: instruction.pos,
                    kind: EventKind::Audio(command),
                });
                return Ok(Outcome::Advance);
            }
        }
        match flag::apply_with(instruction, state, profile)? {
            flag::Decoded::NotHandled => {}
            flag::Decoded::Unrecorded(reason) => {
                count_unrecorded(
                    unrecorded,
                    unrecorded_by_opcode,
                    unrecorded_reasons,
                    instruction.opcode,
                    reason,
                );
                return Ok(Outcome::Advance);
            }
            flag::Decoded::Applied => return Ok(Outcome::Advance),
            flag::Decoded::Control(event) => {
                events.push(Event {
                    script: active.id,
                    script_slot: active.slot,
                    flag_tag,
                    pos: instruction.pos,
                    kind: EventKind::Control(event),
                });
                return Ok(Outcome::Advance);
            }
        }

        match movie::decode_with(instruction, profile)? {
            movie::Decoded::NotHandled => {}
            movie::Decoded::Unrecorded(reason) => {
                count_unrecorded(
                    unrecorded,
                    unrecorded_by_opcode,
                    unrecorded_reasons,
                    instruction.opcode,
                    reason,
                );
                return Ok(Outcome::Advance);
            }
            movie::Decoded::Command(command) => {
                if let Some(loader) = movie_loader.as_mut() {
                    match loader(&command.name) {
                        Ok(source) if *host_blocking && !profile.is_second_recorded_variant() =>
                            movie.play(&command.name, command.image, source)?,
                        Ok(source) => movie.open(&command.name, command.image, source),
                        Err(error) if *host_blocking => {
                            movie.record_missing(&command.name, &error);
                            return Err(error);
                        }
                        Err(error) => movie.record_missing(&command.name, &error),
                    }
                }
                events.push(Event {
                    script: active.id,
                    script_slot: active.slot,
                    flag_tag,
                    pos: instruction.pos,
                    kind: EventKind::Movie(command),
                });
                if movie.active() {
                    wait_scan.block();
                    return Ok(Outcome::Suspend(Suspended::Movie, StepOutcome::Waiting {
                        until_micros: SCAN_WAIT_NO_DEADLINE,
                    }));
                }
                return Ok(Outcome::Advance);
            }
        }

        if semantic == Some(Sem::CharVolume) {
            let body = fixed_body(instruction)?;
            let arg = body
                .get(..2)
                .map(|bytes| i16::from_le_bytes([bytes[0], bytes[1]]))
                .unwrap_or(0);
            wait_scan.char_volume = arg as u16;
            return Ok(Outcome::Advance);
        }

        if semantic == Some(Sem::Ex) {
            // B `0x14012D1E1` and A `0x1402276C7` are the jump-table default
            // case: EX has no main-handler arm and returns without consuming
            // operands. The 7/999/5 operand rule belongs to the wait scanner.
            return Ok(Outcome::Advance);
        }

        if semantic == Some(Sem::Printf) && !profile.is_second_recorded_variant()
            && let [lo, hi, words @ .., 0, 0] = fixed_body(instruction)?
            && words.len().is_multiple_of(2)
        {
            let message = decode_utf16(words)?;
            if let Some(trace) = behavior_trace.as_ref() {
                // Trace the diagnostic without copying game text to a log.
                trace.emit("script_printf",None,None,serde_json::json!({
                    "channel": u16::from_le_bytes([*lo,*hi]),
                    "script_slot": script_slot, "offset":instruction.pos,
                    "characters": message.chars().count(),
                }));
            }
            return Ok(Outcome::Advance);
        }
        if matches!(semantic, Some(Sem::Dialog | Sem::Printf | Sem::TaskScrVar)) {
            if fixed_words(instruction.flag).is_none() {
                count_unrecorded(
                    unrecorded,
                    unrecorded_by_opcode,
                    unrecorded_reasons,
                    instruction.opcode,
                    "flag above the recorded range",
                );
            } else {
                fixed_body(instruction)?;
                let reason = match semantic {
                    Some(Sem::Dialog) => "DIALOG operand semantics are not recorded",
                    Some(Sem::Printf) => "PRINTF operand semantics are not recorded",
                    _ => "TASKSCRVAR operand semantics are not recorded",
                };
                count_unrecorded(
                    unrecorded,
                    unrecorded_by_opcode,
                    unrecorded_reasons,
                    instruction.opcode,
                    reason,
                );
            }
            return Ok(Outcome::Advance);
        }

        let action = parse_action(
            instruction,
            state,
            unresolved_conditions,
            unimplemented,
            semantic,
            profile,
        )?;
        Ok(match action {
            Action::Advance => Outcome::Advance,
            Action::Jump(target) => Outcome::Jump(target),
            Action::Call { target, aux } => Outcome::Call { target, aux },
            Action::FarCall {
                name,
                target,
                aux,
                args,
            } => Outcome::FarCall {
                name,
                target,
                aux,
                args,
            },
            Action::JumpScript { name, target } => Outcome::JumpScript { name, target },
            Action::Return => Outcome::Return,
            Action::End => Outcome::End,
        })
    }

    fn apply_outcome<F>(
        &mut self,
        outcome: Outcome,
        loader: &mut F,
    ) -> Result<Option<StepOutcome>, LucaError>
    where
        F: FnMut(&str) -> Result<Vec<u8>, LucaError>,
    {
        match outcome {
            Outcome::Advance => {
                self.advance_active()?;
                Ok(None)
            }
            Outcome::Jump(target) => {
                let script = self.current_script()?;
                let index = resolve_target(&script, target)?;
                self.active
                    .as_mut()
                    .ok_or_else(|| LucaError::Invalid("no active script".to_string()))?
                    .index = index;
                Ok(None)
            }
            Outcome::Call { target, aux } => {
                let (frame, index) = {
                    let active = self
                        .active
                        .as_ref()
                        .ok_or_else(|| LucaError::Invalid("no active script".to_string()))?;
                    let index = resolve_target(&active.script, target)?;
                    let (build_time, handle) = self.frame_metadata(active.slot);
                    let frame = Frame {
                        id: active.id,
                        name: active.name.clone(),
                        script: Arc::clone(&active.script),
                        index: active.index + 1,
                        slot: active.slot,
                        aux,
                        build_time,
                        handle,
                    };
                    (frame, index)
                };
                self.frames.push(frame);
                self.active
                    .as_mut()
                    .ok_or_else(|| LucaError::Invalid("no active script".to_string()))?
                    .index = index;
                Ok(None)
            }
            Outcome::FarCall {
                name,
                target,
                aux,
                args,
            } => {
                if args.len() > usize::from(u16::MAX - 20_001) + 1 {
                    return Err(LucaError::Invalid("FARCALL argument index overflows".into()));
                }
                let callee_slot = self
                    .script_slots
                    .as_ref()
                    .and_then(|resolver| resolver(&name))
                    .unwrap_or(0);
                let bytes = loader(&name)?;
                let callee = script::decode(&bytes)?;
                let index = resolve_target(&callee, target)?;
                let frame = {
                    let active = self
                        .active
                        .as_ref()
                        .ok_or_else(|| LucaError::Invalid("no active script".to_string()))?;
                    let (build_time, handle) = self.frame_metadata(active.slot);
                    Frame {
                        id: active.id,
                        name: active.name.clone(),
                        script: Arc::clone(&active.script),
                        index: active.index + 1,
                        slot: active.slot,
                        aux,
                        build_time,
                        handle,
                    }
                };
                // Do not partially write arguments if loading the callee,
                // decoding its body, or checking the target failed.
                for (offset,value) in args.into_iter().enumerate() {
                    self.state.set_int(20_001+offset as u16,value);
                }
                self.frames.push(frame);
                let id = self.allocate_script_id();
                self.active = Some(Active {
                    id,
                    name,
                    script: Arc::new(callee),
                    index,
                    slot: callee_slot,
                });
                Ok(None)
            }
            Outcome::JumpScript { name, target } => {
                let next_slot = self
                    .script_slots
                    .as_ref()
                    .and_then(|resolver| resolver(&name))
                    .unwrap_or(0);
                let bytes = loader(&name)?;
                let next = script::decode(&bytes)?;
                let index = resolve_target(&next, target)?;
                let id = self.allocate_script_id();
                self.active = Some(Active {
                    id,
                    name,
                    script: Arc::new(next),
                    index,
                    slot: next_slot,
                });
                Ok(None)
            }
            Outcome::Return => {
                // Both recorded variants treat RETURN/FARRETURN with an empty
                // stack as a no-op that advances past the record (T22 empty
                // stack paths), not as a VM error.
                if !self.pop_caller() {
                    self.advance_active()?;
                }
                Ok(None)
            }
            Outcome::End => Ok(Some(StepOutcome::Ended)),
            Outcome::Suspend(_, _) => unreachable!("suspensions are handled by step_core"),
        }
    }
}

fn count_unrecorded(
    total: &mut usize,
    by_opcode: &mut BTreeMap<u8, usize>,
    reasons: &mut BTreeMap<&'static str, usize>,
    opcode: u8,
    reason: &'static str,
) {
    *total += 1;
    *by_opcode.entry(opcode).or_insert(0) += 1;
    *reasons.entry(reason).or_insert(0) += 1;
}

fn is_scan_wait(semantic: Option<Sem>) -> bool {
    matches!(
        semantic,
        Some(
            Sem::CounterWait
                | Sem::BgmWaitStart
                | Sem::BgmWaitFade
                | Sem::SeWait
                | Sem::SeWaitCount
                | Sem::SeWaitFade
        )
    )
}

fn is_clock_wait(semantic: Option<Sem>) -> bool {
    matches!(
        semantic,
        Some(Sem::MessageWait | Sem::Wait | Sem::WaitTime)
    )
}

struct WaitOperand {
    ticks: u64,
    /// Explicit microseconds for handlers whose duration is already a time
    /// value rather than a 60 Hz tick count.
    micros: Option<u64>,
    duration: i32,
    flags: i16,
    /// Optional signed bytes read by the original handlers after the two
    /// `i16` words; kept for the recorded operand layout and diagnostics.
    _arg3: i8,
    _arg4: i8,
    /// The operand matches a recorded shape; `false` means a fallback was used
    /// and the caller must count the diagnostic.
    recorded: bool,
}

/// Read the wait duration from the recorded operand forms
/// (`tasks/LUCA-SPEC.md` §4.8). Forms outside the recording wait one tick and
/// report `recorded = false` instead of being interpreted as a duration.
fn read_wait_i16(body: &[u8], at: usize, default: i16) -> i16 {
    body.get(at..at + 2)
        .map(|bytes| i16::from_le_bytes([bytes[0], bytes[1]]))
        .unwrap_or(default)
}

fn read_wait_i8(body: &[u8], at: usize, default: i8) -> i8 {
    body.get(at).copied().map(|byte| byte as i8).unwrap_or(default)
}

fn parse_wait(
    instruction: &OwnedInstruction,
    semantic: Option<Sem>,
) -> Result<WaitOperand, LucaError> {
    let body = fixed_body(instruction)?;
    // B `0x14012DD12` / A `0x1402286D9`: signed i16 duration, signed i16
    // flags, then two signed i8 optional arguments, each independently
    // defaulted when the body ends early. WAIT_TIME instead carries an i32
    // millisecond duration and an optional i8 mode defaulting to -1.
    let mut duration = match semantic {
        Some(Sem::WaitTime) => body
            .get(..4)
            .map(|bytes| i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
            .unwrap_or(0),
        Some(Sem::Wait) if body.len() >= 2 => i32::from(read_wait_i16(body, 0, -1)),
        Some(Sem::WaitCount) if body.len() >= 2 => {
            i32::from(read_wait_i16(body, 0, 0))
        }
        _ => 0,
    };
    let mut flags = if matches!(semantic, Some(Sem::Wait | Sem::WaitCount)) {
        read_wait_i16(body, 2, 0)
    } else if semantic == Some(Sem::WaitTime) {
        i16::from(read_wait_i8(body, 4, -1))
    } else {
        0
    };
    let arg3 = read_wait_i8(body, 4, -1);
    let arg4 = read_wait_i8(body, 5, -1);
    let mut recorded = match semantic {
        Some(Sem::Wait) => matches!(body.len(), 0 | 2 | 4 | 6),
        Some(Sem::WaitCount) => matches!(body.len(), 0 | 2 | 4 | 6),
        Some(Sem::WaitTime) => matches!(body.len(), 4 | 5),
        Some(Sem::MessageWait) => matches!(body.len(), 0 | 4),
        _ => false,
    };
    let mut ticks;
    if semantic == Some(Sem::MessageWait) {
        duration = 1;
        ticks = 1;
    } else if semantic == Some(Sem::Wait) && body.is_empty() {
        // The no-argument form is kept as the existing one-tick fallback:
        // A's reader defaults to 0 while B's defaults to -1, and the source's
        // remaining UI/task branch is still [open].
        duration = 1;
        flags = 0;
        recorded = true;
        ticks = 1;
    } else if semantic == Some(Sem::WaitTime) {
        ticks = 0;
    } else if semantic == Some(Sem::Wait) && duration == -1 {
        // A pending motion barrier is also a frame boundary if no animation
        // is in flight. Its actual deadline is resolved against the scene.
        ticks = 1;
    } else if duration < 0 {
        duration = 1;
        flags = 0;
        recorded = false;
        ticks = 1;
    } else {
        ticks = u64::try_from(duration).unwrap_or(0);
    }
    if semantic == Some(Sem::Wait) && body.len() == 1 {
        duration = 1;
        flags = 0;
        recorded = false;
        ticks = 1;
    }
    let micros = if semantic == Some(Sem::WaitTime) {
        Some(u64::try_from(duration.max(0)).unwrap_or(0).saturating_mul(1000))
    } else {
        None
    };
    Ok(WaitOperand {
        ticks,
        micros,
        duration,
        flags,
        _arg3: arg3,
        _arg4: arg4,
        recorded,
    })
}

fn wait_micros(ticks: u64) -> u64 {
    u64::try_from(u128::from(ticks) * 1_000_000 / u128::from(WAIT_TICKS_PER_SECOND))
        .unwrap_or(u64::MAX)
}

fn parse_action(
    instruction: &OwnedInstruction,
    state: &State,
    unresolved_conditions: &mut usize,
    unimplemented: &mut BTreeMap<u8, usize>,
    semantic: Option<Sem>,
    profile: &ScriptProfile,
) -> Result<Action, LucaError> {
    let opcode = instruction.opcode;
    let Some(semantic) = semantic.filter(|semantic| {
        matches!(
            semantic,
            Sem::Goto
                | Sem::Ongoto
                | Sem::Gosub
                | Sem::Ify
                | Sem::Ifn
                | Sem::Return
                | Sem::Jump
                | Sem::Farcall
                | Sem::Farrreturn
                | Sem::End
                | Sem::StartupBegin
                | Sem::StartupEnd
        )
    }) else {
        // Unknown and known-but-unimplemented opcodes share this diagnostic
        // path: count by opcode, let the trace record the step, and advance by
        // the record's own decoded length. Scan-model waits never reach here
        // because `is_scan_wait` handles them first; EX and the recognized
        // flow diagnostics are handled before this fallback. `WAIT` exact
        // main-handler operand semantics remain [open] rather than guessed.
        *unimplemented.entry(opcode).or_insert(0) += 1;
        return Ok(Action::Advance);
    };

    let body = fixed_body(instruction)?;
    match semantic {
        Sem::Goto => Ok(Action::Jump(read_target("GOTO", body)?)),
        Sem::Ify | Sem::Ifn => {
            let Some((expression, rest)) = split_expression(body)? else {
                return Err(LucaError::Invalid(format!(
                    "opcode {opcode} carries no inline condition expression"
                )));
            };
            let target = read_target("conditional jump", rest)?;
            let value = match state.evaluate(expression)? {
                Some(value) => value,
                None => {
                    *unresolved_conditions += 1;
                    return Ok(Action::Advance);
                }
            };
            let jump = if semantic == Sem::Ify {
                value != 0
            } else {
                value == 0
            };
            Ok(if jump {
                Action::Jump(target)
            } else {
                Action::Advance
            })
        }
        Sem::Ongoto => parse_ongoto(body, state, unresolved_conditions),
        Sem::Gosub => {
            if profile.is_second_recorded_variant() {
                if body.len() != 2 {
                    return Err(LucaError::Invalid(format!(
                        "GOSUB carries {} bytes after the fixed words, expected 2",
                        body.len()
                    )));
                }
                let target = i16::from_le_bytes([body[0], body[1]]);
                if target < 0 {
                    return Err(LucaError::Invalid(format!(
                        "GOSUB target {target} is negative"
                    )));
                }
                return Ok(Action::Call {
                    target: target as u32,
                    aux: 0,
                });
            }
            if body.len() != 6 {
                return Err(LucaError::Invalid(format!(
                    "GOSUB carries {} bytes after the fixed words, expected 6",
                    body.len()
                )));
            }
            let aux = u16::from_le_bytes([body[0], body[1]]);
            Ok(Action::Call {
                target: read_target("GOSUB", &body[2..])?,
                aux,
            })
        }
        Sem::Jump => {
            let (label, rest) = decode_signed_label(body)?;
            let target = if rest.is_empty() {
                0
            } else {
                read_target("JUMP", rest)?
            };
            Ok(if label.is_empty() {
                Action::Jump(target)
            } else {
                Action::JumpScript {
                    name: label,
                    target,
                }
            })
        }
        Sem::Farcall => {
            if body.len() < 2 {
                return Err(LucaError::Invalid(
                    "FARCALL is shorter than its selector word".to_string(),
                ));
            }
            let aux = u16::from_le_bytes([body[0], body[1]]);
            let (name, rest) = decode_signed_label(&body[2..])?;
            let (target, mut rest) = if rest.len() < 4 {
                (0u32, rest)
            } else {
                let (target_bytes, tail) = rest.split_at(4);
                (
                    u32::from_le_bytes([
                        target_bytes[0],
                        target_bytes[1],
                        target_bytes[2],
                        target_bytes[3],
                    ]),
                    tail,
                )
            };
            let mut args = Vec::new();
            while !rest.is_empty() {
                let Some((expression, tail)) = split_expression(rest)? else {
                    return Err(LucaError::Invalid(
                        "FARCALL argument is not an inline expression".to_string(),
                    ));
                };
                let value = match state.evaluate(expression)? {
                    Some(value) => value,
                    None => {
                        *unresolved_conditions += 1;
                        return Ok(Action::Advance);
                    }
                };
                rest = tail;
                if value == 0xcccc_ccccu32.cast_signed() {
                    break;
                }
                args.push(value);
            }
            Ok(Action::FarCall {
                name,
                target,
                aux,
                args,
            })
        }
        Sem::Return | Sem::Farrreturn => {
            if !body.is_empty() {
                return Err(LucaError::Invalid(format!(
                    "opcode {opcode} carries {} bytes after the fixed words",
                    body.len()
                )));
            }
            Ok(Action::Return)
        }
        Sem::End => {
            if !body.is_empty() {
                return Err(LucaError::Invalid(format!(
                    "END carries {} bytes after the fixed words",
                    body.len()
                )));
            }
            Ok(Action::End)
        }
        Sem::StartupBegin | Sem::StartupEnd => {
            if !body.is_empty() {
                return Err(LucaError::Invalid(format!(
                    "opcode {opcode} carries {} bytes after the fixed words",
                    body.len()
                )));
            }
            Ok(Action::Advance)
        }
        _ => unreachable!("the match above accepts only control-flow semantics"),
    }
}

/// `ONGOTO`: the working layout reads an inline selector expression followed by
/// a `u16` path count and that many `u32` offsets. A recorded variant instead
/// follows the selector with fixed six-byte entries (a reserved `u16` and one
/// `u32` offset) whose number is implied by the remaining length. The selector
/// value indexes the entry table; a value outside it falls through.
fn parse_ongoto(
    body: &[u8],
    state: &State,
    unresolved_conditions: &mut usize,
) -> Result<Action, LucaError> {
    let Some((expression, rest)) = split_expression(body)? else {
        return Err(LucaError::Invalid(
            "ONGOTO carries no inline selector expression".to_string(),
        ));
    };
    let value = match state.evaluate(expression)? {
        Some(value) => value,
        None => {
            *unresolved_conditions += 1;
            return Ok(Action::Advance);
        }
    };
    let value = if value < 0 { value + 0x100 } else { value };
    if value < 0 {
        return Ok(Action::Advance);
    }
    let count = usize::try_from(value)
        .ok()
        .and_then(|count| count.checked_add(1))
        .ok_or_else(|| LucaError::Invalid("ONGOTO path count overflows".to_string()))?;
    let mut cursor = rest;
    let mut label = String::new();
    let mut target = -1i32;
    for _ in 0..count {
        let (decoded, after_label) = decode_signed_label(cursor)?;
        if !decoded.is_empty() {
            label = decoded;
        }
        let Some((target_bytes, after_target)) = after_label.split_at_checked(4) else {
            return Err(LucaError::Invalid(
                "ONGOTO path target is truncated".to_string(),
            ));
        };
        target = i32::from_le_bytes([
            target_bytes[0],
            target_bytes[1],
            target_bytes[2],
            target_bytes[3],
        ]);
        cursor = after_target;
    }
    if !cursor.is_empty() {
        return Err(LucaError::Invalid(format!(
            "ONGOTO carries {} trailing bytes",
            cursor.len()
        )));
    }
    let Ok(target) = u32::try_from(target) else {
        return Ok(Action::Advance);
    };
    Ok(if label.is_empty() {
        Action::Jump(target)
    } else {
        Action::JumpScript { name: label, target }
    })
}

fn read_target(name: &str, bytes: &[u8]) -> Result<u32, LucaError> {
    let Ok(array) = <[u8; 4]>::try_from(bytes) else {
        return Err(LucaError::Invalid(format!(
            "{name} target needs 4 bytes, {} follow",
            bytes.len()
        )));
    };
    Ok(u32::from_le_bytes(array))
}

/// Signed-i16-count label used by second-variant JUMP/FARCALL/ONGOTO:
/// positive count is UTF-16 plus a terminator word, zero is empty, negative
/// is `abs(count)` narrow bytes plus a one-byte terminator.
pub(crate) fn decode_signed_label(bytes: &[u8]) -> Result<(String, &[u8]), LucaError> {
    let Some((count_bytes, rest)) = bytes.split_at_checked(2) else {
        return Err(LucaError::Invalid(
            "signed label is shorter than its count word".to_string(),
        ));
    };
    let count = i16::from_le_bytes([count_bytes[0], count_bytes[1]]);
    match count {
        0 => Ok((String::new(), rest)),
        n if n > 0 => {
            let units = usize::from(n as u16);
            let bytes_needed = units
                .checked_mul(2)
                .and_then(|raw| raw.checked_add(2))
                .ok_or_else(|| LucaError::Invalid("signed label length overflows".to_string()))?;
            let Some((field, tail)) = rest.split_at_checked(bytes_needed) else {
                return Err(LucaError::Invalid(
                    "positive signed label is truncated".to_string(),
                ));
            };
            if field[units * 2..] != [0, 0] {
                return Err(LucaError::Invalid(
                    "positive signed label has no terminator word".to_string(),
                ));
            }
            Ok((decode_utf16(&field[..units * 2])?, tail))
        }
        n => {
            let length = usize::from(n.unsigned_abs());
            let Some((field, tail)) = rest.split_at_checked(length + 1) else {
                return Err(LucaError::Invalid(
                    "negative signed label is truncated".to_string(),
                ));
            };
            if field[length] != 0 {
                return Err(LucaError::Invalid(
                    "negative signed label has no terminator byte".to_string(),
                ));
            }
            Ok((decode_name(&field[..length])?, tail))
        }
    }
}

fn decode_name(bytes: &[u8]) -> Result<String, LucaError> {
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|error| LucaError::Invalid(format!("script name is not UTF-8: {error}")))
}

fn resolve_target(script: &Script, target: u32) -> Result<usize, LucaError> {
    let offset = usize::try_from(target)
        .map_err(|_| LucaError::Invalid(format!("jump target {target} does not fit usize")))?;
    script.instruction_at(offset).ok_or_else(|| {
        LucaError::Invalid(format!(
            "jump target {offset} is not an instruction boundary"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{Instr, script};
    use crate::script::opcode::DEFAULT;
    use crate::vm::state::WAIT_STATE_BLOCKED;

    fn opcode(name: &str) -> u8 {
        DEFAULT
            .iter()
            .find(|entry| entry.name == name)
            .expect("recorded opcode")
            .opcode
    }

    fn vm_for(instrs: &[Instr]) -> Vm {
        let decoded = script::decode(&script(instrs)).expect("fixture decodes");
        let mut vm = Vm::new(State::with_seed(1));
        vm.begin("test", decoded);
        vm
    }

    #[test]
    fn explicit_zero_flag_disables_an_unlocked_item() {
        let mut vm = vm_for(&[
            Instr::new(opcode("SETCGFLAG"),0,vec![1,0]),
            Instr::new(opcode("SETBGMFLAG"),0,vec![2,0,0,0]),
            Instr::new(opcode("SETCGFLAG"),0,vec![1,0,0]),
            Instr::new(opcode("SETBGMFLAG"),0,vec![2,0,0,0,0]),
            Instr::new(opcode("END"),0,Vec::new()),
        ]);
        vm.step(2).unwrap();
        assert!(vm.state().cg_flag(1) && vm.state().bgm_flag(2));
        vm.step(3).unwrap();
        assert!(!vm.state().cg_flag(1) && !vm.state().bgm_flag(2));
        assert_eq!(vm.unrecorded(),0);
    }

    #[test]
    fn dialog_button_one_is_distinct_from_zero_based_select() {
        let mut b=vec![5,0,8,0,3,0];
        b.extend("A\nB\0".encode_utf16().flat_map(u16::to_le_bytes));
        let mut vm=vm_for(&[Instr::new(opcode("DIALOG"),0,b),Instr::new(opcode("END"),0,Vec::new())]);
        vm.set_host_blocking(true);
        assert_eq!(vm.step(4).unwrap(),StepOutcome::Select);
        let EventKind::Select(select) = &vm.events()[0].kind else { panic!("dialog expected") };
        let mut menu=crate::text::select::SelectMenu::without_metrics(select,&select.texts[0],vm.state());
        assert_eq!(menu.items.len(),2);
        menu.apply(crate::text::select::SelectAction::Confirm);
        assert_eq!(menu.commit(vm.state_mut()),Some(1));
        vm.acknowledge().unwrap();
        assert_eq!(vm.step(4).unwrap(),StepOutcome::Ended);
        assert_eq!(vm.state().int(5),1);
    }

    #[test]
    fn restore_rejects_an_offset_inside_a_record_before_mutating() {
        let mut vm = vm_for(&[Instr::new(opcode("END"), 0, Vec::new())]);
        vm.state_mut().set_int(17, 91);
        let before = vm.script_position();
        let bytes = script(&[Instr::new(opcode("END"), 0, Vec::new())]);
        vm.set_loader(move |_| Ok(bytes.clone()));
        let invalid = crate::save::native::NativeScriptPosition {
            script_slot: 2, script_offset: 1,
        };
        assert!(vm.restore_snapshot(State::new(), scene::Scene::new(), Some("other"), Some(invalid)).is_err());
        assert_eq!(vm.script_position(), before);
        assert_eq!(vm.state().int(17), 91);
        assert_eq!(vm.script_name().as_deref(), Some("test"));
    }

    #[test]
    fn effect_wait_yields_then_observes_only_the_named_channel() {
        let mut vm = vm_for(&[
            Instr::new(opcode("SE_WAIT"), 0, vec![3]),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.set_host_blocking(true);
        let waiting = StepOutcome::Waiting { until_micros: SCAN_WAIT_NO_DEADLINE };
        assert_eq!(vm.step(8).unwrap(), waiting);
        vm.set_effect_channels((1 << 3) | (1 << 9));
        assert_eq!(vm.step(8).unwrap(), waiting);
        vm.set_effect_channels(1 << 9);
        assert_eq!(vm.step(8).unwrap(), StepOutcome::Ended);
    }

    fn second_profile() -> ScriptProfile {
        let mut names: Vec<String> = DEFAULT
            .iter()
            .map(|entry| entry.name.to_owned())
            .collect();
        names[44] = "LOG_PAUSE".to_owned();
        names[51] = "FFSTOP".to_owned();
        ScriptProfile::from_names(
            &names,
            crate::script::profile::ScriptLayout::MULTILINGUAL,
        )
        .with_behavior(crate::script::profile::ScriptBehavior {
            extended_operands: true,
            ..Default::default()
        })
    }

    #[test]
    fn wait_count_arms_scan_state_without_clock_conversion() {
        let mut vm = vm_for(&[
            Instr::new(opcode("WAIT_COUNT"), 0, Vec::new()),
            Instr::new(opcode("LOG_END"), 0, vec![0, 0]),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(
            vm.step(8).expect("step"),
            StepOutcome::Waiting {
                until_micros: u64::MAX
            }
        );
        assert!(vm.wait_scan().wait_flag);
        assert_eq!(vm.wait_scan().wait_state, WAIT_STATE_BLOCKED);
        assert!(vm.waiting_on_skippable_wait());
        assert!(vm.skip_wait());
        assert_eq!(vm.step(8).expect("advance"), StepOutcome::Ended);
        assert!(!vm.wait_scan().wait_flag);
    }

    #[test]
    fn scan_wait_family_has_no_guessed_duration_and_is_not_skippable() {
        let mut vm = vm_for(&[
            Instr::new(opcode("BGM_WAIT_START"), 0, Vec::new()),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(
            vm.step(8).expect("step"),
            StepOutcome::Waiting {
                until_micros: u64::MAX
            }
        );
        assert_eq!(vm.wait_scan().wait_state, WAIT_STATE_BLOCKED);
        assert_eq!(vm.unrecorded(), 0);
        assert!(!vm.waiting_on_skippable_wait());
        assert!(!vm.skip_wait());
    }

    #[test]
    fn wait_count_guard_suppresses_arming() {
        let mut vm = vm_for(&[
            Instr::new(opcode("WAIT_COUNT"), 0, Vec::new()),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.wait_scan_mut().wait_count_enabled = false;
        assert_eq!(vm.step(8).expect("step"), StepOutcome::Ended);
        assert!(!vm.wait_scan().wait_flag);
    }

    #[test]
    fn ex_default_handler_is_a_noop_for_recorded_and_other_codes() {
        for code in [7u16, 999, 5, 3] {
            let mut vm = vm_for(&[
                Instr::new(opcode("EX"), 0, code.to_le_bytes().to_vec()),
                Instr::new(opcode("END"), 0, Vec::new()),
            ]);
            assert_eq!(vm.step(8).expect("EX and END"), StepOutcome::Ended);
            assert_eq!(vm.trace().len(), 2);
            assert!(vm.unimplemented().is_empty());
            assert_eq!(vm.unrecorded(), 0);
        }
    }

    #[test]
    fn ex_default_handler_does_not_validate_or_diagnose_operands() {
        for body in [Vec::new(), vec![1, 2, 3]] {
            let mut vm = vm_for(&[
                Instr::new(opcode("EX"), 0, body),
                Instr::new(opcode("END"), 0, Vec::new()),
            ]);
            assert_eq!(vm.step(8).expect("EX and END"), StepOutcome::Ended);
            assert_eq!(vm.trace().len(), 2);
            assert!(vm.unimplemented().is_empty());
            assert_eq!(vm.unrecorded(), 0);
        }
    }

    #[test]
    fn wait_reads_signed_duration_and_flags_for_second_variant() {
        let bytes = [10u8, 0, 8, 0];
        let mut vm = vm_for(&[
            Instr::new(opcode("WAIT"), 0, bytes.to_vec()),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.set_profile(second_profile());
        let expected = wait_micros(10);
        assert_eq!(
            vm.step(8).expect("wait"),
            StepOutcome::Waiting {
                until_micros: expected
            }
        );
        assert_eq!(vm.wait_scan().wait_timer_ticks, 10);
        assert_eq!(vm.wait_scan().wait_phase, 8);
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn wait_bskip_advances_without_timer_and_sets_active_marker() {
        let mut body = 60u16.to_le_bytes().to_vec();
        body.extend_from_slice(&2u16.to_le_bytes());
        let mut vm = vm_for(&[
            Instr::new(opcode("WAIT_BSKIP"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(vm.step(8).expect("bskip advance"), StepOutcome::Ended);
        assert_eq!(vm.wait_scan().wait_timer_ticks, 0);
        assert_eq!(vm.wait_scan().wait_phase, 2);
        assert!(vm.wait_scan().bskip_active);

        let mut empty = vm_for(&[
            Instr::new(opcode("WAIT_BSKIP"), 0, Vec::new()),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(empty.step(8).expect("no wait"), StepOutcome::Ended);
        assert_eq!(empty.trace().len(), 2);
        assert_eq!(empty.unrecorded(), 0);
        assert!(!empty.wait_scan().bskip_active);
    }

    #[test]
    fn wait_count_arms_scan_wait_without_timer() {
        let mut body = 180u16.to_le_bytes().to_vec();
        body.extend_from_slice(&2u16.to_le_bytes());
        let mut vm = vm_for(&[
            Instr::new(opcode("WAIT_COUNT"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(
            vm.step(8).expect("wait count"),
            StepOutcome::Waiting {
                until_micros: SCAN_WAIT_NO_DEADLINE
            }
        );
        assert_eq!(vm.wait_scan().wait_timer_ticks, 0);
        assert_eq!(vm.wait_scan().wait_phase, 2);
        assert_eq!(vm.wait_scan().wait_state, WAIT_STATE_BLOCKED);
        assert!(vm.wait_scan().wait_flag);
    }

    #[test]
    fn recorded_noop_opcodes_advance_without_operands() {
        for name in [
            "EQUV",
            "FRAMEON",
            "FRAMEOFF",
            "FW",
            "VIB_FILE",
            "BACKJUMP_LOG_RESTORE_POINT",
            "TEXTURE_PREFETCH",
            "CLOSE_PRELOAD_FILE",
            "CLEAR_UNDO_INFO",
        ] {
            let mut vm = vm_for(&[
                Instr::new(opcode(name), 0, Vec::new()),
                Instr::new(opcode("END"), 0, Vec::new()),
            ]);
            assert_eq!(vm.step(8).expect("noop"), StepOutcome::Ended);
            assert_eq!(vm.unrecorded(), 0, "{name}");
            assert!(vm.unimplemented().is_empty(), "{name}");
        }
    }

    #[test]
    fn ffstop_reads_one_signed_byte_advances_and_clears_wait_timer() {
        // 0xFF is read by the signed i8 reader as -1, so it clears the wait
        // timer just like the negative reset branch.
        for value in [0u8, 1, 3, 255] {
            let mut vm = vm_for(&[
                Instr::new(opcode("FFSTOP"), 0, vec![value]),
                Instr::new(opcode("END"), 0, Vec::new()),
            ]);
            vm.wait_scan_mut().wait_timer_ticks = 90;
            vm.wait_scan_mut().bskip_active = true;
            vm.wait_scan_mut().wait_flag = true;
            assert_eq!(vm.step(8).expect("ffstop"), StepOutcome::Ended);
            assert_eq!(vm.trace().len(), 2);
            assert_eq!(vm.unrecorded(), 0);
            assert_eq!(vm.wait_scan().wait_timer_ticks, 0);
            assert!(!vm.wait_scan().bskip_active);
            assert!(!vm.wait_scan().wait_flag);
        }

        // 2 and 4+ fall through the recorded selector without the timer reset.
        for value in [2u8, 255 - 250] {
            let mut vm = vm_for(&[
                Instr::new(opcode("FFSTOP"), 0, vec![value]),
                Instr::new(opcode("END"), 0, Vec::new()),
            ]);
            vm.wait_scan_mut().wait_timer_ticks = 90;
            assert_eq!(vm.step(8).expect("ffstop"), StepOutcome::Ended);
            assert_eq!(vm.wait_scan().wait_timer_ticks, 90);
        }
    }

    #[test]
    fn recognized_flow_opcodes_are_explicit_diagnostics_not_unimplemented() {
        for (name, body) in [
            ("DIALOG", Vec::new()),
            ("PRINTF", Vec::new()),
            ("TASKSCRVAR", Vec::new()),
            ("TROPHY", vec![1, 0]),
            ("VIB_PLAY", Vec::new()),
            ("VIB_STOP", Vec::new()),
        ] {
            let mut vm = vm_for(&[
                Instr::new(opcode(name), 0, body),
                Instr::new(opcode("END"), 0, Vec::new()),
            ]);
            assert_eq!(
                vm.step(8).expect("diagnostic advance"),
                StepOutcome::Ended
            );
            assert!(
                vm.unimplemented().is_empty(),
                "{name} must not fall into the unknown-opcode map"
            );
            assert_eq!(vm.unrecorded(), 1, "{name}");
            assert!(
                vm.unrecorded_reasons()
                    .keys()
                    .any(|reason| reason.contains(name)),
                "{name} diagnostic reason"
            );
        }
    }

    #[test]
    fn empty_init_is_recorded_noop_without_diagnostic() {
        let mut vm = vm_for(&[
            Instr::new(opcode("INIT"), 0, Vec::new()),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(
            vm.step(8).expect("empty INIT advances"),
            StepOutcome::Ended
        );
        assert_eq!(vm.trace().len(), 2);
        assert!(vm.unimplemented().is_empty());
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn second_variant_ongoto_reads_last_label_and_target() {
        let mut body = Vec::new();
        body.extend_from_slice(&(-1i16).to_le_bytes());
        body.extend_from_slice(b"0");
        body.push(0);
        let label: Vec<u16> = "main".encode_utf16().collect();
        body.extend_from_slice(&(label.len() as u16).to_le_bytes());
        for unit in &label {
            body.extend_from_slice(&unit.to_le_bytes());
        }
        body.extend_from_slice(&[0, 0]);
        body.extend_from_slice(&120u32.to_le_bytes());
        let state = State::default();
        let mut unresolved = 0;
        let action = parse_ongoto(&body, &state, &mut unresolved)
            .expect("parse ONGOTO");
        assert!(matches!(
            action,
            Action::JumpScript { name, target } if name == "main" && target == 120
        ));
        assert_eq!(unresolved, 0);
    }

    #[test]
    fn message_wait_records_two_i16_operands_in_host_blocking_mode() {
        let mut vm = vm_for(&[
            Instr::new(opcode("MESSAGE_WAIT"), 0, vec![10, 0, 2, 0]),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.set_host_blocking(true);
        assert_eq!(
            vm.step(8).expect("message wait step"),
            StepOutcome::Message
        );
        assert_eq!(vm.wait_scan().wait_timer_ticks, 10);
        assert_eq!(vm.wait_scan().wait_phase, 2);
        assert_eq!(vm.unrecorded(), 0);

        let mut empty = vm_for(&[
            Instr::new(opcode("MESSAGE_WAIT"), 0, Vec::new()),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        empty.set_host_blocking(true);
        assert_eq!(
            empty.step(8).expect("empty message wait step"),
            StepOutcome::Message
        );
        assert_eq!(empty.unrecorded(), 0);
    }

    #[test]
    fn second_variant_fade_window_requires_two_i16_operands() {
        let mut vm = vm_for(&[
            Instr::new(opcode("FADE_WINDOW"), 0, vec![1, 0, 2, 0]),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.set_profile(second_profile());
        assert_eq!(vm.step(8).expect("fade window step"), StepOutcome::Ended);
        match &vm.events()[0].kind {
            EventKind::FadeWindow(fade) => {
                assert_eq!(fade.target, Some(1));
                assert_eq!(fade.ticks, Some(2));
                assert!(fade.extra.is_empty());
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(vm.unrecorded(), 0);

        let mut bad = vm_for(&[
            Instr::new(opcode("FADE_WINDOW"), 0, vec![1, 0]),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        bad.set_profile(second_profile());
        assert_eq!(bad.step(8).expect("bad fade window advances"), StepOutcome::Ended);
        assert_eq!(bad.unrecorded(), 1);
    }

    #[test]
    fn second_variant_close_window_reads_sixteen_bit_and_two_bytes() {
        let mut vm = vm_for(&[
            Instr::new(opcode("CLOSE_WINDOW"), 0, vec![1, 0, 2, 3]),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.set_profile(second_profile());
        assert_eq!(vm.step(8).expect("close window step"), StepOutcome::Ended);
        match &vm.events()[0].kind {
            EventKind::CloseWindow(close) => {
                assert_eq!(close.value, Some(1));
                assert_eq!(close.flag, Some(2));
                assert_eq!(close.second_flag, Some(3));
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn second_variant_movie_reads_fixed_header_and_utf16_name() {
        let mut body = vec![0u8; 18];
        body.extend_from_slice(&1u16.to_le_bytes());
        body.extend_from_slice(&u16::from(b'M').to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        let mut vm = vm_for(&[
            Instr::new(opcode("MOVIE"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.set_profile(second_profile());
        assert_eq!(vm.step(8).expect("movie step"), StepOutcome::Ended);
        match &vm.events()[0].kind {
            EventKind::Movie(movie) => {
                assert_eq!(movie.name, "M");
                assert!(movie.image.is_none());
                assert_eq!(movie.tail.len(), 18);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn farcall_reads_signed_label_target_and_expression_args() {
        let profile = second_profile();
        let mut params = 5i16.to_le_bytes().to_vec();
        params.extend_from_slice(&(-4i16).to_le_bytes());
        params.extend_from_slice(b"main\0");
        params.extend_from_slice(&120u32.to_le_bytes());
        params.extend_from_slice(&(-1i16).to_le_bytes());
        params.push(b'7');
        params.push(0);
        let instruction = OwnedInstruction {
            pos: 0,
            len: (4 + params.len()) as u16,
            opcode: opcode("FARCALL"),
            flag: 0,
            params,
            pad: None,
        };
        let mut unresolved = 0;
        let mut unimplemented = std::collections::BTreeMap::new();
        let action = parse_action(
            &instruction,
            &State::default(),
            &mut unresolved,
            &mut unimplemented,
            profile.semantic(instruction.opcode),
            &profile,
        )
        .expect("parse FARCALL");
        assert!(matches!(
            action,
            Action::FarCall { name, target, aux, args }
                if name == "main" && target == 120 && aux == 5 && args == [7]
        ));
        assert_eq!(unresolved, 0);
    }

    #[test]
    fn jump_reads_narrow_label_without_target() {
        for profile in [second_profile(), ScriptProfile::default()] {
            let mut params = (-4i16).to_le_bytes().to_vec();
            params.extend_from_slice(b"main\0");
            let instruction = OwnedInstruction {
                pos: 0,
                len: (4 + params.len()) as u16,
                opcode: opcode("JUMP"),
                flag: 0,
                params,
                pad: None,
            };
            let mut unresolved = 0;
            let mut unimplemented = std::collections::BTreeMap::new();
            let action = parse_action(
                &instruction,
                &State::default(),
                &mut unresolved,
                &mut unimplemented,
                profile.semantic(instruction.opcode),
                &profile,
            )
            .expect("parse JUMP");
            assert!(matches!(
                action,
                Action::JumpScript { name, target } if name == "main" && target == 0
            ));
            assert_eq!(unresolved, 0);
        }
    }

    #[test]
    fn dismiss_task_pops_one_caller_without_advancing_or_writing_a_result() {
        let mut vm = vm_for(&[
            Instr::new(opcode("GOSUB"), 0, vec![0,0,14,0,0,0]),
            Instr::new(opcode("END"),0,vec![]),
            Instr::new(opcode("TASK"),0,vec![3,0,11,0]),
            Instr::new(opcode("TASK"),0,vec![4,0]),
        ]);
        vm.set_task_blocking(true);
        vm.state_mut().set_int(11,17);
        assert!(vm.dismiss_task().is_err());
        assert_eq!(vm.step(4).unwrap(),StepOutcome::Task{id:3});
        assert_eq!(vm.return_stack().len(),1);
        vm.dismiss_task().unwrap();
        assert_eq!(vm.state().int(11),17);
        assert!(vm.return_stack().is_empty());
        assert_eq!(vm.step(1).unwrap(),StepOutcome::Ended);
        assert!(vm.pending_task().is_none());
    }

    #[test]
    fn dismiss_without_a_caller_preserves_the_task() {
        let mut vm=vm_for(&[
            Instr::new(opcode("TASK"),0,vec![3,0]),
            Instr::new(opcode("END"),0,vec![]),
        ]);
        vm.set_task_blocking(true);
        assert_eq!(vm.step(1).unwrap(),StepOutcome::Task{id:3});
        assert!(vm.dismiss_task().is_err());
        assert_eq!(vm.step(1).unwrap(),StepOutcome::Task{id:3});
        vm.finish_pending_task(None).unwrap();
        assert_eq!(vm.step(1).unwrap(),StepOutcome::Ended);
    }

    #[test]
    fn second_variant_task_zero_index_is_ignored() {
        let mut vm = vm_for(&[
            Instr::new(opcode("TASK"), 0, vec![0, 0]),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.set_profile(second_profile());
        assert_eq!(vm.step(8).expect("task zero"), StepOutcome::Ended);
        assert!(vm.pending_task().is_none());
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn arithmetic_reads_rhs_and_offset() {
        for profile in [second_profile(), ScriptProfile::default()] {
            let mut body = 10u16.to_le_bytes().to_vec();
            body.extend_from_slice(&(-1i16).to_le_bytes());
            body.push(b'5');
            body.push(0);
            body.extend_from_slice(&2i16.to_le_bytes());
            let mut vm = vm_for(&[
                Instr::new(opcode("ADD"), 0, body),
                Instr::new(opcode("END"), 0, Vec::new()),
            ]);
            vm.set_profile(profile);
            assert_eq!(vm.step(8).expect("add"), StepOutcome::Ended);
            assert_eq!(vm.state().int(12), 5);
            assert_eq!(vm.unrecorded(), 0);
        }
    }

    #[test]
    fn second_variant_varstr_alloc_rejects_slot_above_table() {
        let mut body = 0x00c9u16.to_le_bytes().to_vec();
        body.extend_from_slice(&8i16.to_le_bytes());
        let mut vm = vm_for(&[
            Instr::new(opcode("VARSTR_ALLOC"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.set_profile(second_profile());
        assert_eq!(vm.step(8).expect("varstr_alloc"), StepOutcome::Ended);
        assert!(vm.state().string(0x00c9).is_none());
        assert_eq!(vm.unrecorded(), 1);
    }

    #[test]
    fn second_variant_varstr_alloc_reads_slot_and_capacity() {
        let mut body = 0x0065u16.to_le_bytes().to_vec();
        body.extend_from_slice(&8i16.to_le_bytes());
        let mut vm = vm_for(&[
            Instr::new(opcode("VARSTR_ALLOC"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.set_profile(second_profile());
        assert_eq!(vm.step(8).expect("varstr_alloc"), StepOutcome::Ended);
        assert_eq!(
            vm.state().string(0x0065).and_then(|var| var.capacity(0)),
            Some(8)
        );
        assert_eq!(
            vm.state().string(0x0065).and_then(|var| var.capacity(1)),
            None
        );
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn varstr_add_mode2_is_a_noop() {
        let mut body = 0x0065u16.to_le_bytes().to_vec();
        body.extend_from_slice(&2u16.to_le_bytes());
        let mut vm = vm_for(&[
            Instr::new(opcode("VARSTR_ADD"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(vm.step(8).expect("varstr_add"), StepOutcome::Ended);
        assert!(vm.state().string(0x0065).is_none());
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn varstr_alloc_reads_slot_and_three_capacities() {
        let mut body = 0x0065u16.to_le_bytes().to_vec();
        for capacity in [8u16, 9, 10] {
            body.extend_from_slice(&capacity.to_le_bytes());
        }
        let mut vm = vm_for(&[
            Instr::new(opcode("VARSTR_ALLOC"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(vm.step(8).expect("varstr_alloc"), StepOutcome::Ended);
        let var = vm.state().string(0x0065).expect("string variable");
        assert_eq!(var.capacity(0), Some(8));
        assert_eq!(var.capacity(1), Some(9));
        assert_eq!(var.capacity(2), Some(10));
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn second_variant_varstr_mode0_copies_table_text() {
        let mut set = 0x00c9u16.to_le_bytes().to_vec();
        set.extend_from_slice(&[1, 0, b'A', 0, 0, 0]);
        let mut copy = 0x0065u16.to_le_bytes().to_vec();
        copy.extend_from_slice(&0u16.to_le_bytes());
        copy.extend_from_slice(&0x00c9u16.to_le_bytes());
        let mut vm = vm_for(&[
            Instr::new(opcode("VARSTR_SET"), 0, set),
            Instr::new(opcode("VARSTR"), 0, copy),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.set_profile(second_profile());
        assert_eq!(vm.step(8).expect("varstr"), StepOutcome::Ended);
        assert_eq!(
            vm.state().string(0x0065).and_then(|var| var.text(0)),
            Some("A")
        );
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn second_variant_varstr_mode1_reads_constant_text() {
        let mut body = 0x0065u16.to_le_bytes().to_vec();
        body.extend_from_slice(&1u16.to_le_bytes());
        body.extend_from_slice(&u16::from(b'A').to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        let mut vm = vm_for(&[
            Instr::new(opcode("VARSTR"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.set_profile(second_profile());
        assert_eq!(vm.step(8).expect("varstr"), StepOutcome::Ended);
        assert_eq!(
            vm.state().string(0x0065).and_then(|var| var.text(0)),
            Some("A")
        );
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn varstr_and_add_mode0_use_table_selectors() {
        let mut set_source = (-1i16).to_le_bytes().to_vec();
        set_source.push(b'x');
        set_source.push(0);
        set_source.extend_from_slice(&0x00c9u16.to_le_bytes());
        for ch in ['A', 'B', 'C'] {
            set_source.extend_from_slice(&[1, 0, ch as u8, 0, 0, 0]);
        }
        let mut copy = 0x0065u16.to_le_bytes().to_vec();
        copy.extend_from_slice(&0u16.to_le_bytes());
        for _ in 0..3 {
            copy.extend_from_slice(&0x00c9u16.to_le_bytes());
        }
        let mut set_dest = 0x0066u16.to_le_bytes().to_vec();
        set_dest.extend_from_slice(&1u16.to_le_bytes());
        for ch in ['X', 'Y', 'Z'] {
            set_dest.extend_from_slice(&(ch as u16).to_le_bytes());
            set_dest.extend_from_slice(&0u16.to_le_bytes());
        }
        let mut append = 0x0066u16.to_le_bytes().to_vec();
        append.extend_from_slice(&0u16.to_le_bytes());
        for _ in 0..3 {
            append.extend_from_slice(&0x00c9u16.to_le_bytes());
        }
        let mut vm = vm_for(&[
            Instr::new(opcode("VARSTR_SET"), 0, set_source),
            Instr::new(opcode("VARSTR"), 0, copy),
            Instr::new(opcode("VARSTR"), 0, set_dest),
            Instr::new(opcode("VARSTR_ADD"), 0, append),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(vm.step(8).expect("varstr mode0"), StepOutcome::Ended);
        let copied = vm.state().string(0x0065).expect("copied variable");
        assert_eq!(copied.text(0), Some("A"));
        assert_eq!(copied.text(1), Some("B"));
        assert_eq!(copied.text(2), Some("C"));
        let appended = vm.state().string(0x0066).expect("appended variable");
        assert_eq!(appended.text(0), Some("XA"));
        assert_eq!(appended.text(1), Some("YB"));
        assert_eq!(appended.text(2), Some("ZC"));
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn varstr_mode2_copies_source_slot_texts() {
        let mut set = (-1i16).to_le_bytes().to_vec();
        set.push(b'x');
        set.push(0);
        set.extend_from_slice(&0x00c9u16.to_le_bytes());
        for ch in ['A', 'B', 'C'] {
            set.extend_from_slice(&[1, 0, ch as u8, 0, 0, 0]);
        }
        let mut copy = 0x0065u16.to_le_bytes().to_vec();
        copy.extend_from_slice(&2u16.to_le_bytes());
        copy.extend_from_slice(&0x00c9u16.to_le_bytes());
        let mut vm = vm_for(&[
            Instr::new(opcode("VARSTR_SET"), 0, set),
            Instr::new(opcode("VARSTR"), 0, copy),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(vm.step(8).expect("varstr copy"), StepOutcome::Ended);
        let var = vm.state().string(0x0065).expect("copied string variable");
        assert_eq!(var.text(0), Some("A"));
        assert_eq!(var.text(1), Some("B"));
        assert_eq!(var.text(2), Some("C"));
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn varstr_mode1_reads_slot_mode_and_three_strings() {
        let mut body = 0x0065u16.to_le_bytes().to_vec();
        body.extend_from_slice(&1u16.to_le_bytes());
        for ch in ['A', 'B', 'C'] {
            body.extend_from_slice(&(ch as u16).to_le_bytes());
            body.extend_from_slice(&0u16.to_le_bytes());
        }
        let mut vm = vm_for(&[
            Instr::new(opcode("VARSTR"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(vm.step(8).expect("varstr"), StepOutcome::Ended);
        let var = vm.state().string(0x0065).expect("string variable");
        assert_eq!(var.text(0), Some("A"));
        assert_eq!(var.text(1), Some("B"));
        assert_eq!(var.text(2), Some("C"));
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn varstr_set_reads_label_slot_and_three_bodies() {
        let mut body = (-1i16).to_le_bytes().to_vec();
        body.push(b'x');
        body.push(0);
        body.extend_from_slice(&0x00c9u16.to_le_bytes());
        for ch in ['A', 'B', 'C'] {
            body.extend_from_slice(&[1, 0, ch as u8, 0, 0, 0]);
        }
        let mut vm = vm_for(&[
            Instr::new(opcode("VARSTR_SET"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(vm.step(8).expect("varstr_set"), StepOutcome::Ended);
        let var = vm.state().string(0x00c9).expect("string variable");
        assert_eq!(var.text(0), Some("A"));
        assert_eq!(var.text(1), Some("B"));
        assert_eq!(var.text(2), Some("C"));
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn varstr_add_mode1_appends_three_variants() {
        let mut body = 0x0065u16.to_le_bytes().to_vec();
        body.extend_from_slice(&1u16.to_le_bytes());
        for ch in ['A', 'B', 'C'] {
            body.extend_from_slice(&(ch as u16).to_le_bytes());
            body.extend_from_slice(&0u16.to_le_bytes());
        }
        let mut vm = vm_for(&[
            Instr::new(opcode("VARSTR_ADD"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(vm.step(8).expect("varstr_add"), StepOutcome::Ended);
        let var = vm.state().string(0x0065).expect("string variable");
        assert_eq!(var.text(0), Some("A"));
        assert_eq!(var.text(1), Some("B"));
        assert_eq!(var.text(2), Some("C"));
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn second_variant_varstr_add_mode0_appends_table_text() {
        let mut set = 0x00c9u16.to_le_bytes().to_vec();
        set.extend_from_slice(&[1, 0, b'A', 0, 0, 0]);
        let mut append = 0x0065u16.to_le_bytes().to_vec();
        append.extend_from_slice(&0u16.to_le_bytes());
        append.extend_from_slice(&0x00c9u16.to_le_bytes());
        let mut vm = vm_for(&[
            Instr::new(opcode("VARSTR_SET"), 0, set),
            Instr::new(opcode("VARSTR_ADD"), 0, append),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.set_profile(second_profile());
        assert_eq!(vm.step(8).expect("varstr_add"), StepOutcome::Ended);
        assert_eq!(
            vm.state().string(0x0065).and_then(|var| var.text(0)),
            Some("A")
        );
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn second_variant_varstr_add_mode2_appends_source_text() {
        let mut set = 0x00c9u16.to_le_bytes().to_vec();
        set.extend_from_slice(&[1, 0, b'A', 0, 0, 0]);
        let mut append = 0x0065u16.to_le_bytes().to_vec();
        append.extend_from_slice(&2u16.to_le_bytes());
        append.extend_from_slice(&0x00c9u16.to_le_bytes());
        let mut vm = vm_for(&[
            Instr::new(opcode("VARSTR_SET"), 0, set),
            Instr::new(opcode("VARSTR_ADD"), 0, append),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.set_profile(second_profile());
        assert_eq!(vm.step(8).expect("varstr_add"), StepOutcome::Ended);
        assert_eq!(
            vm.state().string(0x0065).and_then(|var| var.text(0)),
            Some("A")
        );
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn second_variant_varstr_add_appends_constant_text() {
        let mut body = 0x0065u16.to_le_bytes().to_vec();
        body.extend_from_slice(&1u16.to_le_bytes());
        body.extend_from_slice(&u16::from(b'A').to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        let mut vm = vm_for(&[
            Instr::new(opcode("VARSTR_ADD"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.set_profile(second_profile());
        assert_eq!(vm.step(8).expect("varstr_add"), StepOutcome::Ended);
        assert_eq!(
            vm.state().string(0x0065).and_then(|var| var.text(0)),
            Some("A")
        );
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn second_variant_varstr_set_reads_slot_and_text() {
        let mut body = 0x00c9u16.to_le_bytes().to_vec();
        body.extend_from_slice(&[1, 0, b'A', 0, 0, 0]);
        let mut vm = vm_for(&[
            Instr::new(opcode("VARSTR_SET"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.set_profile(second_profile());
        assert_eq!(vm.step(8).expect("varstr_set"), StepOutcome::Ended);
        assert_eq!(
            vm.state().string(0x00c9).and_then(|var| var.text(0)),
            Some("A")
        );
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn second_variant_equ_assigns_expression_at_base_plus_offset() {
        let mut body = 10u16.to_le_bytes().to_vec();
        body.extend_from_slice(&(-2i16).to_le_bytes());
        body.extend_from_slice(b"42");
        body.push(0);
        body.extend_from_slice(&2i16.to_le_bytes());
        let mut vm = vm_for(&[
            Instr::new(opcode("EQU"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.set_profile(second_profile());
        assert_eq!(vm.step(8).expect("equ"), StepOutcome::Ended);
        assert_eq!(vm.state().int(12), 42);
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn flagclr_writes_inclusive_range_and_ignores_reversed_range() {
        let mut body = 10u16.to_le_bytes().to_vec();
        body.extend_from_slice(&12u16.to_le_bytes());
        body.extend_from_slice(&7u16.to_le_bytes());
        let mut vm = vm_for(&[
            Instr::new(opcode("FLAGCLR"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(vm.step(8).expect("flagclr"), StepOutcome::Ended);
        assert_eq!(vm.state().int(10), 7);
        assert_eq!(vm.state().int(11), 7);
        assert_eq!(vm.state().int(12), 7);
        assert_eq!(vm.unrecorded(), 0);

        let mut reversed = 12u16.to_le_bytes().to_vec();
        reversed.extend_from_slice(&10u16.to_le_bytes());
        reversed.extend_from_slice(&9u16.to_le_bytes());
        let mut noop = vm_for(&[
            Instr::new(opcode("FLAGCLR"), 0, reversed),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(noop.step(8).expect("flagclr reversed"), StepOutcome::Ended);
        assert_eq!(noop.state().int(10), 0);
        assert_eq!(noop.unrecorded(), 0);
    }

    #[test]
    fn random_reads_base_bounds_and_offset() {
        let mut body = 10u16.to_le_bytes().to_vec();
        body.extend_from_slice(&(-1i16).to_le_bytes());
        body.push(b'1');
        body.push(0);
        body.extend_from_slice(&(-1i16).to_le_bytes());
        body.push(b'5');
        body.push(0);
        body.extend_from_slice(&2i16.to_le_bytes());
        let mut vm = vm_for(&[
            Instr::new(opcode("RANDOM"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(vm.step(8).expect("random"), StepOutcome::Ended);
        let value = vm.state().int(12);
        assert!((1..=5).contains(&value), "value {value} outside 1..=5");
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn second_variant_equn_reads_base_value_and_offset() {
        let mut body = 10u16.to_le_bytes().to_vec();
        body.extend_from_slice(&42i16.to_le_bytes());
        body.extend_from_slice(&2i16.to_le_bytes());
        let mut vm = vm_for(&[
            Instr::new(opcode("EQUN"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.set_profile(second_profile());
        assert_eq!(vm.step(8).expect("equn"), StepOutcome::Ended);
        assert_eq!(vm.state().int(12), 42);
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn set_writes_consecutive_variables_from_payload_bytes() {
        let mut vm = vm_for(&[
            Instr::new(opcode("SET"), 0, vec![10, 0, 1, 2, 3]),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(vm.step(8).expect("set step"), StepOutcome::Ended);
        assert_eq!(vm.state().int(10), 1);
        assert_eq!(vm.state().int(11), 2);
        assert_eq!(vm.state().int(12), 3);
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn default_profile_select_reads_choice_bodies_and_trailing_words() {
        let mut body = Vec::new();
        body.extend_from_slice(&5i16.to_le_bytes());
        body.extend_from_slice(&0i16.to_le_bytes());
        body.extend_from_slice(&0i16.to_le_bytes());
        body.extend_from_slice(&2u16.to_le_bytes());
        for ch in *b"AB" {
            body.extend_from_slice(&[1, 0, ch, 0, 0, 0]);
        }
        body.extend_from_slice(&7i16.to_le_bytes());
        body.extend_from_slice(&(-1i16).to_le_bytes());
        let mut vm = vm_for(&[
            Instr::new(opcode("SELECT"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(vm.step(8).expect("select step"), StepOutcome::Ended);
        match &vm.events()[0].kind {
            EventKind::Select(select) => {
                assert_eq!(select.variable, 5);
                assert_eq!(select.texts[0], "A$dB");
                assert_eq!(select.choices, 2);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn second_variant_select_reads_choice_bodies_and_trailing_words() {
        let mut body = Vec::new();
        body.extend_from_slice(&5i16.to_le_bytes());
        body.extend_from_slice(&0i16.to_le_bytes());
        body.extend_from_slice(&0i16.to_le_bytes());
        body.extend_from_slice(&2u16.to_le_bytes());
        for ch in *b"AB" {
            body.extend_from_slice(&[1, 0, ch, 0, 0, 0]);
        }
        body.extend_from_slice(&7i16.to_le_bytes());
        body.extend_from_slice(&(-1i16).to_le_bytes());
        let mut vm = vm_for(&[
            Instr::new(opcode("SELECT"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.set_profile(second_profile());
        assert_eq!(vm.step(8).expect("select step"), StepOutcome::Ended);
        match &vm.events()[0].kind {
            EventKind::Select(select) => {
                assert_eq!(select.variable, 5);
                assert_eq!(select.texts[0], "A$dB");
                assert_eq!(select.choices, 2);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn second_variant_message_preserves_all_seven_field_bytes() {
        let mut body = Vec::new();
        body.extend_from_slice(&7u16.to_le_bytes());
        body.extend_from_slice(&[1, 0, b'A', 0, 0, 0]);
        body.extend_from_slice(&3u16.to_le_bytes());
        body.extend_from_slice(&(-5i32).to_le_bytes());
        body.extend_from_slice(&9u16.to_le_bytes());
        body.extend_from_slice(&[1, 0, b'B', 0, 0, 0]);
        body.extend_from_slice(&11u16.to_le_bytes());
        let mut vm = vm_for(&[
            Instr::new(opcode("MESSAGE"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.set_profile(second_profile());
        assert_eq!(vm.step(8).expect("message step"), StepOutcome::Ended);
        match &vm.events()[0].kind {
            EventKind::Message(message) => {
                assert_eq!(message.voice_id, 7);
                assert_eq!(message.texts[0], "A");
                assert_eq!(message.secondary.as_deref(), Some("B"));
                assert_eq!(message.trailer.len(), 16);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn message_ar_set_requires_empty_body() {
        let mut vm = vm_for(&[
            Instr::new(opcode("MESSAGE_AR_SET"), 0, Vec::new()),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(vm.step(8).expect("ar set step"), StepOutcome::Ended);
        assert!(matches!(
            &vm.events()[0].kind,
            EventKind::MessageArSet(set) if set.value.is_none() && set.extra.is_empty()
        ));
        assert_eq!(vm.unrecorded(), 0);

        let mut bad = vm_for(&[
            Instr::new(opcode("MESSAGE_AR_SET"), 0, vec![1, 0]),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(bad.step(8).expect("bad ar set advances"), StepOutcome::Ended);
        assert_eq!(bad.unrecorded(), 1);
    }

    #[test]
    fn log_begin_accepts_absent_trailer() {
        let mut body = vec![0x0a, 0x34, 0x12];
        for _ in 0..3 {
            body.extend_from_slice(&[1, 0, b'A', 0, 0, 0]);
        }
        let mut vm = vm_for(&[
            Instr::new(opcode("LOG_BEGIN"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(vm.step(8).expect("log begin step"), StepOutcome::Ended);
        match &vm.events()[0].kind {
            EventKind::LogBegin(log) => {
                assert_eq!(log.header_byte, 0x0a);
                assert_eq!(log.header_word, 0x1234);
                assert_eq!(log.trailer, 0);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn log_begin_accepts_one_or_fewer_bodies() {
        let mut body = vec![0x0a, 0x34, 0x12];
        body.extend_from_slice(&[1, 0, b'A', 0, 0, 0]);
        let mut vm = vm_for(&[
            Instr::new(opcode("LOG_BEGIN"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(vm.step(8).expect("log begin step"), StepOutcome::Ended);
        match &vm.events()[0].kind {
            EventKind::LogBegin(log) => {
                assert_eq!(log.texts[0], "A");
                assert_eq!(log.texts[1], "");
                assert_eq!(log.trailer, 0);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn log_begin_reads_byte_before_word() {
        let mut body = vec![0x0a, 0x34, 0x12];
        for _ in 0..3 {
            body.extend_from_slice(&[1, 0, b'A', 0, 0, 0]);
        }
        body.push(1);
        let mut vm = vm_for(&[
            Instr::new(opcode("LOG_BEGIN"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(vm.step(8).expect("log begin step"), StepOutcome::Ended);
        match &vm.events()[0].kind {
            EventKind::LogBegin(log) => {
                assert_eq!(log.header_byte, 0x0a);
                assert_eq!(log.header_word, 0x1234);
                assert_eq!(log.trailer, 1);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn second_variant_log_begin_reads_header_and_single_body() {
        let mut body = vec![0x0a, 0x34, 0x12];
        body.extend_from_slice(&[1, 0, b'A', 0, 0, 0]);
        let mut vm = vm_for(&[
            Instr::new(opcode("LOG_BEGIN"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.set_profile(second_profile());
        assert_eq!(vm.step(8).expect("log begin step"), StepOutcome::Ended);
        match &vm.events()[0].kind {
            EventKind::LogBegin(log) => {
                assert_eq!(log.header_byte, 0x0a);
                assert_eq!(log.header_word, 0x1234);
                assert_eq!(log.texts[0], "A");
                assert!(log.task.is_none());
                assert!(log.tail.is_none());
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn empty_return_stack_advances_to_end() {
        let mut vm = vm_for(&[
            Instr::new(opcode("FARRETURN"), 0, Vec::new()),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(vm.step(8).expect("empty return advances"), StepOutcome::Ended);
        assert!(vm.return_stack().is_empty());
    }

    #[test]
    fn second_variant_log_end_reads_four_i16_operands() {
        let mut vm = vm_for(&[
            Instr::new(opcode("LOG_END"), 0, vec![7, 0, 1, 0, 2, 0, 3, 0]),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.set_profile(second_profile());
        assert_eq!(vm.step(8).expect("log end step"), StepOutcome::Ended);
        match &vm.events()[0].kind {
            EventKind::LogEnd(log_end) => {
                assert_eq!(log_end.code, 7);
                assert_eq!(log_end.arguments, &[1, 0, 2, 0, 3, 0]);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn wait_time_skip_gate_advances_without_suspend() {
        let mut body = 250i32.to_le_bytes().to_vec();
        body.push(0xff);
        let mut vm = vm_for(&[
            Instr::new(opcode("WAIT_TIME"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.wait_scan_mut().skip_active = true;
        assert_eq!(vm.step(8).expect("wait time skip"), StepOutcome::Ended);
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn second_variant_wait_time_zero_does_not_suspend() {
        let mut body = 0i32.to_le_bytes().to_vec();
        body.push(0xff);
        let mut vm = vm_for(&[
            Instr::new(opcode("WAIT_TIME"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        vm.set_profile(second_profile());
        assert_eq!(vm.step(8).expect("zero wait advances"), StepOutcome::Ended);
        assert_eq!(vm.unrecorded(), 0);
    }

    #[test]
    fn wait_time_reads_i32_milliseconds_and_optional_mode() {
        let mut body = 250i32.to_le_bytes().to_vec();
        body.push(0xff);
        let mut vm = vm_for(&[
            Instr::new(opcode("WAIT_TIME"), 0, body),
            Instr::new(opcode("END"), 0, Vec::new()),
        ]);
        assert_eq!(
            vm.step(1).expect("wait time step"),
            StepOutcome::Waiting {
                until_micros: 250_000,
            }
        );
        assert_eq!(vm.wait_scan().wait_phase, -1);
    }

    #[test]
    fn second_variant_gosub_reads_two_byte_target() {
        let bytes = script(&[
            Instr::new(opcode("GOSUB"), 0, vec![10, 0]),
            Instr::new(opcode("END"), 0, Vec::new()),
            Instr::new(opcode("FARRETURN"), 0, Vec::new()),
        ]);
        let decoded = script::decode(&bytes).expect("fixture decodes");
        let mut vm = Vm::new(State::with_seed(1));
        vm.set_profile(second_profile());
        vm.begin("caller", decoded);
        assert_eq!(
            vm.step(1).expect("gosub step"),
            StepOutcome::BudgetExhausted
        );
        let stack = vm.return_stack();
        assert_eq!(stack.len(), 1);
        assert_eq!(stack[0].return_offset, 6);
        assert_eq!(stack[0].aux, 0);
        assert_eq!(
            vm.script_position().map(|position| position.script_offset),
            Some(10)
        );
    }

    #[test]
    fn return_stack_roundtrips_gosub_frame_and_pops_on_farrreturn() {
        let bytes = script(&[
            Instr::new(
                opcode("GOSUB"),
                0,
                vec![0x34, 0x12, 14, 0, 0, 0],
            ),
            Instr::new(opcode("END"), 0, Vec::new()),
            Instr::new(opcode("FARRETURN"), 0, Vec::new()),
        ]);
        let decoded = script::decode(&bytes).expect("fixture decodes");
        let mut vm = Vm::new(State::with_seed(1));
        vm.set_script_metadata_resolver(|slot| {
            if slot == 6 {
                (0x1122_3344, 0x5566_7788_99aa_bbcc)
            } else {
                (0, 0)
            }
        });
        vm.begin_at(6, "caller", decoded);
        assert_eq!(
            vm.step(1).expect("gosub step"),
            StepOutcome::BudgetExhausted
        );
        let stack = vm.return_stack();
        assert_eq!(stack.len(), 1);
        assert_eq!(stack[0].slot, 6);
        assert_eq!(stack[0].name, "caller");
        assert_eq!(stack[0].return_offset, 10);
        assert_eq!(stack[0].aux, 0x1234);
        assert_eq!(stack[0].build_time, 0x1122_3344);
        assert_eq!(stack[0].handle, 0x5566_7788_99aa_bbcc);

        let mut restored = Vm::new(State::with_seed(2));
        let loader_bytes = bytes.clone();
        restored.set_loader(move |name: &str| {
            if name == "caller" {
                Ok(loader_bytes.clone())
            } else {
                Err(LucaError::NotFound)
            }
        });
        restored
            .restore_snapshot(
                State::new(),
                crate::scene::Scene::new(),
                Some("caller"),
                Some(crate::save::native::NativeScriptPosition {
                    script_slot: 6,
                    script_offset: 14,
                }),
            )
            .expect("snapshot restores");
        restored
            .restore_return_stack(&stack)
            .expect("return stack restores");
        assert_eq!(restored.return_stack(), stack);
        assert_eq!(
            restored.step(1).expect("farrreturn step"),
            StepOutcome::BudgetExhausted
        );
        assert_eq!(
            restored.script_position().map(|position| position.script_offset),
            Some(10)
        );
        assert!(restored.return_stack().is_empty());
    }
}



