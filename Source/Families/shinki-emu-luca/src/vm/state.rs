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

use std::sync::Arc;
use super::tables::ScriptTables;

use serde::{Deserialize, Serialize};

use crate::error::LucaError;
use crate::script::OwnedInstruction;
use crate::script::opcode::Sem;
use crate::script::profile::ScriptProfile;

/// Number of text variants one string variable keeps: Japanese, English and
/// Chinese. `VARSTR_SET` always carries three and the reference texts differ by
/// language, so the slots are not interchangeable.
pub const TEXT_SLOTS: usize = 3;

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
    pub se_active: bool,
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
    /// Host task ids that are currently active (used by the TASK scan gate).
    pub active_tasks: BTreeSet<u16>,
    /// A `+0x120` / B `+0xdc`: continue marker written by DRAW/WIPE.
    pub continue_bit: bool,
    /// Selected character-volume row (`state+0xb58`).
    pub char_volume: u16,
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
            se_active: false,
            queue_advances: 0,
            scan_ready: true,
            wait_count_enabled: true,
            close_window_flag: false,
            active_message: false,
            skip_stack_depth: 0,
            auto_active: false,
            skip_active: false,
            bgm_gap_flag: false,
            active_tasks: BTreeSet::new(),
            continue_bit: false,
            char_volume: 0,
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
    let mut draw_gate = false;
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
                let id = body
                    .get(..2)
                    .map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
                report.task_id = id;
                if let Some(id) = id
                    && state.active_tasks.contains(&id)
                {
                    stop = false;
                } else {
                    report.barrier = Some(WaitScanBarrier::Task);
                }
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
                draw_gate = false;
                state.block_from_advance();
                report.barrier = Some(WaitScanBarrier::Wait);
            }
            Some(Sem::WaitTime) => {
                report.local_wait = true;
                state.block_from_advance();
                report.barrier = Some(WaitScanBarrier::WaitTime);
            }
            // T29 follow-up: WAIT_BSKIP is transparent in the wait scan;
            // it bypasses local-wait and waitFlag updates.
            Some(Sem::WaitBskip) => {}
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
                if state.se_active {
                    state.block();
                }
                report.barrier = Some(WaitScanBarrier::SeWait);
            }
            Some(Sem::SeWaitCount) => {
                report.local_wait = true;
                if state.se_active {
                    state.block();
                }
                report.barrier = Some(WaitScanBarrier::SeWaitCount);
            }
            Some(Sem::SeWaitFade) => {
                report.local_wait = true;
                if state.se_active {
                    state.block();
                }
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
                if operand.is_some() && operand == profile.imagedload_skip_word() {
                    stop = false;
                } else {
                    if draw_gate {
                        if state.wait_state == WAIT_STATE_ADVANCE {
                            state.wait_state = WAIT_STATE_BLOCKED;
                        }
                        state.wait_flag = true;
                        report.wait_flag = true;
                    }
                    report.local_wait = true;
                    state.wait_flag = true;
                    state.block();
                    report.barrier = Some(WaitScanBarrier::ImageLoad);
                }
            }
            Some(Sem::ImageUpdate) => {
                let operand = body.first().copied();
                report.image_operand = operand;
                if operand.is_some() && operand == profile.imagedload_skip_word() {
                    stop = false;
                } else {
                    if draw_gate {
                        if state.wait_state == WAIT_STATE_ADVANCE {
                            state.wait_state = WAIT_STATE_BLOCKED;
                        }
                        state.wait_flag = true;
                        report.wait_flag = true;
                    }
                    report.local_wait = true;
                    state.wait_flag = true;
                    state.block();
                    report.barrier = Some(WaitScanBarrier::ImageUpdate);
                }
            }
            Some(Sem::Init) => report.barrier = Some(WaitScanBarrier::Init),
            Some(Sem::Stop) => report.barrier = Some(WaitScanBarrier::Stop),
            Some(Sem::Draw) | Some(Sem::Wipe) => {
                report.local_wait = true;
                report.draw_wipe_pairs += 1;
                if report.draw_wipe_pairs != 2 {
                    draw_gate = true;
                } else if state.wait_state == WAIT_STATE_ADVANCE {
                    state.wait_state = WAIT_STATE_BLOCKED;
                }
                stop = false;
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
                if profile
                    .wait_scan_low_range()
                    .is_some_and(|(low, high)| (low..=high).contains(&instruction.opcode))
                {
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
    pub(super) fn from_texts(texts: [String; TEXT_SLOTS]) -> Self {
        Self { texts, capacities: [None; TEXT_SLOTS] }
    }

    pub(crate) fn variants(&self) -> &[String; TEXT_SLOTS] {
        &self.texts
    }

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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub spline_tables: BTreeMap<i16, Vec<u8>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub shakelist_tables: BTreeMap<i16, Vec<u8>>,
    pub ints: BTreeMap<u16, i32>,
    pub texts: BTreeMap<u16, StringVarSnapshot>,
    pub flags: BTreeSet<u16>,
    pub cg_flags: BTreeSet<u16>,
    pub ar_flags: BTreeMap<u16, Vec<u16>>,
    pub bgm_flags: BTreeSet<u32>,
    #[serde(default)]
    pub trophies: BTreeSet<u16>,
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
    pub(crate) tables: Arc<ScriptTables>,
    ints: HashMap<u16, i32>,
    texts: HashMap<u16, StringVar>,
    flags: HashSet<u16>,
    cg_flags: HashSet<u16>,
    pub(crate) cleared_cg: BTreeSet<u16>,
    pub(crate) cleared_bgm: BTreeSet<u32>,
    pub(crate) read_override: Option<bool>,
    ar_flags: HashMap<u16, Vec<u16>>,
    bgm_flags: HashSet<u32>,
    pub(crate) trophies: BTreeSet<u16>,
    pairs: BTreeMap<u16, (u16, u16)>,
    spline_tables: BTreeMap<i16, Vec<u8>>,
    shakelist_tables: BTreeMap<i16, Vec<u8>>,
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
            cleared_cg: BTreeSet::new(),
            cleared_bgm: BTreeSet::new(),
            read_override: None,
            ar_flags: HashMap::new(),
            bgm_flags: HashSet::new(),
            trophies: BTreeSet::new(),
            pairs: BTreeMap::new(),
            tables: Arc::default(),
            spline_tables: BTreeMap::new(),
            shakelist_tables: BTreeMap::new(),
            rng: seed | 1,
        }
    }

    /// Attach declarations from the mounted game, including after loading an
    /// older save without capacities. Existing mutable texts stay intact.
    pub(crate) fn bind_tables(&mut self, tables: Arc<ScriptTables>) {
        for (&id, &limits) in &tables.capacities {
            self.allocate(id, limits);
        }
        self.tables = tables;
    }

    /// Collect every mutable container into a serializable snapshot.
    pub fn snapshot(&self) -> StateSnapshot {
        StateSnapshot {
            spline_tables: self.spline_tables.clone(),
            shakelist_tables: self.shakelist_tables.clone(),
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
            trophies: self.trophies.clone(),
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
            cleared_cg: BTreeSet::new(),
            cleared_bgm: BTreeSet::new(),
            read_override: None,
            ar_flags: snapshot.ar_flags.into_iter().collect(),
            bgm_flags: snapshot.bgm_flags.into_iter().collect(),
            trophies: snapshot.trophies,
            pairs: snapshot.pairs.into_iter().collect(),
            tables: Arc::default(),
            spline_tables: snapshot.spline_tables,
            shakelist_tables: snapshot.shakelist_tables,
            rng: snapshot.rng,
        }
    }

    /// Integer value of `id`; an unset variable reads as zero.
    pub fn int(&self, id: u16) -> i32 {
        if let Some((&counter, flags)) = self.tables.completion_counter.split_first()
            && id == counter
        {
            return flags.iter().filter(|flag|self.ints.get(*flag).is_some_and(|v| *v != 0)).count() as i32;
        }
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
        if let Some(key) = self.pairs.get(&id)
            && let Some(value) = self.tables.strings.get(key)
        {
            return Some(value);
        }
        self.texts.get(&id)
    }

    /// Text of one slot of a string variable.
    pub fn text(&self, id: u16, slot: usize) -> Option<&str> {
        self.string(id).and_then(|var| var.text(slot))
    }

    /// Give a string variable three capacities in characters. Re-allocating
    /// replaces the capacities and keeps the current texts, matching the way
    /// `_varstr` allocates before the script assigns any text.
    pub fn allocate(&mut self, id: u16, capacities: [u16; TEXT_SLOTS]) {
        let var = self.texts.entry(id).or_default();
        var.capacities = capacities.map(Some);
    }

    /// Allocate capacity for one text slot, leaving the other slots unset.
    pub fn allocate_text(&mut self, id: u16, slot: usize, capacity: u16) -> Result<(), LucaError> {
        if slot >= TEXT_SLOTS {
            return Err(LucaError::Invalid(format!(
                "text slot {slot} is outside the {TEXT_SLOTS} recorded variants"
            )));
        }
        let var = self.texts.entry(id).or_default();
        var.capacities[slot] = Some(capacity);
        Ok(())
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
        self.cleared_cg.remove(&id);
        self.cg_flags.insert(id);
    }

    pub fn clear_cg_flag(&mut self, id: u16) {
        self.cg_flags.remove(&id);
        self.cleared_cg.insert(id);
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
        self.cleared_bgm.remove(&id);
        self.bgm_flags.insert(id);
    }

    pub fn clear_bgm_flag(&mut self, id: u32) {
        self.bgm_flags.remove(&id);
        self.cleared_bgm.insert(id);
    }

    pub(crate) fn unlocks(&self) -> (impl Iterator<Item=u16> + '_, impl Iterator<Item=u32> + '_) {
        (self.cg_flags.iter().copied(), self.bgm_flags.iter().copied())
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
        Ok((i64::from(lower) + draw) as i32)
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
                | Sem::NoOp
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
                | Sem::VarStrAdd
                | Sem::Set
                | Sem::Flagclr
                | Sem::Trophy
                | Sem::VibPlay
                | Sem::VibStop
                | Sem::SceneReplayEnd
                | Sem::SaveThumbnail
                | Sem::SplineSet
                | Sem::ShakelistSet
                | Sem::ScissorTriangleListSet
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
            Sem::Eq => self.assign(body, Assignment::Set),
            Sem::NoOp => Ok(Applied::Handled),
            Sem::Equn => self.equn_second_variant(body),
            Sem::Add => self.assign(body, Assignment::Add),
            Sem::Sub => self.assign(body, Assignment::Sub),
            Sem::Mul => self.assign(body, Assignment::Mul),
            Sem::Div => self.assign(body, Assignment::Div),
            Sem::Mod => self.assign(body, Assignment::Mod),
            Sem::And => self.assign(body, Assignment::And),
            Sem::Or => self.assign(body, Assignment::Or),
            Sem::Random => self.random_instruction(body),
            Sem::VarStr if profile.is_second_recorded_variant() => self.varstr_second(body),
            Sem::VarStr => self.varstr(body, script_slot),
            Sem::VarStrSet if profile.is_second_recorded_variant() => {
                self.varstr_set_second(body)
            }
            Sem::VarStrSet => self.varstr_set(body),
            Sem::VarStrAlloc if profile.is_second_recorded_variant() => {
                self.varstr_alloc_second(body)
            }
            Sem::VarStrAlloc => self.varstr_alloc(body),
            Sem::VarStrAdd if profile.is_second_recorded_variant() => {
                self.varstr_add_second(body)
            }
            Sem::VarStrAdd => self.varstr_add_first(body),
            Sem::Set => self.set_stream(body),
            Sem::Flagclr => self.flag_clear(body),
            Sem::Trophy => {
                if profile.is_second_recorded_variant() {
                    if body.len() < 2 {
                        Ok(Applied::Unrecorded("B TROPHY operand body is truncated"))
                    } else {
                        Ok(Applied::Handled)
                    }
                } else {
                    if self.tables.extension.is_some() && body.len()==2 {
                        self.trophies.insert(u16::from_le_bytes([body[0],body[1]]));
                        Ok(Applied::Handled)
                    } else {
                        Ok(Applied::Unrecorded("A TROPHY callback semantics are open"))
                    }
                }
            }
            Sem::VibPlay => {
                if profile.is_second_recorded_variant() {
                    Ok(Applied::Handled)
                } else {
                    Ok(Applied::Unrecorded("A VIB_PLAY vibration semantics are open"))
                }
            }
            Sem::VibStop => {
                if profile.is_second_recorded_variant() {
                    Ok(Applied::Handled)
                } else {
                    Ok(Applied::Unrecorded("A VIB_STOP vibration semantics are open"))
                }
            }
            Sem::SceneReplayEnd => {
                if profile.is_second_recorded_variant() {
                    Ok(Applied::Unrecorded(
                        "B SCENE_REPLAY_END manager semantics are open",
                    ))
                } else {
                    Ok(Applied::Handled)
                }
            }
            Sem::SaveThumbnail => {
                if profile.is_second_recorded_variant() {
                    Ok(Applied::Unrecorded(
                        "B SAVE_THUMBNAIL config semantics are open",
                    ))
                } else {
                    Ok(Applied::Handled)
                }
            }
            Sem::SplineSet => self.store_table(body, true),
            Sem::ShakelistSet => self.store_table(body, false),
            Sem::ScissorTriangleListSet => {
                Arc::make_mut(&mut self.tables).define_triangles(body)?;
                Ok(Applied::Handled)
            }
            _ => Ok(Applied::NotHandled),
        }
    }

    fn store_table(&mut self, body: &[u8], spline: bool) -> Result<Applied, LucaError> {
        let Some(word) = body.get(..2) else {
            return Ok(Applied::Unrecorded(
                "SPLINE_SET/SHAKELIST_SET index is missing",
            ));
        };
        let index = i16::from_le_bytes([word[0], word[1]]);
        if !(0..1000).contains(&index) {
            return Ok(Applied::Handled);
        }
        let payload = body[2..].to_vec();
        if spline {
            self.spline_tables.insert(index, payload);
        } else {
            Arc::make_mut(&mut self.tables).define_shake(body)?;
            self.shakelist_tables.insert(index, payload);
        }
        Ok(Applied::Handled)
    }

    /// `SET`: starting variable index (optionally resolved from an inline
    /// expression when the signed base is negative), followed by consecutive
    /// `u8` values written to successive variables.
    fn set_stream(&mut self, body: &[u8]) -> Result<Applied, LucaError> {
        let Some((raw_base, rest)) = split_word(body) else {
            return Err(LucaError::Invalid(
                "SET carries no starting variable word".to_string(),
            ));
        };
        let signed = raw_base.cast_signed();
        let (base, values) = if signed >= 0 {
            (i32::from(raw_base), rest)
        } else {
            let Some((expression, tail)) = split_expression(rest)? else {
                return Ok(Applied::Unrecorded(
                    "SET negative base has no inline expression",
                ));
            };
            let Some(value) = self.evaluate(expression)? else {
                return Ok(Applied::Unrecorded(
                    "SET base expression calls an engine function this layer does not own",
                ));
            };
            let Some(base) = value.checked_sub(i32::from(signed)) else {
                return Err(LucaError::Invalid(
                    "SET base expression leaves the 32-bit range".to_string(),
                ));
            };
            (base, tail)
        };
        for (offset, byte) in values.iter().enumerate() {
            let index = i64::from(base) + offset as i64;
            let Ok(index) = u16::try_from(index) else {
                return Err(LucaError::Invalid(format!(
                    "SET variable index {index} is outside the 16-bit range"
                )));
            };
            self.set_int(index, i32::from(*byte));
        }
        Ok(Applied::Handled)
    }

    /// Compact assignments carry a signed immediate after 0x7ffe or a
    /// length-prefixed expression. The extended form appends a signed offset.
    fn assign(
        &mut self,
        body: &[u8],
        assignment: Assignment,
    ) -> Result<Applied, LucaError> {
        let Some((raw_base, rest)) = split_word(body) else {
            return Err(LucaError::Invalid(
                "arithmetic carries no base word".to_string(),
            ));
        };
        let signed = raw_base.cast_signed();
        let base_branch = matches!(
            assignment,
            Assignment::Set | Assignment::Add | Assignment::Sub | Assignment::And | Assignment::Or
        );
        let (base, rest) = if signed >= 0 || !base_branch {
            (i32::from(raw_base), rest)
        } else {
            let Some((expression, tail)) = split_expression(rest)? else {
                return Ok(Applied::Unrecorded(
                    "arithmetic negative base has no inline expression",
                ));
            };
            let Some(value) = self.evaluate(expression)? else {
                return Ok(Applied::Unrecorded(
                    "arithmetic base expression calls an engine function this layer does not own",
                ));
            };
            let Some(base) = value.checked_sub(i32::from(signed)) else {
                return Err(LucaError::Invalid(
                    "arithmetic base expression leaves the 32-bit range".to_string(),
                ));
            };
            (base, tail)
        };
        let (operand, tail) = if let Some(raw) = rest.strip_prefix(&0x7ffe_u16.to_le_bytes()) {
            let Some((word, tail)) = split_word(raw) else {
                return Err(LucaError::Invalid("missing assignment immediate".into()));
            };
            (Operand::Constant(i32::from(word.cast_signed())), tail)
        } else if let Some((rhs, tail)) = split_expression(rest)? {
            (Operand::Expression(rhs), tail)
        } else {
            return Ok(Applied::Unrecorded("unknown assignment operand"));
        };
        let offset = match tail {
            [] => 0,
            [lo, hi] => i16::from_le_bytes([*lo, *hi]),
            [_] => return Err(LucaError::Invalid("partial assignment offset".into())),
            _ => return Ok(Applied::Unrecorded("bytes after assignment offset")),
        };
        let Some(destination) = base.checked_add(i32::from(offset)) else {
            return Err(LucaError::Invalid(
                "arithmetic destination leaves the 32-bit range".to_string(),
            ));
        };
        let Ok(index) = u16::try_from(destination) else {
            return Err(LucaError::Invalid(format!(
                "arithmetic destination {destination} is outside the 16-bit range"
            )));
        };
        let Some(value) = (match operand {
            Operand::Constant(value) => Some(value),
            Operand::Expression(rhs) => self.assignment_expression(rhs)?,
        }) else {
            return Ok(Applied::Unrecorded(
                "arithmetic RHS calls an engine function this layer does not own",
            ));
        };
        if matches!(assignment, Assignment::Set) && index == 0 {
            // Expressions with side effects still execute for the discard slot.
            return Ok(Applied::Handled);
        }
        let current = self.int(index);
        let overflow = || LucaError::Invalid("arithmetic leaves the 32-bit range".to_string());
        let next = match assignment {
            Assignment::Set => value,
            Assignment::Add => current.checked_add(value).ok_or_else(overflow)?,
            Assignment::Sub => current.checked_sub(value).ok_or_else(overflow)?,
            Assignment::Mul => current.checked_mul(value).ok_or_else(overflow)?,
            Assignment::Div => {
                if value == 0 {
                    0
                } else {
                    current.checked_div(value).ok_or_else(overflow)?
                }
            }
            Assignment::Mod => {
                if value == 0 {
                    0
                } else {
                    current.checked_rem(value).ok_or_else(overflow)?
                }
            }
            Assignment::And => current & value,
            Assignment::Or => current | value,
        };
        self.set_int(index, next);
        Ok(Applied::Handled)
    }

    fn assignment_expression(&mut self, expr: &[u8]) -> Result<Option<i32>, LucaError> {
        let text = std::str::from_utf8(expr)
            .map_err(|_| LucaError::Invalid("expression is not UTF-8".into()))?.trim();
        if text.starts_with('@') {
            let mut parser = Expr::new(text, self);
            let (name, args) = match parser.call() {
                Ok(value) => value,
                Err(ExprError::Unresolved) => return Ok(None),
                Err(ExprError::Message(error)) => return Err(LucaError::Invalid(error.into())),
            };
            parser.skip_space();
            // Only a complete call on the RHS can change state. In particular
            // never execute a prefix of an invalid arithmetic expression.
            if parser.pos == parser.bytes.len() {
                if name == "math.rand" {
                    let [lower, upper] = args.as_slice() else {
                        return Err(LucaError::Invalid("math.rand needs two bounds".into()));
                    };
                    return self.random(*lower, *upper).map(Some);
                }
                if let Some(ext) = self.tables.extension {
                    return Ok(ext.assign(self, name, &args));
                }
            }
        }
        self.evaluate(expr)
    }

    /// `FLAGCLR`: three signed `i16` operands (start, end inclusive, value).
    /// The value is written to every variable index in the inclusive range.
    fn flag_clear(&mut self, body: &[u8]) -> Result<Applied, LucaError> {
        let Some((start_word, rest)) = split_word(body) else {
            return Err(LucaError::Invalid(
                "FLAGCLR carries no start word".to_string(),
            ));
        };
        let Some((end_word, rest)) = split_word(rest) else {
            return Err(LucaError::Invalid(
                "FLAGCLR carries no end word".to_string(),
            ));
        };
        let Some((value_word, rest)) = split_word(rest) else {
            return Err(LucaError::Invalid(
                "FLAGCLR carries no value word".to_string(),
            ));
        };
        if !rest.is_empty() {
            return Ok(Applied::Unrecorded(
                "FLAGCLR carries bytes after the value word",
            ));
        }
        let start = i32::from(start_word.cast_signed());
        let end = i32::from(end_word.cast_signed());
        if start > end {
            return Ok(Applied::Handled);
        }
        let value = i32::from(value_word.cast_signed());
        for index in start..=end {
            let Ok(index) = u16::try_from(index) else {
                return Err(LucaError::Invalid(format!(
                    "FLAGCLR index {index} is outside the 16-bit range"
                )));
            };
            self.set_int(index, value);
        }
        Ok(Applied::Handled)
    }

    /// B `EQUN`: base (`i16`, optionally resolved from an expression when
    /// negative), immediate value (`i16`) and signed offset (`i16`).
    fn equn_second_variant(&mut self, body: &[u8]) -> Result<Applied, LucaError> {
        let Some((raw_base, rest)) = split_word(body) else {
            return Err(LucaError::Invalid(
                "EQUN carries no destination base word".to_string(),
            ));
        };
        let signed = raw_base.cast_signed();
        let (base, rest) = if signed >= 0 {
            (i32::from(raw_base), rest)
        } else {
            let Some((expression, tail)) = split_expression(rest)? else {
                return Ok(Applied::Unrecorded(
                    "EQUN negative base has no inline expression",
                ));
            };
            let Some(value) = self.evaluate(expression)? else {
                return Ok(Applied::Unrecorded(
                    "EQUN base expression calls an engine function this layer does not own",
                ));
            };
            let Some(base) = value.checked_sub(i32::from(signed)) else {
                return Err(LucaError::Invalid(
                    "EQUN base expression leaves the 32-bit range".to_string(),
                ));
            };
            (base, tail)
        };
        let Some((value, rest)) = split_word(rest) else {
            return Err(LucaError::Invalid("EQUN carries no value word".to_string()));
        };
        let (offset, rest) = if rest.is_empty() {
            (0i32, rest)
        } else {
            let Some((offset, rest)) = split_word(rest) else {
                return Err(LucaError::Invalid("EQUN carries a partial offset".to_string()));
            };
            (i32::from(offset.cast_signed()), rest)
        };
        if !rest.is_empty() {
            return Ok(Applied::Unrecorded(
                "EQUN carries bytes after the offset word",
            ));
        }
        let Some(destination) = base.checked_add(offset) else {
            return Err(LucaError::Invalid(
                "EQUN destination leaves the 32-bit range".to_string(),
            ));
        };
        let Ok(index) = u16::try_from(destination) else {
            return Err(LucaError::Invalid(format!(
                "EQUN destination {destination} is outside the 16-bit range"
            )));
        };
        self.set_int(index, i32::from(value.cast_signed()));
        Ok(Applied::Handled)
    }

    /// B `VARSTR_SET`: `i16` string slot (`0xc9..=0x27c0`) followed by one
    /// length-prefixed UTF-16 message body.
    fn varstr_set_second(&mut self, body: &[u8]) -> Result<Applied, LucaError> {
        let Some((slot, rest)) = split_word(body) else {
            return Err(LucaError::Invalid(
                "VARSTR_SET carries no slot word".to_string(),
            ));
        };
        if !(0x00c9..0x00c9 + 10_000).contains(&slot) {
            return Ok(Applied::Unrecorded(
                "VARSTR_SET slot is outside the recorded range",
            ));
        }
        let Some((text_bytes, rest)) = split_text(rest)? else {
            return Ok(Applied::Unrecorded(
                "VARSTR_SET text is not a length-prefixed UTF-16 field",
            ));
        };
        if !rest.is_empty() {
            return Ok(Applied::Unrecorded(
                "VARSTR_SET carries bytes after the text field",
            ));
        }
        let text = decode_utf16(text_bytes)?;
        self.set_text(slot, [text, String::new(), String::new()])?;
        Ok(Applied::Handled)
    }

    fn random_instruction(&mut self, body: &[u8]) -> Result<Applied, LucaError> {
        let Some((raw_base, rest)) = split_word(body) else {
            return Err(LucaError::Invalid("RANDOM carries no base word".to_string()));
        };
        let signed = raw_base.cast_signed();
        let (base, rest) = if signed >= 0 {
            (i32::from(raw_base), rest)
        } else {
            let Some((expression, tail)) = split_expression(rest)? else {
                return Ok(Applied::Unrecorded(
                    "RANDOM negative base has no inline expression",
                ));
            };
            let Some(value) = self.evaluate(expression)? else {
                return Ok(Applied::Unrecorded(
                    "RANDOM base expression calls an engine function this layer does not own",
                ));
            };
            let Some(base) = value.checked_sub(i32::from(signed)) else {
                return Err(LucaError::Invalid(
                    "RANDOM base expression leaves the 32-bit range".to_string(),
                ));
            };
            (base, tail)
        };
        let Some((lower, rest)) = split_expression(rest)? else {
            return Ok(Applied::Unrecorded(
                "RANDOM lower bound is not an inline expression",
            ));
        };
        let Some((upper, rest)) = split_expression(rest)? else {
            return Ok(Applied::Unrecorded(
                "RANDOM upper bound is not an inline expression",
            ));
        };
        let Some((offset, rest)) = split_word(rest) else {
            return Err(LucaError::Invalid("RANDOM carries no offset word".to_string()));
        };
        if !rest.is_empty() {
            return Ok(Applied::Unrecorded(
                "RANDOM carries bytes past the offset word",
            ));
        }
        let (Some(lower), Some(upper)) = (self.evaluate(lower)?, self.evaluate(upper)?) else {
            return Ok(Applied::Unrecorded(
                "RANDOM bound is not a closed arithmetic expression",
            ));
        };
        let Some(destination) = base.checked_add(i32::from(offset.cast_signed())) else {
            return Err(LucaError::Invalid(
                "RANDOM destination leaves the 32-bit range".to_string(),
            ));
        };
        let Ok(index) = u16::try_from(destination) else {
            return Err(LucaError::Invalid(format!(
                "RANDOM destination {destination} is outside the 16-bit range"
            )));
        };
        let value = self.random(lower, upper)?;
        self.set_int(index, value);
        Ok(Applied::Handled)
    }

    /// `VARSTR` stores literal text: variable, count, then three zero-terminated
    /// UTF-16 texts (§4.7.5). The reference only uses `count == 1`; any other
    /// count is reported instead of guessed.
    fn varstr(&mut self, body: &[u8], script_slot: u16) -> Result<Applied, LucaError> {
        let Some((slot, rest)) = split_word(body) else {
            return Err(LucaError::Invalid("VARSTR carries no slot word".to_string()));
        };
        let Some((mode, rest)) = split_word(rest) else {
            return Err(LucaError::Invalid("VARSTR carries no mode word".to_string()));
        };
        if (1..0x0065).contains(&slot) {
            return match mode {
                0 => {
                    let Some((source, tail)) = split_word(rest) else {
                        return Err(LucaError::Invalid(
                            "VARSTR pair form carries no source word".to_string(),
                        ));
                    };
                    if !tail.is_empty() {
                        return Ok(Applied::Unrecorded(
                            "VARSTR pair form carries bytes past its source word",
                        ));
                    }
                    self.pairs.insert(slot, (script_slot, source));
                    Ok(Applied::Handled)
                }
                2 => {
                    let Some((source, tail)) = split_word(rest) else {
                        return Err(LucaError::Invalid(
                            "VARSTR copy form carries no source slot".to_string(),
                        ));
                    };
                    if !tail.is_empty() {
                        return Ok(Applied::Unrecorded(
                            "VARSTR copy form carries bytes past its source slot",
                        ));
                    }
                    if let Some(pair) = self.pairs.get(&source).copied() {
                        self.pairs.insert(slot, pair);
                    } else {
                        self.pairs.remove(&slot);
                    }
                    Ok(Applied::Handled)
                }
                _ => Ok(Applied::Handled),
            };
        }
        if !(0x0065..0x00c9).contains(&slot) {
            return Ok(Applied::Unrecorded(
                "VARSTR slot is outside the recorded domains",
            ));
        }
        match mode {
            1 => {
                let mut texts: [String; TEXT_SLOTS] = Default::default();
                let mut rest = rest;
                for text in &mut texts {
                    let Some((bytes, tail)) = split_zero_terminated(rest) else {
                        return Ok(Applied::Unrecorded(
                            "VARSTR mode-1 text is not zero terminated",
                        ));
                    };
                    *text = decode_utf16(bytes)?;
                    rest = tail;
                }
                if !rest.is_empty() {
                    return Ok(Applied::Unrecorded(
                        "VARSTR carries bytes past the recorded texts",
                    ));
                }
                self.set_text(slot, texts)?;
                Ok(Applied::Handled)
            }
            2 => {
                let Some((source, tail)) = split_word(rest) else {
                    return Err(LucaError::Invalid(
                        "VARSTR mode-2 form carries no source slot".to_string(),
                    ));
                };
                if !tail.is_empty() {
                    return Ok(Applied::Unrecorded(
                        "VARSTR mode-2 form carries bytes past its source slot",
                    ));
                }
                let texts = self
                    .string(source)
                    .map(|var| [var.text(0).unwrap_or("").to_owned(), var.text(1).unwrap_or("").to_owned(), var.text(2).unwrap_or("").to_owned()])
                    .unwrap_or_default();
                self.set_text(slot, texts)?;
                Ok(Applied::Handled)
            }
            0 => {
                let mut texts: [String; TEXT_SLOTS] = Default::default();
                let mut rest = rest;
                for (variant, text) in texts.iter_mut().enumerate() {
                    let Some((selector, tail)) = split_word(rest) else {
                        return Err(LucaError::Invalid(
                            "VARSTR mode-0 form carries no selector".to_string(),
                        ));
                    };
                    rest = tail;
                    let Some(value) = self.table_text_variant(selector, variant) else {
                        return Ok(Applied::Unrecorded(
                            "VARSTR mode-0 selector is not present in the string table",
                        ));
                    };
                    *text = value;
                }
                if !rest.is_empty() {
                    return Ok(Applied::Unrecorded(
                        "VARSTR mode-0 carries bytes past its selectors",
                    ));
                }
                self.set_text(slot, texts)?;
                Ok(Applied::Handled)
            }
            _ => Ok(Applied::Handled),
        }
    }

    fn table_text_variant(&self, selector: u16, variant: usize) -> Option<String> {
        if !(0x00c9..0x00c9 + 10_000).contains(&selector) {
            return None;
        }
        let var = self.string(selector)?;
        var.text(variant)
            .filter(|text| !text.is_empty())
            .or_else(|| var.text(0))
            .map(str::to_owned)
    }

    /// B `VARSTR`: `i16` slot + `i16` mode. Domain 1 (`1..0x65`) stores/copies
    /// indices; domain 2 (`0x65..`) supports mode 1 constant text and mode 2
    /// slot copy into the single B text slot.
    fn varstr_second(&mut self, body: &[u8]) -> Result<Applied, LucaError> {
        let Some((slot, rest)) = split_word(body) else {
            return Err(LucaError::Invalid("VARSTR carries no slot word".to_string()));
        };
        let Some((mode, rest)) = split_word(rest) else {
            return Err(LucaError::Invalid("VARSTR carries no mode word".to_string()));
        };
        if (1..0x0065).contains(&slot) {
            return match mode {
                0 => {
                    let Some((mut source, tail)) = split_word(rest) else {
                        return Err(LucaError::Invalid(
                            "VARSTR pair form carries no source word".to_string(),
                        ));
                    };
                    if !tail.is_empty() {
                        return Ok(Applied::Unrecorded(
                            "VARSTR pair form carries bytes past its source word",
                        ));
                    }
                    if source.cast_signed() == -1 {
                        source = 0;
                    }
                    self.pairs.insert(slot, (0, source));
                    Ok(Applied::Handled)
                }
                2 => {
                    let Some((source, tail)) = split_word(rest) else {
                        return Err(LucaError::Invalid(
                            "VARSTR copy form carries no source slot".to_string(),
                        ));
                    };
                    if !tail.is_empty() {
                        return Ok(Applied::Unrecorded(
                            "VARSTR copy form carries bytes past its source slot",
                        ));
                    }
                    if let Some(pair) = self.pairs.get(&source).copied() {
                        self.pairs.insert(slot, pair);
                    } else {
                        self.pairs.remove(&slot);
                    }
                    Ok(Applied::Handled)
                }
                _ => Ok(Applied::Unrecorded(
                    "VARSTR domain-1 mode is not recorded",
                )),
            };
        }
        if !(0x0065..0x00c9).contains(&slot) {
            return Ok(Applied::Unrecorded(
                "VARSTR slot is outside the recorded domains",
            ));
        }
        match mode {
            1 => {
                let Some((text_bytes, tail)) = split_zero_terminated(rest) else {
                    return Ok(Applied::Unrecorded(
                        "VARSTR mode-1 text is not zero-terminated UTF-16",
                    ));
                };
                if !tail.is_empty() {
                    return Ok(Applied::Unrecorded(
                        "VARSTR carries bytes after the constant string",
                    ));
                }
                let text = decode_utf16(text_bytes)?;
                self.set_text(slot, [text, String::new(), String::new()])?;
                Ok(Applied::Handled)
            }
            2 => {
                let Some((source, tail)) = split_word(rest) else {
                    return Err(LucaError::Invalid(
                        "VARSTR mode-2 form carries no source slot".to_string(),
                    ));
                };
                if !tail.is_empty() {
                    return Ok(Applied::Unrecorded(
                        "VARSTR mode-2 form carries bytes past its source slot",
                    ));
                }
                let Some(text) = self
                    .string(source)
                    .and_then(|var| var.text(0))
                    .map(str::to_owned)
                else {
                    return Ok(Applied::Unrecorded(
                        "VARSTR mode-2 source slot is not present",
                    ));
                };
                self.set_text(slot, [text, String::new(), String::new()])?;
                Ok(Applied::Handled)
            }
            0 => {
                let Some((source, tail)) = split_word(rest) else {
                    return Err(LucaError::Invalid(
                        "VARSTR mode-0 form carries no source slot".to_string(),
                    ));
                };
                if !tail.is_empty() {
                    return Ok(Applied::Unrecorded(
                        "VARSTR mode-0 form carries bytes past its source slot",
                    ));
                }
                if !(0x00c9..0x00c9 + 10_000).contains(&source) {
                    return Ok(Applied::Unrecorded(
                        "VARSTR mode-0 source slot is outside the recorded range",
                    ));
                }
                let Some(text) = self
                    .string(source)
                    .and_then(|var| var.text(0))
                    .map(str::to_owned)
                else {
                    return Ok(Applied::Unrecorded(
                        "VARSTR mode-0 source slot is not present",
                    ));
                };
                self.set_text(slot, [text, String::new(), String::new()])?;
                Ok(Applied::Handled)
            }
            _ => Ok(Applied::Unrecorded(
                "VARSTR mode is not recorded",
            )),
        }
    }

    /// A `VARSTR_SET`: signed-i16-count label, `i16` slot (`0xc9..=0x27c0`)
    /// and three length-prefixed UTF-16 message bodies.
    fn varstr_set(&mut self, body: &[u8]) -> Result<Applied, LucaError> {
        let (_, id, texts) = super::tables::text_entry(body)?;
        self.set_text(id, texts)?;
        Ok(Applied::Handled)
    }

    /// B `VARSTR_ALLOC`: `i16` slot (`0x65..=0x27c0`) and, only when the slot
    /// is not allocated yet, an `i16` capacity.
    fn varstr_alloc_second(&mut self, body: &[u8]) -> Result<Applied, LucaError> {
        let Some((slot, rest)) = split_word(body) else {
            return Err(LucaError::Invalid(
                "VARSTR_ALLOC carries no slot word".to_string(),
            ));
        };
        if !(0x0065..0x00c9).contains(&slot) {
            return Ok(Applied::Unrecorded(
                "VARSTR_ALLOC slot is outside the recorded range",
            ));
        }
        let allocated = self
            .string(slot)
            .is_some_and(|var| var.capacity(0).is_some());
        if allocated {
            return Ok(Applied::Handled);
        }
        let length = if rest.is_empty() {
            0u16
        } else {
            let Some((length, tail)) = split_word(rest) else {
                return Err(LucaError::Invalid(
                    "VARSTR_ALLOC capacity word is truncated".to_string(),
                ));
            };
            if !tail.is_empty() {
                return Ok(Applied::Unrecorded(
                    "VARSTR_ALLOC carries bytes after the capacity word",
                ));
            }
            length.cast_signed().max(0) as u16
        };
        self.allocate_text(slot, 0, length)?;
        Ok(Applied::Handled)
    }

    /// A `VARSTR_ADD`: `i16 slot`, `i16 mode`; mode 1 appends three
    /// zero-terminated UTF-16 strings to the three text variants.
    fn varstr_add_first(&mut self, body: &[u8]) -> Result<Applied, LucaError> {
        let Some((slot, rest)) = split_word(body) else {
            return Err(LucaError::Invalid(
                "VARSTR_ADD carries no slot word".to_string(),
            ));
        };
        if !(0x0065..0x00c9).contains(&slot) {
            return Ok(Applied::Unrecorded(
                "VARSTR_ADD slot is outside the recorded range",
            ));
        }
        let Some((mode, mut rest)) = split_word(rest) else {
            return Err(LucaError::Invalid(
                "VARSTR_ADD carries no mode word".to_string(),
            ));
        };
        if mode == 0 {
            let mut texts: [String; TEXT_SLOTS] = Default::default();
            for (variant, text) in texts.iter_mut().enumerate() {
                let Some((selector, tail)) = split_word(rest) else {
                    return Err(LucaError::Invalid(
                        "VARSTR_ADD mode-0 form carries no selector".to_string(),
                    ));
                };
                rest = tail;
                let Some(value) = self.table_text_variant(selector, variant) else {
                    return Ok(Applied::Unrecorded(
                        "VARSTR_ADD mode-0 selector is not present in the string table",
                    ));
                };
                *text = value;
            }
            if !rest.is_empty() {
                return Ok(Applied::Unrecorded(
                    "VARSTR_ADD mode-0 carries bytes past its selectors",
                ));
            }
            for (variant, text) in texts.iter().enumerate() {
                self.append_text(slot, variant, text)?;
            }
            return Ok(Applied::Handled);
        }
        if mode == 2 {
            return Ok(Applied::Handled);
        }
        if mode != 1 {
            return Ok(Applied::Unrecorded(
                "A VARSTR_ADD mode is not the constant string form",
            ));
        }
        for variant in 0..TEXT_SLOTS {
            let Some((text_bytes, tail)) = split_zero_terminated(rest) else {
                return Ok(Applied::Unrecorded(
                    "A VARSTR_ADD constant is not zero-terminated UTF-16",
                ));
            };
            rest = tail;
            let text = decode_utf16(text_bytes)?;
            self.append_text(slot, variant, &text)?;
        }
        if !rest.is_empty() {
            return Ok(Applied::Unrecorded(
                "A VARSTR_ADD carries bytes after the constant strings",
            ));
        }
        Ok(Applied::Handled)
    }

    /// B `VARSTR_ADD`: `i16 slot`, `i16 mode` (1 = constant), then one
    /// zero-terminated UTF-16 string appended to text slot 0.
    fn varstr_add_second(&mut self, body: &[u8]) -> Result<Applied, LucaError> {
        let Some((slot, rest)) = split_word(body) else {
            return Err(LucaError::Invalid(
                "VARSTR_ADD carries no slot word".to_string(),
            ));
        };
        if !(0x0065..0x00c9).contains(&slot) {
            return Ok(Applied::Unrecorded(
                "VARSTR_ADD slot is outside the recorded range",
            ));
        }
        let Some((mode, rest)) = split_word(rest) else {
            return Err(LucaError::Invalid(
                "VARSTR_ADD carries no mode word".to_string(),
            ));
        };
        if mode == 0 {
            let Some((source, tail)) = split_word(rest) else {
                return Err(LucaError::Invalid(
                    "VARSTR_ADD mode-0 form carries no source slot".to_string(),
                ));
            };
            if !tail.is_empty() {
                return Ok(Applied::Unrecorded(
                    "VARSTR_ADD mode-0 form carries bytes past its source slot",
                ));
            }
            if !(0x00c9..0x00c9 + 10_000).contains(&source) {
                return Ok(Applied::Unrecorded(
                    "VARSTR_ADD mode-0 source slot is outside the recorded range",
                ));
            }
            let Some(text) = self
                .string(source)
                .and_then(|var| var.text(0))
                .map(str::to_owned)
            else {
                return Ok(Applied::Unrecorded(
                    "VARSTR_ADD mode-0 source slot is not present",
                ));
            };
            self.append_text(slot, 0, &text)?;
            return Ok(Applied::Handled);
        }
        if mode == 2 {
            let Some((source, tail)) = split_word(rest) else {
                return Err(LucaError::Invalid(
                    "VARSTR_ADD mode-2 form carries no source slot".to_string(),
                ));
            };
            if !tail.is_empty() {
                return Ok(Applied::Unrecorded(
                    "VARSTR_ADD mode-2 form carries bytes past its source slot",
                ));
            }
            let Some(text) = self
                .string(source)
                .and_then(|var| var.text(0))
                .map(str::to_owned)
            else {
                return Ok(Applied::Unrecorded(
                    "VARSTR_ADD mode-2 source slot is not present",
                ));
            };
            self.append_text(slot, 0, &text)?;
            return Ok(Applied::Handled);
        }
        if mode != 1 {
            return Ok(Applied::Unrecorded(
                "VARSTR_ADD mode is not the constant string form",
            ));
        }
        let Some((text_bytes, rest)) = split_zero_terminated(rest) else {
            return Ok(Applied::Unrecorded(
                "VARSTR_ADD constant is not zero-terminated UTF-16",
            ));
        };
        if !rest.is_empty() {
            return Ok(Applied::Unrecorded(
                "VARSTR_ADD carries bytes after the constant string",
            ));
        }
        let text = decode_utf16(text_bytes)?;
        self.append_text(slot, 0, &text)?;
        Ok(Applied::Handled)
    }

    fn varstr_alloc(&mut self, body: &[u8]) -> Result<Applied, LucaError> {
        if body.len() != 8 {
            return Ok(Applied::Unrecorded(
                "VARSTR_ALLOC carries more than three capacities",
            ));
        }
        let id = u16::from_le_bytes([body[0], body[1]]);
        if !(0x0065..0x00c9).contains(&id) {
            return Ok(Applied::Unrecorded(
                "VARSTR_ALLOC slot is outside the recorded range",
            ));
        }
        let capacities = [
            u16::from_le_bytes([body[2], body[3]]),
            u16::from_le_bytes([body[4], body[5]]),
            u16::from_le_bytes([body[6], body[7]]),
        ];
        self.allocate(id, capacities);
        Ok(Applied::Handled)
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
enum Operand<'a> {
    Constant(i32),
    Expression(&'a [u8]),
}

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

pub(super) fn split_word(bytes: &[u8]) -> Option<(u16, &[u8])> {
    let (head, tail) = bytes.split_at_checked(2)?;
    Some((u16::from_le_bytes([head[0], head[1]]), tail))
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
    /// The expression reads an engine function with no registered provider.
    Unresolved,
    /// The expression is not a closed arithmetic expression.
    Message(&'static str),
}

/// A recursive-descent parser for the recorded expression grammar: decimal
/// literals, `#`-prefixed variable numbers, parentheses, unary minus, the
/// arithmetic, bitwise, logical and comparison operators. Indexed reads use
/// the same consecutive variable slots as indexed writes. String tests use
/// the first script slot regardless of the UI language.
struct Expr<'a, 'state> {
    bytes: &'a [u8],
    pos: usize,
    state: &'state State,
    depth: u8,
    syntax_only: bool,
}

impl<'a, 'state> Expr<'a, 'state> {
    fn new(text: &'a str, state: &'state State) -> Self {
        Self {
            bytes: text.as_bytes(),
            pos: 0,
            state,
            depth: 0,
            syntax_only: false,
        }
    }

    fn parse(&mut self) -> Result<i32, ExprError> {
        let value = self.logical_or()?;
        self.skip_space();
        if self.pos != self.bytes.len() {
            return Err(ExprError::Message("trailing characters"));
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
                let saved = self.syntax_only;
                self.syntax_only |= value != 0;
                let right = self.logical_and()?;
                self.syntax_only = saved;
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
                let saved = self.syntax_only;
                self.syntax_only |= value == 0;
                let right = self.bit_or()?;
                self.syntax_only = saved;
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
                let right = self.factor()?;
                if !self.syntax_only {
                    value = value.checked_add(right).ok_or(ExprError::Message("overflow"))?;
                }
            } else if self.take(b"-") {
                let right = self.factor()?;
                if !self.syntax_only {
                    value = value.checked_sub(right).ok_or(ExprError::Message("overflow"))?;
                }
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
                let right = self.unary()?;
                if !self.syntax_only {
                    value = value.checked_mul(right).ok_or(ExprError::Message("overflow"))?;
                }
            } else if self.take(b"/") {
                let divisor = self.unary()?;
                if self.syntax_only {continue;}
                if divisor == 0 {
                    return Err(ExprError::Message("division by zero"));
                }
                value = value
                    .checked_div(divisor)
                    .ok_or(ExprError::Message("overflow"))?;
            } else if self.take(b"%") {
                let divisor = self.unary()?;
                if self.syntax_only {continue;}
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
        if self.depth >= 64 {
            return Err(ExprError::Message("expression nesting limit"));
        }
        self.depth += 1;
        let result = self.unary_inner();
        self.depth -= 1;
        result
    }

    fn unary_inner(&mut self) -> Result<i32, ExprError> {
        self.skip_space();
        if self.take(b"-") {
            let value = self.unary()?;
            if self.syntax_only {return Ok(0);}
            return value.checked_neg().ok_or(ExprError::Message("overflow"));
        }
        if self.take(b"+") {
            return self.unary();
        }
        if self.take(b"!") {
            return self.unary().map(|n| i32::from(n == 0));
        }
        self.atom()
    }

    /// The registry includes UTF-8 names, dotted names and bare zero-argument
    /// accessors. Parse nested arguments through the normal expression grammar.
    fn call(&mut self) -> Result<(&'a str, Vec<i32>), ExprError> {
        if !self.take(b"@") { return Err(ExprError::Message("expected a native call")); }
        let begin = self.pos;
        while self.peek().is_some_and(|b| b.is_ascii_alphanumeric()
            || matches!(b, b'_' | b'.') || b >= 0x80)
        {
            self.pos += 1;
        }
        if self.pos == begin { return Err(ExprError::Message("empty native name")); }
        let name = std::str::from_utf8(&self.bytes[begin..self.pos])
            .map_err(|_| ExprError::Message("invalid native function name"))?;
        let mut args = Vec::new();
        self.skip_space();
        if self.take(b"(") {
            self.skip_space();
            if !self.take(b")") {
                loop {
                    args.push(self.logical_or()?);
                    self.skip_space();
                    if self.take(b")") { break; }
                    if !self.take(b",") { return Err(ExprError::Message("missing native argument delimiter")); }
                }
            }
        }
        Ok((name, args))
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
                    let subscript = self.logical_or()?;
                    self.skip_space();
                    if !self.take(b"]") {
                        return Err(ExprError::Message("missing closing bracket"));
                    }
                    if self.syntax_only {return Ok(0);}
                    let index = i32::from(id).checked_add(subscript)
                        .and_then(|id| u16::try_from(id).ok())
                        .ok_or(ExprError::Message("indexed variable outside 16-bit range"))?;
                    Ok(self.state.int(index))
                } else {
                    Ok(self.state.int(id))
                }
            }
            Some(b'$') => {
                self.pos += 1;
                let id = u16::try_from(self.number()?)
                    .map_err(|_| ExprError::Message("string variable above 65535"))?;
                self.skip_space();
                let equal = self.take(b"==");
                if !equal && !self.take(b"!=") {
                    return Err(ExprError::Message("string variable without a comparison"));
                }
                self.skip_space();
                let literal = self.string_literal()?;
                Ok(i32::from((self.state.text(id, 0).unwrap_or("") == literal) == equal))
            }
            Some(byte) if byte.is_ascii_digit() => self.number(),
            Some(b'@') => {
                let (name, args) = self.call()?;
                if self.syntax_only {return Ok(0);}
                self.state.tables.extension
                    .and_then(|ext| ext.query(self.state, name, &args))
                    .ok_or(ExprError::Unresolved)
            }
            Some(_) => Err(ExprError::Message("unsupported token")),
            None => Err(ExprError::Message("expression ends before a value")),
        }
    }

    /// Consume a double-quoted string literal, validating its terminator.
    fn string_literal(&mut self) -> Result<String, ExprError> {
        if !self.take(b"\"") {
            return Err(ExprError::Message("expected a string literal"));
        }
        let mut bytes = Vec::new();
        while let Some(ch) = self.peek() {
            self.pos += 1;
            match ch {
                b'\\' => {
                    let escaped = self.peek().ok_or(ExprError::Message("missing escape"))?;
                    self.pos += 1;
                    bytes.push(match escaped {
                        b'n' => b'\n',
                        b'r' => b'\r',
                        b't' => b'\t',
                        other => other,
                    });
                }
                b'"' => {
                    return String::from_utf8(bytes).map_err(|_| ExprError::Message("invalid UTF-8"));
                }
                byte => bytes.push(byte),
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

    fn variable_op(state: &mut State, op: &str, body: &[u8]) -> Result<Applied, LucaError> {
        let instruction = decode(&[Instr::new(opcode_named(op), 0, body.to_vec())]);
        state.apply(&instruction[0])
    }

    #[test]
    fn compact_assignments_accept_signed_constants_and_unpadded_expressions() {
        let mut state = State::new();
        for (op, value, expected) in [("EQU", -3i16, -3), ("ADD", 8, 5), ("SUB", 2, 3)] {
            let mut body = vec![42, 0, 0xfe, 0x7f];
            body.extend(value.to_le_bytes());
            assert_eq!(variable_op(&mut state, op, &body).unwrap(), Applied::Handled);
            assert_eq!(state.int(42), expected);
        }
        let mut expr = vec![44, 0, 0xfb, 0xff];
        expr.extend(b"#42+5\0");
        assert_eq!(variable_op(&mut state, "EQU", &expr).unwrap(), Applied::Handled);
        assert_eq!(state.int(44), 8);
        expr.push(0);
        assert!(variable_op(&mut state, "EQU", &expr).is_err());
        assert!(variable_op(&mut state, "ADD", &[42, 0, 0xfe, 0x7f]).is_err());
        assert_eq!(state.int(42), 3);
    }

    #[test]
    fn indexed_reads_and_literal_tests_follow_script_values() {
        let mut state = State::new();
        state.set_int(1, 3);
        state.set_int(43, 9);
        state.set_text(105, ["八月".into(), "August".into(), "8月".into()]).unwrap();
        assert_eq!(state.evaluate(b"#40[#1] == 9").unwrap(), Some(1));
        assert_eq!(state.evaluate(b"#44[-1]").unwrap(), Some(9));
        assert!(state.evaluate(b"#65534[2]").is_err());
        assert!(state.evaluate(b"#1[-2]").is_err());
        assert!(state.evaluate(&[b'('; 128]).is_err());
        assert_eq!(state.evaluate(r#"($105=="八月")"#.as_bytes()).unwrap(), Some(1));
        assert_eq!(state.evaluate(br#"$105!="August""#).unwrap(), Some(1));
        assert_eq!(state.evaluate(br#"$105=="August""#).unwrap(), Some(0));
        assert!(state.evaluate(br#"$105=="unfinished"#).is_err());
    }

    #[test]
    fn logical_short_circuit_still_checks_syntax() {
        let state = State::new();
        assert_eq!(state.evaluate(b"1 || (@missing(#8) && 3/0)").unwrap(), Some(1));
        assert_eq!(state.evaluate(b"0 && @missing() || 3==3").unwrap(), Some(1));
        assert_eq!(state.evaluate(b"0 && (#65535[2] + 1) || 0").unwrap(), Some(0));
        assert_eq!(state.evaluate(b"0 || @missing()").unwrap(), None);
        assert!(state.evaluate(b"1 || @missing(2, )").is_err());
        assert!(state.evaluate(b"1 && 3/0").is_err());
    }

    #[test]
    fn native_calls_bind_names_handle_nested_arguments_and_isolate_mutations() {
        let mut state = State::new();
        let mut declarations = ScriptTables::default();
        let mut data = Vec::new();
        for (i,name) in ["game_place", "player_id[0]", "player_id[1]",
            "player_id[2]", "player_id[3]", "battle_character_record_win_count[0]"]
            .into_iter().enumerate() {
            data.extend_from_slice(&(i as u16+10).to_le_bytes());
            data.extend_from_slice(name.as_bytes());
            data.push(0);
        }
        declarations.bind_extension(crate::extensions::Extension::Island, &data).unwrap();
        state.bind_tables(Arc::new(declarations));
        state.set_int(15, 4);
        assert_eq!(state.evaluate("(@勝利回数(1)==4)".as_bytes()).unwrap(),Some(1));
        assert_eq!(state.evaluate("(@勝利回数(2)==4)".as_bytes()).unwrap(),None);
        let set=b"@set_RB_table_tennis_player_id(1, 0, #15 + 1)";
        assert_eq!(state.evaluate(set).unwrap(), None);
        assert_eq!(state.assignment_expression(set).unwrap(), Some(5));
        assert_eq!(state.assignment_expression(
            b"@set_RB_table_tennis_game_place(@get_RB_table_tennis_player_id(1,0))"
        ).unwrap(), Some(5));
        assert_eq!(state.evaluate(b"@get_RB_table_tennis_game_place==5").unwrap(),Some(1));
        assert_eq!(state.evaluate(b"@get_RB_table_tennis_game_place()").unwrap(),Some(5));
        assert!(state.assignment_expression(b"@set_RB_table_tennis_game_place(3,").is_err());
        assert_eq!(state.int(10),5);
    }

    #[test]
    fn random_expressions_evaluate_both_bounds_and_resume_from_save() {
        let mut state = State::with_seed(789);
        state.set_int(41, 12);
        state.set_int(42, 18);
        let saved = state.snapshot();
        let draw = state.assignment_expression(b"@math.rand(#41,#42-1)").unwrap().unwrap();
        assert!((12..18).contains(&draw));
        assert_eq!(draw, State::from_snapshot(saved).random(12, 17).unwrap());
        assert!(state.assignment_expression(b"@math.rand(99,1)").is_err());
        assert!(state.assignment_expression(b"@math.rand(8)").is_err());
        assert_eq!(state.assignment_expression(b"@unregistered()").unwrap(), None);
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
            .with_behavior(crate::script::profile::ScriptBehavior {
                imagedload_skip: Some(8),
                wait_scan_low: Some((0x34, 0x6a)),
                wait_scan_extra_transparent: Vec::new(),
                extended_operands: true,
            })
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

        state.active_tasks.insert(1);
        let active = scan_wait_frame(&instructions, 0, &profile, &mut state);
        assert_eq!(active.scanned, 7);
        assert_eq!(active.barrier, Some(WaitScanBarrier::LogEnd));
        assert_eq!(active.task_id, Some(1));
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
        let no_skip = ScriptProfile::default();
        let mut generic = WaitScanState::default();
        let report = scan_wait_frame(&instructions, 0, &no_skip, &mut generic);
        assert_eq!(report.scanned, 1);
        assert_eq!(report.barrier, Some(WaitScanBarrier::ImageLoad));
        assert!(report.local_wait);

        let first = ScriptProfile::default().with_behavior(crate::script::profile::ScriptBehavior {
            imagedload_skip: Some(7),
            ..Default::default()
        });
        let mut first_state = WaitScanState::default();
        let report = scan_wait_frame(&instructions, 0, &first, &mut first_state);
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
        let profile = ScriptProfile::default().with_behavior(crate::script::profile::ScriptBehavior {
            wait_scan_low: Some((0x35, 0x6a)),
            ..Default::default()
        });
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
        assert_eq!(report.scanned, 3);
        assert_eq!(report.barrier, Some(WaitScanBarrier::LogEnd));
        assert!(report.local_wait);
        assert_eq!(state.wait_state, WAIT_STATE_BLOCKED);

        let single = decode(&[
            Instr::new(opcode_named("DRAW"), 0, Vec::new()),
            Instr::new(opcode_named("LOG_END"), 0, Vec::new()),
        ]);
        let mut state = WaitScanState::default();
        let report = scan_wait_frame(&single, 0, &profile, &mut state);
        assert_eq!(report.draw_wipe_pairs, 1);
        assert_eq!(report.barrier, Some(WaitScanBarrier::LogEnd));

        let gated = decode(&[
            Instr::new(opcode_named("DRAW"), 0, Vec::new()),
            Instr::new(opcode_named("IMAGELOAD"), 0, vec![0]),
            Instr::new(opcode_named("LOG_END"), 0, Vec::new()),
        ]);
        let mut state = WaitScanState {
            wait_state: WAIT_STATE_ADVANCE,
            ..WaitScanState::default()
        };
        let report = scan_wait_frame(&gated, 0, &profile, &mut state);
        assert!(report.wait_flag);
        assert_eq!(state.wait_state, WAIT_STATE_BLOCKED);
        assert_eq!(report.barrier, Some(WaitScanBarrier::ImageLoad));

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



