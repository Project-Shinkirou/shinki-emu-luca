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
//! - the wait family suspends until the injected [`Clock`] reaches the deadline
//!   computed from the record's operand; repeated calls with a clock before the
//!   deadline return the same [`StepOutcome::Waiting`] without moving the PC,
//! - `TASK` yields to the host once and resumes at the next record on the next
//!   call,
//! - `FFSTOP` yields the fast-forward stop value once and resumes the same way.
//!
//! The VM never reads a wall clock and never sleeps; `run` uses an internal
//! immediate clock so bulk execution advances past waits deterministically.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::error::LucaError;
use crate::profile::MovieSource;
use crate::scene;
use crate::script::opcode::Sem;
use crate::script::profile::ScriptProfile;
use crate::script::{self, OwnedInstruction, Script};
use crate::vm::audio::{self, AudioCommand};
use crate::vm::flag;
use crate::vm::message::{self, Decoded, Event, EventKind};
use crate::vm::movie::{self, MovieCommand};
use crate::vm::state::{Applied, State, fixed_body, split_expression};

/// Assumed rate of the `WAIT` operand, which the reference uses in values whose
/// peaks are 30, 60, 90, 120 and 180 (`tasks/LUCA-SPEC.md` §4.8). The unit is a
/// hypothesis until a runtime sample confirms it.
pub const WAIT_TICKS_PER_SECOND: u64 = 60;

/// Recorded default opcode numbers used by the fixture tests.
#[cfg(test)]
mod test_opcodes {
    pub const GOTO: u8 = 15;
    pub const ONGOTO: u8 = 16;
    pub const GOSUB: u8 = 17;
    pub const IFY: u8 = 18;
    pub const IFN: u8 = 19;
    pub const RETURN: u8 = 20;
    pub const JUMP: u8 = 21;
    pub const FARCALL: u8 = 22;
    pub const FARRETURN: u8 = 23;
    pub const END: u8 = 25;
    pub const STARTUP_BETGIN: u8 = 26;
    pub const STARTUP_END: u8 = 27;
    pub const FFSTOP: u8 = 52;
    pub const WAIT: u8 = 72;
    pub const WAIT_BSKIP: u8 = 73;
    pub const TASK: u8 = 124;
}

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
    /// A `TASK` record suspended the script; the next `step` resumes at the
    /// following record.
    Task { id: u16 },
    /// An `FFSTOP` record suspended the script; the next `step` resumes at the
    /// following record.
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
    Wait { until_micros: u64 },
    Task { id: u16 },
    FastForwardStop { value: u8 },
    Message,
    Select,
}

/// Result of preparing one record before its action is applied.
enum Outcome {
    Advance,
    Jump(u32),
    Call { target: u32 },
    FarCall { name: String, target: u32 },
    JumpScript { name: String, target: u32 },
    Return,
    End,
    Suspend(Suspended, StepOutcome),
}

/// One instruction visited by [`Vm::run`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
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

/// Saved caller state for one active call.
struct Frame {
    id: u32,
    name: String,
    script: Arc<Script>,
    index: usize,
    slot: u32,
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
    Call { target: u32 },
    FarCall { name: String, target: u32 },
    JumpScript { name: String, target: u32 },
    Return,
    End,
}

type Loader = Box<dyn FnMut(&str) -> Result<Vec<u8>, LucaError> + Send>;
type ScriptSlotResolver = Box<dyn Fn(&str) -> Option<u32> + Send>;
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
    movie_loader: Option<MovieLoader>,
    image_role: Option<ImageRoleLookup>,
    image_info: Option<ImageInfoLookup>,
    suspended: Option<Suspended>,
    /// When set, `MESSAGE` and `SELECT` suspend until the host acknowledges
    /// them, matching the interactive engine instead of bulk execution.
    host_blocking: bool,
    /// When set, `TASK` stays suspended until the host completes it through
    /// [`Vm::finish_pending_task`].
    task_blocking: bool,
    /// Latest `TASK` operand framed for the host scheduler.
    pending_task: Option<crate::task::TaskRequest>,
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
            movie_loader: None,
            image_role: None,
            image_info: None,
            suspended: None,
            host_blocking: false,
            task_blocking: false,
            pending_task: None,
        }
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
        let id = self.allocate_script_id();
        self.active = Some(Active {
            id,
            name: name.to_owned(),
            script: Arc::new(script),
            index: 0,
            slot: script_slot,
        });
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
        self.state = state;
        self.scene = scene;
        self.frames.clear();
        self.trace.clear();
        self.events.clear();
        self.last_voice_id = 0;
        self.suspended = None;
        self.pending_task = None;
        let Some(name) = script_name.filter(|name| !name.is_empty()) else {
            self.active = None;
            return Ok(());
        };
        let bytes = match self.loader.as_mut() {
            Some(loader) => loader(name)?,
            None => return Err(LucaError::NotFound),
        };
        let decoded = script::decode(&bytes)?;
        let (slot, index) = match position {
            Some(position) => {
                let index = resolve_target(&decoded, position.script_offset)?;
                (position.script_slot, index)
            }
            None => (0, 0),
        };
        let id = self.allocate_script_id();
        self.active = Some(Active {
            id,
            name: name.to_owned(),
            script: Arc::new(decoded),
            index,
            slot,
        });
        Ok(())
    }

    /// Execute at most `budget` records of the active script.
    ///
    /// A clock wait suspends the script and returns [`StepOutcome::Waiting`];
    /// repeated calls before the deadline return the same outcome without
    /// moving the record pointer. `TASK` and `FFSTOP` return their yield once
    /// and resume at the following record on the next call. The VM never sleeps
    /// or reads real time: the injected [`Clock`] alone decides when a wait
    /// ends.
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
            self.movie.poll();
            if let Some(suspended) = self.suspended.take() {
                match suspended {
                    Suspended::Wait { until_micros } => {
                        if self.clock.now_micros() < until_micros {
                            self.suspended = Some(Suspended::Wait { until_micros });
                            return Ok(StepOutcome::Waiting { until_micros });
                        }
                        self.advance_active()?;
                    }
                    Suspended::Task { id } => {
                        if self.task_blocking && self.pending_task.is_some() {
                            self.suspended = Some(Suspended::Task { id });
                            return Ok(StepOutcome::Task { id });
                        }
                        self.pending_task = None;
                        self.advance_active()?;
                    }
                    Suspended::FastForwardStop { .. } => {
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
            host_blocking,
            pending_task,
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
            script: active.id,
            pos: instruction.pos,
            opcode: instruction.opcode,
        });

        match state.apply_with(instruction, profile)? {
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
        let info = |image: u16| match image_info.as_ref() {
            Some(resolve) => resolve(image),
            None => match image_role.as_ref() {
                Some(is_base) if !is_base(image) => {
                    scene::ImageInfo::from_role(scene::ImageRole::Overlay)
                }
                _ => scene::ImageInfo::from_role(scene::ImageRole::Base),
            },
        };
        let semantic = profile.semantic(instruction.opcode);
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
                // `INIT` also emits its control event through the flag layer.
                if semantic != Some(Sem::Init) {
                    return Ok(Outcome::Advance);
                }
            }
        }

        if semantic == Some(Sem::Task) {
            let body = fixed_body(instruction)?;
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
            let body = fixed_body(instruction)?;
            let (value, recorded) = if let [value] = body {
                (*value, true)
            } else {
                (0, false)
            };
            if !recorded {
                count_unrecorded(
                    unrecorded,
                    unrecorded_by_opcode,
                    unrecorded_reasons,
                    instruction.opcode,
                    "FFSTOP operand is not a recorded one-byte value",
                );
            }
            scene.finish_tweens();
            return Ok(Outcome::Suspend(
                Suspended::FastForwardStop { value },
                StepOutcome::FastForwardStop { value },
            ));
        }
        if semantic == Some(Sem::MessageWait) && *host_blocking {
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
            events.push(Event {
                script: active.id,
                pos: instruction.pos,
                kind: EventKind::MessageWait,
            });
            return Ok(Outcome::Suspend(Suspended::Message, StepOutcome::Message));
        }
        if is_wait(semantic) {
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
            let until_micros = clock
                .now_micros()
                .saturating_add(wait_micros(parsed.ticks));
            return Ok(Outcome::Suspend(
                Suspended::Wait { until_micros },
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
                        Ok(source) => movie.open(&command.name, command.image, source),
                        Err(error) => movie.record_missing(&command.name, &error),
                    }
                }
                events.push(Event {
                    script: active.id,
                    pos: instruction.pos,
                    kind: EventKind::Movie(command),
                });
                return Ok(Outcome::Advance);
            }
        }

        let action = parse_action(
            instruction,
            state,
            unresolved_conditions,
            unimplemented,
            semantic,
        )?;
        Ok(match action {
            Action::Advance => Outcome::Advance,
            Action::Jump(target) => Outcome::Jump(target),
            Action::Call { target } => Outcome::Call { target },
            Action::FarCall { name, target } => Outcome::FarCall { name, target },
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
            Outcome::Call { target } => {
                let (frame, index) = {
                    let active = self
                        .active
                        .as_ref()
                        .ok_or_else(|| LucaError::Invalid("no active script".to_string()))?;
                    let index = resolve_target(&active.script, target)?;
                    let frame = Frame {
                        id: active.id,
                        name: active.name.clone(),
                        script: Arc::clone(&active.script),
                        index: active.index + 1,
                        slot: active.slot,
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
            Outcome::FarCall { name, target } => {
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
                    Frame {
                        id: active.id,
                        name: active.name.clone(),
                        script: Arc::clone(&active.script),
                        index: active.index + 1,
                        slot: active.slot,
                    }
                };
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
                let frame = self.frames.pop().ok_or_else(|| {
                    LucaError::Invalid("return stack underflow".to_string())
                })?;
                self.active = Some(Active {
                    id: frame.id,
                    name: frame.name,
                    script: frame.script,
                    index: frame.index,
                    slot: frame.slot,
                });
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

fn is_wait(semantic: Option<Sem>) -> bool {
    matches!(
        semantic,
        Some(
            Sem::MessageWait
                | Sem::WaitCount
                | Sem::WaitTime
                | Sem::WaitTextfeed
                | Sem::CounterWait
                | Sem::Wait
                | Sem::WaitBskip
                | Sem::BgmWaitStart
                | Sem::BgmWaitFade
                | Sem::SeWait
                | Sem::SeWaitCount
                | Sem::SeWaitFade
        )
    )
}

struct WaitOperand {
    ticks: u64,
    /// The operand matches a recorded shape; `false` means a fallback was used
    /// and the caller must count the diagnostic.
    recorded: bool,
}

/// Read the wait duration from the recorded operand forms
/// (`tasks/LUCA-SPEC.md` §4.8). Forms outside the recording wait one tick and
/// report `recorded = false` instead of being interpreted as a duration.
fn parse_wait(
    instruction: &OwnedInstruction,
    semantic: Option<Sem>,
) -> Result<WaitOperand, LucaError> {
    let body = fixed_body(instruction)?;
    let (ticks, recorded) = match (semantic, body) {
        (Some(Sem::Wait), []) => (1, true),
        (Some(Sem::Wait), [low, high]) => {
            let value = u16::from_le_bytes([*low, *high]);
            if value == u16::MAX {
                (1, false)
            } else {
                (u64::from(value), true)
            }
        }
        (Some(Sem::WaitCount), [a, b, c, d]) => {
            let count = u16::from_le_bytes([*a, *b]);
            let tail = u16::from_le_bytes([*c, *d]);
            if tail == u16::MAX {
                (u64::from(count), false)
            } else {
                (1, false)
            }
        }
        (Some(Sem::MessageWait), []) => (1, true),
        // No reference records exist for `WAIT_BSKIP`; the synthetic common
        // form mirrors `WAIT` (empty body one tick, two bytes a `u16` count).
        (Some(Sem::WaitBskip), []) => (1, true),
        (Some(Sem::WaitBskip), [low, high]) => {
            let value = u16::from_le_bytes([*low, *high]);
            if value == u16::MAX {
                (1, false)
            } else {
                (u64::from(value), true)
            }
        }
        _ => (1, false),
    };
    Ok(WaitOperand { ticks, recorded })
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
        // the record's own decoded length. Blocking wait-family opcodes never
        // reach here because `is_wait` suspends on them first.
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
            if body.len() != 6 {
                return Err(LucaError::Invalid(format!(
                    "GOSUB carries {} bytes after the fixed words, expected 6",
                    body.len()
                )));
            }
            Ok(Action::Call {
                target: read_target("GOSUB", &body[2..])?,
            })
        }
        Sem::Jump => {
            let Some((expression, rest)) = split_expression(body)? else {
                return Err(LucaError::Invalid(
                    "JUMP carries no script name expression".to_string(),
                ));
            };
            let name = decode_name(expression)?;
            let target = if rest.is_empty() {
                0
            } else {
                read_target("JUMP", rest)?
            };
            Ok(Action::JumpScript { name, target })
        }
        Sem::Farcall => {
            if body.len() < 2 {
                return Err(LucaError::Invalid(
                    "FARCALL is shorter than its reserved word".to_string(),
                ));
            }
            let Some((expression, rest)) = split_expression(&body[2..])? else {
                return Err(LucaError::Invalid(
                    "FARCALL carries no script name expression".to_string(),
                ));
            };
            Ok(Action::FarCall {
                name: decode_name(expression)?,
                target: read_target("FARCALL", rest)?,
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
    let Some((count_bytes, targets)) = rest.split_at_checked(2) else {
        return Err(LucaError::Invalid(
            "ONGOTO carries no path count".to_string(),
        ));
    };
    let count = u16::from_le_bytes([count_bytes[0], count_bytes[1]]);
    let wide_len = 2usize
        .checked_add(usize::from(count).checked_mul(4).ok_or_else(|| {
            LucaError::Invalid("ONGOTO path count overflows".to_string())
        })?)
        .ok_or_else(|| LucaError::Invalid("ONGOTO path table overflows".to_string()))?;
    let entry_stride = if count > 0 && rest.len() == wide_len {
        // Count-prefixed table: two header bytes then four-byte offsets.
        4usize
    } else if rest.len().is_multiple_of(6) {
        // Six-byte entries: a reserved word before each four-byte offset.
        6usize
    } else {
        return Err(LucaError::Invalid(format!(
            "ONGOTO carries {} bytes after the selector, expected count-prefixed or six-byte entries",
            rest.len()
        )));
    };
    let value = match state.evaluate(expression)? {
        Some(value) => value,
        None => {
            *unresolved_conditions += 1;
            return Ok(Action::Advance);
        }
    };
    if value < 0 {
        return Ok(Action::Advance);
    }
    let Ok(index) = usize::try_from(value) else {
        return Ok(Action::Advance);
    };
    let (path_count, table, offset) = if entry_stride == 4 {
        (usize::from(count), targets, 0usize)
    } else {
        (rest.len() / 6, rest, 2usize)
    };
    if index >= path_count {
        return Ok(Action::Advance);
    }
    let at = index
        .checked_mul(entry_stride)
        .and_then(|start| start.checked_add(offset))
        .ok_or_else(|| LucaError::Invalid("ONGOTO path offset overflows".to_string()))?;
    let Some(bytes) = table.get(at..at + 4) else {
        return Err(LucaError::Invalid(
            "ONGOTO path table is truncated".to_string(),
        ));
    };
    Ok(Action::Jump(u32::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3],
    ])))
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
    use super::test_opcodes::*;
    use super::*;
    use crate::fixtures::{Instr, script};
    use crate::vm::audio::{AudioCommand, Bgm, Se, Volume};
    use crate::vm::flag::ControlEvent;
    use crate::vm::message::EventKind;
    use crate::vm::state::fixed_words;

    fn words(values: &[u16]) -> Vec<u8> {
        values.iter().flat_map(|value| value.to_le_bytes()).collect()
    }

    fn fixed_bytes(flag: u8) -> usize {
        fixed_words(flag).expect("fixture flags are recorded") * 2
    }

    fn with_fixed(flag: u8, body: &[u8]) -> Vec<u8> {
        let mut params = vec![0u8; fixed_bytes(flag)];
        params.extend_from_slice(body);
        params
    }

    fn expr_field(text: &str) -> Vec<u8> {
        let length = i16::try_from(text.len()).expect("fixture expression is short");
        let mut out = (-length).to_le_bytes().to_vec();
        out.extend_from_slice(text.as_bytes());
        out.push(0);
        out
    }

    fn equn(id: u16, value: u16) -> Instr {
        Instr::new(1, 0, words(&[id, value]))
    }

    fn goto(flag: u8, target: u32) -> Instr {
        Instr::new(GOTO, flag, with_fixed(flag, &target.to_le_bytes()))
    }

    fn conditional(opcode: u8, flag: u8, expression: &str, target: u32) -> Instr {
        let mut body = expr_field(expression);
        body.extend_from_slice(&target.to_le_bytes());
        Instr::new(opcode, flag, with_fixed(flag, &body))
    }

    fn ongoto(flag: u8, expression: &str, targets: &[u32]) -> Instr {
        let mut body = expr_field(expression);
        body.extend_from_slice(&(targets.len() as u16).to_le_bytes());
        for target in targets {
            body.extend_from_slice(&target.to_le_bytes());
        }
        Instr::new(ONGOTO, flag, with_fixed(flag, &body))
    }

    fn gosub(flag: u8, tag: u16, target: u32) -> Instr {
        let mut body = words(&[tag]);
        body.extend_from_slice(&target.to_le_bytes());
        Instr::new(GOSUB, flag, with_fixed(flag, &body))
    }

    fn farcall(flag: u8, tag: u16, name: &str, target: u32) -> Instr {
        let mut body = words(&[tag]);
        body.extend_from_slice(&expr_field(name));
        body.extend_from_slice(&target.to_le_bytes());
        Instr::new(FARCALL, flag, with_fixed(flag, &body))
    }

    fn jump(flag: u8, name: &str, target: Option<u32>) -> Instr {
        let mut body = expr_field(name);
        if let Some(target) = target {
            body.extend_from_slice(&target.to_le_bytes());
        }
        Instr::new(JUMP, flag, with_fixed(flag, &body))
    }

    fn marker(opcode: u8, flag: u8) -> Instr {
        Instr::new(opcode, flag, with_fixed(flag, &[]))
    }

    /// Byte offset of every fixture record, matching `Instr::encode`.
    fn layout(instrs: &[Instr]) -> Vec<usize> {
        let mut offsets = Vec::with_capacity(instrs.len());
        let mut pos = 0usize;
        for instr in instrs {
            offsets.push(pos);
            let len = 4 + instr.params.len();
            pos += (len + 1) & !1;
        }
        offsets
    }

    fn positions(vm: &Vm) -> Vec<usize> {
        vm.trace().iter().map(|step| step.pos).collect()
    }

    fn run_bytes(
        instrs: &[Instr],
        loader: &mut dyn FnMut(&str) -> Result<Vec<u8>, LucaError>,
    ) -> Result<(Vm, RunOutcome), LucaError> {
        let body = script(instrs);
        let decoded = script::decode(&body)?;
        let mut vm = Vm::with_seed(1);
        let outcome = vm.run("main", decoded, &mut |name| loader(name))?;
        Ok((vm, outcome))
    }

    fn no_loader(_name: &str) -> Result<Vec<u8>, LucaError> {
        Err(LucaError::NotFound)
    }

    /// A jump target is a byte offset, not an instruction number. The fixture
    /// places a two-record skip so the target offset and its instruction index
    /// differ; resolving by index would land on the wrong record.
    #[test]
    fn jump_targets_resolve_by_byte_offset() {
        let mut instrs = vec![
            equn(6001, 0),
            goto(0, 0),
            equn(6001, 99),
            equn(6002, 99),
            equn(6001, 7),
            marker(END, 0),
        ];
        let offsets = layout(&instrs);
        instrs[1] = goto(0, u32::try_from(offsets[4]).expect("short fixture"));
        let decoded = script::decode(&script(&instrs)).expect("fixture decodes");
        let mut vm = Vm::with_seed(1);
        let mut loader = no_loader;
        assert_eq!(
            vm.run("main", decoded, &mut loader).expect("script ends"),
            RunOutcome::Ended
        );

        assert_ne!(offsets[4], 4, "the fixture must separate offset from index");
        assert_eq!(positions(&vm), vec![offsets[0], offsets[1], offsets[4], offsets[5]]);
        assert_eq!(vm.state().int(6001), 7);
        assert_eq!(vm.state().int(6002), 0);

        // A target inside a record is rejected instead of being rounded.
        let bad = script::decode(&script(&[goto(0, 2), marker(END, 0)])).unwrap();
        let mut vm = Vm::with_seed(1);
        let error = vm.run("main", bad, &mut loader).expect_err("misaligned target");
        assert!(
            matches!(error, LucaError::Invalid(ref message) if message.contains("boundary")),
            "unexpected error: {error}"
        );
    }

    /// Every control-flow opcode must move execution to the expected record.
    /// A shared trace catches a branch that silently falls through or a return
    /// that resumes at the wrong record.
    #[test]
    fn control_flow_trace_matches() {
        const L_A: usize = 5;
        const L_TRUE: usize = 10;
        const L_IFN: usize = 12;
        const L_END: usize = 16;
        const L_SUB: usize = 17;
        const L_BAD: usize = 19;

        let skeleton = vec![
            marker(STARTUP_BETGIN, 0),
            equn(6001, 1),
            marker(STARTUP_END, 0),
            ongoto(0, "#6001", &[0, 0]),
            equn(6001, 99),
            conditional(IFN, 0, "(#6001==1)", 0),
            equn(6002, 10),
            conditional(IFY, 0, "(#6002==11)", 0),
            conditional(IFY, 0, "(#6002==10)", 0),
            equn(6002, 99),
            conditional(IFN, 1, "(#6001==2)", 0),
            equn(6004, 99),
            gosub(1, 3, 0),
            equn(6003, 1),
            goto(0, 0),
            equn(6005, 99),
            marker(END, 0),
            equn(6004, 42),
            marker(RETURN, 0),
            equn(6006, 99),
            marker(END, 0),
        ];
        let offsets = layout(&skeleton);
        let at = |index: usize| u32::try_from(offsets[index]).expect("short fixture");

        let instrs = vec![
            marker(STARTUP_BETGIN, 0),
            equn(6001, 1),
            marker(STARTUP_END, 0),
            ongoto(0, "#6001", &[at(L_BAD), at(L_A)]),
            equn(6001, 99),
            conditional(IFN, 0, "(#6001==1)", at(L_BAD)),
            equn(6002, 10),
            conditional(IFY, 0, "(#6002==11)", at(L_BAD)),
            conditional(IFY, 0, "(#6002==10)", at(L_TRUE)),
            equn(6002, 99),
            conditional(IFN, 1, "(#6001==2)", at(L_IFN)),
            equn(6004, 99),
            gosub(1, 3, at(L_SUB)),
            equn(6003, 1),
            goto(0, at(L_END)),
            equn(6005, 99),
            marker(END, 0),
            equn(6004, 42),
            marker(RETURN, 0),
            equn(6006, 99),
            marker(END, 0),
        ];

        let (vm, outcome) = run_bytes(&instrs, &mut no_loader).expect("script ends");
        assert_eq!(outcome, RunOutcome::Ended);
        assert_eq!(
            positions(&vm),
            vec![
                offsets[0],
                offsets[1],
                offsets[2],
                offsets[3],
                offsets[5],
                offsets[6],
                offsets[7],
                offsets[8],
                offsets[10],
                offsets[12],
                offsets[17],
                offsets[18],
                offsets[13],
                offsets[14],
                offsets[16],
            ]
        );
        assert_eq!(vm.state().int(6001), 1);
        assert_eq!(vm.state().int(6002), 10);
        assert_eq!(vm.state().int(6003), 1);
        assert_eq!(vm.state().int(6004), 42);
        assert_eq!(vm.state().int(6005), 0);
        assert_eq!(vm.state().int(6006), 0);
        assert_eq!(vm.unresolved_conditions(), 0);
        assert_eq!(vm.unimplemented().len(), 0);
    }

    /// `JUMP` replaces the active script without a return frame; both the
    /// explicit target and the default offset zero must enter the named script.
    #[test]
    fn cross_script_jump_replaces_current_script() {
        let callee_instrs = vec![equn(6002, 99), equn(6003, 6), marker(END, 0)];
        let callee_offsets = layout(&callee_instrs);
        let callee = script(&callee_instrs);

        let main_instrs = vec![
            equn(6001, 1),
            jump(1, "next", Some(callee_offsets[1] as u32)),
            equn(6001, 99),
            marker(END, 0),
        ];
        let main_offsets = layout(&main_instrs);

        let mut loader = |name: &str| -> Result<Vec<u8>, LucaError> {
            if name == "next" {
                Ok(callee.clone())
            } else {
                Err(LucaError::NotFound)
            }
        };
        let (vm, outcome) = run_bytes(&main_instrs, &mut loader).expect("jump ends");
        assert_eq!(outcome, RunOutcome::Ended);
        assert_eq!(vm.state().int(6001), 1);
        assert_eq!(vm.state().int(6002), 0, "the record before the target is skipped");
        assert_eq!(vm.state().int(6003), 6);
        let trace: Vec<(u32, usize)> = vm
            .trace()
            .iter()
            .map(|step| (step.script, step.pos))
            .collect();
        assert_eq!(
            trace,
            vec![
                (0, main_offsets[0]),
                (0, main_offsets[1]),
                (1, callee_offsets[1]),
                (1, callee_offsets[2]),
            ]
        );

        // No trailing offset means the first record of the named script.
        let default_instrs = vec![jump(1, "next", None)];
        let body = script(&default_instrs);
        let decoded = script::decode(&body).unwrap();
        let mut vm = Vm::with_seed(1);
        assert_eq!(
            vm.run("main", decoded, &mut loader).unwrap(),
            RunOutcome::Ended
        );
        assert_eq!(vm.state().int(6002), 99);
        assert_eq!(vm.state().int(6003), 6);
    }

    /// GOSUB inside a called script must return to that script, and FARRETURN
    /// must return to the caller, proving the two calls share one LIFO stack.
    #[test]
    fn far_call_and_return_use_a_shared_stack() {
        const CALLEE_SUB: usize = 4;
        let callee_skeleton = vec![
            equn(6002, 99),
            equn(6003, 7),
            gosub(0, 1, 0),
            marker(FARRETURN, 1),
            equn(6005, 9),
            marker(RETURN, 0),
        ];
        let callee_offsets = layout(&callee_skeleton);
        let callee_instrs = vec![
            equn(6002, 99),
            equn(6003, 7),
            gosub(0, 1, callee_offsets[CALLEE_SUB] as u32),
            marker(FARRETURN, 1),
            equn(6005, 9),
            marker(RETURN, 0),
        ];
        let callee = script(&callee_instrs);

        let main_instrs = vec![
            equn(6001, 1),
            farcall(1, 4, "callee", callee_offsets[1] as u32),
            equn(6004, 2),
            marker(END, 0),
        ];
        let main_offsets = layout(&main_instrs);

        let mut loader = |name: &str| -> Result<Vec<u8>, LucaError> {
            if name == "callee" {
                Ok(callee.clone())
            } else {
                Err(LucaError::NotFound)
            }
        };
        let (vm, outcome) = run_bytes(&main_instrs, &mut loader).expect("calls return");
        assert_eq!(outcome, RunOutcome::Ended);
        assert_eq!(vm.state().int(6001), 1);
        assert_eq!(vm.state().int(6002), 0);
        assert_eq!(vm.state().int(6003), 7);
        assert_eq!(vm.state().int(6004), 2);
        assert_eq!(vm.state().int(6005), 9);
        let trace: Vec<(u32, usize)> = vm
            .trace()
            .iter()
            .map(|step| (step.script, step.pos))
            .collect();
        assert_eq!(
            trace,
            vec![
                (0, main_offsets[0]),
                (0, main_offsets[1]),
                (1, callee_offsets[1]),
                (1, callee_offsets[2]),
                (1, callee_offsets[4]),
                (1, callee_offsets[5]),
                (1, callee_offsets[3]),
                (0, main_offsets[2]),
                (0, main_offsets[3]),
            ]
        );
    }

    /// A return without a matching call must be an error rather than reading a
    /// stale frame or silently continuing after the record.
    #[test]
    fn return_stack_underflow_is_error() {
        for opcode in [RETURN, FARRETURN] {
            let body = script(&[marker(opcode, 0)]);
            let decoded = script::decode(&body).unwrap();
            let mut vm = Vm::with_seed(1);
            let mut loader = no_loader;
            let error = vm
                .run("main", decoded, &mut loader)
                .expect_err("empty stack must fail");
            assert!(
                matches!(error, LucaError::Invalid(ref message) if message.contains("underflow")),
                "opcode {opcode}: unexpected error: {error}"
            );
        }

        // The stack must be empty again after the single call returned.
        let skeleton = vec![
            gosub(0, 1, 0),
            marker(FARRETURN, 0),
            marker(RETURN, 0),
            marker(RETURN, 0),
        ];
        let offsets = layout(&skeleton);
        let instrs = vec![
            gosub(0, 1, offsets[2] as u32),
            marker(FARRETURN, 0),
            marker(RETURN, 0),
            marker(RETURN, 0),
        ];
        let body = script(&instrs);
        let decoded = script::decode(&body).unwrap();
        let mut vm = Vm::with_seed(1);
        let mut loader = no_loader;
        let error = vm
            .run("main", decoded, &mut loader)
            .expect_err("second return must fail");
        assert!(matches!(error, LucaError::Invalid(_)));
    }

    fn wait(flag: u8, body: &[u8]) -> Instr {
        Instr::new(WAIT, flag, with_fixed(flag, body))
    }

    fn task(flag: u8, body: &[u8]) -> Instr {
        Instr::new(TASK, flag, with_fixed(flag, body))
    }

    fn ffstop(flag: u8, body: &[u8]) -> Instr {
        Instr::new(FFSTOP, flag, with_fixed(flag, body))
    }

    struct FakeClock {
        now: std::sync::Arc<std::sync::atomic::AtomicU64>,
    }

    impl FakeClock {
        fn new() -> (Self, std::sync::Arc<std::sync::atomic::AtomicU64>) {
            let now = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
            (
                Self {
                    now: std::sync::Arc::clone(&now),
                },
                now,
            )
        }
    }

    impl Clock for FakeClock {
        fn now_micros(&self) -> u64 {
            self.now.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    fn clocked_vm(instrs: &[Instr]) -> (Vm, std::sync::Arc<std::sync::atomic::AtomicU64>) {
        let decoded = script::decode(&script(instrs)).expect("fixture decodes");
        let (clock, now) = FakeClock::new();
        let mut vm = Vm::with_seed(1);
        vm.set_clock(clock);
        vm.begin("main", decoded);
        (vm, now)
    }

    /// `step` reads only the injected clock: the same frozen clock must yield
    /// the same waiting outcome and visit no new record, and advancing the
    /// clock to the deadline must resume at the record after the wait.
    #[test]
    fn vm_step_is_clock_driven() {
        let instrs = vec![
            equn(6001, 1),
            wait(0, &60u16.to_le_bytes()),
            equn(6002, 2),
            marker(END, 0),
        ];
        let offsets = layout(&instrs);
        let (mut vm, now) = clocked_vm(&instrs);

        let waiting = StepOutcome::Waiting {
            until_micros: 1_000_000,
        };
        assert_eq!(vm.step(100).expect("step runs"), waiting);
        assert_eq!(positions(&vm), vec![offsets[0], offsets[1]]);
        assert_eq!(vm.state().int(6001), 1);
        assert_eq!(vm.state().int(6002), 0);

        // Frozen clock: nothing moves and the local trace point repeats.
        for _ in 0..8 {
            assert_eq!(vm.step(100).expect("step stays suspended"), waiting);
        }
        assert_eq!(positions(&vm), vec![offsets[0], offsets[1]]);
        assert_eq!(vm.state().int(6002), 0);

        now.store(1_000_000, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(vm.step(100).expect("wait resumes"), StepOutcome::Ended);
        assert_eq!(vm.state().int(6002), 2);
        assert_eq!(
            positions(&vm),
            vec![offsets[0], offsets[1], offsets[2], offsets[3]],
            "the wait record is visited once, not once per resumed call"
        );
    }

    /// A timed wait must not resume one microsecond before its deadline, and
    /// the step budget must stop between records without skipping the wait.
    #[test]
    fn wait_resumes_only_after_clock_advance() {
        let instrs = vec![
            equn(6001, 1),
            wait(1, &60u16.to_le_bytes()),
            equn(6002, 2),
            marker(END, 0),
        ];
        let offsets = layout(&instrs);
        let (mut vm, now) = clocked_vm(&instrs);

        let waiting = StepOutcome::Waiting {
            until_micros: 1_000_000,
        };
        assert_eq!(vm.step(10).expect("wait starts"), waiting);

        now.store(999_999, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(vm.step(10).expect("one microsecond short"), waiting);
        assert_eq!(vm.state().int(6002), 0);
        assert_eq!(positions(&vm), vec![offsets[0], offsets[1]]);

        // At the deadline the wait advances for free, then the budget controls
        // how many following records run.
        now.store(1_000_000, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(vm.step(1).expect("resumes"), StepOutcome::BudgetExhausted);
        assert_eq!(vm.state().int(6002), 2);
        assert_eq!(
            positions(&vm),
            vec![offsets[0], offsets[1], offsets[2]]
        );

        assert_eq!(vm.step(1).expect("end runs"), StepOutcome::Ended);
        assert_eq!(
            positions(&vm),
            vec![offsets[0], offsets[1], offsets[2], offsets[3]]
        );
    }

    /// A wait with no operand defaults to one tick; one with a zero operand
    /// still yields once and resumes on the next call at the same clock.
    #[test]
    fn wait_defaults_and_zero_operand_are_bounded() {
        let instrs = vec![
            wait(0, &[]),
            wait(0, &0u16.to_le_bytes()),
            equn(6001, 7),
            marker(END, 0),
        ];
        let (mut vm, now) = clocked_vm(&instrs);

        let first = StepOutcome::Waiting {
            until_micros: wait_micros(1),
        };
        assert_eq!(vm.step(10).expect("default wait"), first);
        assert_eq!(vm.state().int(6001), 0);

        // The first wait needs one tick; its deadline is 1/60 of a second.
        now.store(wait_micros(1), std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            vm.step(10).expect("second wait"),
            StepOutcome::Waiting {
                until_micros: wait_micros(1),
            }
        );
        assert_eq!(vm.state().int(6001), 0);

        // A zero-operand wait has its deadline at the current clock value, so
        // the next call resumes without any clock movement.
        assert_eq!(vm.step(10).expect("zero wait resumes"), StepOutcome::Ended);
        assert_eq!(vm.state().int(6001), 7);
    }

    /// `WAIT_BSKIP` has no reference records; its synthetic common forms follow
    /// `WAIT` (empty one tick, two bytes a tick count) without diagnostics.
    #[test]
    fn wait_bskip_uses_synthetic_operand_forms() {
        let instrs = vec![
            Instr::new(WAIT_BSKIP, 0, Vec::new()),
            Instr::new(WAIT_BSKIP, 0, 90u16.to_le_bytes().to_vec()),
            marker(END, 0),
        ];
        let (mut vm, now) = clocked_vm(&instrs);

        assert_eq!(
            vm.step(10).expect("empty bskip"),
            StepOutcome::Waiting {
                until_micros: wait_micros(1),
            }
        );
        assert_eq!(vm.unrecorded(), 0);

        let first = wait_micros(1);
        now.store(first, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            vm.step(10).expect("timed bskip"),
            StepOutcome::Waiting {
                until_micros: first + wait_micros(90),
            }
        );
        assert_eq!(vm.unrecorded(), 0);

        now.store(first + wait_micros(90), std::sync::atomic::Ordering::Relaxed);
        assert_eq!(vm.step(10).expect("ends"), StepOutcome::Ended);
    }

    /// The frozen clock and a long wait must return immediately instead of
    /// sleeping or spinning for the duration.
    #[test]
    fn no_wallclock_sleep() {
        let instrs = vec![
            wait(0, &3600u16.to_le_bytes()),
            marker(END, 0),
        ];
        let (mut vm, now) = clocked_vm(&instrs);
        let expected = StepOutcome::Waiting {
            until_micros: 60_000_000,
        };

        let started = std::time::Instant::now();
        for _ in 0..100 {
            assert_eq!(vm.step(16).expect("frozen wait"), expected);
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "step must return without sleeping until the deadline"
        );
        assert_eq!(now.load(std::sync::atomic::Ordering::Relaxed), 0, "the VM must not move the injected clock");
        assert_eq!(vm.trace().len(), 1, "the wait record is not re-visited");
    }

    /// Task and fast-forward stop records yield once and resume at the next
    /// record on the following call; both are reported without touching the
    /// clock.
    #[test]
    fn task_and_ffstop_yield_and_resume() {
        let instrs = vec![
            equn(6001, 1),
            task(0, &words(&[43, 1])),
            ffstop(1, &[1]),
            equn(6002, 2),
            marker(END, 0),
        ];
        let offsets = layout(&instrs);
        let (mut vm, now) = clocked_vm(&instrs);

        assert_eq!(
            vm.step(10).expect("task yields"),
            StepOutcome::Task { id: 43 }
        );
        assert_eq!(positions(&vm), vec![offsets[0], offsets[1]]);
        assert_eq!(vm.state().int(6001), 1);
        assert_eq!(vm.state().int(6002), 0);

        assert_eq!(
            vm.step(10).expect("ffstop yields"),
            StepOutcome::FastForwardStop { value: 1 }
        );
        assert_eq!(positions(&vm), vec![offsets[0], offsets[1], offsets[2]]);

        assert_eq!(vm.step(10).expect("resumes and ends"), StepOutcome::Ended);
        assert_eq!(vm.state().int(6002), 2);
        assert_eq!(
            positions(&vm),
            vec![offsets[0], offsets[1], offsets[2], offsets[3], offsets[4]]
        );
        assert_eq!(now.load(std::sync::atomic::Ordering::Relaxed), 0, "yields do not advance the clock");
        assert_eq!(vm.unrecorded(), 0);
    }

    /// Operand forms outside the recording must be counted and still waited on
    /// with the fallback tick instead of passing silently or hanging.
    #[test]
    fn unrecorded_wait_forms_are_counted() {
        let instrs = vec![
            wait(1, &[0x0a, 0x00, 0x08, 0x00]),
            wait(1, &u16::MAX.to_le_bytes()),
            marker(END, 0),
        ];
        let (mut vm, now) = clocked_vm(&instrs);

        let one_tick = StepOutcome::Waiting {
            until_micros: wait_micros(1),
        };
        assert_eq!(vm.step(10).expect("unrecorded wait"), one_tick);
        assert_eq!(vm.unrecorded(), 1);

        let first_deadline = wait_micros(1);
        now.store(first_deadline, std::sync::atomic::Ordering::Relaxed);
        let second_deadline = first_deadline + wait_micros(1);
        assert_eq!(
            vm.step(10).expect("sentinel wait"),
            StepOutcome::Waiting {
                until_micros: second_deadline,
            }
        );
        assert_eq!(vm.unrecorded(), 2);

        now.store(second_deadline, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(vm.step(10).expect("ends"), StepOutcome::Ended);
    }

    /// The budget stops the loop between records without executing the next one.
    #[test]
    fn step_budget_stops_between_records() {
        let instrs = vec![
            equn(6001, 1),
            equn(6002, 2),
            equn(6003, 3),
            marker(END, 0),
        ];
        let (mut vm, _now) = clocked_vm(&instrs);

        assert_eq!(vm.step(2).expect("budget two"), StepOutcome::BudgetExhausted);
        assert_eq!(vm.state().int(6001), 1);
        assert_eq!(vm.state().int(6002), 2);
        assert_eq!(vm.state().int(6003), 0);
        assert_eq!(vm.trace().len(), 2);

        assert_eq!(vm.step(0).expect("zero budget"), StepOutcome::BudgetExhausted);
        assert_eq!(vm.trace().len(), 2);

        assert_eq!(vm.step(1).expect("budget one"), StepOutcome::BudgetExhausted);
        assert_eq!(vm.state().int(6003), 3);
        assert_eq!(vm.trace().len(), 3);

        assert_eq!(vm.step(1).expect("end"), StepOutcome::Ended);
        assert_eq!(vm.trace().len(), 4);
    }

    const MESSAGE_OPCODE: u8 = 36;
    const VOICE_OPCODE: u8 = 46;
    const VOICE_STOP_OPCODE: u8 = 47;
    const BGM_OPCODE: u8 = 107;
    const BGM_PUSH_OPCODE: u8 = 110;
    const BGM_POP_OPCODE: u8 = 111;
    const BGM_ASYNC_FADE_STOP_OPCODE: u8 = 112;
    const SE_OPCODE: u8 = 113;
    const SE_STOP_OPCODE: u8 = 114;
    const VOLUME_OPCODE: u8 = 118;

    fn voice_instr() -> Instr {
        Instr::new(VOICE_OPCODE, 1, with_fixed(1, &[]))
    }

    fn bgm_instr() -> Instr {
        let mut body = 100001u32.to_le_bytes().to_vec();
        body.extend_from_slice(&60u16.to_le_bytes());
        body.push(1);
        Instr::new(BGM_OPCODE, 0, body)
    }

    fn se_instr() -> Instr {
        let mut body = vec![0u8];
        body.extend_from_slice(&200196u32.to_le_bytes());
        Instr::new(SE_OPCODE, 0, body)
    }

    fn volume_instr() -> Instr {
        Instr::new(VOLUME_OPCODE, 1, with_fixed(1, &[1, 1, 0x00, 0x3c]))
    }

    fn message_instr(flag: u8, voice_id: u16, texts: [&str; 3]) -> Instr {
        let mut body = voice_id.to_le_bytes().to_vec();
        let units: Vec<u16> = texts[0].encode_utf16().collect();
        body.extend_from_slice(&u16::try_from(units.len()).expect("short text").to_le_bytes());
        for unit in &units {
            body.extend_from_slice(&unit.to_le_bytes());
        }
        if !units.is_empty() {
            body.extend_from_slice(&[0, 0]);
        }
        if texts[1].is_empty() {
            body.extend_from_slice(&0u16.to_le_bytes());
        } else {
            let length = i16::try_from(texts[1].len()).expect("short text");
            body.extend_from_slice(&(-length).to_le_bytes());
            body.extend_from_slice(texts[1].as_bytes());
            body.push(0);
        }
        let units: Vec<u16> = texts[2].encode_utf16().collect();
        body.extend_from_slice(&u16::try_from(units.len()).expect("short text").to_le_bytes());
        for unit in &units {
            body.extend_from_slice(&unit.to_le_bytes());
        }
        if !units.is_empty() {
            body.extend_from_slice(&[0, 0]);
        }
        body.push(0x0b);
        Instr::new(MESSAGE_OPCODE, flag, with_fixed(flag, &body))
    }

    /// A `MESSAGE` record must surface its decoded texts and voice id as an
    /// event instead of being counted as unimplemented or losing a slot.
    #[test]
    fn message_emits_text_and_voice_id() {
        let instrs = vec![
            message_instr(3, 1234, ["あいう", "abc", "甲乙"]),
            message_instr(3, 0, ["", "", ""]),
            marker(END, 0),
        ];
        let offsets = layout(&instrs);
        let (vm, outcome) = run_bytes(&instrs, &mut no_loader).expect("script ends");
        assert_eq!(outcome, RunOutcome::Ended);

        let events = vm.events();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].script, 0);
        assert_eq!(events[0].pos, offsets[0]);
        match &events[0].kind {
            EventKind::Message(message) => {
                assert_eq!(message.voice_id, 1234);
                assert_eq!(
                    message.texts,
                    ["あいう".to_string(), "abc".to_string(), "甲乙".to_string()]
                );
                assert_eq!(message.trailer, [0x0b]);
            }
            other => panic!("expected a message event, got {other:?}"),
        }
        match &events[1].kind {
            EventKind::Message(message) => {
                assert_eq!(message.voice_id, 0);
                assert!(message.texts.iter().all(String::is_empty));
            }
            other => panic!("expected an empty message event, got {other:?}"),
        }
        assert_eq!(vm.messages().count(), 2);
        assert_eq!(vm.unimplemented().len(), 0);
        assert_eq!(vm.unrecorded(), 0);
    }

    /// Audio commands and message events share one ordered stream, and the
    /// operand-free `VOICE` record picks up the preceding message's voice id.
    #[test]
    fn audio_commands_are_ordered_with_messages() {
        let instrs = vec![
            message_instr(3, 7, ["あいう", "abc", "甲乙"]),
            voice_instr(),
            bgm_instr(),
            se_instr(),
            volume_instr(),
            marker(BGM_PUSH_OPCODE, 0),
            marker(BGM_POP_OPCODE, 0),
            marker(BGM_ASYNC_FADE_STOP_OPCODE, 0),
            marker(SE_STOP_OPCODE, 0),
            marker(VOICE_STOP_OPCODE, 0),
            message_instr(3, 9, ["かきく", "def", "丙丁"]),
            marker(END, 0),
        ];
        let (vm, outcome) = run_bytes(&instrs, &mut no_loader).expect("script ends");
        assert_eq!(outcome, RunOutcome::Ended);

        let kinds: Vec<&EventKind> = vm.events().iter().map(|event| &event.kind).collect();
        assert_eq!(kinds.len(), 11);
        match kinds[0] {
            EventKind::Message(message) => {
                assert_eq!(message.voice_id, 7);
                assert_eq!(message.texts[0], "あいう");
            }
            other => panic!("expected the first message, got {other:?}"),
        }
        assert_eq!(
            kinds[1],
            &EventKind::Audio(AudioCommand::Voice { voice_id: 7, operand: None })
        );
        assert_eq!(
            kinds[2],
            &EventKind::Audio(AudioCommand::Bgm(Bgm {
                id: Some(100001),
                duration: Some(60),
                flag: Some(1),
                tail: Vec::new(),
            }))
        );
        assert_eq!(
            kinds[3],
            &EventKind::Audio(AudioCommand::Se(Se {
                channel: Some(0),
                id: Some(200196),
                tail: Vec::new(),
            }))
        );
        assert_eq!(
            kinds[4],
            &EventKind::Audio(AudioCommand::Volume(Volume {
                target: 1,
                channel: 1,
                level: 0x3c00,
                duration: None,
            }))
        );
        assert_eq!(kinds[5], &EventKind::Audio(AudioCommand::BgmPush));
        assert_eq!(kinds[6], &EventKind::Audio(AudioCommand::BgmPop));
        assert_eq!(
            kinds[7],
            &EventKind::Audio(AudioCommand::BgmAsyncFadeStop)
        );
        assert_eq!(kinds[8], &EventKind::Audio(AudioCommand::SeStop));
        assert_eq!(kinds[9], &EventKind::Audio(AudioCommand::VoiceStop));
        match kinds[10] {
            EventKind::Message(message) => assert_eq!(message.voice_id, 9),
            other => panic!("expected the second message, got {other:?}"),
        }

        let message_positions: Vec<usize> = vm
            .events()
            .iter()
            .enumerate()
            .filter_map(|(index, event)| {
                matches!(event.kind, EventKind::Message(_)).then_some(index)
            })
            .collect();
        let voice_stop = kinds
            .iter()
            .position(|kind| **kind == EventKind::Audio(AudioCommand::VoiceStop))
            .expect("voice stop recorded");
        assert_eq!(message_positions, vec![0, 10]);
        assert!(
            voice_stop > message_positions[0] && voice_stop < message_positions[1],
            "VOICE_STOP must stay between the two messages"
        );
        assert_eq!(vm.messages().count(), 2);
        assert_eq!(vm.audio_commands().count(), 9);
        assert_eq!(vm.unimplemented().len(), 0);
        assert_eq!(vm.unrecorded(), 0);
    }

    const ARFLAGSET_OPCODE: u8 = 31;
    const INIT_OPCODE: u8 = 53;
    const STOP_OPCODE: u8 = 54;
    const SKIP_SCOPE_BEGIN_OPCODE: u8 = 104;
    const SKIP_SCOPE_END_OPCODE: u8 = 105;
    const SETCGFLAG_OPCODE: u8 = 120;
    const SETBGMFLAG_OPCODE: u8 = 123;

    /// Flag setters write the persistent state containers, and a following
    /// `INIT` in a fresh script must not clear them.
    #[test]
    fn flags_persist_across_init() {
        let ar_body = words(&[7, 10, 20, 30, 40]);
        let instrs = vec![
            Instr::new(SETCGFLAG_OPCODE, 0, 42u16.to_le_bytes()),
            Instr::new(SETCGFLAG_OPCODE, 1, with_fixed(1, &43u16.to_le_bytes())),
            Instr::new(SETCGFLAG_OPCODE, 0, vec![45, 0, 0]),
            Instr::new(ARFLAGSET_OPCODE, 1, with_fixed(1, &ar_body)),
            Instr::new(SETBGMFLAG_OPCODE, 0, 100001u32.to_le_bytes()),
            Instr::new(INIT_OPCODE, 0, vec![1, 0]),
            Instr::new(STOP_OPCODE, 0, 1u16.to_le_bytes()),
            marker(SKIP_SCOPE_BEGIN_OPCODE, 0),
            marker(SKIP_SCOPE_END_OPCODE, 0),
            marker(END, 0),
        ];
        let first = script::decode(&script(&instrs)).expect("first script decodes");
        let mut vm = Vm::with_seed(1);
        let mut loader = no_loader;
        assert_eq!(
            vm.run("first", first, &mut loader).expect("first script ends"),
            RunOutcome::Ended
        );
        assert!(vm.state().cg_flag(42));
        assert!(vm.state().cg_flag(43));
        assert!(vm.state().cg_flag(45));
        assert!(vm.state().ar_flag(7));
        assert_eq!(
            vm.state().ar_flag_values(7),
            Some(&[10u16, 20, 30, 40][..])
        );
        assert!(vm.state().bgm_flag(100001));
        assert_eq!(vm.events().len(), 4);
        assert!(matches!(
            vm.events()[0].kind,
            EventKind::Control(ControlEvent::Init {
                first: 1,
                second: 0
            })
        ));
        assert!(matches!(
            vm.events()[1].kind,
            EventKind::Control(ControlEvent::Stop { value: 1 })
        ));
        assert!(matches!(
            vm.events()[2].kind,
            EventKind::Control(ControlEvent::SkipScopeBegin)
        ));
        assert!(matches!(
            vm.events()[3].kind,
            EventKind::Control(ControlEvent::SkipScopeEnd)
        ));
        assert_eq!(vm.unimplemented().len(), 0);
        assert_eq!(vm.unrecorded(), 0);

        let second = vec![Instr::new(INIT_OPCODE, 0, vec![2, 8]), marker(END, 0)];
        let second = script::decode(&script(&second)).expect("second script decodes");
        assert_eq!(
            vm.run("second", second, &mut loader).expect("second script ends"),
            RunOutcome::Ended
        );
        assert!(vm.state().cg_flag(42));
        assert!(vm.state().cg_flag(43));
        assert!(vm.state().cg_flag(45));
        assert!(vm.state().ar_flag(7));
        assert!(vm.state().bgm_flag(100001));
    }

    /// An unknown opcode must not stop the script: its record length is
    /// skipped, the following records run, and the opcode is counted once.
    #[test]
    fn unknown_opcode_advances_and_counts() {
        const UNKNOWN: u8 = 200;
        let instrs = vec![
            equn(6001, 1),
            Instr::new(UNKNOWN, 0, vec![1, 2, 3, 4, 5]),
            equn(6002, 2),
            marker(END, 0),
        ];
        let offsets = layout(&instrs);
        let (vm, outcome) = run_bytes(&instrs, &mut no_loader).expect("script ends");
        assert_eq!(outcome, RunOutcome::Ended);
        assert_eq!(vm.state().int(6001), 1);
        assert_eq!(vm.state().int(6002), 2);
        assert_eq!(vm.unimplemented().get(&UNKNOWN), Some(&1));
        assert_eq!(vm.unimplemented().values().sum::<usize>(), 1);
        assert_eq!(vm.unrecorded(), 0);
        assert_eq!(
            positions(&vm),
            vec![offsets[0], offsets[1], offsets[2], offsets[3]]
        );

        // A known opcode with no handler takes the same path.
        let known = vec![marker(13, 0), equn(6003, 3), marker(END, 0)];
        let (vm, outcome) = run_bytes(&known, &mut no_loader).expect("script ends");
        assert_eq!(outcome, RunOutcome::Ended);
        assert_eq!(vm.state().int(6003), 3);
        assert_eq!(vm.unimplemented().get(&13), Some(&1));
        assert_eq!(vm.unrecorded(), 0);
    }

    /// Conditions using unmodelled constructs must count as unresolved and
    /// fall through instead of aborting the script; the logical operators
    /// evaluate and keep the surrounding branches working.
    #[test]
    fn unresolved_condition_falls_through() {
        let instrs = vec![
            equn(6001, 1),
            conditional(IFN, 0, "(#367[#10003]==0)", 0),
            equn(6002, 2),
            conditional(IFN, 0, "(#6001==1&&#6002==2)", 0),
            equn(6003, 3),
            conditional(IFN, 0, "(#6001==1||#6003==9)", 0),
            equn(6004, 4),
            marker(END, 0),
        ];
        let (vm, outcome) = run_bytes(&instrs, &mut no_loader).expect("script ends");
        assert_eq!(outcome, RunOutcome::Ended);
        assert_eq!(vm.state().int(6002), 2, "unresolved condition falls through");
        assert_eq!(vm.state().int(6003), 3, "resolved true condition falls through IFN");
        assert_eq!(vm.state().int(6004), 4);
        assert_eq!(vm.unresolved_conditions(), 1);
        assert_eq!(vm.unrecorded(), 0);
    }

    fn push_text16(body: &mut Vec<u8>, text: &str) {
        let units: Vec<u16> = text.encode_utf16().collect();
        body.extend_from_slice(&u16::try_from(units.len()).expect("short").to_le_bytes());
        for unit in units {
            body.extend_from_slice(&unit.to_le_bytes());
        }
        if !text.is_empty() {
            body.extend_from_slice(&0u16.to_le_bytes());
        }
    }

    fn select_instr(variable: u16, jp: &str) -> Instr {
        let mut body = words(&[variable, 0, 0, 0]);
        push_text16(&mut body, jp);
        push_text16(&mut body, "");
        push_text16(&mut body, "");
        body.extend_from_slice(&words(&[0, 2]));
        Instr::new(40, 1, with_fixed(1, &body))
    }

    /// In host-blocking mode a message and a selection each suspend the script
    /// until the host acknowledges them; repeated steps keep returning the same
    /// suspension without moving the record pointer.
    #[test]
    fn host_blocking_waits_for_message_and_select_acknowledgement() {
        let instrs = vec![
            message_instr(3, 7, ["あいう", "", ""]),
            select_instr(6001, "はい$dいいえ"),
            marker(END, 0),
        ];
        let decoded = script::decode(&script(&instrs)).expect("fixture decodes");
        let mut vm = Vm::with_seed(1);
        vm.set_host_blocking(true);
        vm.begin("main", decoded);

        assert_eq!(vm.step(64).expect("message suspends"), StepOutcome::Message);
        assert_eq!(vm.trace().len(), 1);
        assert_eq!(vm.events().len(), 1);
        for _ in 0..2 {
            assert_eq!(vm.step(64).expect("still suspended"), StepOutcome::Message);
            assert_eq!(vm.trace().len(), 1, "suspension keeps the PC in place");
            assert_eq!(vm.events().len(), 1, "no duplicate event");
        }
        vm.acknowledge().expect("message acknowledged");

        assert_eq!(vm.step(64).expect("select suspends"), StepOutcome::Select);
        assert_eq!(vm.trace().len(), 2);
        assert_eq!(vm.events().len(), 2);
        match &vm.events()[1].kind {
            EventKind::Select(select) => {
                assert_eq!(select.variable, 6001);
                assert_eq!(select.texts[0], "はい$dいいえ");
                assert_eq!(select.choices, 2);
            }
            other => panic!("expected a select event, got {other:?}"),
        }
        assert_eq!(vm.step(64).expect("still suspended"), StepOutcome::Select);
        vm.state_mut().set_int(6001, 1);
        vm.acknowledge().expect("selection acknowledged");
        assert_eq!(vm.step(64).expect("script ends"), StepOutcome::Ended);
        assert_eq!(vm.state().int(6001), 1);
        assert_eq!(vm.trace().len(), 3);
        assert!(vm.acknowledge().is_err(), "nothing is suspended after END");

        // Without host blocking the same script runs through in bulk.
        let decoded = script::decode(&script(&instrs)).expect("fixture decodes");
        let mut bulk = Vm::with_seed(1);
        bulk.begin("main", decoded);
        assert_eq!(bulk.step(64).expect("bulk ceiling reached"), StepOutcome::Ended);
        assert_eq!(bulk.events().len(), 2);
        assert_eq!(bulk.trace().len(), 3);
    }

    /// The six-byte `ONGOTO` table must index by the selector value and reach
    /// the same destination as the count-prefixed fixture form.
    #[test]
    fn ongoto_six_byte_entries_select_by_value() {
        let build = |targets: &[u32]| {
            let mut body = expr_field("#6001");
            for target in targets {
                body.extend_from_slice(&0u16.to_le_bytes());
                body.extend_from_slice(&target.to_le_bytes());
            }
            Instr::new(ONGOTO, 0, body)
        };
        let mut instrs = vec![
            equn(6001, 1),
            build(&[0, 0]),
            equn(6002, 99),
            marker(END, 0),
        ];
        let offsets = layout(&instrs);
        instrs[1] = build(&[
            u32::try_from(offsets[2]).expect("short"),
            u32::try_from(offsets[3]).expect("short"),
        ]);
        let (vm, outcome) = run_bytes(&instrs, &mut no_loader).expect("script ends");
        assert_eq!(outcome, RunOutcome::Ended);
        assert_eq!(vm.state().int(6002), 0, "selector 1 takes the second entry");
        assert_eq!(positions(&vm), vec![offsets[0], offsets[1], offsets[3]]);

        // A selector outside the entries falls through to the next record.
        let mut fallthrough = instrs.clone();
        fallthrough[0] = equn(6001, 2);
        let (vm, outcome) = run_bytes(&fallthrough, &mut no_loader).expect("script ends");
        assert_eq!(outcome, RunOutcome::Ended);
        assert_eq!(vm.state().int(6002), 99);
    }

    /// Two engine configurations must run through the same code: one keeps the
    /// recorded multilingual table and layout, the other renumbers every
    /// mnemonic and uses the single-slot layout. The renamed script must
    /// round-trip byte-for-byte and produce the same events under the supplied
    /// profile, while the default profile leaves its opcodes unhandled.
    #[test]
    fn new_script_variants_keep_roundtrip_and_vm_behavior_generic() {
        use crate::script::opcode::DEFAULT;
        use crate::script::profile::ScriptLayout;

        let names: Vec<String> = DEFAULT.iter().map(|entry| entry.name.to_owned()).collect();
        let shift = 3usize;
        let mut rotated = names.clone();
        rotated.rotate_right(shift);
        let profile = ScriptProfile::from_names(&rotated, ScriptLayout::SINGLE);
        assert_eq!(profile.semantic((36 + shift) as u8), Some(Sem::Message));

        let message = |voice_id: u16| {
            let mut body = voice_id.to_le_bytes().to_vec();
            push_text16(&mut body, "あ");
            body.extend_from_slice(&[0x0b, 0x0a, 0, 0, 0]);
            Instr::new((36 + shift) as u8, 3, with_fixed(3, &body))
        };
        let select = || {
            let mut body = words(&[28001, 0, 0, 0]);
            push_text16(&mut body, "はい$dいいえ");
            body.extend_from_slice(&words(&[0, 2]));
            Instr::new((40 + shift) as u8, 1, with_fixed(1, &body))
        };
        let log_begin = || {
            let mut body = vec![0, 0, 0];
            push_text16(&mut body, "ログ");
            body.push(0x19);
            Instr::new((43 + shift) as u8, 3, with_fixed(3, &body))
        };
        let log_end = Instr::new((45 + shift) as u8, 0, 1u16.to_le_bytes().to_vec());
        let voice = Instr::new((46 + shift) as u8, 1, with_fixed(1, &[]));
        let bgm = {
            let mut body = 100010u32.to_le_bytes().to_vec();
            body.extend_from_slice(&[0, 0, 2, 0, 60, 0, 60, 0]);
            Instr::new((107 + shift) as u8, 1, with_fixed(1, &body))
        };
        let end = Instr::new((25 + shift) as u8, 0, Vec::new());

        let raw = script(&[message(7), select(), log_begin(), log_end, voice, bgm, end]);
        let decoded = script::decode(&raw).expect("generic profile script decodes");
        assert_eq!(script::encode(&decoded), raw, "roundtrip is byte identical");

        let mut vm = Vm::with_seed(1);
        vm.set_profile(profile);
        let mut no_loader = |_name: &str| Err(LucaError::NotFound);
        assert_eq!(
            vm.run("main", decoded, &mut no_loader).expect("generic script runs"),
            RunOutcome::Ended
        );
        assert_eq!(vm.unrecorded(), 0);
        let kinds: Vec<&EventKind> = vm.events().iter().map(|event| &event.kind).collect();
        assert!(matches!(
            kinds.first(),
            Some(EventKind::Message(message))
                if message.voice_id == 7
                    && message.texts[0] == "あ"
                    && message.texts[1].is_empty()
                    && message.texts[2].is_empty()
        ));
        assert!(matches!(
            kinds.get(1),
            Some(EventKind::Select(select))
                if select.variable == 28001
                    && select.texts[0] == "はい$dいいえ"
                    && select.choices == 2
        ));
        assert!(matches!(
            kinds.get(2),
            Some(EventKind::LogBegin(log)) if log.texts[0] == "ログ" && log.trailer == 0x19
        ));
        assert!(matches!(
            kinds.get(3),
            Some(EventKind::LogEnd(log_end)) if log_end.code == 1 && log_end.arguments.is_empty()
        ));
        assert!(matches!(
            kinds.get(4),
            Some(EventKind::Audio(AudioCommand::Voice { voice_id: 7, operand: None }))
        ));
        assert!(matches!(
            kinds.get(5),
            Some(EventKind::Audio(AudioCommand::Bgm(Bgm { id: Some(100010), tail, .. })))
                if tail == &[0, 0, 2, 0, 60, 0, 60, 0]
        ));

        // The same record numbers are not message-family instructions under the
        // recorded table, so a profile is what binds the script to its engine.
        let first = script::decode(&raw).expect("decodes").instructions()[0].clone();
        assert!(
            !matches!(
                message::decode(&first).expect("default table lookup"),
                Decoded::Event(EventKind::Message(_))
            ),
            "the rotated opcode must not decode as a message under the default table"
        );
    }
}
