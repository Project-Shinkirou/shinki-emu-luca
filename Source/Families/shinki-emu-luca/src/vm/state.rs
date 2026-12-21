//! Variable state and the arithmetic and string instruction family.
//!
//! The parameter block of every record is `flag`-dependent fixed words followed
//! by the operands (`tasks/LUCA-SPEC.md` §4.7.1). Those fixed words are the
//! instruction counter the compiler wrote; they carry no runtime value, so this
//! module skips them instead of reading them as data.
//!
//! A string operand is a length-prefixed field. In the expression encoding the
//! length word is negative and counts UTF-8 bytes, and the text ends with one
//! zero byte; in the text encoding the length word is positive and counts
//! UTF-16 code units, and the text ends with one zero unit. A zero length word
//! is the empty string and has no terminator. Both forms are recorded in
//! §4.7.2 and were checked against every reference record of these opcodes.
//!
//! [`State::apply`] handles one instruction and reports whether it belonged to
//! this family. Operand forms outside the recording are reported as
//! [`Applied::Unrecorded`] so the caller can count them and advance by the
//! record's own length, as the opcode policy requires.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::error::LucaError;
use crate::script::OwnedInstruction;
use crate::script::opcode::Sem;
use crate::script::profile::ScriptProfile;

/// Number of text variants one string variable keeps: Japanese, English and
/// Chinese. `VARSTR_SET` always carries three and the reference texts differ by
/// language, so the slots are not interchangeable.
pub const TEXT_SLOTS: usize = 3;

/// The operand word that introduces a 16-bit constant instead of an inline
/// expression (`tasks/LUCA-SPEC.md` §4.7.3).
const CONSTANT_MARKER: u16 = 0x7ffe;

/// Seed used when the caller does not supply one. A fixed default keeps
/// replays deterministic.
const DEFAULT_SEED: u64 = 0x9e37_79b9_7f4a_7c15;

/// What applying one instruction to the state did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applied {
    /// The instruction changed the state.
    Handled,
    /// The opcode is not part of the variable family.
    NotHandled,
    /// A known variable instruction whose operand form is not recorded; the
    /// caller must count it and continue after the record.
    Unrecorded(&'static str),
}

/// Wait/scan state values recorded at A `+0x2770` / B `+0x1524`.
pub const WAIT_STATE_IDLE: u8 = 0;
/// The wait state from which the scan may advance toward a blocked wait.
pub const WAIT_STATE_ADVANCE: u8 = 2;
/// The wait state that blocks the frame-level scanner and VM progression.
pub const WAIT_STATE_BLOCKED: u8 = 3;

/// One of the recorded ten message windows.
///
/// A `MESSAGE` scan treats a window as active when it exists, is visible,
/// runs in mode 1, and its auxiliary word is zero. Field offsets are A
/// `base+0x20F8*i` (`+0x50` vtable, `+0x135C` visible, `+0x1300` mode,
/// `+0x130C` aux) and B `base+0x1C60*i` (`+0x50`, `+0x64`, `+0`, `+0xC`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MessageWindowState {
    pub exists: bool,
    pub visible: bool,
    pub mode: u8,
    pub aux_clear: bool,
}

impl MessageWindowState {
    pub fn is_active(self) -> bool {
        self.exists && self.visible && self.mode == 1 && self.aux_clear
    }
}

/// One queued message entry consumed by the frame scanner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MessageQueueEntry {
    /// Last `u16` of the queue record is zero, which sets the wait flag.
    pub terminal_zero: bool,
}

impl Default for MessageQueueEntry {
    fn default() -> Self {
        Self {
            terminal_zero: true,
        }
    }
}

/// Explicit wait/scan fields corresponding to the recorded VM task fields.
///
/// The fields mirror the verified A/B state fields described in
/// `tasks/LUCA-FLOW-DOSSIER.md` §1.5: the wait state (`+0x1524`/`+0x2770`),
/// the wait flag (`+0x228d6`/`+0x290e7`), the scan guard
/// (`+0x1528`/`+0x2774`), the WAIT_COUNT enable guard
/// (`+0x228bd`/`+0x290cd`), the CLOSE_WINDOW flag (`+0x1554`/`+0x27ac`),
/// the active-message marker (`+0x14fc`/`+0x273c`) and the skip stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitScanState {
    pub wait_state: u8,
    pub wait_flag: bool,
    /// Recorded message timer in VM ticks (`+1F40`/`+2400` raw double).
    pub wait_timer_ticks: u32,
    /// B `+1F5C` / A `+241C`: wait phase operand (`0/1/2`, or a script
    /// `i16`, including `-1` for reset).
    pub wait_phase: i32,
    /// B `+1F4C` / A `+240C`: `WAIT_BSKIP` active marker.
    pub bskip_active: bool,
    /// Active/visible flags of the ten recorded message windows.
    pub windows: [MessageWindowState; 10],
    /// Pending message queue records consumed by the `MESSAGE` scan branch.
    pub message_queue: Vec<MessageQueueEntry>,
    pub message_consumed: usize,
    pub close_window_consumed: usize,
    pub bgm_consumed: usize,
    pub se_consumed: usize,
    pub queue_advances: usize,
    /// `+0x1528`/`+0x2774`: the recorded scan is entered only while this
    /// guard is non-zero. Stored as a boolean, defaulting to true.
    pub scan_ready: bool,
    /// `+0x228bd`/`+0x290cd`: WAIT_COUNT arms only while the original field
    /// is zero; true here means the field is zero (arming enabled).
    pub wait_count_enabled: bool,
    /// `+0x1554`/`+0x27ac`: set when CLOSE_WINDOW's operand byte is non-zero.
    pub close_window_flag: bool,
    /// `+0x14fc`/`+0x273c`: an active message window exists.
    pub active_message: bool,
    /// Depth of the recorded A `+0x27e0/+0x27e8` or B `+0x1588/+0x1590`
    /// skip-scope stack while scanning.
    pub skip_stack_depth: usize,
    /// Auto and skip reading modes, synchronized before cleanup/scans.
    pub auto_active: bool,
    pub skip_active: bool,
    /// Recorded helper flag used by the BGM wait-scan branch: a zero first
    /// operand with a non-zero second operand arms the later wait condition.
    pub bgm_gap_flag: bool,
}

impl Default for WaitScanState {
    fn default() -> Self {
        Self {
            wait_state: WAIT_STATE_IDLE,
            wait_flag: false,
            wait_timer_ticks: 0,
            wait_phase: 0,
            bskip_active: false,
            windows: [MessageWindowState::default(); 10],
            message_queue: Vec::new(),
            message_consumed: 0,
            close_window_consumed: 0,
            bgm_consumed: 0,
            se_consumed: 0,
            queue_advances: 0,
            scan_ready: true,
            wait_count_enabled: true,
            close_window_flag: false,
            active_message: false,
            skip_stack_depth: 0,
            auto_active: false,
            skip_active: false,
            bgm_gap_flag: false,
        }
    }
}

impl WaitScanState {
    /// Clear the transient wait state left by a skipped or completed wait.
    pub fn clear_wait(&mut self) {
        self.wait_state = WAIT_STATE_IDLE;
        self.wait_flag = false;
        self.wait_timer_ticks = 0;
        self.wait_phase = 0;
        self.bskip_active = false;
    }

    /// Whether any of the ten recorded message windows is active.
    pub fn has_active_window(&self) -> bool {
        self.active_message || self.windows.iter().any(|window| window.is_active())
    }

    pub fn active_windows(&self) -> usize {
        self.windows
            .iter()
            .filter(|window| window.is_active())
            .count()
    }

    pub fn set_window(&mut self, index: usize, window: MessageWindowState) {
        if let Some(slot) = self.windows.get_mut(index) {
            *slot = window;
        }
    }

    /// Advance the recorded wait timer by `ticks` (the engine subtracts one
    /// frame delta). Hitting zero clears the B `+1F5C`/A `+241C` phase and the
    /// bskip marker.
    pub fn tick_wait_timer(&mut self, ticks: u32) -> bool {
        if self.wait_timer_ticks == 0 {
            return true;
        }
        let next = self.wait_timer_ticks.saturating_sub(ticks);
        self.wait_timer_ticks = next;
        if next == 0 {
            self.wait_phase = 0;
            self.bskip_active = false;
            true
        } else {
            false
        }
    }

    /// Apply the recorded `FFSTOP` value side effects. The handler reads one
    /// signed byte and returns normally (no host yield); values `0`, `1`, and
    /// `3` clear the pending wait timers, while negative reset values clear
    /// the same transient scan/timer state.
    pub fn apply_ffstop(&mut self, value: i8) {
        if matches!(value, -3..=-1 | 0 | 1 | 3) {
            self.clear_wait();
        }
    }

    /// Block progression from the recorded ready state (`2 -> 3`).
    pub fn block_from_advance(&mut self) {
        if self.wait_state == WAIT_STATE_ADVANCE {
            self.wait_state = WAIT_STATE_BLOCKED;
        }
    }

    /// Block progression unconditionally.
    pub fn block(&mut self) {
        self.wait_state = WAIT_STATE_BLOCKED;
    }
}

/// Why a frame-level wait scan stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitScanBarrier {
    Guard,
    End,
    Message,
    MessageClear,
    MessageWait,
    Select,
    CloseWindow,
    LogBegin,
    LogBreak,
    LogPause,
    LogEnd,
    Task,
    Ex,
    Movie,
    DrawWipe,
    Wait,
    WaitCount,
    WaitTime,
    WaitBskip,
    WaitTextfeed,
    CounterWait,
    BgmWaitStart,
    BgmWaitFade,
    SeWait,
    SeWaitCount,
    SeWaitFade,
    ImageLoad,
    ImageUpdate,
    Init,
    Stop,
    Bgm,
    Se,
    LocalWait,
    Malformed,
}

/// Result of one frame-level wait scan.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WaitScanReport {
    pub scanned: usize,
    pub barrier: Option<WaitScanBarrier>,
    pub wait_flag: bool,
    pub wait_state: u8,
    pub local_wait: bool,
    pub bgm_operands: Option<(u16, u16)>,
    pub se_operands: Option<(u8, u16, u8)>,
    pub image_operand: Option<u8>,
    pub close_window_requested: bool,
    pub ex_code: Option<u16>,
    pub task_id: Option<u16>,
    pub draw_wipe_pairs: usize,
    pub active_windows: usize,
    pub message_consumed: usize,
    pub close_window_consumed: usize,
    pub bgm_consumed: usize,
    pub se_consumed: usize,
    pub queue_advances: usize,
}

/// Scan executable records from `start` until a recorded barrier or wait.
///
/// This is the core of the wait scan (`FUN_14017c4e0` / `FUN_14026ba50`):
/// transparent records are skipped, wait and message/UI barriers stop the
/// scan, BGM/SE inspect their queue operands, IMAGELOAD/IMAGEUPDATE skip on
/// the profile-defined operand byte, and WAIT_COUNT arms the wait flag without
/// inventing a wall-clock deadline.
pub fn scan_wait_frame(
    instructions: &[OwnedInstruction],
    start: usize,
    profile: &ScriptProfile,
    state: &mut WaitScanState,
) -> WaitScanReport {
    let mut report = WaitScanReport::default();
    let start_message = state.message_consumed;
    let start_close = state.close_window_consumed;
    let start_bgm = state.bgm_consumed;
    let start_se = state.se_consumed;
    let start_advances = state.queue_advances;
    if !state.scan_ready {
        report.wait_flag = state.wait_flag;
        report.wait_state = state.wait_state;
        report.barrier = Some(WaitScanBarrier::Guard);
        return report;
    }

    let mut index = start;
    while let Some(instruction) = instructions.get(index) {
        report.scanned += 1;
        let semantic = profile.semantic(instruction.opcode);

        // Transparent helpers: SE_STOP, SETCGFLAG, FADE_WINDOW, and A's
        // additional 0x40/0x41 skips.
        if matches!(
            semantic,
            Some(Sem::SeStop | Sem::Setcgflag | Sem::FadeWindow)
        ) || profile
            .wait_scan_extra_transparent()
            .contains(&instruction.opcode)
        {
            index += 1;
            continue;
        }

        let body = match fixed_body(instruction) {
            Ok(body) => body,
            Err(_) => {
                report.barrier = Some(WaitScanBarrier::Malformed);
                break;
            }
        };

        let mut stop = true;
        match semantic {
            Some(Sem::End) => report.barrier = Some(WaitScanBarrier::End),
            Some(Sem::Task) => {
                report.task_id = body
                    .get(..2)
                    .map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
                report.barrier = Some(WaitScanBarrier::Task);
            }
            Some(Sem::Ex) => {
                let code = body
                    .get(..2)
                    .map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
                report.ex_code = code;
                if matches!(code, Some(7 | 999)) {
                    stop = false;
                } else {
                    report.barrier = Some(WaitScanBarrier::Ex);
                }
            }
            Some(Sem::Movie) => report.barrier = Some(WaitScanBarrier::Movie),
            Some(Sem::LogBegin) => report.barrier = Some(WaitScanBarrier::LogBegin),
            Some(Sem::LogBreak) => report.barrier = Some(WaitScanBarrier::LogBreak),
            Some(Sem::LogPause) => report.barrier = Some(WaitScanBarrier::LogPause),
            Some(Sem::LogEnd) => report.barrier = Some(WaitScanBarrier::LogEnd),
            Some(Sem::Message) => {
                // B `0x14017C4E0`: consume a queued message only when the
                // wait state is already capable of advancing or any of the
                // ten windows is active; otherwise stop the scan here.
                if state.wait_state == WAIT_STATE_ADVANCE || state.has_active_window() {
                    state.message_consumed = state.message_consumed.saturating_add(1);
                    let entry = state.message_queue.pop().unwrap_or_default();
                    if entry.terminal_zero {
                        state.wait_flag = true;
                        report.wait_flag = true;
                    }
                    if !state.message_queue.is_empty() {
                        stop = false;
                    } else {
                        report.barrier = Some(WaitScanBarrier::Message);
                    }
                } else {
                    report.barrier = Some(WaitScanBarrier::Message);
                }
            }
            Some(Sem::MessageClear) => report.barrier = Some(WaitScanBarrier::MessageClear),
            Some(Sem::MessageWait) => report.barrier = Some(WaitScanBarrier::MessageWait),
            Some(Sem::Select) => report.barrier = Some(WaitScanBarrier::Select),
            Some(Sem::CloseWindow) => {
                if body.len() >= 3 {
                    state.close_window_consumed = state.close_window_consumed.saturating_add(1);
                }
                if body.get(2).is_some_and(|byte| *byte != 0) {
                    state.close_window_flag = true;
                    report.close_window_requested = true;
                }
                report.barrier = Some(WaitScanBarrier::CloseWindow);
            }
            Some(Sem::WaitCount) => {
                if state.wait_count_enabled {
                    state.wait_flag = true;
                    state.block();
                    report.wait_flag = true;
                }
                report.local_wait = true;
                report.barrier = Some(WaitScanBarrier::WaitCount);
            }
            Some(Sem::Wait) => {
                report.local_wait = true;
                state.block_from_advance();
                report.barrier = Some(WaitScanBarrier::Wait);
            }
            Some(Sem::WaitTime) => {
                report.local_wait = true;
                state.block_from_advance();
                report.barrier = Some(WaitScanBarrier::WaitTime);
            }
            Some(Sem::WaitBskip) => {
                report.local_wait = true;
                state.block_from_advance();
                report.barrier = Some(WaitScanBarrier::WaitBskip);
            }
            Some(Sem::WaitTextfeed) => {
                report.local_wait = true;
                state.block_from_advance();
                report.barrier = Some(WaitScanBarrier::WaitTextfeed);
            }
            Some(Sem::CounterWait) => {
                report.local_wait = true;
                state.block();
                report.barrier = Some(WaitScanBarrier::CounterWait);
            }
            Some(Sem::BgmWaitStart) => {
                report.local_wait = true;
                state.block();
                report.barrier = Some(WaitScanBarrier::BgmWaitStart);
            }
            Some(Sem::BgmWaitFade) => {
                report.local_wait = true;
                state.block();
                report.barrier = Some(WaitScanBarrier::BgmWaitFade);
            }
            Some(Sem::SeWait) => {
                report.local_wait = true;
                state.block();
                report.barrier = Some(WaitScanBarrier::SeWait);
            }
            Some(Sem::SeWaitCount) => {
                report.local_wait = true;
                state.block();
                report.barrier = Some(WaitScanBarrier::SeWaitCount);
            }
            Some(Sem::SeWaitFade) => {
                report.local_wait = true;
                state.block();
                report.barrier = Some(WaitScanBarrier::SeWaitFade);
            }
            Some(Sem::Bgm) => {
                if let Some(pair) = body.get(..4) {
                    state.bgm_consumed = state.bgm_consumed.saturating_add(1);
                    let first = u16::from_le_bytes([pair[0], pair[1]]);
                    let second = u16::from_le_bytes([pair[2], pair[3]]);
                    report.bgm_operands = Some((first, second));
                    if first == 0 && second != 0 {
                        state.bgm_gap_flag = true;
                    }
                    if state.bgm_gap_flag && first != 0 {
                        state.wait_flag = true;
                        report.wait_flag = true;
                        state.block_from_advance();
                    }
                }
                report.barrier = Some(WaitScanBarrier::Bgm);
            }
            Some(Sem::Se) => {
                if let Some(operands) = body.get(..4) {
                    state.se_consumed = state.se_consumed.saturating_add(1);
                    let channel = operands[0];
                    let id = u16::from_le_bytes([operands[1], operands[2]]);
                    let last = operands[3];
                    report.se_operands = Some((channel, id, last));
                    if last == 1 {
                        state.wait_flag = true;
                        report.wait_flag = true;
                        state.block_from_advance();
                        report.barrier = Some(WaitScanBarrier::Se);
                    } else {
                        stop = false;
                    }
                } else {
                    report.barrier = Some(WaitScanBarrier::Malformed);
                }
            }
            Some(Sem::ImageLoad) => {
                let operand = body.first().copied();
                report.image_operand = operand;
                if operand == Some(profile.imagedload_skip_word()) {
                    stop = false;
                } else {
                    report.local_wait = true;
                    state.wait_flag = true;
                    state.block();
                    report.barrier = Some(WaitScanBarrier::ImageLoad);
                }
            }
            Some(Sem::ImageUpdate) => {
                let operand = body.first().copied();
                report.image_operand = operand;
                if operand == Some(profile.imagedload_skip_word()) {
                    stop = false;
                } else {
                    report.local_wait = true;
                    state.wait_flag = true;
                    state.block();
                    report.barrier = Some(WaitScanBarrier::ImageUpdate);
                }
            }
            Some(Sem::Init) => report.barrier = Some(WaitScanBarrier::Init),
            Some(Sem::Stop) => report.barrier = Some(WaitScanBarrier::Stop),
            Some(Sem::Draw) | Some(Sem::Wipe) => {
                report.draw_wipe_pairs += 1;
                if report.draw_wipe_pairs >= 2 {
                    report.local_wait = true;
                    state.block_from_advance();
                    report.barrier = Some(WaitScanBarrier::DrawWipe);
                } else {
                    stop = false;
                }
            }
            Some(Sem::SkipScopeBegin) => {
                state.skip_stack_depth = state.skip_stack_depth.saturating_add(1);
                stop = false;
            }
            Some(Sem::SkipScopeEnd) => {
                state.skip_stack_depth = state.skip_stack_depth.saturating_sub(1);
                stop = false;
            }
            _ => {
                let (low, high) = profile.wait_scan_low_range();
                if (low..=high).contains(&instruction.opcode) {
                    report.local_wait = true;
                    state.block_from_advance();
                    report.barrier = Some(WaitScanBarrier::LocalWait);
                } else {
                    stop = false;
                }
            }
        }

        if stop {
            break;
        }
        index += 1;
    }

    report.wait_flag = state.wait_flag;
    report.wait_state = state.wait_state;
    report.active_windows = state.active_windows();
    report.message_consumed = state.message_consumed.saturating_sub(start_message);
    report.close_window_consumed = state.close_window_consumed.saturating_sub(start_close);
    report.bgm_consumed = state.bgm_consumed.saturating_sub(start_bgm);
    report.se_consumed = state.se_consumed.saturating_sub(start_se);
    report.queue_advances = state.queue_advances.saturating_sub(start_advances);
    report
}

/// Clear the auto/skip flags only when a `WAIT`/`WAIT_COUNT` instruction is
/// immediately followed by `LOG_END` (`0x2d`), matching the recorded cleanup
/// `FUN_140161050` / `FUN_140253c70`.
///
/// `wait_index` points at the WAIT or WAIT_COUNT record. Returns `true` when
/// the cleanup condition held and the flags were cleared.
pub fn auto_skip_cleanup(
    instructions: &[OwnedInstruction],
    wait_index: usize,
    profile: &ScriptProfile,
    state: &mut WaitScanState,
) -> bool {
    if !(state.auto_active || state.skip_active) {
        return false;
    }
    let Some(wait) = instructions.get(wait_index) else {
        return false;
    };
    let wait_semantics = profile.semantic(wait.opcode);
    if !matches!(wait_semantics, Some(Sem::Wait | Sem::WaitCount)) {
        return false;
    }
    let Some(next) = instructions.get(wait_index.saturating_add(1)) else {
        return false;
    };
    if profile.semantic(next.opcode) != Some(Sem::LogEnd) {
        return false;
    }
    state.auto_active = false;
    state.skip_active = false;
    state.clear_wait();
    state.queue_advances = state.queue_advances.saturating_add(1);
    true
}

/// One string variable: three text variants and the capacity `VARSTR_ALLOC`
/// gave each of them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StringVar {
    texts: [String; TEXT_SLOTS],
    capacities: [Option<u16>; TEXT_SLOTS],
}

impl StringVar {
    pub fn text(&self, slot: usize) -> Option<&str> {
        self.texts.get(slot).map(String::as_str)
    }

    pub fn capacity(&self, slot: usize) -> Option<u16> {
        self.capacities.get(slot).copied().flatten()
    }
}

/// Serializable form of one [`StringVar`], used by the save format.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StringVarSnapshot {
    pub texts: [String; TEXT_SLOTS],
    pub capacities: [Option<u16>; TEXT_SLOTS],
}

/// Serializable form of every mutable variable container in [`State`].
///
/// Collections are ordered so two snapshots of the same state serialize to the
/// same JSON bytes; the random generator word is kept verbatim so a restored
/// state continues the same sequence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateSnapshot {
    pub ints: BTreeMap<u16, i32>,
    pub texts: BTreeMap<u16, StringVarSnapshot>,
    pub flags: BTreeSet<u16>,
    pub cg_flags: BTreeSet<u16>,
    pub ar_flags: BTreeMap<u16, Vec<u16>>,
    pub bgm_flags: BTreeSet<u32>,
    /// A-variant local string-reference pairs keyed by string variable id:
    /// `(script_slot, text_id)`.
    #[serde(default)]
    pub pairs: BTreeMap<u16, (u16, u16)>,
    pub rng: u64,
}

/// Integer variables, string variables, flags and the random source.
///
/// Variables are created on first use because scripts reference numbers that
/// never appear in an assignment in the same entry; the engine's own variable
/// table is not required to run them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    ints: HashMap<u16, i32>,
    texts: HashMap<u16, StringVar>,
    flags: HashSet<u16>,
    cg_flags: HashSet<u16>,
    ar_flags: HashMap<u16, Vec<u16>>,
    bgm_flags: HashSet<u32>,
    pairs: BTreeMap<u16, (u16, u16)>,
    rng: u64,
}

impl Default for State {
    fn default() -> Self {
        Self::with_seed(DEFAULT_SEED)
    }
}

impl State {
    /// Fresh state with the default seed.
    pub fn new() -> Self {
        Self::default()
    }

    /// Fresh state whose random sequence is reproducible from `seed`.
    pub fn with_seed(seed: u64) -> Self {
        Self {
            ints: HashMap::new(),
            texts: HashMap::new(),
            flags: HashSet::new(),
            cg_flags: HashSet::new(),
            ar_flags: HashMap::new(),
            bgm_flags: HashSet::new(),
            pairs: BTreeMap::new(),
            rng: seed | 1,
        }
    }

    /// Collect every mutable container into a serializable snapshot.
    pub fn snapshot(&self) -> StateSnapshot {
        StateSnapshot {
            ints: self.ints.iter().map(|(id, value)| (*id, *value)).collect(),
            texts: self
                .texts
                .iter()
                .map(|(id, var)| {
                    (
                        *id,
                        StringVarSnapshot {
                            texts: var.texts.clone(),
                            capacities: var.capacities,
                        },
                    )
                })
                .collect(),
            flags: self.flags.iter().copied().collect(),
            cg_flags: self.cg_flags.iter().copied().collect(),
            ar_flags: self
                .ar_flags
                .iter()
                .map(|(id, values)| (*id, values.clone()))
                .collect(),
            bgm_flags: self.bgm_flags.iter().copied().collect(),
            pairs: self.pairs.clone(),
            rng: self.rng,
        }
    }

    /// Rebuild a state from a snapshot, keeping the captured random word.
    pub fn from_snapshot(snapshot: StateSnapshot) -> Self {
        Self {
            ints: snapshot.ints.into_iter().collect(),
            texts: snapshot
                .texts
                .into_iter()
                .map(|(id, var)| {
                    (
                        id,
                        StringVar {
                            texts: var.texts,
                            capacities: var.capacities,
                        },
                    )
                })
                .collect(),
            flags: snapshot.flags.into_iter().collect(),
            cg_flags: snapshot.cg_flags.into_iter().collect(),
            ar_flags: snapshot.ar_flags.into_iter().collect(),
            bgm_flags: snapshot.bgm_flags.into_iter().collect(),
            pairs: snapshot.pairs.into_iter().collect(),
            rng: snapshot.rng,
        }
    }

    /// Integer value of `id`; an unset variable reads as zero.
    pub fn int(&self, id: u16) -> i32 {
        self.ints.get(&id).copied().unwrap_or(0)
    }

    /// Set an integer variable.
    pub fn set_int(&mut self, id: u16, value: i32) {
        self.ints.insert(id, value);
    }

    /// Every integer variable that has been assigned.
    pub fn ints(&self) -> impl Iterator<Item = (u16, i32)> + '_ {
        self.ints.iter().map(|(id, value)| (*id, *value))
    }

    /// A string variable, if `VARSTR_ALLOC` or a text assignment created it.
    pub fn string(&self, id: u16) -> Option<&StringVar> {
        self.texts.get(&id)
    }

    /// Text of one slot of a string variable.
    pub fn text(&self, id: u16, slot: usize) -> Option<&str> {
        self.texts.get(&id).and_then(|var| var.text(slot))
    }

    /// Give a string variable three capacities in characters. Re-allocating
    /// replaces the capacities and keeps the current texts, matching the way
    /// `_varstr` allocates before the script assigns any text.
    pub fn allocate(&mut self, id: u16, capacities: [u16; TEXT_SLOTS]) {
        let var = self.texts.entry(id).or_default();
        var.capacities = capacities.map(Some);
    }

    /// Replace all three texts of a string variable, honouring its capacities.
    pub fn set_text(&mut self, id: u16, texts: [String; TEXT_SLOTS]) -> Result<(), LucaError> {
        for (slot, text) in texts.iter().enumerate() {
            self.check_capacity(id, slot, text)?;
        }
        let var = self.texts.entry(id).or_default();
        var.texts = texts;
        Ok(())
    }

    /// Append to one slot of a string variable, honouring its capacity.
    pub fn append_text(&mut self, id: u16, slot: usize, text: &str) -> Result<(), LucaError> {
        if slot >= TEXT_SLOTS {
            return Err(LucaError::Invalid(format!(
                "text slot {slot} is outside the {TEXT_SLOTS} recorded variants"
            )));
        }
        let current = self
            .texts
            .get(&id)
            .map(|var| var.texts[slot].clone())
            .unwrap_or_default();
        let mut combined = current;
        combined.push_str(text);
        self.check_capacity(id, slot, &combined)?;
        self.texts.entry(id).or_default().texts[slot] = combined;
        Ok(())
    }

    fn check_capacity(&self, id: u16, slot: usize, text: &str) -> Result<(), LucaError> {
        let Some(capacity) = self.texts.get(&id).and_then(|var| var.capacity(slot)) else {
            return Ok(());
        };
        let length = text.chars().count();
        if length > usize::from(capacity) {
            return Err(LucaError::Invalid(format!(
                "string variable {id} slot {slot} holds {length} characters, capacity is {capacity}"
            )));
        }
        Ok(())
    }

    pub fn flag(&self, id: u16) -> bool {
        self.flags.contains(&id)
    }

    pub fn set_flag(&mut self, id: u16) {
        self.flags.insert(id);
    }


    /// Whether `SETCGFLAG` recorded `id`. These flags persist across scripts.
    pub fn cg_flag(&self, id: u16) -> bool {
        self.cg_flags.contains(&id)
    }

    pub fn set_cg_flag(&mut self, id: u16) {
        self.cg_flags.insert(id);
    }

    /// Whether `ARFLAGSET` recorded `id`.
    pub fn ar_flag(&self, id: u16) -> bool {
        self.ar_flags.contains_key(&id)
    }

    /// The uninterpreted words stored with an AR flag.
    pub fn ar_flag_values(&self, id: u16) -> Option<&[u16]> {
        self.ar_flags.get(&id).map(Vec::as_slice)
    }

    pub fn set_ar_flag(&mut self, id: u16, values: Vec<u16>) {
        self.ar_flags.insert(id, values);
    }

    /// Whether `SETBGMFLAG` recorded the music-track id.
    pub fn bgm_flag(&self, id: u32) -> bool {
        self.bgm_flags.contains(&id)
    }

    pub fn set_bgm_flag(&mut self, id: u32) {
        self.bgm_flags.insert(id);
    }
    pub fn clear_flag(&mut self, id: u16) {
        self.flags.remove(&id);
    }

    /// Local A `VARSTR` reference pair for one string variable id.
    pub fn script_pair(&self, id: u16) -> Option<(u16, u16)> {
        self.pairs.get(&id).copied()
    }

    /// Replace one local A `VARSTR` reference pair.
    pub fn set_script_pair(&mut self, id: u16, script_slot: u16, text_id: u16) {
        self.pairs.insert(id, (script_slot, text_id));
    }

    /// A random value in `lower..=upper`. The sequence depends only on the
    /// seed, so a replay observes the same draws.
    pub fn random(&mut self, lower: i32, upper: i32) -> Result<i32, LucaError> {
        if lower > upper {
            return Err(LucaError::Invalid(format!(
                "random range {lower}..={upper} is empty"
            )));
        }
        let span = i64::from(upper) - i64::from(lower) + 1;
        let draw = i64::try_from(self.next_u64() % (span as u64)).unwrap_or(0);
        Ok(lower + i32::try_from(draw).unwrap_or(0))
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// Apply one instruction of the variable family.
    ///
    /// Returns [`Applied::NotHandled`] for every other opcode, so the caller can
    /// hand the record to the next layer without this module knowing about it.
    pub fn apply(&mut self, instruction: &OwnedInstruction) -> Result<Applied, LucaError> {
        self.apply_with(instruction, &crate::script::profile::ScriptProfile::default())
    }

    /// Apply one instruction using the active engine profile's mnemonic table.
    pub fn apply_with(
        &mut self,
        instruction: &OwnedInstruction,
        profile: &crate::script::profile::ScriptProfile,
    ) -> Result<Applied, LucaError> {
        self.apply_with_script_slot(instruction, profile, 0)
    }

    /// Apply one instruction while supplying the current 1-based script slot
    /// for A local string-reference (`VARSTR` count 0) records.
    pub fn apply_with_script_slot(
        &mut self,
        instruction: &OwnedInstruction,
        profile: &crate::script::profile::ScriptProfile,
        script_slot: u16,
    ) -> Result<Applied, LucaError> {
        use crate::script::opcode::Sem;

        let opcode = instruction.opcode;
        let Some(semantic) = profile.semantic(opcode) else {
            return Ok(Applied::NotHandled);
        };
        if !matches!(
            semantic,
            Sem::Eq
                | Sem::Equn
                | Sem::Equv
                | Sem::Add
                | Sem::Sub
                | Sem::Mul
                | Sem::Div
                | Sem::Mod
                | Sem::And
                | Sem::Or
                | Sem::Random
                | Sem::VarStr
                | Sem::VarStrSet
                | Sem::VarStrAlloc
        ) {
            return Ok(Applied::NotHandled);
        }

        let Some(fixed) = fixed_words(instruction.flag) else {
            return Ok(Applied::Unrecorded("flag above the recorded range"));
        };
        let fixed_bytes = fixed * 2;
        if instruction.params.len() < fixed_bytes {
            return Err(LucaError::Invalid(format!(
                "opcode {opcode} flag {} claims {fixed} fixed words but carries {} bytes",
                instruction.flag,
                instruction.params.len()
            )));
        }
        let body = &instruction.params[fixed_bytes..];

        match semantic {
            // EQU and EQUV read the same operand shape; for EQUV the shape is
            // assumed by name, not observed in the reference (§4.7.5).
            Sem::Eq | Sem::Equv => self.assign(body, Assignment::Set),
            Sem::Equn => self.equal_number(body),
            Sem::Add => self.assign(body, Assignment::Add),
            Sem::Sub => self.assign(body, Assignment::Sub),
            Sem::Mul => self.assign(body, Assignment::Mul),
            Sem::Div => self.assign(body, Assignment::Div),
            Sem::Mod => self.assign(body, Assignment::Mod),
            Sem::And => self.assign(body, Assignment::And),
            Sem::Or => self.assign(body, Assignment::Or),
            Sem::Random => self.random_instruction(body),
            Sem::VarStr => self.varstr(body, script_slot),
            Sem::VarStrSet => self.varstr_set(body),
            Sem::VarStrAlloc => self.varstr_alloc(body),
            _ => Ok(Applied::NotHandled),
        }
    }

    fn assign(&mut self, body: &[u8], assignment: Assignment) -> Result<Applied, LucaError> {
        let Some((id, rest)) = split_word(body) else {
            return Err(LucaError::Invalid(
                "assignment carries no variable word".to_string(),
            ));
        };
        let Some(operand) = decode_operand(rest)? else {
            return Ok(Applied::Unrecorded("operand word is neither a length nor the constant marker"));
        };
        let Some(value) = self.value(operand)? else {
            return Ok(Applied::Unrecorded(
                "expression calls an engine function this layer does not own",
            ));
        };
        let current = self.int(id);
        let next = assignment.combine(current, value)?;
        self.set_int(id, next);
        Ok(Applied::Handled)
    }

    /// `EQUN` stores a number. The reference also carries a longer form whose
    /// first word is neither a variable in `_varname` nor an instruction
    /// offset; that destination is not recorded (§4.7.4), so it is counted
    /// rather than written to a guessed variable.
    fn equal_number(&mut self, body: &[u8]) -> Result<Applied, LucaError> {
        if body.len() == 4 {
            let id = u16::from_le_bytes([body[0], body[1]]);
            let value = u16::from_le_bytes([body[2], body[3]]);
            self.set_int(id, i32::from(value));
            return Ok(Applied::Handled);
        }
        if body.len() >= 6 {
            // Validate the recorded shape so a truncated record still fails.
            let _ = decode_operand(&body[2..])?;
            return Ok(Applied::Unrecorded(
                "EQUN with an inline expression has an unrecorded destination",
            ));
        }
        Err(LucaError::Invalid(
            "EQUN record is shorter than two words".to_string(),
        ))
    }

    fn random_instruction(&mut self, body: &[u8]) -> Result<Applied, LucaError> {
        let Some((id, rest)) = split_word(body) else {
            return Err(LucaError::Invalid("RANDOM carries no variable word".to_string()));
        };
        let Some((lower, rest)) = split_expression(rest)? else {
            return Ok(Applied::Unrecorded("RANDOM lower bound is not an inline expression"));
        };
        let Some((upper, rest)) = split_expression(rest)? else {
            return Ok(Applied::Unrecorded("RANDOM upper bound is not an inline expression"));
        };
        if !rest.is_empty() {
            return Ok(Applied::Unrecorded("RANDOM carries bytes past the upper bound"));
        }
        let (Some(lower), Some(upper)) = (self.evaluate(lower)?, self.evaluate(upper)?) else {
            return Ok(Applied::Unrecorded("RANDOM bound is not a closed arithmetic expression"));
        };
        let value = self.random(lower, upper)?;
        self.set_int(id, value);
        Ok(Applied::Handled)
    }

    /// `VARSTR` stores literal text: variable, count, then three zero-terminated
    /// UTF-16 texts (§4.7.5). The reference only uses `count == 1`; any other
    /// count is reported instead of guessed.
    fn varstr(&mut self, body: &[u8], script_slot: u16) -> Result<Applied, LucaError> {
        let Some((id, rest)) = split_word(body) else {
            return Err(LucaError::Invalid("VARSTR carries no variable word".to_string()));
        };
        let Some((count, mut rest)) = split_word(rest) else {
            return Err(LucaError::Invalid("VARSTR carries no count word".to_string()));
        };
        if count == 0 {
            let Some((text_id, tail)) = split_word(rest) else {
                return Ok(Applied::Unrecorded(
                    "VARSTR reference form is missing its text id",
                ));
            };
            if !tail.is_empty() {
                return Ok(Applied::Unrecorded(
                    "VARSTR reference form carries bytes past its text id",
                ));
            }
            self.pairs.insert(id, (script_slot, text_id));
            return Ok(Applied::Handled);
        }
        if count == 2 {
            let Some((source_id, tail)) = split_word(rest) else {
                return Ok(Applied::Unrecorded(
                    "VARSTR copy form is missing its source variable",
                ));
            };
            if !tail.is_empty() {
                return Ok(Applied::Unrecorded(
                    "VARSTR copy form carries bytes past its source variable",
                ));
            }
            if let Some(pair) = self.pairs.get(&source_id).copied() {
                self.pairs.insert(id, pair);
            } else {
                self.pairs.remove(&id);
            }
            return Ok(Applied::Handled);
        }
        if count != 1 {
            return Ok(Applied::Unrecorded("VARSTR count other than zero/one/two is not recorded"));
        }
        let mut texts: [String; TEXT_SLOTS] = Default::default();
        for text in &mut texts {
            let Some((bytes, tail)) = split_zero_terminated(rest) else {
                return Ok(Applied::Unrecorded("VARSTR text is not zero terminated"));
            };
            *text = decode_utf16(bytes)?;
            rest = tail;
        }
        if !rest.is_empty() {
            return Ok(Applied::Unrecorded("VARSTR carries bytes past the recorded texts"));
        }
        self.set_text(id, texts)?;
        Ok(Applied::Handled)
    }

    /// `VARSTR_SET` stores a scenario label, a variable id and three
    /// length-prefixed UTF-16 texts (§4.7.6).
    fn varstr_set(&mut self, body: &[u8]) -> Result<Applied, LucaError> {
        let Some((_label, rest)) = split_expression(body)? else {
            return Ok(Applied::Unrecorded("VARSTR_SET label is not an inline expression"));
        };
        let Some((id, mut rest)) = split_word(rest) else {
            return Err(LucaError::Invalid("VARSTR_SET carries no variable word".to_string()));
        };
        let mut texts: [String; TEXT_SLOTS] = Default::default();
        for text in &mut texts {
            let Some((bytes, tail)) = split_text(rest)? else {
                return Ok(Applied::Unrecorded("VARSTR_SET text is not length prefixed"));
            };
            *text = decode_utf16(bytes)?;
            rest = tail;
        }
        if !rest.is_empty() {
            return Ok(Applied::Unrecorded("VARSTR_SET carries bytes past the recorded texts"));
        }
        self.set_text(id, texts)?;
        Ok(Applied::Handled)
    }

    fn varstr_alloc(&mut self, body: &[u8]) -> Result<Applied, LucaError> {
        if body.len() != 8 {
            return Ok(Applied::Unrecorded("VARSTR_ALLOC carries more than three capacities"));
        }
        let id = u16::from_le_bytes([body[0], body[1]]);
        let capacities = [
            u16::from_le_bytes([body[2], body[3]]),
            u16::from_le_bytes([body[4], body[5]]),
            u16::from_le_bytes([body[6], body[7]]),
        ];
        self.allocate(id, capacities);
        Ok(Applied::Handled)
    }

    fn value(&self, operand: Operand<'_>) -> Result<Option<i32>, LucaError> {
        match operand {
            Operand::Constant(value) => Ok(Some(i32::from(value))),
            Operand::Expression(text) => self.evaluate(text),
        }
    }

    /// Evaluate an inline expression. `None` means the expression calls into the
    /// engine, which this layer does not own; the caller counts it instead of
    /// guessing a value.
    pub fn evaluate(&self, text: &[u8]) -> Result<Option<i32>, LucaError> {
        let text = std::str::from_utf8(text)
            .map_err(|error| LucaError::Invalid(format!("expression is not UTF-8: {error}")))?;
        let mut parser = Expr::new(text, self);
        match parser.parse() {
            Ok(value) => Ok(Some(value)),
            Err(ExprError::Unresolved) => Ok(None),
            Err(ExprError::Message(message)) => Err(LucaError::Invalid(format!(
                "expression {text:?}: {message}"
            ))),
        }
    }
}

/// The arithmetic operations that share the `variable, operand` shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Assignment {
    Set,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    And,
    Or,
}

impl Assignment {
    fn combine(self, current: i32, value: i32) -> Result<i32, LucaError> {
        let overflow = || LucaError::Invalid("arithmetic leaves the 32-bit range".to_string());
        match self {
            Self::Set => Ok(value),
            Self::Add => current.checked_add(value).ok_or_else(overflow),
            Self::Sub => current.checked_sub(value).ok_or_else(overflow),
            Self::Mul => current.checked_mul(value).ok_or_else(overflow),
            Self::Div => {
                if value == 0 {
                    return Err(LucaError::Invalid("division by zero".to_string()));
                }
                current.checked_div(value).ok_or_else(overflow)
            }
            Self::Mod => {
                if value == 0 {
                    return Err(LucaError::Invalid("modulo by zero".to_string()));
                }
                current.checked_rem(value).ok_or_else(overflow)
            }
            Self::And => Ok(current & value),
            Self::Or => Ok(current | value),
        }
    }
}

/// The two recorded operand forms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operand<'a> {
    /// A 16-bit constant introduced by [`CONSTANT_MARKER`].
    Constant(u16),
    /// An inline expression string without its terminator.
    Expression(&'a [u8]),
}

/// Number of fixed words the compiler wrote for a `flag` value.
pub(crate) fn fixed_words(flag: u8) -> Option<usize> {
    match flag {
        0 => Some(0),
        1 => Some(1),
        2 | 3 => Some(2),
        _ => None,
    }
}

/// The operand bytes after the `flag`-dependent fixed words.
///
/// An unknown `flag` is rejected by the caller before this is called; a record
/// shorter than its fixed words is an error rather than a silent truncation.
pub(crate) fn fixed_body(instruction: &OwnedInstruction) -> Result<&[u8], LucaError> {
    let Some(words) = fixed_words(instruction.flag) else {
        return Err(LucaError::Invalid(format!(
            "opcode {} flag {} is outside the recorded range",
            instruction.opcode, instruction.flag
        )));
    };
    let bytes = words * 2;
    instruction.params.get(bytes..).ok_or_else(|| {
        LucaError::Invalid(format!(
            "opcode {} flag {} needs {bytes} fixed bytes, {} present",
            instruction.opcode,
            instruction.flag,
            instruction.params.len()
        ))
    })
}

fn split_word(bytes: &[u8]) -> Option<(u16, &[u8])> {
    let (head, tail) = bytes.split_at_checked(2)?;
    Some((u16::from_le_bytes([head[0], head[1]]), tail))
}

/// Decode the recorded operand form (§4.7.3). `None` means the bytes are not a
/// recorded form; a truncated record is an error instead.
fn decode_operand(bytes: &[u8]) -> Result<Option<Operand<'_>>, LucaError> {
    let Some((word, rest)) = split_word(bytes) else {
        return Err(LucaError::Invalid(
            "operand is shorter than one word".to_string(),
        ));
    };
    if word == CONSTANT_MARKER {
        if rest.len() != 2 {
            return Ok(None);
        }
        return Ok(Some(Operand::Constant(u16::from_le_bytes([rest[0], rest[1]]))));
    }
    let length = word.cast_signed();
    if length >= 0 {
        return Ok(None);
    }
    let length = usize::from(length.unsigned_abs());
    if rest.len() < length + 1 {
        return Err(LucaError::Invalid(format!(
            "expression claims {length} bytes but {} follow",
            rest.len()
        )));
    }
    if rest[length] != 0 || rest.len() != length + 1 {
        return Ok(None);
    }
    Ok(Some(Operand::Expression(&rest[..length])))
}

/// A field split into its payload and the bytes that follow.
pub(crate) type Field<'a> = Option<(&'a [u8], &'a [u8])>;

/// Split one UTF-8 expression field: negative byte length, text, one zero byte.
pub(crate) fn split_expression(bytes: &[u8]) -> Result<Field<'_>, LucaError> {
    let Some((word, rest)) = split_word(bytes) else {
        return Ok(None);
    };
    let length = word.cast_signed();
    if length >= 0 {
        return Ok(None);
    }
    let length = usize::from(length.unsigned_abs());
    let Some((text, tail)) = rest.split_at_checked(length + 1) else {
        return Err(LucaError::Invalid(format!(
            "expression claims {length} bytes but {} follow",
            rest.len()
        )));
    };
    if text[length] != 0 {
        return Ok(None);
    }
    Ok(Some((&text[..length], tail)))
}

/// Split one UTF-16 text field: positive code-unit length, text, one zero unit.
/// A zero length carries no terminator, matching the empty `VARSTR_SET` slots.
pub(crate) fn split_text(bytes: &[u8]) -> Result<Field<'_>, LucaError> {
    let Some((length, rest)) = split_word(bytes) else {
        return Ok(None);
    };
    let length = usize::from(length);
    if length == 0 {
        return Ok(Some((&[], rest)));
    }
    let bytes_needed = length * 2 + 2;
    let Some((field, tail)) = rest.split_at_checked(bytes_needed) else {
        return Err(LucaError::Invalid(format!(
            "text claims {length} units but {} bytes follow",
            rest.len()
        )));
    };
    if field[length * 2..] != [0, 0] {
        return Ok(None);
    }
    Ok(Some((&field[..length * 2], tail)))
}

/// Split one zero-terminated UTF-16 text, used by `VARSTR` where the field has
/// no length word.
fn split_zero_terminated(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut end = 0;
    while end + 1 < bytes.len() {
        if bytes[end] == 0 && bytes[end + 1] == 0 {
            return Some((&bytes[..end], &bytes[end + 2..]));
        }
        end += 2;
    }
    None
}

pub(crate) fn decode_utf16(bytes: &[u8]) -> Result<String, LucaError> {
    let (pairs, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(LucaError::Invalid(
            "UTF-16 text has an odd byte count".to_string(),
        ));
    }
    let units: Vec<u16> = pairs
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    String::from_utf16(&units)
        .map_err(|error| LucaError::Invalid(format!("text is not valid UTF-16: {error}")))
}

/// Errors of the expression parser.
enum ExprError {
    /// The expression reads a construct whose value this layer does not
    /// determine: an engine call, an indexed variable or a string comparison.
    Unresolved,
    /// The expression is not a closed arithmetic expression.
    Message(&'static str),
}

/// A recursive-descent parser for the recorded expression grammar: decimal
/// literals, `#`-prefixed variable numbers, parentheses, unary minus, the
/// arithmetic, bitwise, logical and comparison operators. Function calls
/// such as `@math.rand(...)`, indexed variables and string comparisons are
/// parsed but report [`ExprError::Unresolved`].
struct Expr<'a> {
    bytes: &'a [u8],
    pos: usize,
    state: &'a State,
    unresolved: bool,
}

impl<'a> Expr<'a> {
    fn new(text: &'a str, state: &'a State) -> Self {
        Self {
            bytes: text.as_bytes(),
            pos: 0,
            state,
            unresolved: false,
        }
    }

    fn parse(&mut self) -> Result<i32, ExprError> {
        let value = self.logical_or()?;
        self.skip_space();
        if self.pos != self.bytes.len() {
            return Err(ExprError::Message("trailing characters"));
        }
        if self.unresolved {
            return Err(ExprError::Unresolved);
        }
        Ok(value)
    }

    fn skip_space(&mut self) {
        while self.bytes.get(self.pos) == Some(&b' ') || self.bytes.get(self.pos) == Some(&b'\t') {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn take(&mut self, text: &[u8]) -> bool {
        if self.bytes[self.pos..].starts_with(text) {
            self.pos += text.len();
            true
        } else {
            false
        }
    }

    /// Lowest precedence: logical or, returning 1 or 0.
    fn logical_or(&mut self) -> Result<i32, ExprError> {
        let mut value = self.logical_and()?;
        loop {
            self.skip_space();
            if self.take(b"||") {
                let right = self.logical_and()?;
                value = i32::from(value != 0 || right != 0);
            } else {
                return Ok(value);
            }
        }
    }

    /// Logical and, returning 1 or 0. Binds tighter than `||` and looser than
    /// the bitwise operators.
    fn logical_and(&mut self) -> Result<i32, ExprError> {
        let mut value = self.bit_or()?;
        loop {
            self.skip_space();
            if self.take(b"&&") {
                let right = self.bit_or()?;
                value = i32::from(value != 0 && right != 0);
            } else {
                return Ok(value);
            }
        }
    }

    fn bit_or(&mut self) -> Result<i32, ExprError> {
        let mut value = self.bit_and()?;
        loop {
            self.skip_space();
            if self.peek() == Some(b'|') && self.bytes.get(self.pos + 1) != Some(&b'|') {
                self.pos += 1;
                value |= self.bit_and()?;
            } else {
                return Ok(value);
            }
        }
    }

    fn bit_and(&mut self) -> Result<i32, ExprError> {
        let mut value = self.comparison()?;
        loop {
            self.skip_space();
            if self.peek() == Some(b'&') && self.bytes.get(self.pos + 1) != Some(&b'&') {
                self.pos += 1;
                value &= self.comparison()?;
            } else {
                return Ok(value);
            }
        }
    }

    fn comparison(&mut self) -> Result<i32, ExprError> {
        let mut value = self.term()?;
        loop {
            self.skip_space();
            let operator = if self.take(b"==") {
                0u8
            } else if self.take(b"!=") {
                1
            } else if self.take(b"<=") {
                2
            } else if self.take(b">=") {
                3
            } else if self.take(b"<") {
                4
            } else if self.take(b">") {
                5
            } else {
                return Ok(value);
            };
            let right = self.term()?;
            value = i32::from(match operator {
                0 => value == right,
                1 => value != right,
                2 => value <= right,
                3 => value >= right,
                4 => value < right,
                _ => value > right,
            });
        }
    }

    fn term(&mut self) -> Result<i32, ExprError> {
        let mut value = self.factor()?;
        loop {
            self.skip_space();
            if self.take(b"+") {
                value = value.checked_add(self.factor()?).ok_or(ExprError::Message("overflow"))?;
            } else if self.take(b"-") {
                value = value.checked_sub(self.factor()?).ok_or(ExprError::Message("overflow"))?;
            } else {
                return Ok(value);
            }
        }
    }

    fn factor(&mut self) -> Result<i32, ExprError> {
        let mut value = self.unary()?;
        loop {
            self.skip_space();
            if self.take(b"*") {
                value = value.checked_mul(self.unary()?).ok_or(ExprError::Message("overflow"))?;
            } else if self.take(b"/") {
                let divisor = self.unary()?;
                if divisor == 0 {
                    return Err(ExprError::Message("division by zero"));
                }
                value = value
                    .checked_div(divisor)
                    .ok_or(ExprError::Message("overflow"))?;
            } else if self.take(b"%") {
                let divisor = self.unary()?;
                if divisor == 0 {
                    return Err(ExprError::Message("modulo by zero"));
                }
                value = value
                    .checked_rem(divisor)
                    .ok_or(ExprError::Message("overflow"))?;
            } else {
                return Ok(value);
            }
        }
    }

    fn unary(&mut self) -> Result<i32, ExprError> {
        self.skip_space();
        if self.take(b"-") {
            return self
                .unary()?
                .checked_neg()
                .ok_or(ExprError::Message("overflow"));
        }
        if self.take(b"+") {
            return self.unary();
        }
        self.atom()
    }

    fn atom(&mut self) -> Result<i32, ExprError> {
        self.skip_space();
        match self.peek() {
            Some(b'(') => {
                self.pos += 1;
                let value = self.logical_or()?;
                self.skip_space();
                if !self.take(b")") {
                    return Err(ExprError::Message("missing closing parenthesis"));
                }
                Ok(value)
            }
            Some(b'#') => {
                self.pos += 1;
                let id = self.number()?;
                let id = u16::try_from(id).map_err(|_| ExprError::Message("variable above 65535"))?;
                self.skip_space();
                if self.peek() == Some(b'[') {
                    self.pos += 1;
                    self.logical_or()?;
                    self.skip_space();
                    if !self.take(b"]") {
                        return Err(ExprError::Message("missing closing bracket"));
                    }
                    // The subscripted storage is not modelled here, so the
                    // value is not computed and the caller counts it instead.
                    self.unresolved = true;
                    Ok(0)
                } else {
                    Ok(self.state.int(id))
                }
            }
            Some(b'$') => {
                self.pos += 1;
                let _id = self.number()?;
                self.skip_space();
                if !(self.take(b"==") || self.take(b"!=")) {
                    return Err(ExprError::Message("string variable without a comparison"));
                }
                self.skip_space();
                self.string_literal()?;
                // String variable values are not modelled here.
                self.unresolved = true;
                Ok(0)
            }
            Some(byte) if byte.is_ascii_digit() => self.number(),
            Some(b'@') => Err(ExprError::Unresolved),
            Some(_) => Err(ExprError::Message("unsupported token")),
            None => Err(ExprError::Message("expression ends before a value")),
        }
    }

    /// Consume a double-quoted string literal, validating its terminator.
    fn string_literal(&mut self) -> Result<(), ExprError> {
        if self.peek() != Some(b'"') {
            return Err(ExprError::Message("expected a string literal"));
        }
        let mut at = self.pos + 1;
        while at < self.bytes.len() {
            match self.bytes[at] {
                b'\\' => at += 2,
                b'"' => {
                    self.pos = at + 1;
                    return Ok(());
                }
                _ => at += 1,
            }
        }
        Err(ExprError::Message("unterminated string literal"))
    }

    fn number(&mut self) -> Result<i32, ExprError> {
        let start = self.pos;
        while matches!(self.peek(), Some(byte) if byte.is_ascii_digit()) {
            self.pos += 1;
        }
        if start == self.pos {
            return Err(ExprError::Message("expected a decimal number"));
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| ExprError::Message("number is not ASCII"))?;
        text.parse::<i32>()
            .map_err(|_| ExprError::Message("number above the 32-bit range"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{Instr, script};

    fn opcode_named(name: &str) -> u8 {
        crate::script::opcode::DEFAULT
            .iter()
            .find(|entry| entry.name == name)
            .unwrap_or_else(|| panic!("recorded opcode {name}"))
            .opcode
    }

    fn decode(instrs: &[Instr]) -> Vec<OwnedInstruction> {
        crate::script::decode(&script(instrs))
            .expect("fixture script decodes")
            .instructions()
            .to_vec()
    }

    fn second_profile() -> ScriptProfile {
        let mut names: Vec<String> = crate::script::opcode::DEFAULT
            .iter()
            .map(|entry| entry.name.to_owned())
            .collect();
        names[44] = "LOG_PAUSE".to_owned();
        names[51] = "FFSTOP".to_owned();
        ScriptProfile::from_names(&names, crate::script::profile::ScriptLayout::MULTILINGUAL)
    }

    #[test]
    fn wait_scan_skips_transparent_records_and_stops_at_task() {
        let profile = ScriptProfile::default();
        let instructions = decode(&[
            Instr::new(opcode_named("SE_STOP"), 0, Vec::new()),
            Instr::new(opcode_named("SETCGFLAG"), 0, vec![1, 0]),
            Instr::new(opcode_named("FADE_WINDOW"), 0, Vec::new()),
            Instr::new(0x40, 0, Vec::new()),
            Instr::new(0x41, 0, Vec::new()),
            Instr::new(opcode_named("TASK"), 0, vec![1, 0]),
            Instr::new(opcode_named("LOG_END"), 0, Vec::new()),
        ]);
        let mut state = WaitScanState::default();
        let report = scan_wait_frame(&instructions, 0, &profile, &mut state);
        assert_eq!(report.scanned, 6);
        assert_eq!(report.barrier, Some(WaitScanBarrier::Task));
        assert_eq!(report.task_id, Some(1));
    }

    #[test]
    fn wait_scan_stops_at_recorded_barriers() {
        let profile = ScriptProfile::default();
        let barriers = [
            ("MESSAGE", WaitScanBarrier::Message),
            ("MESSAGE_CLEAR", WaitScanBarrier::MessageClear),
            ("MESSAGE_WAIT", WaitScanBarrier::MessageWait),
            ("SELECT", WaitScanBarrier::Select),
            ("CLOSE_WINDOW", WaitScanBarrier::CloseWindow),
            ("LOG_BEGIN", WaitScanBarrier::LogBegin),
            ("LOG_BREAK", WaitScanBarrier::LogBreak),
            ("LOG_END", WaitScanBarrier::LogEnd),
            ("MOVIE", WaitScanBarrier::Movie),
            ("END", WaitScanBarrier::End),
            ("INIT", WaitScanBarrier::Init),
            ("STOP", WaitScanBarrier::Stop),
        ];
        for (name, expected) in barriers {
            let instructions = decode(&[
                Instr::new(opcode_named(name), 0, Vec::new()),
                Instr::new(opcode_named("SE_STOP"), 0, Vec::new()),
            ]);
            let mut state = WaitScanState::default();
            let report = scan_wait_frame(&instructions, 0, &profile, &mut state);
            assert_eq!(report.scanned, 1, "{name}");
            assert_eq!(report.barrier, Some(expected), "{name}");
        }
    }

    #[test]
    fn wait_scan_wait_count_arms_without_clock_conversion() {
        let profile = ScriptProfile::default();
        let instructions = decode(&[Instr::new(opcode_named("WAIT_COUNT"), 0, Vec::new())]);
        let mut state = WaitScanState::default();
        let report = scan_wait_frame(&instructions, 0, &profile, &mut state);
        assert!(report.wait_flag);
        assert_eq!(report.wait_state, WAIT_STATE_BLOCKED);
        assert_eq!(state.wait_state, WAIT_STATE_BLOCKED);
        assert_eq!(report.barrier, Some(WaitScanBarrier::WaitCount));
        assert_eq!(state.wait_state, 3);

        let mut suppressed = WaitScanState {
            wait_count_enabled: false,
            ..WaitScanState::default()
        };
        let report = scan_wait_frame(&instructions, 0, &profile, &mut suppressed);
        assert!(!report.wait_flag);
        assert_ne!(suppressed.wait_state, WAIT_STATE_BLOCKED);
        assert_eq!(report.barrier, Some(WaitScanBarrier::WaitCount));
    }

    #[test]
    fn wait_scan_wait_moves_ready_state_to_blocked() {
        let profile = ScriptProfile::default();
        let instructions = decode(&[Instr::new(opcode_named("WAIT"), 0, Vec::new())]);
        let mut state = WaitScanState {
            wait_state: WAIT_STATE_ADVANCE,
            ..WaitScanState::default()
        };
        let report = scan_wait_frame(&instructions, 0, &profile, &mut state);
        assert!(report.local_wait);
        assert_eq!(report.wait_state, WAIT_STATE_BLOCKED);
        assert_eq!(report.barrier, Some(WaitScanBarrier::Wait));
    }

    #[test]
    fn wait_scan_ex_continues_only_on_recorded_codes() {
        let profile = ScriptProfile::default();
        for code in [7u16, 999] {
            let instructions = decode(&[
                Instr::new(opcode_named("EX"), 0, code.to_le_bytes().to_vec()),
                Instr::new(opcode_named("LOG_END"), 0, Vec::new()),
            ]);
            let mut state = WaitScanState::default();
            let report = scan_wait_frame(&instructions, 0, &profile, &mut state);
            assert_eq!(report.ex_code, Some(code));
            assert_eq!(report.scanned, 2);
            assert_eq!(report.barrier, Some(WaitScanBarrier::LogEnd));
        }
        let instructions = decode(&[
            Instr::new(opcode_named("EX"), 0, 5u16.to_le_bytes().to_vec()),
            Instr::new(opcode_named("LOG_END"), 0, Vec::new()),
        ]);
        let mut state = WaitScanState::default();
        let report = scan_wait_frame(&instructions, 0, &profile, &mut state);
        assert_eq!(report.ex_code, Some(5));
        assert_eq!(report.scanned, 1);
        assert_eq!(report.barrier, Some(WaitScanBarrier::Ex));
    }

    #[test]
    fn wait_scan_image_skip_selection_is_profile_driven() {
        let instructions = decode(&[
            Instr::new(opcode_named("IMAGELOAD"), 0, vec![7]),
            Instr::new(opcode_named("LOG_END"), 0, Vec::new()),
        ]);
        let mut first = WaitScanState::default();
        let report = scan_wait_frame(&instructions, 0, &ScriptProfile::default(), &mut first);
        assert_eq!(report.scanned, 2);
        assert_eq!(report.barrier, Some(WaitScanBarrier::LogEnd));

        let mut second = WaitScanState::default();
        let report = scan_wait_frame(&instructions, 0, &second_profile(), &mut second);
        assert_eq!(report.scanned, 1);
        assert_eq!(report.barrier, Some(WaitScanBarrier::ImageLoad));
        assert!(report.local_wait);

        let skipped = decode(&[
            Instr::new(opcode_named("IMAGELOAD"), 0, vec![8]),
            Instr::new(opcode_named("LOG_END"), 0, Vec::new()),
        ]);
        let mut second = WaitScanState::default();
        let report = scan_wait_frame(&skipped, 0, &second_profile(), &mut second);
        assert_eq!(report.scanned, 2);
        assert_eq!(report.barrier, Some(WaitScanBarrier::LogEnd));
    }

    #[test]
    fn wait_scan_bgm_and_se_read_queue_operands() {
        let profile = ScriptProfile::default();
        let bgm = decode(&[
            Instr::new(opcode_named("BGM"), 0, vec![0, 0, 1, 0]),
            Instr::new(opcode_named("BGM"), 0, vec![2, 0, 0, 0]),
        ]);
        let mut state = WaitScanState::default();
        let first = scan_wait_frame(&bgm, 0, &profile, &mut state);
        assert_eq!(first.barrier, Some(WaitScanBarrier::Bgm));
        assert_eq!(first.bgm_operands, Some((0, 1)));
        assert!(!first.wait_flag);
        assert!(state.bgm_gap_flag);

        state.wait_state = WAIT_STATE_ADVANCE;
        let second = scan_wait_frame(&bgm, 1, &profile, &mut state);
        assert_eq!(second.bgm_operands, Some((2, 0)));
        assert!(second.wait_flag);
        assert_eq!(state.wait_state, WAIT_STATE_BLOCKED);

        let se = decode(&[
            Instr::new(opcode_named("SE"), 0, vec![0, 0, 0, 1]),
            Instr::new(opcode_named("LOG_END"), 0, Vec::new()),
        ]);
        let mut state = WaitScanState {
            wait_state: WAIT_STATE_ADVANCE,
            ..WaitScanState::default()
        };
        let report = scan_wait_frame(&se, 0, &profile, &mut state);
        assert_eq!(report.se_operands, Some((0, 0, 1)));
        assert!(report.wait_flag);
        assert_eq!(state.wait_state, WAIT_STATE_BLOCKED);
        assert_eq!(report.barrier, Some(WaitScanBarrier::Se));

        let skipped = decode(&[
            Instr::new(opcode_named("SE"), 0, vec![0, 0, 0, 0]),
            Instr::new(opcode_named("LOG_END"), 0, Vec::new()),
        ]);
        let mut state = WaitScanState::default();
        let report = scan_wait_frame(&skipped, 0, &profile, &mut state);
        assert_eq!(report.scanned, 2);
        assert_eq!(report.barrier, Some(WaitScanBarrier::LogEnd));
    }

    #[test]
    fn wait_scan_draw_wipe_pair_and_close_window() {
        let profile = ScriptProfile::default();
        let paired = decode(&[
            Instr::new(opcode_named("DRAW"), 0, Vec::new()),
            Instr::new(opcode_named("WIPE"), 0, Vec::new()),
            Instr::new(opcode_named("LOG_END"), 0, Vec::new()),
        ]);
        let mut state = WaitScanState {
            wait_state: WAIT_STATE_ADVANCE,
            ..WaitScanState::default()
        };
        let report = scan_wait_frame(&paired, 0, &profile, &mut state);
        assert_eq!(report.draw_wipe_pairs, 2);
        assert_eq!(report.scanned, 2);
        assert_eq!(report.barrier, Some(WaitScanBarrier::DrawWipe));
        assert_eq!(state.wait_state, WAIT_STATE_BLOCKED);

        let single = decode(&[
            Instr::new(opcode_named("DRAW"), 0, Vec::new()),
            Instr::new(opcode_named("LOG_END"), 0, Vec::new()),
        ]);
        let mut state = WaitScanState::default();
        let report = scan_wait_frame(&single, 0, &profile, &mut state);
        assert_eq!(report.draw_wipe_pairs, 1);
        assert_eq!(report.barrier, Some(WaitScanBarrier::LogEnd));

        let close = decode(&[Instr::new(opcode_named("CLOSE_WINDOW"), 0, vec![0, 0, 1])]);
        let mut state = WaitScanState::default();
        let report = scan_wait_frame(&close, 0, &profile, &mut state);
        assert!(report.close_window_requested);
        assert!(state.close_window_flag);
        assert_eq!(report.barrier, Some(WaitScanBarrier::CloseWindow));

        let local = decode(&[
            Instr::new(opcode_named("MOVE"), 0, Vec::new()),
            Instr::new(opcode_named("LOG_END"), 0, Vec::new()),
        ]);
        let mut state = WaitScanState::default();
        let report = scan_wait_frame(&local, 0, &profile, &mut state);
        assert_eq!(report.barrier, Some(WaitScanBarrier::LocalWait));
        assert!(report.local_wait);
    }

    #[test]
    fn varstr_reference_and_copy_forms_track_script_pairs() {
        let mut state = State::new();
        let direct = [1, 0, 0, 0, 0xca, 0x00];
        assert_eq!(state.varstr(&direct, 6).unwrap(), Applied::Handled);
        assert_eq!(state.script_pair(1), Some((6, 202)));
        let copy = [2, 0, 2, 0, 1, 0];
        assert_eq!(state.varstr(&copy, 6).unwrap(), Applied::Handled);
        assert_eq!(state.script_pair(2), Some((6, 202)));
        let restored = State::from_snapshot(state.snapshot());
        assert_eq!(restored.script_pair(1), Some((6, 202)));
        assert_eq!(restored.script_pair(2), Some((6, 202)));
    }

    #[test]
    fn message_scan_consumes_queue_only_with_ready_state_or_active_window() {
        let profile = ScriptProfile::default();
        let instructions = decode(&[
            Instr::new(opcode_named("MESSAGE"), 0, Vec::new()),
            Instr::new(opcode_named("LOG_END"), 0, Vec::new()),
        ]);
        let mut state = WaitScanState::default();
        let report = scan_wait_frame(&instructions, 0, &profile, &mut state);
        assert_eq!(report.message_consumed, 0);
        assert_eq!(report.barrier, Some(WaitScanBarrier::Message));
        assert!(!report.wait_flag);

        state.wait_state = WAIT_STATE_ADVANCE;
        state.message_queue.push(MessageQueueEntry {
            terminal_zero: true,
        });
        let report = scan_wait_frame(&instructions, 0, &profile, &mut state);
        assert_eq!(report.message_consumed, 1);
        assert!(report.wait_flag);
        assert!(state.wait_flag);

        let mut windowed = WaitScanState::default();
        windowed.set_window(
            3,
            MessageWindowState {
                exists: true,
                visible: true,
                mode: 1,
                aux_clear: true,
            },
        );
        windowed.message_queue.push(MessageQueueEntry {
            terminal_zero: false,
        });
        let report = scan_wait_frame(&instructions, 0, &profile, &mut windowed);
        assert_eq!(report.active_windows, 1);
        assert_eq!(report.message_consumed, 1);
        assert!(!report.wait_flag);
        assert_eq!(report.barrier, Some(WaitScanBarrier::Message));

        windowed.windows[3].visible = false;
        let report = scan_wait_frame(&instructions, 0, &profile, &mut windowed);
        assert_eq!(report.active_windows, 0);
        assert_eq!(report.message_consumed, 0);
    }

    #[test]
    fn scanner_reports_bgm_se_close_counts_and_cleanup_queue_advance() {
        let profile = ScriptProfile::default();
        let mut state = WaitScanState::default();
        let bgm = decode(&[Instr::new(opcode_named("BGM"), 0, vec![0, 0, 1, 0])]);
        let report = scan_wait_frame(&bgm, 0, &profile, &mut state);
        assert_eq!(report.bgm_consumed, 1);
        let se = decode(&[Instr::new(opcode_named("SE"), 0, vec![0, 0, 0, 0])]);
        let report = scan_wait_frame(&se, 0, &profile, &mut state);
        assert_eq!(report.se_consumed, 1);
        let close = decode(&[Instr::new(opcode_named("CLOSE_WINDOW"), 0, vec![0, 0, 1])]);
        let report = scan_wait_frame(&close, 0, &profile, &mut state);
        assert_eq!(report.close_window_consumed, 1);

        let cleanup = decode(&[
            Instr::new(opcode_named("WAIT"), 0, Vec::new()),
            Instr::new(opcode_named("LOG_END"), 0, Vec::new()),
        ]);
        let mut ready = WaitScanState {
            auto_active: true,
            wait_timer_ticks: 30,
            wait_phase: 2,
            bskip_active: true,
            ..WaitScanState::default()
        };
        assert!(auto_skip_cleanup(&cleanup, 0, &profile, &mut ready));
        assert_eq!(ready.queue_advances, 1);
        assert_eq!(ready.wait_timer_ticks, 0);
        assert_eq!(ready.wait_phase, 0);
        assert!(!ready.bskip_active);
    }

    #[test]
    fn wait_timer_tick_clears_phase_only_when_zero() {
        let mut state = WaitScanState {
            wait_timer_ticks: 2,
            wait_phase: 2,
            bskip_active: true,
            ..WaitScanState::default()
        };
        assert!(!state.tick_wait_timer(1));
        assert_eq!(state.wait_timer_ticks, 1);
        assert_eq!(state.wait_phase, 2);
        assert!(state.tick_wait_timer(1));
        assert_eq!(state.wait_timer_ticks, 0);
        assert_eq!(state.wait_phase, 0);
        assert!(!state.bskip_active);
    }

    #[test]
    fn auto_skip_cleanup_only_clears_after_wait_then_log_end() {
        let profile = ScriptProfile::default();
        let wait_then_end = decode(&[
            Instr::new(opcode_named("WAIT"), 0, Vec::new()),
            Instr::new(opcode_named("LOG_END"), 0, Vec::new()),
        ]);
        let mut state = WaitScanState {
            auto_active: true,
            wait_flag: true,
            wait_state: WAIT_STATE_BLOCKED,
            ..WaitScanState::default()
        };
        assert!(auto_skip_cleanup(&wait_then_end, 0, &profile, &mut state));
        assert!(!state.auto_active);
        assert!(!state.skip_active);
        assert_eq!(state.wait_state, WAIT_STATE_IDLE);
        assert!(!state.wait_flag);

        let wait_count_then_end = decode(&[
            Instr::new(opcode_named("WAIT_COUNT"), 0, Vec::new()),
            Instr::new(opcode_named("LOG_END"), 0, Vec::new()),
        ]);
        let mut state = WaitScanState {
            skip_active: true,
            ..WaitScanState::default()
        };
        assert!(auto_skip_cleanup(
            &wait_count_then_end,
            0,
            &profile,
            &mut state
        ));
        assert!(!state.auto_active);
        assert!(!state.skip_active);

        let wrong_previous = decode(&[
            Instr::new(opcode_named("MESSAGE"), 0, Vec::new()),
            Instr::new(opcode_named("LOG_END"), 0, Vec::new()),
        ]);
        let mut state = WaitScanState {
            auto_active: true,
            skip_active: true,
            ..WaitScanState::default()
        };
        assert!(!auto_skip_cleanup(
            &wrong_previous,
            0,
            &profile,
            &mut state
        ));
        assert!(state.auto_active && state.skip_active);

        let wrong_next = decode(&[
            Instr::new(opcode_named("WAIT"), 0, Vec::new()),
            Instr::new(opcode_named("MESSAGE"), 0, Vec::new()),
        ]);
        let mut state = WaitScanState {
            auto_active: true,
            ..WaitScanState::default()
        };
        assert!(!auto_skip_cleanup(&wrong_next, 0, &profile, &mut state));
        assert!(state.auto_active);

        let mut inactive = WaitScanState::default();
        assert!(!auto_skip_cleanup(
            &wait_then_end,
            0,
            &profile,
            &mut inactive
        ));
    }
}



