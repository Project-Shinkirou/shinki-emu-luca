//! Opcode table recorded from the reference instruction stream.
//!
//! Only the numbers whose name is established in the format fact base are
//! listed here; an unlisted number stays uninterpreted and prints as
//! `op<number>` so a misclassification cannot hide behind a plausible name.
//! Names, numbers and the observed `flag` values come from `tasks/LUCA-SPEC.md`
//! §4.2, §4.5 and `luca_probe opcodes`. §4.5 assigns the remaining numbers by
//! comparing a third-party table with the reference histogram; the assignment
//! never moves an instruction boundary, because a record is skipped by its own
//! length, so a wrong name only mislabels. No third-party code is copied.
//!
//! Parameter payloads are variable-length and their inner structure belongs to
//! the VM. What the table records is the branch layout verified by probing:
//! `GOTO`, `GOSUB` and `IFN` keep the target four bytes before the end of the
//! parameters, followed by a mode word that is zero for a byte offset in the
//! current script. `FARCALL` names its callee, so its target position is not
//! recorded.

/// Position of a branch target inside the parameter block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Jump {
    /// Bytes from the start of the target `u16` to the end of the parameters.
    pub from_end: u8,
    /// The final `u16` is a mode word: zero means the target is a byte offset
    /// in the current script, non-zero is resolved elsewhere.
    pub mode_word: bool,
}

impl Jump {
    /// The recorded `GOTO`/`IFN` form.
    pub const TAIL_WITH_MODE: Self = Self {
        from_end: 4,
        mode_word: true,
    };
}

/// One recorded opcode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpcodeEntry {
    pub opcode: u8,
    pub name: &'static str,
    /// `flag` values observed in the reference scripts; bit `n` is set for
    /// flag `n`. Zero means the opcode never occurs in the reference, so its
    /// flag forms are unobserved.
    pub flags: u16,
    /// Verified branch layout, if the opcode branches in this script.
    pub jump: Option<Jump>,
    /// Suspends the script until the host clock advances.
    pub blocks: bool,
}

const fn plain(opcode: u8, name: &'static str, flags: u16) -> OpcodeEntry {
    OpcodeEntry {
        opcode,
        name,
        flags,
        jump: None,
        blocks: false,
    }
}

/// Entries read from the reference engine's own mnemonic table.
///
/// The shipped engine keeps its executable mnemonics in a read-only name table
/// and a pointer array that indexes it by opcode number, so the numbering below
/// is the engine's, not an inference. Every number the fact base had already
/// pinned agrees with it, including `END` = 25 and `MESSAGE` = 36. The three
/// non-executable tail names (`MANPU`, `SCENARIO`, `UNKNOWN`) are deliberately
/// absent: they are sentinels next to the table, not opcode entries.
///
/// The flag masks are the values `luca_probe opcodes` observed; a zero mask
/// means the reference scripts never execute that opcode, so its flag forms are
/// unknown. `blocks` marks names that state a wait, which the VM task confirms
/// against the host clock.
pub const DEFAULT: &[OpcodeEntry] = &[
    plain(0, "EQU", 0b0011),
    plain(1, "EQUN", 0b0011),
    plain(2, "EQUV", 0),
    plain(3, "ADD", 0b0011),
    plain(4, "SUB", 0b0010),
    plain(5, "MUL", 0),
    // The single record carrying this number sits in an image package and its
    // flag is unlike every other opcode; it is a substring of a longer entry
    // that happens to close, so no flag form is recorded.
    plain(6, "DIV", 0),
    plain(7, "MOD", 0),
    plain(8, "AND", 0),
    plain(9, "OR", 0),
    plain(10, "RANDOM", 0),
    plain(11, "VARSTR", 0b0011),
    plain(12, "VARSTR_ADD", 0),
    plain(13, "SET", 0),
    plain(14, "FLAGCLR", 0),
    OpcodeEntry {
        opcode: 15,
        name: "GOTO",
        flags: 0b0011,
        jump: Some(Jump::TAIL_WITH_MODE),
        blocks: false,
    },
    plain(16, "ONGOTO", 0),
    OpcodeEntry {
        opcode: 17,
        name: "GOSUB",
        flags: 0b0011,
        jump: Some(Jump::TAIL_WITH_MODE),
        blocks: false,
    },
    plain(18, "IFY", 0b0011),
    OpcodeEntry {
        opcode: 19,
        name: "IFN",
        flags: 0b0011,
        jump: Some(Jump::TAIL_WITH_MODE),
        blocks: false,
    },
    plain(20, "RETURN", 0),
    plain(21, "JUMP", 0b0010),
    plain(22, "FARCALL", 0b0011),
    plain(23, "FARRETURN", 0b0011),
    plain(24, "JUMPPOINT", 0),
    plain(25, "END", 0b1011),
    // The engine spells this name with the transposed letters; the recorded
    // spelling is kept so diagnostics match its own traces.
    plain(26, "STARTUP_BETGIN", 0b0001),
    plain(27, "STARTUP_END", 0b0001),
    plain(28, "TASKSCRVAR", 0),
    plain(29, "VARSTR_SET", 0b0010),
    plain(30, "VARSTR_ALLOC", 0b0010),
    plain(31, "ARFLAGSET", 0b0010),
    plain(32, "COLORBG_SET", 0),
    plain(33, "SPLINE_SET", 0),
    plain(34, "SHAKELIST_SET", 0b0010),
    plain(35, "SCISSOR_TRIANGLELIST_SET", 0b0010),
    plain(36, "MESSAGE", 0b1000),
    plain(37, "MESSAGE_CLEAR", 0b0011),
    OpcodeEntry {
        opcode: 38,
        name: "MESSAGE_WAIT",
        flags: 0b0011,
        jump: None,
        blocks: true,
    },
    plain(39, "MESSAGE_AR_SET", 0),
    plain(40, "SELECT", 0b0010),
    plain(41, "CLOSE_WINDOW", 0b0011),
    plain(42, "FADE_WINDOW", 0),
    plain(43, "LOG_BEGIN", 0b1000),
    plain(44, "LOG_BREAK", 0),
    plain(45, "LOG_END", 0b0011),
    plain(46, "VOICE", 0b0010),
    plain(47, "VOICE_STOP", 0),
    OpcodeEntry {
        opcode: 48,
        name: "WAIT_COUNT",
        flags: 0b0010,
        jump: None,
        blocks: true,
    },
    OpcodeEntry {
        opcode: 49,
        name: "WAIT_TIME",
        flags: 0,
        jump: None,
        blocks: true,
    },
    OpcodeEntry {
        opcode: 50,
        name: "WAIT_TEXTFEED",
        flags: 0b0001,
        jump: None,
        blocks: true,
    },
    OpcodeEntry {
        opcode: 51,
        name: "COUNTER_WAIT",
        flags: 0,
        jump: None,
        blocks: true,
    },
    plain(52, "FFSTOP", 0b0011),
    plain(53, "INIT", 0b0011),
    plain(54, "STOP", 0b0011),
    plain(55, "IMAGELOAD", 0b0011),
    plain(56, "IMAGEUPDATE", 0b0011),
    plain(57, "ARC", 0),
    plain(58, "MOVE", 0b0011),
    plain(59, "MOVE_SKIP", 0),
    plain(60, "ROT", 0b0001),
    plain(61, "PEND", 0),
    plain(62, "FADE", 0b0011),
    plain(63, "SCALE", 0b0011),
    plain(64, "SHAKE", 0),
    plain(65, "SHAKELIST", 0b0001),
    plain(66, "BASE", 0),
    plain(67, "MCMOVE", 0),
    plain(68, "MCARC", 0),
    plain(69, "MCROT", 0),
    plain(70, "MCSHAKE", 0b0010),
    plain(71, "MCFADE", 0),
    OpcodeEntry {
        opcode: 72,
        name: "WAIT",
        flags: 0b0011,
        jump: None,
        blocks: true,
    },
    OpcodeEntry {
        opcode: 73,
        name: "WAIT_BSKIP",
        flags: 0,
        jump: None,
        blocks: true,
    },
    plain(74, "DRAW", 0b0011),
    plain(75, "WIPE", 0b0011),
    plain(76, "FRAMEON", 0),
    plain(77, "FRAMEOFF", 0),
    plain(78, "FW", 0),
    plain(79, "SCISSOR", 0b0001),
    plain(80, "DELAY", 0),
    plain(81, "RASTER", 0),
    plain(82, "TONE", 0),
    plain(83, "SCALECOSSIN", 0),
    plain(84, "BMODE", 0b0011),
    plain(85, "SIZE", 0),
    plain(86, "SPLINE", 0),
    plain(87, "DISP", 0b0010),
    plain(88, "MASK", 0b0001),
    plain(89, "FACE", 0),
    plain(90, "SEPIA", 0b0011),
    plain(91, "SEPIA_COLOR", 0b0011),
    plain(92, "CUSTOMMOVE", 0b0011),
    plain(93, "SWAP", 0b0011),
    plain(94, "ADDCOLOR", 0b0001),
    plain(95, "SUBCOLOR", 0),
    plain(96, "SATURATION", 0b0001),
    plain(97, "CONTRAST", 0),
    plain(98, "PRIORITY", 0b0011),
    plain(99, "UVWH", 0),
    plain(100, "EVSCROLL", 0b0001),
    plain(101, "COLORLEVEL", 0b0010),
    plain(102, "NEGA", 0),
    plain(103, "TONECURVE", 0),
    plain(104, "SKIP_SCOPE_BEGIN", 0),
    plain(105, "SKIP_SCOPE_END", 0),
    plain(106, "QUAKE", 0b0011),
    plain(107, "BGM", 0b0011),
    OpcodeEntry {
        opcode: 108,
        name: "BGM_WAIT_START",
        flags: 0,
        jump: None,
        blocks: true,
    },
    OpcodeEntry {
        opcode: 109,
        name: "BGM_WAIT_FADE",
        flags: 0,
        jump: None,
        blocks: true,
    },
    plain(110, "BGM_PUSH", 0),
    plain(111, "BGM_POP", 0),
    plain(112, "BGM_ASYNC_FADE_STOP", 0),
    plain(113, "SE", 0b0011),
    plain(114, "SE_STOP", 0),
    OpcodeEntry {
        opcode: 115,
        name: "SE_WAIT",
        flags: 0b0010,
        jump: None,
        blocks: true,
    },
    OpcodeEntry {
        opcode: 116,
        name: "SE_WAIT_COUNT",
        flags: 0,
        jump: None,
        blocks: true,
    },
    OpcodeEntry {
        opcode: 117,
        name: "SE_WAIT_FADE",
        flags: 0,
        jump: None,
        blocks: true,
    },
    plain(118, "VOLUME", 0b0011),
    plain(119, "MOVIE", 0b1000),
    plain(120, "SETCGFLAG", 0b0011),
    plain(121, "EX", 0),
    plain(122, "TROPHY", 0b0010),
    plain(123, "SETBGMFLAG", 0b0011),
    plain(124, "TASK", 0b1011),
    plain(125, "PRINTF", 0b0010),
    plain(126, "DIALOG", 0b0010),
    plain(127, "VIB_PLAY", 0),
    plain(128, "VIB_FILE", 0),
    plain(129, "VIB_STOP", 0),
    plain(130, "CHAR_VOLUME", 0),
    plain(131, "SCENE_REPLAY_END", 0),
    plain(132, "SAVE_THUMBNAIL", 0),
    plain(133, "TEXTURE_PREFETCH", 0),
    plain(134, "CLOSE_PRELOAD_FILE", 0),
    plain(135, "CLEAR_UNDO_INFO", 0),
    plain(136, "BACKJUMP_LOG_RESTORE_POINT", 0),
];

/// Non-executable sentinel names stored beside the engine opcode table.
const OPCODE_TAIL_NAMES: [&str; 3] = ["MANPU", "SCENARIO", "UNKNOWN"];

/// Whether `name` is one of the non-executable sentinel tail names.
fn is_opcode_tail_name(name: &str) -> bool {
    OPCODE_TAIL_NAMES.contains(&name)
}

/// Name of an established opcode, or `None` for a number with no recorded
/// meaning.
pub fn name(opcode: u8) -> Option<&'static str> {
    entry(opcode).map(|recorded| recorded.name)
}

/// Recorded entry for `opcode`.
pub fn entry(opcode: u8) -> Option<&'static OpcodeEntry> {
    DEFAULT.iter().find(|recorded| recorded.opcode == opcode)
}

/// Semantics this core gives to an instruction, independent of the number the
/// active engine table assigns to its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Sem {
    Eq,
    Equn,
    NoOp,
    Set,
    Flagclr,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    And,
    Or,
    Random,
    VarStr,
    VarStrSet,
    VarStrAlloc,
    VarStrAdd,
    Goto,
    Ongoto,
    Gosub,
    Ify,
    Ifn,
    Return,
    Jump,
    Farcall,
    Farrreturn,
    End,
    StartupBegin,
    StartupEnd,
    MessageWait,
    MessageArSet,
    FadeWindow,
    WaitCount,
    WaitTime,
    WaitTextfeed,
    CounterWait,
    Ffstop,
    Wait,
    WaitBskip,
    BgmWaitStart,
    BgmWaitFade,
    SeWait,
    SeWaitCount,
    SeWaitFade,
    Task,
    Message,
    MessageClear,
    Select,
    CloseWindow,
    LogBegin,
    LogBreak,
    LogPause,
    LogEnd,
    Voice,
    VoiceStop,
    Bgm,
    BgmPush,
    BgmPop,
    BgmAsyncFadeStop,
    Se,
    SeStop,
    Volume,
    Arflagset,
    Init,
    Stop,
    SkipScopeBegin,
    SkipScopeEnd,
    Setcgflag,
    Setbgmflag,
    ImageLoad,
    ImageUpdate,
    Move,
    MoveSkip,
    Rot,
    Fade,
    Scale,
    Shake,
    ShakeList,
    McShake,
    Base,
    Disp,
    CustomMove,
    Wipe,
    Delay,
    Priority,
    Bmode,
    Mask,
    Nega,
    Sepia,
    SepiaColor,
    Saturation,
    Contrast,
    Uvwh,
    Colorlevel,
    Swap,
    Scissor,
    Tone,
    Tonecurve,
    Raster,
    ColorBgSet,
    AddColor,
    SubColor,
    Trophy,
    VibPlay,
    VibStop,
    SceneReplayEnd,
    SaveThumbnail,
    SplineSet,
    ShakelistSet,
    ScissorTriangleListSet,
    EvScroll,
    Quake,
    Movie,
    Ex,
    Draw,
    CharVolume,
    TaskScrVar,
    Dialog,
    Printf,
}

/// Map an engine mnemonic to the semantic slot this core handles. Names that
/// are not handled return `None`; the caller counts the record and advances.
pub fn semantic_from_name(name: &str) -> Option<Sem> {
    Some(match name {
        "EQU" => Sem::Eq,
        "EQUN" => Sem::Equn,
        "EQUV" => Sem::NoOp,
        "FRAMEON" => Sem::NoOp,
        "FRAMEOFF" => Sem::NoOp,
        "FW" => Sem::NoOp,
        "VIB_FILE" => Sem::NoOp,
        "BACKJUMP_LOG_RESTORE_POINT" => Sem::NoOp,
        "TEXTURE_PREFETCH" => Sem::NoOp,
        "CLOSE_PRELOAD_FILE" => Sem::NoOp,
        "CLEAR_UNDO_INFO" => Sem::NoOp,
        "ADD" => Sem::Add,
        "SUB" => Sem::Sub,
        "MUL" => Sem::Mul,
        "DIV" => Sem::Div,
        "MOD" => Sem::Mod,
        "AND" => Sem::And,
        "OR" => Sem::Or,
        "RANDOM" => Sem::Random,
        "VARSTR" => Sem::VarStr,
        "VARSTR_SET" => Sem::VarStrSet,
        "VARSTR_ALLOC" => Sem::VarStrAlloc,
        "VARSTR_ADD" => Sem::VarStrAdd,
        "SET" => Sem::Set,
        "FLAGCLR" => Sem::Flagclr,
        "GOTO" => Sem::Goto,
        "ONGOTO" => Sem::Ongoto,
        "GOSUB" => Sem::Gosub,
        "IFY" => Sem::Ify,
        "IFN" => Sem::Ifn,
        "RETURN" => Sem::Return,
        "JUMP" => Sem::Jump,
        "FARCALL" => Sem::Farcall,
        "FARRETURN" => Sem::Farrreturn,
        "END" => Sem::End,
        "STARTUP_BETGIN" => Sem::StartupBegin,
        "STARTUP_END" => Sem::StartupEnd,
        "MESSAGE_WAIT" => Sem::MessageWait,
        "MESSAGE_AR_SET" => Sem::MessageArSet,
        "FADE_WINDOW" => Sem::FadeWindow,
        "WAIT_COUNT" => Sem::WaitCount,
        "WAIT_TIME" => Sem::WaitTime,
        "WAIT_TEXTFEED" => Sem::WaitTextfeed,
        "COUNTER_WAIT" => Sem::CounterWait,
        "FFSTOP" => Sem::Ffstop,
        "WAIT" => Sem::Wait,
        "WAIT_BSKIP" => Sem::WaitBskip,
        "BGM_WAIT_START" => Sem::BgmWaitStart,
        "BGM_WAIT_FADE" => Sem::BgmWaitFade,
        "SE_WAIT" => Sem::SeWait,
        "SE_WAIT_COUNT" => Sem::SeWaitCount,
        "SE_WAIT_FADE" => Sem::SeWaitFade,
        "TASK" => Sem::Task,
        "MESSAGE" => Sem::Message,
        "MESSAGE_CLEAR" => Sem::MessageClear,
        "SELECT" => Sem::Select,
        "CLOSE_WINDOW" => Sem::CloseWindow,
        "LOG_BEGIN" => Sem::LogBegin,
        "LOG_BREAK" => Sem::LogBreak,
        "LOG_PAUSE" => Sem::LogPause,
        "LOG_END" => Sem::LogEnd,
        "VOICE" => Sem::Voice,
        "VOICE_STOP" => Sem::VoiceStop,
        "BGM" => Sem::Bgm,
        "BGM_PUSH" => Sem::BgmPush,
        "BGM_POP" => Sem::BgmPop,
        "BGM_ASYNC_FADE_STOP" => Sem::BgmAsyncFadeStop,
        "SE" => Sem::Se,
        "SE_STOP" => Sem::SeStop,
        "VOLUME" => Sem::Volume,
        "ARFLAGSET" => Sem::Arflagset,
        "INIT" => Sem::Init,
        "STOP" => Sem::Stop,
        "SKIP_SCOPE_BEGIN" => Sem::SkipScopeBegin,
        "SKIP_SCOPE_END" => Sem::SkipScopeEnd,
        "SETCGFLAG" => Sem::Setcgflag,
        "SETBGMFLAG" => Sem::Setbgmflag,
        "IMAGELOAD" => Sem::ImageLoad,
        "IMAGEUPDATE" => Sem::ImageUpdate,
        "MOVE" => Sem::Move,
        "MOVE_SKIP" => Sem::MoveSkip,
        "ROT" => Sem::Rot,
        "FADE" => Sem::Fade,
        "SCALE" => Sem::Scale,
        "SHAKE" => Sem::Shake,
        "SHAKELIST" => Sem::ShakeList,
        "MCSHAKE" => Sem::McShake,
        "BASE" => Sem::Base,
        "DISP" => Sem::Disp,
        "CUSTOMMOVE" => Sem::CustomMove,
        "WIPE" => Sem::Wipe,
        "DELAY" => Sem::Delay,
        "PRIORITY" => Sem::Priority,
        "BMODE" => Sem::Bmode,
        "MASK" => Sem::Mask,
        "NEGA" => Sem::Nega,
        "SEPIA" => Sem::Sepia,
        "SEPIA_COLOR" => Sem::SepiaColor,
        "SATURATION" => Sem::Saturation,
        "CONTRAST" => Sem::Contrast,
        "UVWH" => Sem::Uvwh,
        "COLORLEVEL" => Sem::Colorlevel,
        "SWAP" => Sem::Swap,
        "SCISSOR" => Sem::Scissor,
        "TONE" => Sem::Tone,
        "TONECURVE" => Sem::Tonecurve,
        "RASTER" => Sem::Raster,
        "COLORBG_SET" => Sem::ColorBgSet,
        "ADDCOLOR" => Sem::AddColor,
        "SUBCOLOR" => Sem::SubColor,
        "TROPHY" => Sem::Trophy,
        "VIB_PLAY" => Sem::VibPlay,
        "VIB_STOP" => Sem::VibStop,
        "SCENE_REPLAY_END" => Sem::SceneReplayEnd,
        "SAVE_THUMBNAIL" => Sem::SaveThumbnail,
        "SPLINE_SET" => Sem::SplineSet,
        "SHAKELIST_SET" => Sem::ShakelistSet,
        "SCISSOR_TRIANGLELIST_SET" => Sem::ScissorTriangleListSet,
        "EVSCROLL" => Sem::EvScroll,
        "QUAKE" => Sem::Quake,
        "MOVIE" => Sem::Movie,
        "EX" => Sem::Ex,
        "DRAW" => Sem::Draw,
        "CHAR_VOLUME" => Sem::CharVolume,
        "TASKSCRVAR" => Sem::TaskScrVar,
        "DIALOG" => Sem::Dialog,
        "PRINTF" => Sem::Printf,
        _ => return None,
    })
}

/// Result of looking a number up in a [`Table`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup<'a> {
    Known(&'a OpcodeEntry),
    Unknown(u8),
}

impl Lookup<'_> {
    pub fn name(&self) -> Option<&'static str> {
        match self {
            Self::Known(recorded) => Some(recorded.name),
            Self::Unknown(_) => None,
        }
    }
}

/// Branch metadata recorded for a mnemonic, when the format fact base pins it.
fn jump_for_name(name: &str) -> Option<Jump> {
    match name {
        "GOTO" | "GOSUB" | "IFN" => Some(Jump::TAIL_WITH_MODE),
        _ => None,
    }
}

/// Whether the recorded wait scan treats a mnemonic as host-blocking.
fn blocks_for_name(name: &str) -> bool {
    matches!(
        name,
        "MESSAGE_WAIT"
            | "WAIT_COUNT"
            | "WAIT_TIME"
            | "WAIT_TEXTFEED"
            | "COUNTER_WAIT"
            | "WAIT"
            | "WAIT_BSKIP"
            | "BGM_WAIT_START"
            | "BGM_WAIT_FADE"
            | "SE_WAIT"
            | "SE_WAIT_COUNT"
            | "SE_WAIT_FADE"
    )
}

/// A lookup table that an external engine profile can overlay on [`DEFAULT`].
///
/// The default table covers the reference scripts; a title that renumbers or
/// renames an opcode feeds its own entries through [`Table::overlay`] or its
/// engine name table through [`Table::from_names`] before the VM starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Table {
    entries: [Option<OpcodeEntry>; 256],
    names: [Option<String>; 256],
}

impl Default for Table {
    fn default() -> Self {
        Self::from_entries(DEFAULT.iter().copied())
    }
}

impl Table {
    pub fn from_entries(entries: impl IntoIterator<Item = OpcodeEntry>) -> Self {
        let mut table = Self {
            entries: [None; 256],
            names: std::array::from_fn(|_| None),
        };
        table.overlay(entries);
        table
    }

    /// Build a table from an engine's own ordered mnemonic list.
    ///
    /// Index in `names` is the opcode number; names past 255 are ignored by the
    /// one-byte opcode space. Entries carry only the name because the engine
    /// list has no per-entry flags; jump layout and blocking metadata are
    /// derived from the recorded mnemonic where the fact base pins it, and stay
    /// absent/false for every other name instead of being fabricated. The
    /// non-executable tail sentinels (`MANPU`, `SCENARIO`, `UNKNOWN`) are
    /// ignored.
    pub fn from_names(names: &[String]) -> Self {
        let mut table = Self {
            entries: [None; 256],
            names: std::array::from_fn(|_| None),
        };
        for (opcode, name) in names.iter().take(256).enumerate() {
            if is_opcode_tail_name(name) {
                continue;
            }
            table.names[opcode] = Some(name.clone());
        }
        table
    }

    /// Replace or add entries. A later entry for the same number wins, which is
    /// how a profile overrides the built-in recording.
    pub fn overlay(&mut self, entries: impl IntoIterator<Item = OpcodeEntry>) {
        for recorded in entries {
            let opcode = usize::from(recorded.opcode);
            self.entries[opcode] = Some(recorded);
            self.names[opcode] = None;
        }
    }

    pub fn get(&self, opcode: u8) -> Lookup<'_> {
        match self.entries[usize::from(opcode)].as_ref() {
            Some(recorded) => Lookup::Known(recorded),
            None => Lookup::Unknown(opcode),
        }
    }

    pub fn name(&self, opcode: u8) -> Option<&str> {
        if let Some(name) = self.names[usize::from(opcode)].as_deref() {
            return Some(name);
        }
        self.get(opcode).name()
    }

    /// Semantic slot of `opcode` under this table's mnemonic list.
    pub fn semantic(&self, opcode: u8) -> Option<Sem> {
        self.name(opcode).and_then(semantic_from_name)
    }

    pub fn is_blocking(&self, opcode: u8) -> bool {
        match self.get(opcode) {
            Lookup::Known(recorded) => recorded.blocks,
            Lookup::Unknown(_) => self.names[usize::from(opcode)]
                .as_deref()
                .is_some_and(blocks_for_name),
        }
    }

    pub fn jump(&self, opcode: u8) -> Option<Jump> {
        match self.get(opcode) {
            Lookup::Known(recorded) => recorded.jump,
            Lookup::Unknown(_) => self.names[usize::from(opcode)]
                .as_deref()
                .and_then(jump_for_name),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first twenty rows of the recorded histogram table, read left to
    /// right and top to bottom. A rename or a shifted number must fail here.
    const RECORDED_PREFIX: [(u8, &str); 20] = [
        (36, "MESSAGE"),
        (92, "CUSTOMMOVE"),
        (74, "DRAW"),
        (63, "SCALE"),
        (56, "IMAGEUPDATE"),
        (22, "FARCALL"),
        (55, "IMAGELOAD"),
        (23, "FARRETURN"),
        (72, "WAIT"),
        (100, "EVSCROLL"),
        (0, "EQU"),
        (106, "QUAKE"),
        (120, "SETCGFLAG"),
        (84, "BMODE"),
        (53, "INIT"),
        (90, "SEPIA"),
        (41, "CLOSE_WINDOW"),
        (11, "VARSTR"),
        (58, "MOVE"),
        (25, "END"),
    ];

    #[test]
    fn table_matches_recorded_prefix() {
        let table = Table::default();
        for (opcode, expected) in RECORDED_PREFIX {
            assert_eq!(table.name(opcode), Some(expected), "opcode {opcode}");
        }

        // The spelling in the fact base is kept verbatim.
        assert_eq!(table.name(26), Some("STARTUP_BETGIN"));
        assert_eq!(table.name(124), Some("TASK"));
        assert_eq!(name(36), Some("MESSAGE"));
    }

    #[test]
    fn unknown_opcode_is_reported() {
        let table = Table::default();
        assert_eq!(table.get(199), Lookup::Unknown(199));
        assert_eq!(table.get(233), Lookup::Unknown(233));
        assert_eq!(table.name(199), None);
        assert!(!table.is_blocking(199));
        assert_eq!(table.jump(199), None);
        assert_eq!(name(233), None);
    }

    #[test]
    fn branches_record_their_target() {
        let table = Table::default();
        for opcode in [15, 17, 19] {
            assert_eq!(
                table.jump(opcode),
                Some(Jump::TAIL_WITH_MODE),
                "opcode {opcode}"
            );
        }
        assert_eq!(table.jump(36), None, "MESSAGE does not branch here");
        assert_eq!(table.jump(22), None, "FARCALL names its callee");
        assert!(table.is_blocking(72), "WAIT");
        assert!(table.is_blocking(38), "MESSAGE_WAIT");
        assert!(table.is_blocking(115), "SE_WAIT");
        assert!(!table.is_blocking(124), "TASK launches work, it does not wait");
        assert!(!table.is_blocking(36));
    }

    /// Numbers whose name was settled by an occurrence count that the reference
    /// histogram records. A shift in any of them would break this table, and a
    /// shift in the numbering is exactly the failure a name table invites.
    #[test]
    fn counts_pin_the_second_half_of_the_table() {
        let table = Table::default();
        const PINNED: [(u8, &str); 13] = [
            (17, "GOSUB"),
            (18, "IFY"),
            (21, "JUMP"),
            (37, "MESSAGE_CLEAR"),
            (40, "SELECT"),
            (46, "VOICE"),
            (52, "FFSTOP"),
            (54, "STOP"),
            (60, "ROT"),
            (75, "WIPE"),
            (79, "SCISSOR"),
            (91, "SEPIA_COLOR"),
            (118, "VOLUME"),
        ];
        for (opcode, expected) in PINNED {
            assert_eq!(table.name(opcode), Some(expected), "opcode {opcode}");
        }

        // Every one of these names occurs exactly once in the histogram, so a
        // neighbouring number cannot carry the same name.
        assert_eq!(table.name(88), Some("MASK"));
        assert_eq!(table.name(93), Some("SWAP"));
        assert_eq!(table.name(98), Some("PRIORITY"));
        assert_eq!(table.name(119), Some("MOVIE"));
        assert_eq!(table.name(123), Some("SETBGMFLAG"));
    }

    #[test]
    fn defaults_are_sorted_and_unique() {
        assert!(DEFAULT
            .windows(2)
            .all(|pair| pair[0].opcode < pair[1].opcode));
        for recorded in DEFAULT {
            assert!(!recorded.name.is_empty());
            assert!(
                recorded.flags & !0b1011 == 0,
                "op{} records a flag value the reference never uses",
                recorded.opcode
            );
        }

        // The executable table holds exactly this many entries, from EQU at 0
        // through BACKJUMP_LOG_RESTORE_POINT at 136; a shorter table would mean
        // a name was dropped and every number after it shifted. The three
        // non-executable tail names are not entries.
        assert_eq!(DEFAULT.len(), 137);
        assert_eq!(DEFAULT[0].name, "EQU");
        assert_eq!(DEFAULT[DEFAULT.len() - 1].name, "BACKJUMP_LOG_RESTORE_POINT");
        for tail in ["MANPU", "SCENARIO", "UNKNOWN"] {
            assert!(
                DEFAULT.iter().all(|entry| entry.name != tail),
                "tail sentinel {tail} must not be executable"
            );
        }

        // Only the numbers the reference actually executes carry a flag mask.
        let executed = DEFAULT.iter().filter(|entry| entry.flags != 0).count();
        assert_eq!(executed, 69);

        let names: std::collections::BTreeSet<_> =
            DEFAULT.iter().map(|entry| entry.name).collect();
        assert_eq!(names.len(), DEFAULT.len(), "names must not repeat");
    }

    #[test]
    fn flow_and_audio_semantics_cover_recorded_names() {
        const SEMANTICS: [(&str, Sem); 5] = [
            ("EX", Sem::Ex),
            ("DRAW", Sem::Draw),
            ("CHAR_VOLUME", Sem::CharVolume),
            ("DIALOG", Sem::Dialog),
            ("PRINTF", Sem::Printf),
        ];
        for (name, expected) in SEMANTICS {
            assert!(
                DEFAULT.iter().any(|entry| entry.name == name),
                "{name} must be in the recorded executable table"
            );
            assert_eq!(semantic_from_name(name), Some(expected), "{name}");
        }
        assert_eq!(semantic_from_name("MANPU"), None);
        assert_eq!(semantic_from_name("SCENARIO"), None);
        assert_eq!(semantic_from_name("UNKNOWN"), None);
    }

    #[test]
    fn profile_names_derive_metadata_and_ignore_tail_sentinels() {
        let mut names: Vec<String> = DEFAULT
            .iter()
            .map(|entry| entry.name.to_owned())
            .collect();
        let main_len = names.len();
        names.extend(["MANPU", "SCENARIO", "UNKNOWN"].map(str::to_owned));
        let table = Table::from_names(&names);

        for entry in DEFAULT {
            assert_eq!(table.name(entry.opcode), Some(entry.name));
            assert_eq!(table.jump(entry.opcode), entry.jump, "jump {}", entry.name);
            assert_eq!(
                table.is_blocking(entry.opcode),
                entry.blocks,
                "blocks {}",
                entry.name
            );
        }
        for offset in 0..3 {
            let opcode = u8::try_from(main_len + offset).expect("tail fits opcode space");
            assert_eq!(table.name(opcode), None, "tail opcode {opcode}");
            assert_eq!(table.jump(opcode), None);
            assert!(!table.is_blocking(opcode));
        }
    }

    #[test]
    fn an_external_profile_overrides_the_recording() {
        let mut table = Table::default();
        table.overlay([OpcodeEntry {
            opcode: 36,
            name: "MESSAGE_LOCAL",
            flags: 0b0001,
            jump: None,
            blocks: false,
        }]);

        assert_eq!(table.name(36), Some("MESSAGE_LOCAL"));
        assert_eq!(table.name(74), Some("DRAW"), "other entries are kept");
        assert_eq!(
            Table::from_entries(DEFAULT.iter().copied()).name(36),
            Some("MESSAGE"),
            "a fresh table keeps the recording"
        );
    }
}
