//! Session pump: input queue, host-clock stepping, CPU frame publication.
//!
//! The ABI lifecycle in `native` owns the session registry; a [`Session`]
//! holds the per-session epochs, the advertised CPU surface and the
//! cancellation flag that concurrent `cancel` calls publish. Ordinary calls
//! are serialized by the host and reach the pump behind a lock.
//!
//! Time comes only from the injected [`Clock`]. The pump never sleeps or
//! reads elapsed real time unless the default monotonic clock is in use; each
//! [`Session::frame`] poll checks the clock, samples the scene at the 60 Hz
//! host grid and publishes a new generation when a tick is due. Published
//! pixels are immutable and shared with the host through a CPU lease, so
//! releasing a lease never touches session state and stays valid after close.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use shinki_emu_abi as abi;
use shinki_emu_sdk::native::{NativeFailure, lease_cpu};

use crate::audio::mixer::LoopPoint;
use crate::audio::output::{AudioCommand, AudioDevice, AudioOutput, SourceFactory};
use crate::config::GlobalConfig;
use crate::cz::Image;
use crate::discovery::{BootFailure, BootScript, discover_boot_script};
use crate::error::LucaError;
use crate::exe::EngineProfile;
use crate::mvt::{MvtDecoder, MvtFrame, MvtLoop};
use crate::oracle::{parity, trace};
use crate::profile::ResourceIndex;
use crate::save::Directories;
use crate::save::format::SlotCoreState;
use crate::save::manager::SaveDataManager;
use crate::save::native::{
    self as native_save, NativeBodyState, NativeScriptPosition, NativeSlotImport, NativeVariant,
};
use crate::save::system::SystemDataStore;
use crate::scene::canvas::{self, Canvas, RenderStats, TextureSource};
use crate::scene::capture::{FRAMES_PER_SECOND, frame_micros};
use crate::scene::layer::{LayerId, Scene};
use crate::scene::{ImageInfo, ImageRole};
use crate::script::profile::ScriptProfile;
use crate::task::{
    EngineTaskTicks, TASK_TABLE_ENTRY, TaskRegistry, TaskTable,
};
use crate::text::layout::{self, Layout, TextFeed};
use crate::text::render::FontFace;
use crate::text::select::{SelectAction, SelectMenu, SelectOutcome};
use crate::ui::backlog::{BacklogEntry, BacklogKind, BacklogLayout, BacklogPlan};
use crate::ui::boot_logo::{BootLogoPlayer, BootStepOutcome, ticks_to_micros};
use crate::ui::gallery::{
    self, GalleryMode, GalleryOutcome, GalleryPlan, GalleryState, GalleryVisuals,
};
use crate::ui::hud::{HudAction, HudButtonState, HudControlPlan, HudLayout};
use crate::ui::message_win::{MessageWindowLayout, MessageWindowPlan};
use crate::ui::options::{OptionsOutcome, OptionsPlan, OptionsState};
use crate::ui::save_load::{
    AutosaveIndicator, SaveConfirmKind, SaveLoadAction, SaveLoadMode, SaveLoadOutcome,
    SaveLoadPlan, SaveLoadState, SaveSlotView,
};
use crate::ui::select::{SelectLayout, SelectPlan};
use crate::ui::system_menu::{
    LanguageListOutcome, LanguageListState, SystemMenuAction, SystemMenuConfirmKind,
    SystemMenuOutcome, SystemMenuPlan, SystemMenuState,
};
use crate::ui::title::TitleMenuAction;
use crate::ui::voice_music::{
    self, AudioArchivePlan, MusicPlayerOutcome, MusicPlayerState, MusicTaskKind,
    VoiceCollectionOutcome, VoiceCollectionState,
};
use crate::ui::{self, TitleScreen, UiDiagnostics, UiPack};
use crate::vm::audio::{AudioCommand as VmAudioCommand, Volume};
use crate::vm::exec::{Clock, StepOutcome, Vm};
use crate::vm::flag::ControlEvent;
use crate::vm::message::{Event, EventKind};
use crate::vm::state::{State, StringVarSnapshot};

/// Initial context epoch reported by every new session.
pub const CONTEXT_EPOCH: u64 = 1;
/// Output epoch of the fixed session raster.
pub const OUTPUT_EPOCH: u64 = 1;
/// Largest number of events accepted by one `input` call.
pub const MAX_INPUT_EVENTS: usize = 256;
/// Largest number of ordered events retained by one session.
pub const INPUT_QUEUE_CAPACITY: usize = 4096;
/// Largest physical key name accepted from the host.
const PHYSICAL_KEY_LIMIT: usize = 128;
/// Largest logical key or committed text accepted from the host.
const LOGICAL_KEY_LIMIT: usize = 32_768;
/// Seed of the session VM variable state.
const VM_SEED: u64 = 1;
/// Records the VM may execute while publishing one frame.
const VM_BUDGET_PER_FRAME: usize = 512;

/// Owned copy of the window facts carried by an input event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueuedWindow {
    pub drawable_width: u32,
    pub drawable_height: u32,
    pub focused: bool,
    pub suspended: bool,
}

/// Owned copy of one host input event.
///
/// The host keeps ownership of the memory behind the ABI pointers; the queue
/// stores its own copies so nothing borrows across calls.
#[derive(Clone, Debug, PartialEq)]
pub struct QueuedInput {
    pub kind: u32,
    pub pressed: bool,
    pub repeat: bool,
    pub button: u32,
    pub physical_key: String,
    pub logical_key: String,
    pub x: f64,
    pub y: f64,
    pub displayed: abi::FrameIdentity,
    pub window: QueuedWindow,
}

/// Which presentation stage the session pump is currently in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RuntimePhase {
    #[default]
    Idle,
    Boot,
    Title,
    Scenario,
}

impl RuntimePhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Boot => "boot",
            Self::Title => "title",
            Self::Scenario => "scenario",
        }
    }
}

/// What the presented interface is waiting for before the VM may continue.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RuntimeWait {
    #[default]
    None,
    Message,
    MessageWait,
    Select,
}

impl RuntimeWait {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Message => "message",
            Self::MessageWait => "message_wait",
            Self::Select => "select",
        }
    }
}

/// Broad classification of a VM error that stopped the scenario script.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeFailure {
    Expression,
    ReturnStackUnderflow,
    PastLastInstruction,
    Invalid,
    Io,
    EmptyEntry,
    NotFound,
    Unsupported,
}

impl RuntimeFailure {
    fn classify(error: &LucaError) -> Self {
        match error {
            LucaError::Invalid(message) if message.starts_with("expression ") => Self::Expression,
            LucaError::Invalid(message) if message == "return stack underflow" => {
                Self::ReturnStackUnderflow
            }
            LucaError::Invalid(message) if message.contains("ran past its last instruction") => {
                Self::PastLastInstruction
            }
            LucaError::Invalid(_) => Self::Invalid,
            LucaError::Io(_) => Self::Io,
            LucaError::EmptyEntry => Self::EmptyEntry,
            LucaError::NotFound => Self::NotFound,
            LucaError::Unsupported(_) => Self::Unsupported,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Expression => "expression",
            Self::ReturnStackUnderflow => "return_stack_underflow",
            Self::PastLastInstruction => "past_last_instruction",
            Self::Invalid => "invalid",
            Self::Io => "io",
            Self::EmptyEntry => "empty_entry",
            Self::NotFound => "not_found",
            Self::Unsupported => "unsupported",
        }
    }
}

/// What bounded VM steps returned while the scenario was running.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VmOutcomeCounts {
    pub ended: usize,
    pub budget_exhausted: usize,
    pub waiting: usize,
    pub last_wait_until_micros: Option<u64>,
    pub task_yields: BTreeMap<u16, usize>,
    pub fast_forward_stops: BTreeMap<u8, usize>,
    pub message_suspensions: usize,
    pub select_suspensions: usize,
    pub errors: usize,
    pub last_error: Option<RuntimeFailure>,
    pub last_error_opcode: Option<u8>,
}

impl VmOutcomeCounts {
    fn record(&mut self, outcome: StepOutcome) {
        match outcome {
            StepOutcome::Ended => self.ended += 1,
            StepOutcome::BudgetExhausted => self.budget_exhausted += 1,
            StepOutcome::Waiting { until_micros } => {
                self.waiting += 1;
                self.last_wait_until_micros = Some(until_micros);
            }
            StepOutcome::Task { id } => *self.task_yields.entry(id).or_insert(0) += 1,
            StepOutcome::FastForwardStop { value } => {
                *self.fast_forward_stops.entry(value).or_insert(0) += 1;
            }
            StepOutcome::Message => self.message_suspensions += 1,
            StepOutcome::Select => self.select_suspensions += 1,
        }
    }
}

/// Events emitted by the VM since the scenario started, counted by category.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RuntimeEvents {
    pub messages: usize,
    pub clears: usize,
    pub message_waits: usize,
    pub message_ar_sets: usize,
    pub fade_windows: usize,
    pub selects: usize,
    pub close_windows: usize,
    pub log_begin: usize,
    pub log_break: usize,
    pub log_end: usize,
    pub audio_bgm: usize,
    pub audio_se: usize,
    pub audio_voice: usize,
    pub audio_voice_stop: usize,
    pub audio_volume: usize,
    pub audio_other: usize,
    pub control_init: usize,
    pub control_stop: usize,
    pub control_skip_scope: usize,
    pub movies: usize,
}

impl RuntimeEvents {
    pub fn audio_total(&self) -> usize {
        self.audio_bgm
            + self.audio_se
            + self.audio_voice
            + self.audio_voice_stop
            + self.audio_volume
            + self.audio_other
    }
}

/// Read-only snapshot of what the session pump reached and left unsupported.
///
/// This is core-internal observability for diagnostics and tests; it is not an
/// ABI structure. It carries only categories, identifiers and counts, never
/// script text or resource paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeDiagnostics {
    pub phase: RuntimePhase,
    pub waiting: RuntimeWait,
    pub script_done: bool,
    pub records: usize,
    pub unrecorded: usize,
    pub unrecorded_by_opcode: BTreeMap<u8, usize>,
    pub unrecorded_reasons: BTreeMap<&'static str, usize>,
    pub unresolved_conditions: usize,
    pub unimplemented: BTreeMap<u8, usize>,
    pub outcomes: VmOutcomeCounts,
    pub events: RuntimeEvents,
    pub window_visible: bool,
    pub message_visible: bool,
    pub message_frame: Option<usize>,
    pub select_visible: bool,
    pub select_style: &'static str,
    pub select_items: usize,
    pub select_focus: usize,
    pub select_state_count: usize,
    pub audio_started: bool,
    pub render: Option<RenderStats>,
    pub title_items: usize,
    pub ui: Option<UiDiagnostics>,
    pub title_animation_frames: u64,
    pub title_movie_frames: u64,
    pub title_movie_unsupported: usize,
    pub title_audio_source: Option<&'static str>,
    pub title_menu_action: Option<String>,
    pub title_menu_actions: BTreeMap<String, usize>,
    pub title_unrouted: usize,
    pub title_pending_task: Option<String>,
    pub title_transition: Option<&'static str>,
    pub hud_visible: bool,
    pub hud_buttons: usize,
    pub hud_skin: &'static str,
    pub hud_action: Option<&'static str>,
    pub hud_panel: Option<&'static str>,
    pub hud_requests: BTreeMap<&'static str, usize>,
    pub hud_blocked: usize,
    pub reading_auto: bool,
    pub reading_skip: bool,
    pub skip_scope_depth: usize,
    pub auto_advances: usize,
    pub skip_advances: usize,
    pub skip_blocked: usize,
    pub voice_active: usize,
    pub voice_started: usize,
    pub voice_interrupted: usize,
    pub voice_dropped: usize,
    pub voice_stopped: usize,
    pub voice_missing: usize,
    pub backlog_open: bool,
    pub backlog_entries: usize,
    pub backlog_lines: usize,
    pub backlog_scroll: usize,
    pub backlog_pages: usize,
    pub backlog_page: usize,
    pub backlog_chapters: usize,
    pub backlog_replays: usize,
    pub backlog_voice: Option<u16>,
    pub options_open: bool,
    pub options_page: usize,
    pub options_pages: usize,
    pub options_focus: usize,
    pub options_items: usize,
    pub options_dirty: bool,
    pub options_applied: usize,
    pub options_cancelled: usize,
    pub options_restored_defaults: usize,
    pub save_ui_open: bool,
    pub save_ui_mode: Option<&'static str>,
    pub save_ui_page: usize,
    pub save_ui_pages: usize,
    pub save_ui_focus: usize,
    pub save_ui_slots: usize,
    pub save_ui_occupied: usize,
    pub save_ui_confirm: Option<&'static str>,
    pub save_ui_saved: usize,
    pub save_ui_native_writes: usize,
    pub save_ui_loaded: usize,
    pub save_ui_deleted: usize,
    pub save_ui_fallbacks: usize,
    pub save_ui_autosaves: usize,
    pub save_ui_cleared: usize,
    pub save_ui_missing: usize,
    pub save_ui_errors: usize,
    pub save_ui_load_rejected: usize,
    pub save_ui_restored: usize,
    pub save_ui_last_slot: Option<u32>,
    pub save_ui_loaded_slot: Option<u32>,
    pub save_ui_save_roots: usize,
    pub save_ui_native_roots: usize,
    pub save_ui_read_only_roots: usize,
    pub save_ui_read_only_slots: usize,
    pub save_ui_save_root_invalid: usize,
    pub autosave_active: bool,
    pub autosave_total: usize,
    pub save_ui_slot_hash: u64,
    pub gallery_open: bool,
    pub gallery_mode: Option<&'static str>,
    pub gallery_page: usize,
    pub gallery_pages: usize,
    pub gallery_focus: usize,
    pub gallery_scroll_row: usize,
    pub gallery_zoom: u32,
    pub gallery_item: Option<usize>,
    pub gallery_member: usize,
    pub gallery_items: usize,
    pub gallery_unlocked: usize,
    pub gallery_locked: usize,
    pub gallery_opened: usize,
    pub gallery_closed: usize,
    pub gallery_views: usize,
    pub gallery_locked_attempts: usize,
    pub gallery_switches: usize,
    pub gallery_zooms: usize,
    pub gallery_last_action: Option<&'static str>,
    pub voice_open: bool,
    pub voice_mode: Option<&'static str>,
    pub voice_character: Option<usize>,
    pub voice_voices: usize,
    pub voice_favorites: usize,
    pub voice_focus: usize,
    pub voice_playing: Option<u32>,
    pub voice_plays: usize,
    pub voice_stops: usize,
    pub voice_favorites_added: usize,
    pub voice_favorites_removed: usize,
    pub voice_saves: usize,
    pub music_open: bool,
    pub music_kind: Option<&'static str>,
    pub music_mode: Option<&'static str>,
    pub music_tracks: usize,
    pub music_favorites: usize,
    pub music_focus: usize,
    pub music_playing: Option<u32>,
    pub music_looping: bool,
    pub music_plays: usize,
    pub music_stops: usize,
    pub music_switches: usize,
    pub audio_ui_opened: usize,
    pub audio_ui_closed: usize,
    pub audio_ui_saves: usize,
    pub audio_ui_errors: usize,
    pub audio_ui_last_action: Option<&'static str>,
    pub system_menu_open: bool,
    pub system_menu_items: usize,
    pub system_menu_focus: usize,
    pub system_menu_confirm: Option<&'static str>,
    pub system_menu_opened: usize,
    pub system_menu_closed: usize,
    pub system_menu_routes: usize,
    pub system_menu_last_action: Option<&'static str>,
    pub system_menu_actions: BTreeMap<&'static str, usize>,
    pub system_menu_errors: usize,
    pub system_menu_quick_saves: usize,
    pub system_menu_quick_loads: usize,
    pub system_menu_clears: usize,
    pub system_menu_exits: usize,
    pub back_to_title: usize,
    pub language_list_open: bool,
    pub language_list_focus: usize,
    pub language_list_confirm: bool,
    pub language_list_languages: usize,
    pub language_current: String,
    pub language_indicator_visible: bool,
    pub language_switches: usize,
    pub manual_open: bool,
    pub manual_page: usize,
    pub manual_pages: usize,
    pub manual_opened: usize,
    pub title_movie_requests: usize,
    pub native_slots_imported: usize,
    pub native_slots_rejected: usize,
    pub native_slots_ignored: usize,
    pub native_slots_skipped: usize,
    pub native_reject_reasons: BTreeMap<&'static str, usize>,
    pub native_import_hash: u64,
    pub native_body_decoded: usize,
    pub native_body_verified_fields: usize,
    pub native_body_unknown_fields: usize,
    pub native_body_unknown_bytes: usize,
    pub native_body_state_hash: u64,
    pub task_active: Vec<u16>,
    pub task_started: usize,
    pub task_completed: usize,
    pub task_ticks: usize,
    pub task_registered: usize,
    pub task_unimplemented: BTreeMap<u16, usize>,
    pub task_unimplemented_total: usize,
    pub task_compat: BTreeMap<u16, usize>,
    pub task_compat_total: usize,
    /// Why boot discovery failed to select a script, when it did.
    pub boot_failure: Option<BootFailure>,
    pub resource_trace_requests: usize,
    pub resource_trace_fallbacks: usize,
    pub resource_trace_missing: usize,
    pub resource_trace_dropped: usize,
    pub resource_trace_digest: String,
    pub parity_violations: usize,
    pub parity_categories: BTreeMap<String, usize>,
    pub input_ignored: usize,
    pub input_debounced: usize,
}

/// Default host clock: monotonic elapsed time since session creation.
struct MonotonicClock {
    origin: Instant,
}

impl Clock for MonotonicClock {
    fn now_micros(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_micros()).unwrap_or(u64::MAX)
    }
}

/// Resolves no textures: used by sessions that have no resource index.
struct NoTextures;

impl TextureSource for NoTextures {
    fn resolve(&self, _image: u16) -> Option<Arc<Image>> {
        None
    }
}

/// Clock adapter that lets the VM share the pump's host clock.
struct SharedClock(Arc<dyn Clock + Send + Sync>);

impl Clock for SharedClock {
    fn now_micros(&self) -> u64 {
        self.0.now_micros()
    }
}

/// Texture source that resolves image words against the session resources.
struct IndexTextures<'a> {
    resources: &'a Mutex<ResourceIndex>,
}

impl TextureSource for IndexTextures<'_> {
    fn resolve(&self, image: u16) -> Option<Arc<Image>> {
        let index = self
            .resources
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        trace::with_purpose("background", || index.image_by_id(image))
    }
}

/// Resource root selected by `script_root`, or automatic discovery.
///
/// An explicit `script_root` is used as given (relative paths resolve below
/// the game root); an empty value selects `<game>/files` when it exists.
pub fn resource_root(script_root: &str, game_root: &Path) -> PathBuf {
    if !script_root.is_empty() {
        let path = Path::new(script_root);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            game_root.join(path)
        }
    } else {
        let files = game_root.join("files");
        if files.is_dir() {
            files
        } else {
            game_root.to_path_buf()
        }
    }
}

/// Locate and decode the scenario entry script below `root`.
pub fn boot_script(root: &Path) -> Option<BootScript> {
    let profile = ScriptProfile::from_env().unwrap_or_default();
    discover_boot_script(root, &profile).script
}

/// One immutable raster published to the host.
struct Published {
    generation: u64,
    timestamp_ns: u64,
    pixels: Arc<Vec<u8>>,
}

/// Largest 60 Hz tick whose `frame_micros` does not exceed `now_micros`.
fn due_tick(now_micros: u64) -> u64 {
    let numerator = (u128::from(now_micros) + 1) * u128::from(FRAMES_PER_SECOND);
    u64::try_from((numerator - 1) / 1_000_000).unwrap_or(u64::MAX)
}

/// What the running script is waiting for before it may continue.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PendingWait {
    #[default]
    None,
    Message,
    MessageWait,
    Select,
}

/// Topmost input-consuming overlay, in draw order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OverlaySurface {
    Language,
    Manual,
    SystemMenu,
    Music,
    Voice,
    Gallery,
    SaveLoad,
    Options,
}

/// One message line currently shown in the window.
struct MessageView {
    key: (u32, usize),
    was_seen: bool,
    seen_marked: bool,
    speaker: Option<String>,
    speaker_width: u32,
    layout: Layout,
    feed: TextFeed,
    window: MessageWindowLayout,
    voice_id: u16,
    texts: [String; 3],
}

/// Manual viewer navigation state; images load from the resource index.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ManualRuntime {
    page: usize,
    moves: usize,
    closes: usize,
}

/// Audio work queued by the interface for the session pump to resolve and
/// hand to the audio worker.
#[derive(Clone, Debug, PartialEq, Eq)]
enum AudioIntent {
    Bgm {
        word: u32,
        fade_frames: u64,
        looping: bool,
    },
    BgmStop,
    Se { channel: usize, word: u32 },
    Voice { voice_id: u16 },
    VoiceStop,
    StopAllSe,
    Volume(Volume),
}

/// Reading modes, read history and skip-scope nesting.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ReadingRuntime {
    auto: bool,
    skip: bool,
    skip_scope_depth: usize,
    auto_ready_at: Option<u64>,
    skip_ready_at: Option<u64>,
    seen: BTreeSet<(u32, usize)>,
    auto_advances: usize,
    skip_advances: usize,
    skip_blocked: usize,
}

/// Logical voice playback state used to apply the configured interruption
/// policy before audio bytes are resolved.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct VoiceRuntime {
    active: usize,
    current_id: Option<u16>,
    started: usize,
    interrupted: usize,
    dropped: usize,
    stopped: usize,
    missing: usize,
}

/// Clock-driven opacity transition of the message window.
#[derive(Clone, Copy, Debug)]
struct WindowFade {
    from: f32,
    to: f32,
    start_micros: u64,
    duration_micros: u64,
}

impl WindowFade {
    fn alpha_at(&self, now_micros: u64) -> f32 {
        if self.duration_micros == 0 {
            return self.to;
        }
        let elapsed = now_micros.saturating_sub(self.start_micros).min(self.duration_micros);
        let progress = elapsed as f32 / self.duration_micros as f32;
        self.from + (self.to - self.from) * progress.clamp(0.0, 1.0)
    }

    fn done(&self, now_micros: u64) -> bool {
        self.duration_micros == 0
            || now_micros
                >= self
                    .start_micros
                    .saturating_add(self.duration_micros)
    }
}

/// One active choice menu with its asset-derived layout.
struct SelectView {
    menu: SelectMenu,
    layout: SelectLayout,
    script: u32,
    pos: usize,
}

/// Pointer drag state for the backlog scrollbar grip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BacklogDrag {
    grab_offset: i32,
}

const MAX_BACKLOG_ENTRIES: usize = 4096;

/// Recorded message-log history and the backlog view state.
#[derive(Clone, Debug, Default)]
struct BacklogRuntime {
    entries: Vec<BacklogEntry>,
    scroll: usize,
    focus: Option<usize>,
    drag: Option<BacklogDrag>,
    chapter: usize,
    open: bool,
    opened_at: Option<u64>,
    pending_log: Option<usize>,
    replays: usize,
    last_replay: Option<u16>,
}

impl BacklogRuntime {
    fn chapter_count(&self) -> usize {
        self.entries
            .iter()
            .map(|entry| entry.chapter)
            .max()
            .map_or(0, |chapter| chapter.saturating_add(1))
    }
}

/// Message window, choice menu and the input that advances them.
struct Interface {
    font: Option<FontFace>,
    config: GlobalConfig,
    message_window: MessageWindowPlan,
    hud: HudControlPlan,
    select_plan: SelectPlan,
    backlog_plan: BacklogPlan,
    backlog: BacklogRuntime,
    processed_events: usize,
    message: Option<MessageView>,
    window_visible: bool,
    window_alpha: f32,
    fade: Option<WindowFade>,
    forced_frame: Option<usize>,
    now_micros: u64,
    select: Option<SelectView>,
    pending: PendingWait,
    reading: ReadingRuntime,
    voice: VoiceRuntime,
    panel: Option<HudAction>,
    hud_action: Option<HudAction>,
    hud_requests: BTreeMap<&'static str, usize>,
    hud_blocked: usize,
    audio_queue: Vec<AudioIntent>,
}

impl Interface {
    fn new(
        font: Option<FontFace>,
        config: &GlobalConfig,
        message_window: MessageWindowPlan,
        hud: HudControlPlan,
        select_plan: SelectPlan,
        backlog_plan: BacklogPlan,
    ) -> Self {
        Self {
            font,
            config: config.clone(),
            message_window,
            hud,
            select_plan,
            backlog_plan,
            backlog: BacklogRuntime::default(),
            processed_events: 0,
            message: None,
            window_visible: false,
            window_alpha: 1.0,
            fade: None,
            forced_frame: None,
            now_micros: 0,
            select: None,
            pending: PendingWait::None,
            reading: ReadingRuntime::default(),
            voice: VoiceRuntime::default(),
            panel: None,
            hud_action: None,
            hud_requests: BTreeMap::new(),
            hud_blocked: 0,
            audio_queue: Vec::new(),
        }
    }

    /// Drop per-script view state when a new scenario run begins.
    fn reset(&mut self) {
        self.processed_events = 0;
        self.message = None;
        self.window_visible = false;
        self.window_alpha = 1.0;
        self.fade = None;
        self.forced_frame = None;
        self.now_micros = 0;
        self.select = None;
        self.pending = PendingWait::None;
        self.reading = ReadingRuntime::default();
        self.voice = VoiceRuntime::default();
        self.panel = None;
        self.hud_action = None;
        self.hud_requests.clear();
        self.hud_blocked = 0;
        self.backlog = BacklogRuntime::default();
        self.audio_queue.clear();
    }

    fn window_idle(&self) -> bool {
        self.fade.is_none()
            && self
                .message
                .as_ref()
                .is_none_or(|view| view.feed.finished())
    }

    fn refresh_window_layout(&mut self) {
        let forced = self.forced_frame;
        let Some(view) = self.message.as_mut() else {
            return;
        };
        view.window = self
            .message_window
            .layout(&self.config, view.speaker_width, forced);
    }

    /// Re-select the active message text slot after a language change and
    /// rebuild its layout with the new font and language resources.
    fn reload_language_text(&mut self, language: &str, state: Option<&State>, now_micros: u64) {
        let Some(texts) = self.message.as_ref().map(|view| view.texts.clone()) else {
            return;
        };
        let raw = select_slot_text(&texts, language).to_string();
        if raw.trim().is_empty() {
            return;
        }
        let Some(font) = self.font.as_ref() else {
            return;
        };
        let default_state = State::default();
        let state = state.unwrap_or(&default_state);
        let substituted = substitute_variables(&raw, state);
        let resolved = crate::text::markup::expand_conditions(&substituted, state);
        let document = layout::parse(&resolved);
        let speaker_width = document
            .speaker
            .as_deref()
            .map(|speaker| measure_text(font.metrics(), speaker))
            .unwrap_or(0);
        let window_layout = self
            .message_window
            .layout(&self.config, speaker_width, self.forced_frame);
        let wrapped = layout::wrap_with_ruby_at(
            &document,
            font.metrics(),
            window_layout.text_width,
            font.size(),
            font.ruby_size(),
        );
        let was_finished = self
            .message
            .as_ref()
            .is_some_and(|view| view.feed.finished());
        let mut feed = TextFeed::new(&wrapped, self.config.text.reveal_micros);
        if was_finished {
            feed.finish();
        } else {
            feed.start(now_micros);
        }
        if let Some(view) = self.message.as_mut() {
            view.speaker = document.speaker;
            view.speaker_width = speaker_width;
            view.layout = wrapped;
            view.feed = feed;
            view.window = window_layout;
        }
    }

    fn current_window_layout(&self) -> MessageWindowLayout {
        if let Some(view) = &self.message {
            view.window.clone()
        } else {
            self.message_window
                .layout(&self.config, 0, self.forced_frame)
        }
    }

    fn current_hud_layout(&self) -> HudLayout {
        self.hud
            .layout(&self.config, Some(&self.current_window_layout()))
    }

    fn backlog_line_height(&self) -> u32 {
        self.font.as_ref().map_or(1, |font| {
            u32::from(font.metrics().line_height_at(font.size())).max(1)
        })
    }

    fn backlog_layout(&self) -> BacklogLayout {
        self.backlog_plan.layout(
            &self.config,
            &self.backlog.entries,
            self.backlog_line_height(),
            self.backlog.scroll,
        )
    }

    fn prepare_backlog_document(&self, raw: &str, state: &State) -> layout::Document {
        let substituted = substitute_variables(raw, state);
        let resolved = crate::text::markup::expand_conditions(&substituted, state);
        layout::parse(&resolved)
    }

    #[allow(clippy::too_many_arguments)]
    fn push_backlog_entry(
        &mut self,
        kind: BacklogKind,
        speaker: Option<String>,
        text: String,
        layout: Layout,
        voice_id: u16,
        script: u32,
        pos: usize,
        log_header: Option<u16>,
    ) -> Option<usize> {
        let speaker = speaker.filter(|name| !name.trim().is_empty());
        if self.backlog.entries.len() >= MAX_BACKLOG_ENTRIES {
            self.backlog.entries.remove(0);
            self.backlog.focus = self.backlog.focus.and_then(|index| index.checked_sub(1));
            self.backlog.pending_log = self
                .backlog
                .pending_log
                .and_then(|index| index.checked_sub(1));
        }
        let index = self.backlog.entries.len();
        self.backlog.entries.push(BacklogEntry {
            kind,
            speaker,
            text,
            layout,
            voice_id,
            chapter: self.backlog.chapter,
            script,
            pos,
            log_header,
            log_end_code: None,
        });
        Some(index)
    }

    #[allow(clippy::too_many_arguments)]
    fn append_backlog(
        &mut self,
        kind: BacklogKind,
        speaker: Option<String>,
        text: String,
        document: &layout::Document,
        voice_id: u16,
        script: u32,
        pos: usize,
        log_header: Option<u16>,
    ) -> Option<usize> {
        let wrapped = if let Some(font) = &self.font {
            layout::wrap_with_ruby_at(
                document,
                font.metrics(),
                self.backlog_plan.wrap_width(&self.config),
                font.size(),
                font.ruby_size(),
            )
        } else {
            Layout {
                line_height: 1,
                characters: document.characters(),
                ..Layout::default()
            }
        };
        self.push_backlog_entry(
            kind,
            speaker,
            text,
            wrapped,
            voice_id,
            script,
            pos,
            log_header,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn record_backlog_raw(
        &mut self,
        kind: BacklogKind,
        raw: &str,
        voice_id: u16,
        script: u32,
        pos: usize,
        log_header: Option<u16>,
        state: &State,
    ) -> Option<usize> {
        if raw.trim().is_empty() {
            return None;
        }
        let document = self.prepare_backlog_document(raw, state);
        let speaker = document.speaker.clone();
        self.append_backlog(
            kind,
            speaker,
            raw.to_string(),
            &document,
            voice_id,
            script,
            pos,
            log_header,
        )
    }

    fn open_backlog(&mut self, now_micros: u64) {
        if self.backlog.open {
            return;
        }
        self.backlog.open = true;
        self.backlog.opened_at = Some(now_micros);
        self.backlog.drag = None;
        let line_height = self.backlog_line_height();
        let top = self.backlog_plan.layout(
            &self.config,
            &self.backlog.entries,
            line_height,
            0,
        );
        self.backlog.scroll = top.max_scroll;
        self.backlog.focus = self
            .backlog
            .entries
            .iter()
            .rposition(|entry| entry.voice_id != 0)
            .or_else(|| self.backlog.entries.len().checked_sub(1));
    }

    fn close_backlog(&mut self, now_micros: u64) {
        if !self.backlog.open {
            return;
        }
        self.backlog.open = false;
        self.backlog.drag = None;
        if let Some(opened) = self.backlog.opened_at.take() {
            let delta = now_micros.saturating_sub(opened);
            if delta > 0 {
                if let Some(view) = self.message.as_mut() {
                    view.feed.delay(delta);
                }
                if let Some(fade) = self.fade.as_mut() {
                    fade.start_micros = fade.start_micros.saturating_add(delta);
                }
                if let Some(ready) = self.reading.auto_ready_at.as_mut() {
                    *ready = ready.saturating_add(delta);
                }
                if let Some(ready) = self.reading.skip_ready_at.as_mut() {
                    *ready = ready.saturating_add(delta);
                }
            }
        }
    }

    fn replay_backlog_voice(&mut self, index: usize) {
        let Some(voice_id) = self.backlog.entries.get(index).map(|entry| entry.voice_id)
        else {
            return;
        };
        if voice_id == 0 {
            return;
        }
        self.backlog.replays = self.backlog.replays.saturating_add(1);
        self.backlog.last_replay = Some(voice_id);
        self.request_voice(voice_id);
    }

    fn hud_visible(&self) -> bool {
        self.window_visible
            && self.pending != PendingWait::Select
            && self.hud.has_surface()
    }

    fn refresh_select_layout(&mut self) {
        if let Some(view) = self.select.as_mut() {
            view.layout = self.select_plan.layout(&self.config, &view.menu);
            self.select_plan.apply_rects(&view.layout, &mut view.menu);
        }
    }

    fn mark_seen(&mut self) {
        let Some(key) = self.message.as_ref().map(|view| view.key) else {
            return;
        };
        self.reading.seen.insert(key);
        if let Some(view) = self.message.as_mut() {
            view.seen_marked = true;
        }
    }

    fn request_voice(&mut self, voice_id: u16) {
        if voice_id == 0 {
            return;
        }
        match self.config.audio.voice_policy {
            crate::audio::mixer::VoiceInterrupt::Interrupt => {
                if self.voice.active > 0 {
                    self.voice.interrupted = self.voice.interrupted.saturating_add(1);
                }
                self.voice.active = 1;
                self.voice.current_id = Some(voice_id);
                self.voice.started = self.voice.started.saturating_add(1);
                self.audio_queue.push(AudioIntent::Voice { voice_id });
            }
            crate::audio::mixer::VoiceInterrupt::Ignore => {
                if self.voice.active > 0 {
                    self.voice.dropped = self.voice.dropped.saturating_add(1);
                } else {
                    self.voice.active = 1;
                    self.voice.current_id = Some(voice_id);
                    self.voice.started = self.voice.started.saturating_add(1);
                    self.audio_queue.push(AudioIntent::Voice { voice_id });
                }
            }
            crate::audio::mixer::VoiceInterrupt::Mix => {
                self.voice.active = self.voice.active.saturating_add(1);
                self.voice.current_id = Some(voice_id);
                self.voice.started = self.voice.started.saturating_add(1);
                self.audio_queue.push(AudioIntent::Voice { voice_id });
            }
        }
    }

    fn stop_voice(&mut self) {
        if self.voice.active > 0 {
            self.voice.stopped = self.voice.stopped.saturating_add(1);
        }
        self.voice.active = 0;
        self.voice.current_id = None;
        self.audio_queue.push(AudioIntent::VoiceStop);
    }

    fn note_voice_missing(&mut self, voice_id: u16) {
        self.voice.missing = self.voice.missing.saturating_add(1);
        self.voice.active = self.voice.active.saturating_sub(1);
        if self.voice.active == 0 || self.voice.current_id == Some(voice_id) {
            self.voice.current_id = None;
        }
    }

    fn base_pointer(&self, input: &QueuedInput) -> Option<(f64, f64)> {
        pointer_to_base(&self.config, input)
    }

    fn base_pointer_u32(&self, input: &QueuedInput) -> Option<(u32, u32)> {
        let (x, y) = self.base_pointer(input)?;
        if !x.is_finite()
            || !y.is_finite()
            || x < 0.0
            || y < 0.0
            || x > f64::from(u32::MAX)
            || y > f64::from(u32::MAX)
        {
            return None;
        }
        Some((x.round() as u32, y.round() as u32))
    }

    fn activate_hud(&mut self, action: HudAction, now_micros: u64) {
        self.hud_action = Some(action);
        if self.panel.is_some() && action != HudAction::Close {
            if self.panel == Some(action) {
                self.panel = None;
                self.close_backlog(now_micros);
            } else {
                self.hud_blocked = self.hud_blocked.saturating_add(1);
            }
            return;
        }
        match action {
            HudAction::Skip => {
                self.reading.skip = !self.reading.skip;
                if self.reading.skip {
                    self.reading.auto = false;
                    self.reading.auto_ready_at = None;
                    self.reading.skip_ready_at = None;
                } else {
                    self.reading.skip_ready_at = None;
                }
            }
            HudAction::Auto => {
                self.reading.auto = !self.reading.auto;
                if self.reading.auto {
                    self.reading.skip = false;
                    self.reading.skip_ready_at = None;
                    self.reading.auto_ready_at = None;
                } else {
                    self.reading.auto_ready_at = None;
                }
            }
            HudAction::Voice => {
                let voice_id = self.message.as_ref().map_or(0, |view| view.voice_id);
                if voice_id != 0 {
                    self.request_voice(voice_id);
                }
            }
            HudAction::Close => {
                self.panel = None;
                self.close_backlog(now_micros);
            }
            other => {
                if let Some(entry) = other.system_entry() {
                    self.panel = Some(other);
                    if other == HudAction::Backlog {
                        self.open_backlog(now_micros);
                    } else {
                        self.close_backlog(now_micros);
                    }
                    let counter = self.hud_requests.entry(entry).or_insert(0);
                    *counter = counter.saturating_add(1);
                }
            }
        }
    }

    /// Take the events the VM appended since the last call and turn them into
    /// window, menu and suspension state.
    fn consume(&mut self, vm: &mut Vm, now_micros: u64) {
        self.now_micros = now_micros;
        let events: Vec<Event> = vm.events()[self.processed_events..].to_vec();
        self.processed_events = vm.events().len();
        for event in events {
            let key = (event.script, event.pos);
            match event.kind {
                EventKind::Message(message) => {
                    let raw = select_message_text(&message, &self.config.language).to_string();
                    self.reading.auto_ready_at = None;
                    self.reading.skip_ready_at = None;
                    if raw.trim().is_empty() {
                        // A line without text carries no content to read.
                        self.window_visible = false;
                        self.message = None;
                        self.fade = None;
                        let _ = vm.acknowledge();
                        continue;
                    }
                    self.window_visible = true;
                    self.window_alpha = 1.0;
                    self.fade = None;
                    if let Some(font) = &self.font {
                        let substituted = substitute_variables(&raw, vm.state());
                        let resolved =
                            crate::text::markup::expand_conditions(&substituted, vm.state());
                        let document = layout::parse(&resolved);
                        let speaker_width = document
                            .speaker
                            .as_deref()
                            .map(|speaker| measure_text(font.metrics(), speaker))
                            .unwrap_or(0);
                        let window_layout = self.message_window.layout(
                            &self.config,
                            speaker_width,
                            self.forced_frame,
                        );
                        let wrapped = layout::wrap_with_ruby_at(
                            &document,
                            font.metrics(),
                            window_layout.text_width,
                            font.size(),
                            font.ruby_size(),
                        );
                        let mut feed =
                            TextFeed::new(&wrapped, self.config.text.reveal_micros);
                        feed.start(now_micros);
                        let voice_id = message.voice_id;
                        let was_seen = self.reading.seen.contains(&key);
                        let backlog_layout = layout::wrap_with_ruby_at(
                            &document,
                            font.metrics(),
                            self.backlog_plan.wrap_width(&self.config),
                            font.size(),
                            font.ruby_size(),
                        );
                        let backlog_speaker = document.speaker.clone();
                        let backlog_text = raw.clone();
                        self.message = Some(MessageView {
                            key,
                            was_seen,
                            seen_marked: false,
                            speaker: document.speaker,
                            speaker_width,
                            layout: wrapped,
                            feed,
                            window: window_layout,
                            voice_id,
                            texts: message.texts.clone(),
                        });
                        self.push_backlog_entry(
                            BacklogKind::Message,
                            backlog_speaker,
                            backlog_text,
                            backlog_layout,
                            voice_id,
                            key.0,
                            key.1,
                            None,
                        );
                        self.pending = PendingWait::Message;
                        if voice_id != 0 {
                            self.request_voice(voice_id);
                        }
                    } else {
                        self.message = None;
                        self.pending = PendingWait::Message;
                    }
                }
                EventKind::MessageWait => {
                    if self.window_idle() {
                        let _ = vm.acknowledge();
                    } else {
                        self.pending = PendingWait::MessageWait;
                    }
                }
                EventKind::MessageArSet(set) => {
                    self.forced_frame = match set.value {
                        Some(index) if index != u16::MAX => {
                            let index = usize::from(index);
                            (index < self.message_window.frames().len()).then_some(index)
                        }
                        _ => None,
                    };
                    self.refresh_window_layout();
                }
                EventKind::FadeWindow(fade) => {
                    let target = fade.target.unwrap_or(0);
                    let show = target != 0;
                    if !show && !self.window_visible {
                        continue;
                    }
                    let duration = match fade.ticks {
                        Some(ticks) if ticks != 0 && ticks != u16::MAX => {
                            ticks_to_micros(u32::from(ticks))
                        }
                        _ => self.config.message.fade_micros,
                    };
                    let destination = if show { 1.0 } else { 0.0 };
                    let from = if show && !self.window_visible {
                        0.0
                    } else {
                        self.window_alpha
                    };
                    if duration == 0 {
                        self.fade = None;
                        if show {
                            self.window_visible = true;
                            self.window_alpha = 1.0;
                        } else {
                            self.window_visible = false;
                            self.window_alpha = 1.0;
                            self.message = None;
                        }
                    } else {
                        if show {
                            self.window_visible = true;
                        }
                        self.window_alpha = from;
                        self.fade = Some(WindowFade {
                            from,
                            to: destination,
                            start_micros: now_micros,
                            duration_micros: duration,
                        });
                    }
                }
                EventKind::Clear => {
                    self.message = None;
                    self.reading.auto_ready_at = None;
                    self.reading.skip_ready_at = None;
                }
                EventKind::CloseWindow(_) => {
                    self.window_visible = false;
                    self.window_alpha = 1.0;
                    self.fade = None;
                    self.message = None;
                    self.reading.auto_ready_at = None;
                    self.reading.skip_ready_at = None;
                }
                EventKind::Select(select) => {
                    self.reading.auto = false;
                    self.reading.skip = false;
                    self.reading.auto_ready_at = None;
                    self.reading.skip_ready_at = None;
                    if let Some(font) = &self.font {
                        let width = self.select_plan.wrap_width(&self.config);
                        let mut menu = SelectMenu::build_with_state(
                            &select,
                            vm.state(),
                            font.metrics(),
                            width,
                            font.ruby_size(),
                        );
                        let layout = self.select_plan.layout(&self.config, &menu);
                        self.select_plan.apply_rects(&layout, &mut menu);
                        self.select = Some(SelectView {
                            menu,
                            layout,
                            script: key.0,
                            pos: key.1,
                        });
                        self.pending = PendingWait::Select;
                    } else {
                        // No metrics means no menu can be laid out; take the
                        // first choice so the script cannot deadlock.
                        vm.state_mut().set_int(select.variable, 0);
                        self.record_backlog_raw(
                            BacklogKind::Choice,
                            "",
                            0,
                            key.0,
                            key.1,
                            None,
                            vm.state(),
                        );
                        let _ = vm.acknowledge();
                    }
                }
                EventKind::LogBegin(log) => {
                    let raw = select_slot_text(&log.texts, &self.config.language).to_string();
                    let index = self.record_backlog_raw(
                        BacklogKind::Log,
                        &raw,
                        0,
                        key.0,
                        key.1,
                        Some(log.header_word),
                        vm.state(),
                    );
                    self.backlog.pending_log = index;
                    if !raw.trim().is_empty() {
                        self.reading.auto_ready_at = None;
                        self.reading.skip_ready_at = None;
                        self.window_visible = true;
                        self.window_alpha = 1.0;
                        self.fade = None;
                        if let Some(font) = &self.font {
                            let substituted = substitute_variables(&raw, vm.state());
                            let resolved = crate::text::markup::expand_conditions(
                                &substituted,
                                vm.state(),
                            );
                            let document = layout::parse(&resolved);
                            let forced_frame = self.forced_frame;
                            let window_layout = self.message_window.layout(
                                &self.config,
                                0,
                                forced_frame,
                            );
                            let wrapped = layout::wrap_with_ruby_at(
                                &document,
                                font.metrics(),
                                window_layout.text_width,
                                font.size(),
                                font.ruby_size(),
                            );
                            let mut feed =
                                TextFeed::new(&wrapped, self.config.text.reveal_micros);
                            feed.start(now_micros);
                            let was_seen = self.reading.seen.contains(&key);
                            self.message = Some(MessageView {
                                key,
                                was_seen,
                                seen_marked: false,
                                speaker: document.speaker,
                                speaker_width: 0,
                                layout: wrapped,
                                feed,
                                window: window_layout,
                                voice_id: 0,
                                texts: log.texts.clone(),
                            });
                        } else {
                            self.message = None;
                        }
                    }
                }
                EventKind::LogBreak => {
                    self.backlog.chapter = self.backlog.chapter.saturating_add(1);
                    self.backlog.pending_log = None;
                }
                EventKind::LogEnd(log) => {
                    if let Some(index) = self.backlog.pending_log.take()
                        && let Some(entry) = self.backlog.entries.get_mut(index)
                    {
                        entry.log_end_code = Some(log.code);
                    }
                }
                EventKind::Audio(command) => match command {
                    VmAudioCommand::Bgm(bgm) => {
                        if let Some(id) = bgm.id {
                            self.audio_queue.push(AudioIntent::Bgm {
                                word: id,
                                fade_frames: u64::from(bgm.duration.unwrap_or(0)),
                                looping: false,
                            });
                        }
                    }
                    VmAudioCommand::Se(se) => {
                        if let Some(id) = se.id {
                            let channel = usize::from(se.channel.unwrap_or(0).min(15));
                            self.audio_queue.push(AudioIntent::Se { channel, word: id });
                        }
                    }
                    VmAudioCommand::Voice { voice_id, .. } => {
                        self.request_voice(voice_id);
                    }
                    VmAudioCommand::VoiceStop => {
                        self.stop_voice();
                    }
                    VmAudioCommand::Volume(volume) => {
                        self.audio_queue.push(AudioIntent::Volume(volume));
                    }
                    VmAudioCommand::SeStop => {
                        self.audio_queue.push(AudioIntent::StopAllSe);
                    }
                    VmAudioCommand::BgmPush
                    | VmAudioCommand::BgmPop
                    | VmAudioCommand::BgmAsyncFadeStop => {}
                },
                EventKind::Control(control) => match control {
                    ControlEvent::SkipScopeBegin => {
                        self.reading.skip_scope_depth =
                            self.reading.skip_scope_depth.saturating_add(1);
                    }
                    ControlEvent::SkipScopeEnd => {
                        self.reading.skip_scope_depth =
                            self.reading.skip_scope_depth.saturating_sub(1);
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }

    /// Advance the reveal clock, reading modes and any window fade.
    fn tick(&mut self, mut vm: Option<&mut Vm>, now_micros: u64) {
        self.now_micros = now_micros;
        if self.backlog.open {
            return;
        }
        if let Some(fade) = self.fade {
            self.window_alpha = fade.alpha_at(now_micros);
            if fade.done(now_micros) {
                self.fade = None;
                if fade.to <= 0.0 {
                    self.window_visible = false;
                    self.window_alpha = 1.0;
                    self.message = None;
                } else {
                    self.window_alpha = 1.0;
                }
            }
        }
        if self.window_visible
            && let Some(view) = self.message.as_mut()
            && !view.feed.finished()
        {
            view.feed.tick(now_micros);
        }
        let feed_finished = self
            .message
            .as_ref()
            .is_some_and(|view| view.feed.finished() && !view.seen_marked);
        if feed_finished {
            self.mark_seen();
        }
        if self.pending == PendingWait::Message {
            let was_seen = self
                .message
                .as_ref()
                .is_some_and(|view| view.was_seen);
            let skip_eligible = was_seen
                || self.config.reading.skip_unread
                || self.reading.skip_scope_depth > 0;
            let mut acknowledge = false;
            if self.reading.skip {
                if !skip_eligible {
                    self.reading.skip = false;
                    self.reading.skip_blocked = self.reading.skip_blocked.saturating_add(1);
                    self.reading.skip_ready_at = None;
                } else {
                    let finished = self
                        .message
                        .as_ref()
                        .is_some_and(|view| view.feed.finished());
                    if !finished {
                        if let Some(view) = self.message.as_mut() {
                            view.feed.finish();
                        }
                        self.mark_seen();
                    }
                    if self.reading.skip_ready_at.is_none() {
                        self.reading.skip_ready_at = Some(
                            now_micros
                                .saturating_add(self.config.reading.skip_interval_micros),
                        );
                    }
                    if self
                        .reading
                        .skip_ready_at
                        .is_some_and(|ready| now_micros >= ready)
                    {
                        acknowledge = true;
                        self.reading.skip_advances =
                            self.reading.skip_advances.saturating_add(1);
                    }
                }
            } else if self.reading.auto {
                let finished = self
                    .message
                    .as_ref()
                    .is_some_and(|view| view.feed.finished());
                if finished {
                    if self.reading.auto_ready_at.is_none() {
                        self.reading.auto_ready_at = Some(
                            now_micros.saturating_add(self.config.reading.auto_wait_micros),
                        );
                    }
                    if self
                        .reading
                        .auto_ready_at
                        .is_some_and(|ready| now_micros >= ready)
                    {
                        acknowledge = true;
                        self.reading.auto_advances =
                            self.reading.auto_advances.saturating_add(1);
                    }
                }
            }
            if acknowledge {
                self.mark_seen();
                self.reading.auto_ready_at = None;
                self.reading.skip_ready_at = None;
                self.pending = PendingWait::None;
                if let Some(vm) = vm.as_mut() {
                    let _ = vm.acknowledge();
                }
            }
        }
        if self.pending == PendingWait::MessageWait && self.window_idle() {
            if let Some(vm) = vm.as_mut() {
                let _ = vm.acknowledge();
            }
            self.pending = PendingWait::None;
        }
    }

    fn scroll_backlog_by(&mut self, delta: i64) {
        let layout = self.backlog_layout();
        let current = i64::try_from(layout.scroll).unwrap_or(i64::MAX);
        let limit = i64::try_from(layout.max_scroll).unwrap_or(i64::MAX);
        let target = current.saturating_add(delta).clamp(0, limit);
        self.backlog.scroll = usize::try_from(target).unwrap_or(0);
    }

    fn update_backlog_drag(&mut self, input: &QueuedInput) {
        let Some(drag) = self.backlog.drag else {
            return;
        };
        let Some((x, y)) = self.base_pointer(input) else {
            return;
        };
        if !x.is_finite()
            || !y.is_finite()
            || x < 0.0
            || y < 0.0
            || x > f64::from(u32::MAX)
            || y > f64::from(u32::MAX)
        {
            return;
        }
        let layout = self.backlog_layout();
        let thumb_top = (y.round() as i64)
            .saturating_sub(i64::from(drag.grab_offset))
            .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        let scroll = layout.scroll_for_thumb_top(thumb_top);
        self.backlog.scroll = scroll.min(layout.max_scroll);
    }

    fn handle_backlog_input(&mut self, input: &QueuedInput, now_micros: u64) {
        if !input_active(input) {
            return;
        }
        let hud_press = input.pressed
            && !input.repeat
            && input.kind == abi::INPUT_POINTER_BUTTON
            && input.button == abi::BUTTON_PRIMARY;
        if hud_press && self.hud_visible()
            && let Some((x, y)) = self.base_pointer(input)
        {
            let layout = self.current_hud_layout();
            if layout.visible
                && let Some(action) = layout.hit(x, y)
            {
                self.activate_hud(action, now_micros);
                return;
            }
        }
        if input.repeat {
            return;
        }
        match input.kind {
            abi::INPUT_POINTER_BUTTON if input.button == abi::BUTTON_PRIMARY => {
                if !input.pressed {
                    if self.backlog.drag.is_some() {
                        self.update_backlog_drag(input);
                        self.backlog.drag = None;
                    }
                    return;
                }
                let Some((x, y)) = self.base_pointer(input) else {
                    return;
                };
                if !x.is_finite()
                    || !y.is_finite()
                    || x < 0.0
                    || y < 0.0
                    || x > f64::from(u32::MAX)
                    || y > f64::from(u32::MAX)
                {
                    return;
                }
                let layout = self.backlog_layout();
                if layout.hit_track(x, y) {
                    let pointer_y = (y.round() as u64).min(i32::MAX as u64) as i32;
                    let bar_height = layout.bar.height.min(i32::MAX as u32) as i32;
                    if layout.bar.y >= 0 && pointer_y >= layout.bar.y && pointer_y < layout.bar.bottom()
                    {
                        self.backlog.drag = Some(BacklogDrag {
                            grab_offset: pointer_y.saturating_sub(layout.bar.y),
                        });
                    } else {
                        let half = bar_height / 2;
                        let target_top = pointer_y.saturating_sub(half);
                        let scroll = layout.scroll_for_thumb_top(target_top);
                        self.backlog.scroll = scroll.min(layout.max_scroll);
                        self.backlog.drag = Some(BacklogDrag { grab_offset: half });
                    }
                    return;
                }
                if let Some(index) = layout.hit_entry(x, y) {
                    self.backlog.focus = Some(index);
                    self.replay_backlog_voice(index);
                }
            }
            abi::INPUT_POINTER_BUTTON if input.button == abi::BUTTON_SECONDARY => {
                if input.pressed {
                    self.panel = None;
                    self.close_backlog(now_micros);
                }
            }
            abi::INPUT_POINTER_MOVE => {
                if self.backlog.drag.is_some() {
                    self.update_backlog_drag(input);
                }
            }
            abi::INPUT_WHEEL => {
                if input.y > 0.0 {
                    self.scroll_backlog_by(-1);
                } else if input.y < 0.0 {
                    self.scroll_backlog_by(1);
                }
            }
            abi::INPUT_KEY => {
                if is_key(input, "Escape") || is_key(input, "Backspace") {
                    self.panel = None;
                    self.close_backlog(now_micros);
                } else if is_key(input, "ArrowUp") || is_key(input, "KeyW") {
                    self.scroll_backlog_by(-1);
                } else if is_key(input, "ArrowDown") || is_key(input, "KeyS") {
                    self.scroll_backlog_by(1);
                } else if is_key(input, "PageUp") {
                    let page = self.backlog_layout().visible_lines as i64;
                    self.scroll_backlog_by(-page);
                } else if is_key(input, "PageDown") {
                    let page = self.backlog_layout().visible_lines as i64;
                    self.scroll_backlog_by(page);
                } else if is_key(input, "Home") {
                    self.backlog.scroll = 0;
                } else if is_key(input, "End") {
                    let layout = self.backlog_layout();
                    self.backlog.scroll = layout.max_scroll;
                } else if (is_confirm_input(input) || is_key(input, "KeyV"))
                    && let Some(index) = self.backlog.focus
                {
                    self.replay_backlog_voice(index);
                }
            }
            _ => {}
        }
    }

    /// Route one host input event to the current wait, if any.
    fn handle_input(&mut self, mut vm: Option<&mut Vm>, input: &QueuedInput, now_micros: u64) {
        if !input_active(input) {
            return;
        }
        if self.backlog.open {
            self.handle_backlog_input(input, now_micros);
            return;
        }
        if !input.pressed || input.repeat {
            return;
        }
        if self.window_visible
            && self.pending != PendingWait::Select
            && input.kind == abi::INPUT_POINTER_BUTTON
            && input.button == abi::BUTTON_PRIMARY
            && let Some((x, y)) = self.base_pointer(input)
        {
            let layout = self.current_hud_layout();
            if layout.visible
                && let Some(action) = layout.hit(x, y)
            {
                self.activate_hud(action, now_micros);
                return;
            }
        }
        match self.pending {
            PendingWait::None | PendingWait::MessageWait => {}
            PendingWait::Message => {
                let confirm = is_confirm_input(input);
                let click = input.kind == abi::INPUT_POINTER_BUTTON
                    && input.button == abi::BUTTON_PRIMARY
                    && self.base_pointer(input).is_some();
                let wheel = input.kind == abi::INPUT_WHEEL && input.y > 0.0;
                if !(confirm || click || wheel) {
                    return;
                }
                if let Some(view) = self.message.as_mut() {
                    if view.feed.paused() {
                        view.feed.resume(now_micros);
                        self.reading.auto_ready_at = None;
                        self.reading.skip_ready_at = None;
                        return;
                    }
                    if !view.feed.finished() {
                        view.feed.finish();
                        self.reading.auto_ready_at = None;
                        self.reading.skip_ready_at = None;
                        self.mark_seen();
                        return;
                    }
                }
                self.mark_seen();
                self.reading.auto_ready_at = None;
                self.reading.skip_ready_at = None;
                self.pending = PendingWait::None;
                if let Some(vm) = vm {
                    let _ = vm.acknowledge();
                }
            }
            PendingWait::Select => {
                if self.select.is_none() {
                    self.pending = PendingWait::None;
                    return;
                }
                let pointer = self.base_pointer(input);
                let Some(view) = self.select.as_mut() else {
                    return;
                };
                let action = if is_key(input, "ArrowUp") || is_key(input, "KeyW") {
                    Some(SelectAction::MoveUp)
                } else if is_key(input, "ArrowDown") || is_key(input, "KeyS") {
                    Some(SelectAction::MoveDown)
                } else if is_confirm_input(input) {
                    Some(SelectAction::Confirm)
                } else if is_key(input, "Escape")
                    || is_key(input, "Backspace")
                    || (input.kind == abi::INPUT_POINTER_BUTTON
                        && input.button == abi::BUTTON_SECONDARY)
                {
                    Some(SelectAction::Cancel)
                } else if input.kind == abi::INPUT_POINTER_BUTTON
                    && input.button == abi::BUTTON_PRIMARY
                {
                    pointer
                        .filter(|&(x, y)| {
                            x.is_finite()
                                && y.is_finite()
                                && x >= 0.0
                                && y >= 0.0
                                && x <= f64::from(u32::MAX)
                                && y <= f64::from(u32::MAX)
                        })
                        .map(|(x, y)| SelectAction::Pointer {
                            x: x.round() as u32,
                            y: y.round() as u32,
                        })
                } else {
                    None
                };
                let Some(action) = action else {
                    return;
                };
                let outcome = view.menu.apply(action);
                match outcome {
                    SelectOutcome::Chosen(index) => {
                        let chosen = view.menu.items.get(index).map(|item| item.text.clone());
                        let (script, pos) = (view.script, view.pos);
                        if let Some(vm) = vm.as_deref_mut() {
                            let _ = view.menu.commit(vm.state_mut());
                            let _ = vm.acknowledge();
                        }
                        self.select = None;
                        self.pending = PendingWait::None;
                        if let Some(text) = chosen {
                            let default_state = State::default();
                            let state_vm = vm.as_deref();
                            let state = state_vm.map(|vm| vm.state()).unwrap_or(&default_state);
                            self.record_backlog_raw(
                                BacklogKind::Choice,
                                &text,
                                0,
                                script,
                                pos,
                                None,
                                state,
                            );
                        }
                    }
                    SelectOutcome::Focus(_) => self.refresh_select_layout(),
                    SelectOutcome::Cancelled | SelectOutcome::Ignored => {}
                }
            }
        }
    }

    /// Paint the message window and choice menu over the rendered scene.
    fn render(&self, canvas: &mut canvas::Canvas) {
        if self.window_visible {
            if let Some(view) = &self.message {
                self.message_window
                    .draw_window(canvas, &view.window, self.window_alpha);
                if let Some(font) = &self.font {
                    if let Some(speaker) = &view.speaker {
                        font.draw_text(
                            canvas,
                            speaker,
                            view.window.speaker_x,
                            view.window.speaker_y,
                            view.window.speaker_color,
                            self.window_alpha,
                        );
                    }
                    font.draw_layout_with_color(
                        canvas,
                        &view.layout,
                        view.window.text_x,
                        view.window.text_y,
                        view.feed.revealed(),
                        self.window_alpha,
                        view.window.text_color,
                    );
                    if view.feed.finished() {
                        self.message_window.draw_cursor(
                            canvas,
                            &view.window,
                            self.window_alpha,
                            self.now_micros,
                        );
                    }
                    if view.voice_id != 0 {
                        self.message_window.draw_voice_icon(
                            canvas,
                            &view.window,
                            self.window_alpha,
                            self.now_micros,
                        );
                    }
                }
            } else {
                let window = self.message_window.layout(
                    &self.config,
                    0,
                    self.forced_frame,
                );
                self.message_window
                    .draw_window(canvas, &window, self.window_alpha);
            }
        }
        if self.backlog.open {
            let layout = self.backlog_layout();
            self.backlog_plan.draw(
                canvas,
                &layout,
                &self.backlog.entries,
                self.font.as_ref(),
                self.backlog.focus,
                self.message_window.voice(),
                1.0,
            );
        }
        if self.hud_visible() {
            let layout = self.current_hud_layout();
            self.hud.draw(
                canvas,
                &layout,
                self.window_alpha,
                self.now_micros,
                HudButtonState {
                    auto: self.reading.auto,
                    skip: self.reading.skip,
                    panel: self.panel,
                },
            );
        }
        if let Some(view) = &self.select {
            self.select_plan.draw(
                canvas,
                &view.menu,
                &view.layout,
                self.font.as_ref(),
            );
        }
    }
}

const TEXT_SLOT_JAPANESE: usize = 0;
const TEXT_SLOT_ENGLISH: usize = 1;
const TEXT_SLOT_CHINESE: usize = 2;

fn select_slot_text<'a>(texts: &'a [String], language: &str) -> &'a str {
    let tag = crate::config::language_tag(language);
    let order = match tag.as_str() {
        "en" => [TEXT_SLOT_ENGLISH, TEXT_SLOT_JAPANESE, TEXT_SLOT_CHINESE],
        "zc" => [TEXT_SLOT_CHINESE, TEXT_SLOT_JAPANESE, TEXT_SLOT_ENGLISH],
        _ => [TEXT_SLOT_JAPANESE, TEXT_SLOT_ENGLISH, TEXT_SLOT_CHINESE],
    };
    for index in order.into_iter().chain(0..texts.len()) {
        if let Some(text) = texts.get(index)
            && !text.trim().is_empty()
        {
            return text;
        }
    }
    ""
}

fn select_message_text<'a>(
    message: &'a crate::vm::message::Message,
    language: &str,
) -> &'a str {
    select_slot_text(&message.texts, language)
}

fn measure_text(metrics: &crate::font::metrics::MetricsTable, text: &str) -> u32 {
    text.chars()
        .map(|ch| {
            u32::from(
                metrics
                    .width(ch as u32)
                    .unwrap_or_else(|| metrics.size()),
            )
        })
        .sum()
}

fn input_active(input: &QueuedInput) -> bool {
    input.window.focused && !input.window.suspended
}

fn pointer_to_base(config: &GlobalConfig, input: &QueuedInput) -> Option<(f64, f64)> {
    if !input_active(input) {
        return None;
    }
    config.screen.pointer_to_base(input.x, input.y)
}

fn is_key(input: &QueuedInput, name: &str) -> bool {
    input.kind == abi::INPUT_KEY && input.physical_key == name
}

fn is_confirm_input(input: &QueuedInput) -> bool {
    matches!(
        input.physical_key.as_str(),
        "Enter" | "NumpadEnter" | "Space" | "KeyZ" | "KeyX"
    ) && input.kind == abi::INPUT_KEY
}

/// Replace `$(id)` tags with the current integer variable value before
/// parsing, so the value is measured and revealed like ordinary text.
fn substitute_variables(raw: &str, state: &State) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
    let mut at = 0usize;
    while at < chars.len() {
        if chars[at] == '$' && chars.get(at + 1) == Some(&'(') {
            let mut cursor = at + 2;
            let mut id = 0u32;
            let mut digits = 0usize;
            while let Some(digit) = chars.get(cursor).and_then(|ch| ch.to_digit(10)) {
                id = id.saturating_mul(10).saturating_add(digit);
                cursor += 1;
                digits += 1;
            }
            if digits > 0
                && chars.get(cursor) == Some(&')')
                && let Ok(id) = u16::try_from(id)
            {
                out.push_str(&state.int(id).to_string());
                at = cursor + 1;
                continue;
            }
        }
        out.push(chars[at]);
        at += 1;
    }
    out
}

/// Pre-game screens driven by the pump before the scenario flow starts.
enum Frontend {
    Boot {
        player: BootLogoPlayer,
    },
    Title {
        state: Box<TitleState>,
    },
}

/// Deterministic clock-sampled reader over one looping `MVT` title movie.
struct TitleMoviePlayer {
    decoder: MvtDecoder,
    current: Arc<Image>,
    next: Option<MvtFrame>,
    next_pts_abs: u64,
    cycle_offset_us: u64,
    cycle_duration_us: u64,
    decoder_loops: u32,
    frames_shown: u64,
}

impl TitleMoviePlayer {
    fn open(bytes: &[u8]) -> Result<Self, LucaError> {
        let mut decoder = MvtDecoder::open(bytes, MvtLoop::Forever)?;
        let Some(first) = decoder.next_blocking()? else {
            return Err(LucaError::Invalid(
                "title movie stream yielded no frames".to_string(),
            ));
        };
        let end = first.pts_us.saturating_add(first.duration_us);
        Ok(Self {
            decoder,
            current: first.image,
            next: None,
            next_pts_abs: 0,
            cycle_offset_us: 0,
            cycle_duration_us: end,
            decoder_loops: 0,
            frames_shown: 0,
        })
    }

    fn fill_next(&mut self) -> Result<(), LucaError> {
        if self.next.is_some() {
            return Ok(());
        }
        let loops_before = self.decoder.loops_completed();
        let Some(frame) = self.decoder.next_blocking()? else {
            return Err(LucaError::Invalid(
                "title movie ended without a loop".to_string(),
            ));
        };
        let loops_after = self.decoder.loops_completed();
        if loops_after > self.decoder_loops {
            let mut wrapped = loops_after.saturating_sub(self.decoder_loops);
            if loops_after > loops_before && wrapped == 0 {
                wrapped = 1;
            }
            for _ in 0..wrapped {
                self.cycle_offset_us = self
                    .cycle_offset_us
                    .saturating_add(self.cycle_duration_us.max(1));
            }
            self.cycle_duration_us = 0;
            self.decoder_loops = loops_after;
        }
        let end = frame.pts_us.saturating_add(frame.duration_us);
        self.cycle_duration_us = self.cycle_duration_us.max(end);
        self.next_pts_abs = self.cycle_offset_us.saturating_add(frame.pts_us);
        self.next = Some(frame);
        Ok(())
    }

    /// Advance to the frame covering `target_us` on the looped timeline.
    fn advance_to(&mut self, target_us: u64) -> Result<(), LucaError> {
        loop {
            if self.next.is_none() {
                self.fill_next()?;
            }
            if self.next_pts_abs > target_us {
                break;
            }
            if let Some(frame) = self.next.take() {
                self.current = frame.image;
                self.frames_shown = self.frames_shown.saturating_add(1);
            }
        }
        Ok(())
    }

    fn current(&self) -> &Arc<Image> {
        &self.current
    }
}

/// Live title-screen state: clock origin, animation player, transitions and
/// the last routed menu action.
struct TitleState {
    selection: usize,
    entered_us: Option<u64>,
    transition_in: bool,
    transition_to_game: Option<u64>,
    movie: Option<TitleMoviePlayer>,
    movie_attempted: bool,
    audio_attempted: bool,
}

impl TitleState {
    fn new(transition_in: bool) -> Self {
        Self {
            selection: 0,
            entered_us: None,
            transition_in,
            transition_to_game: None,
            movie: None,
            movie_attempted: false,
            audio_attempted: false,
        }
    }
}

fn is_primary_click(input: &QueuedInput) -> bool {
    input.kind == abi::INPUT_POINTER_BUTTON && input.button == abi::BUTTON_PRIMARY
}

fn title_hit(title: &TitleScreen, x: f64, y: f64) -> Option<usize> {
    ui::title::hit_test(title, x, y)
}

struct Pump {
    clock: Arc<dyn Clock + Send + Sync>,
    profile: ScriptProfile,
    engine: Option<EngineProfile>,
    task_registry: Option<TaskRegistry>,
    paused: bool,
    finished: bool,
    inputs: VecDeque<QueuedInput>,
    input_ignored: usize,
    input_debounced: usize,
    scene: Scene,
    resources: Option<Arc<Mutex<ResourceIndex>>>,
    config: GlobalConfig,
    pending_boot: Option<BootScript>,
    ui: Option<UiPack>,
    frontend: Option<Frontend>,
    title_frames_shown: u64,
    title_movie_frames: u64,
    title_movie_unsupported: usize,
    title_audio_source: Option<&'static str>,
    title_menu_action: Option<String>,
    title_menu_actions: BTreeMap<String, usize>,
    title_unrouted: usize,
    title_pending_task: Option<String>,
    title_transition: Option<&'static str>,
    vm: Option<Vm>,
    script_done: bool,
    interface: Interface,
    options_plan: OptionsPlan,
    options: Option<OptionsState>,
    options_applied: usize,
    options_cancelled: usize,
    options_restored_defaults: usize,
    save_directory: Option<PathBuf>,
    game_root: Option<PathBuf>,
    executable_directory: Option<PathBuf>,
    save_ui_save_roots: usize,
    save_ui_native_roots: usize,
    save_ui_read_only_roots: usize,
    save_ui_read_only_slots: usize,
    save_ui_save_root_invalid: usize,
    save_load_plan: SaveLoadPlan,
    save_load: Option<SaveLoadState>,
    save_manager: Option<SaveDataManager>,
    save_trailer_override: Option<[u16; 8]>,
    autosave_indicator: AutosaveIndicator,
    save_ui_saved: usize,
    save_ui_native_writes: usize,
    save_ui_loaded: usize,
    save_ui_deleted: usize,
    save_ui_fallbacks: usize,
    save_ui_autosaves: usize,
    save_ui_cleared: usize,
    save_ui_missing: usize,
    save_ui_errors: usize,
    save_ui_load_rejected: usize,
    save_ui_restored: usize,
    save_ui_last_slot: Option<u32>,
    save_ui_loaded_slot: Option<u32>,
    pending_load: Option<SlotCoreState>,
    last_loaded_state: Option<SlotCoreState>,
    gallery_plan: GalleryPlan,
    gallery: Option<GalleryState>,
    gallery_opened: usize,
    gallery_closed: usize,
    gallery_views: usize,
    gallery_locked_attempts: usize,
    gallery_switches: usize,
    gallery_zooms: usize,
    gallery_last_action: Option<&'static str>,
    voice_music_plan: AudioArchivePlan,
    voice_collection: Option<VoiceCollectionState>,
    music_player: Option<MusicPlayerState>,
    voice_fallback_store: SystemDataStore,
    audio_ui_opened: usize,
    audio_ui_closed: usize,
    audio_ui_saves: usize,
    audio_ui_errors: usize,
    audio_ui_last_action: Option<&'static str>,
    system_menu_plan: SystemMenuPlan,
    system_menu: Option<SystemMenuState>,
    language_list: Option<LanguageListState>,
    manual: Option<ManualRuntime>,
    system_menu_opened: usize,
    system_menu_closed: usize,
    system_menu_routes: usize,
    system_menu_last_action: Option<&'static str>,
    system_menu_actions: BTreeMap<&'static str, usize>,
    system_menu_errors: usize,
    system_menu_quick_saves: usize,
    system_menu_quick_loads: usize,
    system_menu_clears: usize,
    system_menu_exits: usize,
    back_to_title_count: usize,
    language_switches: usize,
    manual_opened: usize,
    title_movie_requests: usize,
    boot_template: Option<BootScript>,
    native_config_targets: Vec<PathBuf>,
    text_config_target: Option<PathBuf>,
    native_slots: BTreeMap<u32, NativeSlotImport>,
    native_bodies: BTreeMap<u32, NativeBodyState>,
    native_slots_rejected: usize,
    native_slots_ignored: usize,
    native_slots_skipped: usize,
    native_reject_reasons: BTreeMap<&'static str, usize>,
    outcomes: VmOutcomeCounts,
    render_stats: Option<RenderStats>,
    boot_failure: Option<BootFailure>,
    audio: AudioOutput,
    audio_config_applied: bool,
    published: Option<Published>,
    next_tick: u64,
    generation: u64,
}

impl Pump {
    fn new(clock: Arc<dyn Clock + Send + Sync>, audio: AudioOutput) -> Self {
        Self {
            clock,
            profile: ScriptProfile::default(),
            engine: None,
            task_registry: None,
            paused: false,
            finished: false,
            inputs: VecDeque::new(),
            input_ignored: 0,
            input_debounced: 0,
            scene: Scene::new(),
            resources: None,
            pending_boot: None,
            ui: None,
            frontend: None,
            title_frames_shown: 0,
            title_movie_frames: 0,
            title_movie_unsupported: 0,
            title_audio_source: None,
            title_menu_action: None,
            title_menu_actions: BTreeMap::new(),
            title_unrouted: 0,
            title_pending_task: None,
            title_transition: None,
            vm: None,
            script_done: false,
            config: GlobalConfig::fallback(),
            interface: Interface::new(
                None,
                &GlobalConfig::fallback(),
                MessageWindowPlan::empty(),
                HudControlPlan::empty(),
                SelectPlan::empty(),
                BacklogPlan::empty(),
            ),
            options_plan: OptionsPlan::empty(),
            options: None,
            options_applied: 0,
            options_cancelled: 0,
            options_restored_defaults: 0,
            save_directory: None,
            game_root: None,
            executable_directory: None,
            save_ui_save_roots: 0,
            save_ui_native_roots: 0,
            save_ui_read_only_roots: 0,
            save_ui_read_only_slots: 0,
            save_ui_save_root_invalid: 0,
            save_load_plan: SaveLoadPlan::empty(),
            save_load: None,
            save_manager: None,
            save_trailer_override: None,
            autosave_indicator: AutosaveIndicator::default(),
            save_ui_saved: 0,
            save_ui_native_writes: 0,
            save_ui_loaded: 0,
            save_ui_deleted: 0,
            save_ui_fallbacks: 0,
            save_ui_autosaves: 0,
            save_ui_cleared: 0,
            save_ui_missing: 0,
            save_ui_errors: 0,
            save_ui_load_rejected: 0,
            save_ui_restored: 0,
            save_ui_last_slot: None,
            save_ui_loaded_slot: None,
            pending_load: None,
            last_loaded_state: None,
            gallery_plan: GalleryPlan::empty(),
            gallery: None,
            gallery_opened: 0,
            gallery_closed: 0,
            gallery_views: 0,
            gallery_locked_attempts: 0,
            gallery_switches: 0,
            gallery_zooms: 0,
            gallery_last_action: None,
            voice_music_plan: AudioArchivePlan::default(),
            voice_collection: None,
            music_player: None,
            voice_fallback_store: SystemDataStore::default(),
            audio_ui_opened: 0,
            audio_ui_closed: 0,
            audio_ui_saves: 0,
            audio_ui_errors: 0,
            audio_ui_last_action: None,
            system_menu_plan: SystemMenuPlan::empty(),
            system_menu: None,
            language_list: None,
            manual: None,
            system_menu_opened: 0,
            system_menu_closed: 0,
            system_menu_routes: 0,
            system_menu_last_action: None,
            system_menu_actions: BTreeMap::new(),
            system_menu_errors: 0,
            system_menu_quick_saves: 0,
            system_menu_quick_loads: 0,
            system_menu_clears: 0,
            system_menu_exits: 0,
            back_to_title_count: 0,
            language_switches: 0,
            manual_opened: 0,
            title_movie_requests: 0,
            boot_template: None,
            native_config_targets: Vec::new(),
            text_config_target: None,
            native_slots: BTreeMap::new(),
            native_bodies: BTreeMap::new(),
            native_slots_rejected: 0,
            native_slots_ignored: 0,
            native_slots_skipped: 0,
            native_reject_reasons: BTreeMap::new(),
            outcomes: VmOutcomeCounts::default(),
            render_stats: None,
            boot_failure: None,
            audio,
            audio_config_applied: false,
            published: None,
            next_tick: 0,
            generation: 0,
        }
    }

    /// Load the generic engine presentation assets. The scenario flow starts
    /// after the boot logos and the title screen hand over to the game.
    fn track_native_slot(&mut self, slot: &NativeSlotImport) {
        self.native_slots.insert(slot.slot, slot.clone());
        match slot.decode_body() {
            Ok(state) => {
                self.native_bodies.insert(slot.slot, state);
            }
            Err(_) => {
                self.native_bodies.remove(&slot.slot);
            }
        }
    }

    fn forget_native_slot(&mut self, slot: u32) {
        self.native_slots.remove(&slot);
        self.native_bodies.remove(&slot);
    }

    fn clear_native_slots(&mut self) {
        self.native_slots.clear();
        self.native_bodies.clear();
    }

    fn install(
        &mut self,
        resources: Arc<Mutex<ResourceIndex>>,
        boot: BootScript,
        profile: ScriptProfile,
        engine: Option<&EngineProfile>,
        config: Option<GlobalConfig>,
    ) {
        let (
            config,
            font,
            ui,
            message_window,
            hud,
            select,
            backlog,
            options_plan,
            save_load_plan,
            gallery_plan,
            voice_music_plan,
            system_menu_plan,
        ) = {
            let index = resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let config =
                config.unwrap_or_else(|| GlobalConfig::engine_defaults(engine, &index));
            let mut ui = UiPack::load_with_config(&index, &config, engine);
            let font = ui.take_body_font();
            let message_window = ui.message_window.clone();
            let hud = ui.hud.clone();
            let select = ui.select.clone();
            let backlog = ui.backlog.clone();
            let options_plan = ui.options.clone();
            let save_load_plan = ui.save_load.clone();
            let gallery_plan = ui.gallery.clone();
            let voice_music_plan = ui.audio_archive.clone();
            let system_menu_plan = ui.system_menu.clone();
            (
                config,
                font,
                ui,
                message_window,
                hud,
                select,
                backlog,
                options_plan,
                save_load_plan,
                gallery_plan,
                voice_music_plan,
                system_menu_plan,
            )
        };
        self.resources = Some(resources);
        self.config = config;
        self.options_plan = options_plan;
        self.options = None;
        self.options_applied = 0;
        self.options_cancelled = 0;
        self.options_restored_defaults = 0;
        self.save_load_plan = save_load_plan;
        self.save_load = None;
        self.save_manager = None;
        self.save_ui_save_roots = 0;
        self.save_ui_native_roots = 0;
        self.save_ui_read_only_roots = 0;
        self.save_ui_read_only_slots = 0;
        self.save_ui_save_root_invalid = 0;
        self.autosave_indicator = AutosaveIndicator::default();
        self.save_ui_saved = 0;
        self.save_ui_native_writes = 0;
        self.save_ui_loaded = 0;
        self.save_ui_deleted = 0;
        self.save_ui_fallbacks = 0;
        self.save_ui_autosaves = 0;
        self.save_ui_cleared = 0;
        self.save_ui_missing = 0;
        self.save_ui_errors = 0;
        self.save_ui_load_rejected = 0;
        self.save_ui_restored = 0;
        self.save_ui_last_slot = None;
        self.save_ui_loaded_slot = None;
        self.pending_load = None;
        self.last_loaded_state = None;
        self.gallery_plan = gallery_plan;
        self.gallery = None;
        self.gallery_opened = 0;
        self.gallery_closed = 0;
        self.gallery_views = 0;
        self.gallery_locked_attempts = 0;
        self.gallery_switches = 0;
        self.gallery_zooms = 0;
        self.gallery_last_action = None;
        self.voice_music_plan = voice_music_plan;
        self.voice_collection = None;
        self.music_player = None;
        self.voice_fallback_store = SystemDataStore::default();
        self.audio_ui_opened = 0;
        self.audio_ui_closed = 0;
        self.audio_ui_saves = 0;
        self.audio_ui_errors = 0;
        self.audio_ui_last_action = None;
        self.system_menu_plan = system_menu_plan;
        self.system_menu = None;
        self.language_list = None;
        self.manual = None;
        self.system_menu_opened = 0;
        self.system_menu_closed = 0;
        self.system_menu_routes = 0;
        self.system_menu_last_action = None;
        self.system_menu_actions.clear();
        self.system_menu_errors = 0;
        self.system_menu_quick_saves = 0;
        self.system_menu_quick_loads = 0;
        self.system_menu_clears = 0;
        self.system_menu_exits = 0;
        self.back_to_title_count = 0;
        self.language_switches = 0;
        self.manual_opened = 0;
        self.title_movie_requests = 0;
        self.boot_template = Some(boot.clone());
        self.clear_native_slots();
        self.native_slots_rejected = 0;
        self.native_slots_ignored = 0;
        self.native_slots_skipped = 0;
        self.native_reject_reasons.clear();
        self.audio_config_applied = false;
        self.pending_boot = Some(boot);
        self.profile = profile;
        self.engine = engine.cloned();
        self.task_registry = None;
        self.vm = None;
        self.script_done = false;
        self.outcomes = VmOutcomeCounts::default();
        self.render_stats = None;
        self.boot_failure = None;
        self.title_frames_shown = 0;
        self.title_movie_frames = 0;
        self.title_movie_unsupported = 0;
        self.title_audio_source = None;
        self.title_menu_action = None;
        self.title_menu_actions.clear();
        self.title_unrouted = 0;
        self.title_pending_task = None;
        self.title_transition = None;
        self.interface = Interface::new(
            font,
            &self.config,
            message_window,
            hud,
            select,
            backlog,
        );
        let has_boot = !ui.boot_logo.entries.is_empty();
        let boot_player = BootLogoPlayer::new(&ui.boot_logo);
        let has_title = ui
            .title
            .as_ref()
            .is_some_and(|title| !title.items.is_empty() || title.background.is_some());
        self.ui = Some(ui);
        if has_boot {
            self.frontend = Some(Frontend::Boot {
                player: boot_player,
            });
        } else if has_title {
            self.frontend = Some(Frontend::Title {
                state: Box::new(TitleState::new(false)),
            });
        } else {
            self.frontend = None;
            self.start_game();
        }
    }

    /// Start the scenario-flow VM on this pump with the stored resources.
    fn start_game(&mut self) {
        let (Some(resources), Some(boot)) =
            (self.resources.clone(), self.pending_boot.take())
        else {
            return;
        };
        self.task_registry = Some({
            let index = resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.build_task_registry(&index)
        });
        let clock = SharedClock(Arc::clone(&self.clock));
        let mut vm = Vm::with_clock(State::with_seed(VM_SEED), clock);
        vm.set_host_blocking(true);
        vm.set_task_blocking(true);
        vm.set_profile(self.profile.clone());
        let loader_resources = Arc::clone(&resources);
        vm.set_loader(move |name: &str| {
            let index = loader_resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            trace::with_purpose("script", || index.script(name))
        });
        let movie_resources = Arc::clone(&resources);
        vm.set_movie_loader(move |name: &str| {
            let index = movie_resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            trace::with_purpose("script", || index.movie(name))
        });
        let info_resources = Arc::clone(&resources);
        vm.set_image_info(move |image: u16| {
            let index = info_resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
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
        });
        let slot_resources = Arc::clone(&resources);
        vm.set_script_slot_resolver(move |name: &str| {
            let index = slot_resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            index.script_slot(name)
        });
        let boot_slot = u32::try_from(boot.entry)
            .ok()
            .and_then(|entry| entry.checked_add(1))
            .unwrap_or(0);
        vm.begin_at(boot_slot, &boot.name, boot.script);
        if let Some(pending) = self.pending_load.take() {
            let state = State::from_snapshot(pending.state.clone());
            let scene = Scene::from_snapshot(pending.scene.clone());
            let script_name = pending
                .script_name
                .clone()
                .unwrap_or_else(|| boot.name.clone());
            match vm.restore_snapshot(
                state,
                scene.clone(),
                Some(&script_name),
                pending.script_position,
            ) {
                Ok(()) => {
                    self.scene = scene;
                }
                Err(error) => {
                    self.outcomes.errors = self.outcomes.errors.saturating_add(1);
                    self.outcomes.last_error =
                        Some(RuntimeFailure::classify(&error));
                }
            }
        }
        self.vm = Some(vm);
        self.script_done = false;
        self.outcomes = VmOutcomeCounts::default();
        self.render_stats = None;
        self.interface.reset();
    }

    /// Build the host task dispatcher from the package `_task` table and the
    /// engine task families whose behavior the core implements.
    fn build_task_registry(&self, resources: &ResourceIndex) -> TaskRegistry {
        let table = resources
            .entry_bytes(TASK_TABLE_ENTRY)
            .ok()
            .and_then(|bytes| TaskTable::parse(&bytes).ok())
            .unwrap_or_default();
        let mut registry = TaskRegistry::with_compat(table, self.config.task.clone());
        registry.register_engine_tasks(self.engine.as_ref(), &self.engine_task_ticks());
        registry
    }

    /// Completion timings of registered engine tasks, read from discovered
    /// assets and executable facts instead of constants.
    fn engine_task_ticks(&self) -> EngineTaskTicks {
        let boot_logo = self.ui.as_ref().map_or(1, |pack| {
            let timing = pack.boot_logo.timing;
            let logos = u32::try_from(pack.boot_logo.entries.len()).unwrap_or(u32::MAX);
            logos
                .max(1)
                .saturating_mul(timing.hold_ticks.saturating_add(timing.fade_ticks))
                .max(1)
        });
        let title_menu = self
            .ui
            .as_ref()
            .and_then(|pack| pack.title.as_ref())
            .map_or(1, |title| title.transition_ticks.max(1));
        let message_win = self
            .ui
            .as_ref()
            .map_or(1, |pack| u32::from(!pack.message_window.has_frame()).min(1));
        let select_win = self
            .ui
            .as_ref()
            .map_or(1, |pack| u32::from(pack.select.diagnostics.states == 0));
        let message_log = self
            .ui
            .as_ref()
            .map_or(1, |pack| u32::from(!pack.backlog.has_bar()));
        let log_voice = 1;
        EngineTaskTicks {
            boot_logo: boot_logo.min(crate::task::MAX_TASK_TICKS),
            title_menu: title_menu.min(crate::task::MAX_TASK_TICKS),
            message_win,
            select_win,
            message_log,
            log_voice,
        }
    }

    /// Advance or start the host task currently suspended in the VM.
    fn poll_host_task(&mut self) {
        let Self {
            vm,
            task_registry,
            outcomes,
            ..
        } = self;
        let Some(vm) = vm.as_mut() else {
            return;
        };
        if vm.pending_task().is_none() {
            return;
        }
        let Some(registry) = task_registry.as_mut() else {
            let _ = vm.finish_pending_task(Some(0));
            return;
        };
        if let Err(error) = registry.poll_vm(vm) {
            outcomes.errors += 1;
            outcomes.last_error = Some(RuntimeFailure::classify(&error));
            outcomes.last_error_opcode = vm.trace().last().map(|step| step.opcode);
            let _ = vm.finish_pending_task(Some(0));
        }
    }

    fn filter_inputs(&mut self, inputs: &VecDeque<QueuedInput>) -> Vec<QueuedInput> {
        let mut accepted = Vec::with_capacity(inputs.len());
        let mut primary_pressed = false;
        let mut secondary_pressed = false;
        for input in inputs {
            if !input_active(input) {
                self.input_ignored = self.input_ignored.saturating_add(1);
                continue;
            }
            if input.kind == abi::INPUT_POINTER_BUTTON && input.pressed {
                if input.repeat {
                    self.input_debounced = self.input_debounced.saturating_add(1);
                    continue;
                }
                let slot = match input.button {
                    abi::BUTTON_PRIMARY => Some(&mut primary_pressed),
                    abi::BUTTON_SECONDARY => Some(&mut secondary_pressed),
                    _ => None,
                };
                if let Some(flag) = slot {
                    if *flag {
                        self.input_debounced = self.input_debounced.saturating_add(1);
                        continue;
                    }
                    *flag = true;
                }
            }
            accepted.push(input.clone());
        }
        accepted
    }

    fn active_overlay(&self) -> Option<OverlaySurface> {
        if self.language_list.is_some() {
            Some(OverlaySurface::Language)
        } else if self.manual.is_some() {
            Some(OverlaySurface::Manual)
        } else if self.system_menu.is_some() {
            Some(OverlaySurface::SystemMenu)
        } else if self.music_player.is_some() {
            Some(OverlaySurface::Music)
        } else if self.voice_collection.is_some() {
            Some(OverlaySurface::Voice)
        } else if self.gallery.is_some() {
            Some(OverlaySurface::Gallery)
        } else if self.save_load.is_some() {
            Some(OverlaySurface::SaveLoad)
        } else if self.options.is_some() {
            Some(OverlaySurface::Options)
        } else {
            None
        }
    }

    fn route_overlay_input(
        &mut self,
        overlay: OverlaySurface,
        input: &QueuedInput,
        now_micros: u64,
    ) {
        match overlay {
            OverlaySurface::Language => self.handle_language_list_input(input),
            OverlaySurface::Manual => self.handle_manual_input(input),
            OverlaySurface::SystemMenu => self.handle_system_menu_input(input, now_micros),
            OverlaySurface::Music => self.handle_music_player_input(input),
            OverlaySurface::Voice => self.handle_voice_collection_input(input),
            OverlaySurface::Gallery => self.handle_gallery_input(input, now_micros),
            OverlaySurface::SaveLoad => self.handle_save_load_input(input, now_micros),
            OverlaySurface::Options => self.handle_options_input(input),
        }
    }

    /// Sample the scene and publish a frame when the host clock reached the
    /// next 60 Hz tick. Paused or finished pumps hold their last frame.
    fn advance(&mut self, now_micros: u64) -> Result<(), NativeFailure> {
        if self.paused || self.finished || now_micros < frame_micros(self.next_tick) {
            return Ok(());
        }
        let raw_inputs = std::mem::take(&mut self.inputs);
        let inputs = self.filter_inputs(&raw_inputs);
        self.autosave_indicator.advance(now_micros);
        if self.frontend.is_some() {
            return self.advance_frontend(&inputs, now_micros);
        }
        for input in &inputs {
            if let Some(overlay) = self.active_overlay() {
                self.route_overlay_input(overlay, input, now_micros);
                continue;
            }
            if self.system_menu_shortcut(input) {
                self.open_system_menu();
                continue;
            }
            self.interface
                .handle_input(self.vm.as_mut(), input, now_micros);
            if self.active_overlay().is_some() {
                continue;
            }
            match self.interface.panel {
                Some(HudAction::Save) if self.save_load.is_none() => {
                    self.open_save_load(SaveLoadMode::Save);
                }
                Some(HudAction::Load) if self.save_load.is_none() => {
                    self.open_save_load(SaveLoadMode::Load);
                }
                Some(HudAction::Menu) if self.system_menu.is_none() => {
                    self.open_system_menu();
                }
                _ => {}
            }
        }
        if self.save_load.is_none()
            && self.gallery.is_none()
            && self.voice_collection.is_none()
            && self.music_player.is_none()
            && self.system_menu.is_none()
            && self.language_list.is_none()
            && self.manual.is_none()
            && self.options.is_none()
        {
            self.interface.tick(self.vm.as_mut(), now_micros);
        }
        if self.vm.is_some() {
            if !self.script_done
                && self.interface.pending == PendingWait::None
                && !self.interface.backlog.open
                && self.save_load.is_none()
                && self.gallery.is_none()
                && self.voice_collection.is_none()
                && self.music_player.is_none()
                && self.system_menu.is_none()
                && self.language_list.is_none()
                && self.manual.is_none()
                && self.options.is_none()
            {
                if self
                    .vm
                    .as_ref()
                    .is_some_and(|vm| vm.pending_task().is_some())
                {
                    self.poll_host_task();
                }
                if self
                    .vm
                    .as_ref()
                    .is_some_and(|vm| vm.pending_task().is_none())
                {
                    let result = self
                        .vm
                        .as_mut()
                        .map(|vm| vm.step(VM_BUDGET_PER_FRAME));
                    match result {
                        Some(Ok(StepOutcome::Ended)) => {
                            self.script_done = true;
                            self.outcomes.record(StepOutcome::Ended);
                        }
                        Some(Ok(outcome)) => self.outcomes.record(outcome),
                        Some(Err(error)) => {
                            self.script_done = true;
                            self.outcomes.errors += 1;
                            self.outcomes.last_error =
                                Some(RuntimeFailure::classify(&error));
                            self.outcomes.last_error_opcode = self
                                .vm
                                .as_ref()
                                .and_then(|vm| vm.trace().last().map(|step| step.opcode));
                        }
                        None => {}
                    }
                    if self
                        .vm
                        .as_ref()
                        .is_some_and(|vm| vm.pending_task().is_some())
                    {
                        self.poll_host_task();
                    }
                }
                if let Some(vm) = self.vm.as_mut() {
                    self.interface.consume(vm, now_micros);
                }
            }
            if let Some(vm) = self.vm.as_mut() {
                vm.scene_mut().sample(now_micros);
            }
        } else {
            self.scene.sample(now_micros);
        }
        self.flush_audio();
        let (base_width, base_height) = (self.config.screen.base_width, self.config.screen.base_height);
        let rendered = match (self.vm.as_ref(), self.resources.as_deref()) {
            (Some(vm), Some(resources)) => {
                let textures = IndexTextures { resources };
                canvas::render(vm.scene(), base_width, base_height, &textures)
            }
            _ => canvas::render(&self.scene, base_width, base_height, &NoTextures),
        };
        let (mut canvas, stats) = rendered.map_err(|_| {
            NativeFailure::new(
                abi::CORE_ERROR,
                "LUCA_FRAME",
                "scene frame could not be rendered",
            )
        })?;
        self.render_stats = Some(stats);
        self.interface.render(&mut canvas);
        if let Some(state) = self.options.as_ref() {
            let layout = self.options_plan.layout(
                &self.config,
                state.page,
                state.settings().len(),
            );
            self.options_plan.draw(
                &mut canvas,
                &layout,
                state,
                self.interface.font.as_ref(),
            );
        }
        self.render_save_load_overlay(&mut canvas, now_micros);
        self.render_gallery_overlay(&mut canvas, now_micros);
        self.render_voice_collection_overlay(&mut canvas);
        self.render_music_overlay(&mut canvas);
        self.render_system_menu_overlay(&mut canvas, now_micros);
        self.render_manual_overlay(&mut canvas);
        self.render_language_list_overlay(&mut canvas);
        self.publish(canvas, now_micros)
    }

    fn ensure_audio_config(&mut self) {
        if self.audio_config_applied {
            return;
        }
        self.audio_config_applied = true;
        let audio = self.config.audio;
        let _ = self
            .audio
            .set_master_volume(f32::from(audio.master) / 100.0);
        let _ = self.audio.set_bgm_volume(f32::from(audio.bgm) / 100.0);
        let _ = self.audio.set_se_volume(f32::from(audio.se) / 100.0);
        let _ = self
            .audio
            .set_voice_volume(f32::from(audio.voice) / 100.0);
        let _ = self.audio.set_voice_policy(audio.voice_policy);
    }

    fn flush_audio(&mut self) {
        let intents = std::mem::take(&mut self.interface.audio_queue);
        if intents.is_empty() {
            return;
        }
        self.ensure_audio_config();
        let Some(resources) = self.resources.clone() else {
            return;
        };
        let mut missing_voice = Vec::new();
        for intent in intents {
            match intent {
                AudioIntent::Bgm {
                    word,
                    fade_frames,
                    looping,
                } => {
                    if word == 0 {
                        continue;
                    }
                    let bytes = {
                        let index = resources
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        trace::with_purpose("audio", || index.audio_bytes_of_word(word))
                    };
                    if let Some(bytes) = bytes {
                        let shared = Arc::new(bytes);
                        let loop_point = if looping {
                            voice_music::loop_point_for_track(&shared)
                        } else {
                            None
                        };
                        let _ = self.audio.play_bgm_bytes(shared, loop_point, fade_frames);
                    }
                }
                AudioIntent::BgmStop => {
                    let _ = self.audio.stop_bgm(0);
                }
                AudioIntent::Se { channel, word } => {
                    if word == 0 {
                        continue;
                    }
                    let bytes = {
                        let index = resources
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        trace::with_purpose("audio", || index.audio_bytes_of_word(word))
                    };
                    if let Some(bytes) = bytes {
                        let _ = self
                            .audio
                            .play_se(channel, SourceFactory::bytes(Arc::new(bytes)));
                    }
                }
                AudioIntent::Voice { voice_id } => {
                    let bytes = {
                        let index = resources
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        trace::with_purpose("audio", || {
                            index.audio_bytes_of_word(u32::from(voice_id))
                        })
                    };
                    if let Some(bytes) = bytes {
                        let _ = self
                            .audio
                            .play_voice(SourceFactory::bytes(Arc::new(bytes)));
                    } else {
                        missing_voice.push(voice_id);
                    }
                }
                AudioIntent::VoiceStop => {
                    let _ = self.audio.stop_voice();
                }
                AudioIntent::StopAllSe => {
                    let _ = self.audio.stop_all_se();
                }
                AudioIntent::Volume(volume) => {
                    let _ = self.audio.apply_volume(volume);
                }
            }
        }
        for voice_id in missing_voice {
            self.interface.note_voice_missing(voice_id);
        }
    }

    fn start_title_audio(&mut self) {
        self.ensure_audio_config();
        let Some(resources) = self.resources.clone() else {
            return;
        };
        let Some(plan) = self.ui.as_ref().and_then(|pack| pack.title.as_ref()) else {
            return;
        };
        let audio = plan.audio.clone();
        let (word, is_bgm) = match (&audio.bgm, &audio.se) {
            (Some(word), _) => (word.clone(), true),
            (None, Some(word)) => (word.clone(), false),
            (None, None) => return,
        };
        let bytes = {
            let index = resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            trace::with_purpose("audio", || index.audio_bytes_of_word(word.word))
        };
        let Some(bytes) = bytes else {
            return;
        };
        let loop_point = LoopPoint::new(0, u64::MAX / 2).ok();
        if self
            .audio
            .play_bgm_bytes(Arc::new(bytes), loop_point, 0)
            .is_ok()
        {
            self.title_audio_source = Some(if is_bgm { "bgm" } else { "se" });
        }
    }

    fn stop_title_audio(&mut self) {
        if self.audio.is_started() {
            let _ = self.audio.stop_bgm(0);
        }
        self.title_audio_source = None;
    }

    fn start_title_movie(&mut self) {
        let Some(resources) = self.resources.clone() else {
            return;
        };
        let Some(movie) = self
            .ui
            .as_ref()
            .and_then(|pack| pack.title.as_ref())
            .and_then(|title| title.animation.movie.clone())
        else {
            return;
        };
        let source = {
            let index = resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            trace::with_purpose("title", || index.movie(&movie.name))
        };
        let opened = source
            .and_then(|source| crate::scene::movie::mvt_bytes(&source))
            .and_then(|bytes| TitleMoviePlayer::open(&bytes));
        match opened {
            Ok(player) => {
                if let Some(Frontend::Title { state }) = self.frontend.as_mut() {
                    state.movie = Some(player);
                }
            }
            Err(_) => self.title_movie_unsupported += 1,
        }
    }

    fn activate_title(
        state: &mut TitleState,
        routes: &[TitleMenuAction],
        index: usize,
        now_micros: u64,
        route_event: &mut Option<String>,
        pending_task: &mut Option<String>,
        unrouted: &mut bool,
    ) {
        let action = routes
            .get(index)
            .cloned()
            .unwrap_or(TitleMenuAction::Unmapped);
        match action {
            TitleMenuAction::Start => {
                if state.transition_to_game.is_none() {
                    state.transition_to_game = Some(now_micros);
                }
            }
            TitleMenuAction::Task(task) => {
                *route_event = Some(task.clone());
                *pending_task = Some(task);
            }
            TitleMenuAction::Unmapped => {
                *route_event = Some(format!("unmapped:{index}"));
                *unrouted = true;
            }
        }
    }

    fn is_options_task(name: &str) -> bool {
        let lower = name.to_ascii_lowercase();
        lower.contains("options") || lower == "configwin" || lower == "config" || lower.ends_with("config")
    }

    fn open_options(&mut self) {
        if self.options.is_some() {
            return;
        }
        let defaults = match self.resources.clone() {
            Some(resources) => {
                let index = resources
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                GlobalConfig::engine_defaults(self.engine.as_ref(), &index)
            }
            None => GlobalConfig::fallback(),
        };
        self.options = Some(OptionsState::new(self.config.clone(), defaults));
    }

    fn route_options_key(&mut self, key: &str) {
        if self.options.is_none() {
            return;
        }
        let before = self
            .options
            .as_ref()
            .map_or(0, |state| state.defaults_restored);
        let outcome = match self.options.as_mut() {
            Some(state) => state.handle_key(key),
            None => return,
        };
        let after = self
            .options
            .as_ref()
            .map_or(before, |state| state.defaults_restored);
        self.options_restored_defaults = self
            .options_restored_defaults
            .saturating_add(after.saturating_sub(before));
        self.finish_options_outcome(outcome);
    }

    fn finish_options_outcome(&mut self, outcome: OptionsOutcome) {
        match outcome {
            OptionsOutcome::Changed => {
                if let Some(state) = self.options.as_ref() {
                    let config = state.working.clone();
                    self.apply_live_config(config);
                }
            }
            OptionsOutcome::Applied => {
                if let Some(state) = self.options.take() {
                    self.options_applied = self.options_applied.saturating_add(1);
                    self.apply_live_config(state.working);
                    self.persist_configuration();
                }
            }
            OptionsOutcome::Cancelled => {
                if let Some(state) = self.options.take() {
                    self.options_cancelled = self.options_cancelled.saturating_add(1);
                    self.apply_live_config(state.original);
                }
            }
            OptionsOutcome::Unchanged => {}
        }
    }

    fn handle_options_input(&mut self, input: &QueuedInput) {
        if self.options.is_none() || !input.pressed || input.repeat {
            return;
        }
        match input.kind {
            abi::INPUT_KEY => {
                let key = if input.physical_key.is_empty() {
                    input.logical_key.as_str()
                } else {
                    input.physical_key.as_str()
                };
                self.route_options_key(key);
            }
            abi::INPUT_POINTER_BUTTON if input.button == abi::BUTTON_PRIMARY => {
                let Some((x, y)) = self.interface.base_pointer_u32(input) else {
                    return;
                };
                let layout = self.options.as_ref().map(|state| {
                    self.options_plan
                        .layout(&self.config, state.page, state.settings().len())
                });
                let Some(layout) = layout else {
                    return;
                };
                let before = self
                    .options
                    .as_ref()
                    .map_or(0, |state| state.defaults_restored);
                let outcome = self
                    .options
                    .as_mut()
                    .map(|state| state.handle_pointer(x, y, &layout))
                    .unwrap_or(OptionsOutcome::Unchanged);
                let after = self
                    .options
                    .as_ref()
                    .map_or(before, |state| state.defaults_restored);
                self.options_restored_defaults = self
                    .options_restored_defaults
                    .saturating_add(after.saturating_sub(before));
                self.finish_options_outcome(outcome);
            }
            _ => {}
        }
    }

    /// Persist the confirmed configuration to declared files only. Native
    /// engine configuration keeps every unknown block/trailing byte and is
    /// rewritten only when a core settings block already exists; an existing
    /// text configuration file is rewritten through the text layer.
    fn persist_configuration(&mut self) {
        for target in &self.native_config_targets {
            let Ok(bytes) = std::fs::read(target) else {
                continue;
            };
            if bytes.len() > crate::config::native::MAX_NATIVE_CONFIG_BYTES {
                continue;
            }
            let Ok(mut document) = crate::config::native::parse(&bytes) else {
                continue;
            };
            let Ok(true) = document.write_core_settings(&self.config) else {
                continue;
            };
            let Ok(written) = document.serialize() else {
                continue;
            };
            let _ = std::fs::write(target, written);
        }
        if let Some(target) = &self.text_config_target {
            let _ = std::fs::write(target, self.config.write_text());
        }
    }

    /// Apply a changed configuration to the live session: font, text speed,
    /// audio volumes, window layout and language take effect immediately.
    fn apply_live_config(&mut self, new_config: GlobalConfig) {
        let old = self.config.clone();
        let language_changed = old.language != new_config.language
            || old.catalog != new_config.catalog
            || old.screen.base_width != new_config.screen.base_width
            || old.screen.base_height != new_config.screen.base_height;
        let font_changed = language_changed
            || old.font_family != new_config.font_family
            || old.text.font_size != new_config.text.font_size
            || old.text.font_fraction != new_config.text.font_fraction;
        self.config = new_config.clone();
        self.interface.config = new_config.clone();
        if let Some(resources) = self.resources.clone() {
            let (reloaded, font) = {
                let index = resources
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if language_changed {
                    let mut ui = UiPack::load_with_config(&index, &new_config, self.engine.as_ref());
                    let font = ui.take_body_font();
                    (Some(ui), font)
                } else if font_changed {
                    (None, new_config.body_font(&index))
                } else {
                    (None, None)
                }
            };
            if let Some(ui) = reloaded {
                self.options_plan = ui.options.clone();
                self.save_load_plan = ui.save_load.clone();
                self.gallery_plan = ui.gallery.clone();
                self.gallery = None;
                self.voice_music_plan = ui.audio_archive.clone();
                self.voice_collection = None;
                self.music_player = None;
                self.system_menu_plan = ui.system_menu.clone();
                self.interface.message_window = ui.message_window.clone();
                self.interface.hud = ui.hud.clone();
                self.interface.select_plan = ui.select.clone();
                self.interface.backlog_plan = ui.backlog.clone();
                self.interface.font = font;
                self.ui = Some(ui);
            } else if font_changed {
                self.interface.font = font;
            }
        } else if font_changed {
            self.interface.font = None;
        }
        self.interface.refresh_window_layout();
        self.interface.refresh_select_layout();
        if language_changed {
            let now_micros = self.interface.now_micros;
            let (interface, vm) = (&mut self.interface, &self.vm);
            interface.reload_language_text(
                &new_config.language,
                vm.as_ref().map(|vm| vm.state()),
                now_micros,
            );
        }
        if let Some(view) = self.interface.message.as_mut() {
            view.feed
                .set_micros_per_character(new_config.text.reveal_micros);
        }
        self.audio_config_applied = false;
        self.ensure_audio_config();
    }

    fn system_menu_shortcut(&self, input: &QueuedInput) -> bool {
        if !input.pressed
            || input.repeat
            || self.frontend.is_some()
            || self.vm.is_none()
            || self.system_menu_plan.items.is_empty()
            || self.interface.backlog.open
            || self.interface.pending == PendingWait::Select
            || !self.interface.window_visible
        {
            return false;
        }
        match input.kind {
            abi::INPUT_POINTER_BUTTON => input.button == abi::BUTTON_SECONDARY,
            abi::INPUT_KEY => {
                let key = if input.physical_key.is_empty() {
                    input.logical_key.as_str()
                } else {
                    input.physical_key.as_str()
                };
                matches!(key, "Escape" | "Backquote")
            }
            _ => false,
        }
    }

    fn open_system_menu(&mut self) {
        if self.system_menu.is_some() {
            return;
        }
        self.system_menu = Some(SystemMenuState::new());
        self.system_menu_opened = self.system_menu_opened.saturating_add(1);
    }

    fn close_system_menu(&mut self) {
        if self.system_menu.take().is_some() {
            self.system_menu_closed = self.system_menu_closed.saturating_add(1);
        }
        if matches!(self.interface.panel, Some(HudAction::Menu)) {
            self.interface.panel = None;
        }
    }

    fn record_system_menu_action(&mut self, action: SystemMenuAction) {
        let label = action.label();
        self.system_menu_routes = self.system_menu_routes.saturating_add(1);
        self.system_menu_last_action = Some(label);
        *self.system_menu_actions.entry(label).or_insert(0) += 1;
    }

    fn handle_system_menu_input(&mut self, input: &QueuedInput, now_micros: u64) {
        if !input.pressed || input.repeat {
            return;
        }
        let outcome = {
            let plan = &self.system_menu_plan;
            let config = &self.config;
            let Some(state) = self.system_menu.as_mut() else {
                return;
            };
            match input.kind {
                abi::INPUT_KEY => {
                    let key = if input.physical_key.is_empty() {
                        input.logical_key.as_str()
                    } else {
                        input.physical_key.as_str()
                    };
                    state.handle_key(key, plan)
                }
                abi::INPUT_POINTER_BUTTON if input.button == abi::BUTTON_PRIMARY => {
                    match self.interface.base_pointer_u32(input) {
                        Some((x, y)) => state.handle_pointer(x, y, plan, config),
                        None => SystemMenuOutcome::Unchanged,
                    }
                }
                abi::INPUT_POINTER_BUTTON if input.button == abi::BUTTON_SECONDARY => {
                    state.handle_key("Escape", plan)
                }
                _ => SystemMenuOutcome::Unchanged,
            }
        };
        self.apply_system_menu_outcome(outcome, now_micros);
    }

    fn apply_system_menu_outcome(&mut self, outcome: SystemMenuOutcome, now_micros: u64) {
        match outcome {
            SystemMenuOutcome::Closed => self.close_system_menu(),
            SystemMenuOutcome::Action(action) => {
                self.route_system_menu_action(action, now_micros);
            }
            SystemMenuOutcome::Confirmed(kind) => {
                self.confirm_system_menu_action(kind, now_micros);
            }
            SystemMenuOutcome::Unchanged
            | SystemMenuOutcome::Focused(_)
            | SystemMenuOutcome::ConfirmOpened(_)
            | SystemMenuOutcome::ConfirmCancelled => {}
        }
    }

    fn confirm_system_menu_action(
        &mut self,
        kind: SystemMenuConfirmKind,
        _now_micros: u64,
    ) {
        match kind {
            SystemMenuConfirmKind::BackToTitle => {
                self.record_system_menu_action(SystemMenuAction::BackToTitle);
                self.close_system_menu();
                self.return_to_title();
            }
            SystemMenuConfirmKind::ClearSave => {
                self.close_system_menu();
                self.ensure_save_manager();
                if self.save_manager.is_none() {
                    self.system_menu_errors = self.system_menu_errors.saturating_add(1);
                } else {
                    self.perform_clear_saves();
                    self.system_menu_clears = self.system_menu_clears.saturating_add(1);
                    self.record_system_menu_action(SystemMenuAction::ClearSave);
                }
            }
            SystemMenuConfirmKind::Exit => {
                self.record_system_menu_action(SystemMenuAction::Exit);
                self.system_menu_exits = self.system_menu_exits.saturating_add(1);
                self.close_system_menu();
            }
            SystemMenuConfirmKind::LanguageSwitch(code) => {
                self.close_system_menu();
                self.apply_language_switch(code);
            }
        }
    }

    fn route_system_menu_action(&mut self, action: SystemMenuAction, now_micros: u64) {
        self.record_system_menu_action(action);
        match action {
            SystemMenuAction::Save => {
                self.close_system_menu();
                self.open_save_load(SaveLoadMode::Save);
            }
            SystemMenuAction::Load => {
                self.close_system_menu();
                self.open_save_load(SaveLoadMode::Load);
            }
            SystemMenuAction::Options => {
                self.close_system_menu();
                self.open_options();
            }
            SystemMenuAction::Close => self.close_system_menu(),
            SystemMenuAction::QuickSave => {
                self.close_system_menu();
                self.ensure_save_manager();
                let slot = self.save_load_plan.quick_slot();
                if self.save_manager.is_some() {
                    self.perform_save_slot(slot, true, false, now_micros);
                    self.system_menu_quick_saves = self.system_menu_quick_saves.saturating_add(1);
                } else {
                    self.system_menu_errors = self.system_menu_errors.saturating_add(1);
                }
            }
            SystemMenuAction::QuickLoad => {
                self.close_system_menu();
                self.ensure_save_manager();
                let slot = self.save_load_plan.quick_slot();
                if self.save_manager.is_some() {
                    self.perform_load_slot(slot, now_micros);
                    self.system_menu_quick_loads = self.system_menu_quick_loads.saturating_add(1);
                } else {
                    self.system_menu_errors = self.system_menu_errors.saturating_add(1);
                }
            }
            SystemMenuAction::Manual => {
                self.close_system_menu();
                self.open_manual();
            }
            SystemMenuAction::VoiceCollection => {
                self.close_system_menu();
                self.open_voice_collection();
            }
            SystemMenuAction::LanguageList => {
                self.close_system_menu();
                self.open_language_list();
            }
            SystemMenuAction::BackToTitle
            | SystemMenuAction::ClearSave
            | SystemMenuAction::Exit => {
                if let Some(state) = self.system_menu.as_mut() {
                    let kind = match action {
                        SystemMenuAction::BackToTitle => SystemMenuConfirmKind::BackToTitle,
                        SystemMenuAction::ClearSave => SystemMenuConfirmKind::ClearSave,
                        _ => SystemMenuConfirmKind::Exit,
                    };
                    let _ = state.open_confirm(kind);
                }
            }
            SystemMenuAction::Unmapped => {}
        }
    }

    fn open_language_list(&mut self) {
        if self.language_list.is_some() {
            return;
        }
        let mut state = LanguageListState::new();
        let current = self.config.language_tag();
        if let Some(index) = self
            .system_menu_plan
            .language_options
            .iter()
            .position(|option| option.tag == current)
        {
            state.focus = index;
        }
        self.language_list = Some(state);
    }

    fn close_language_list(&mut self) {
        self.language_list = None;
    }

    fn handle_language_list_input(&mut self, input: &QueuedInput) {
        if !input.pressed || input.repeat {
            return;
        }
        let outcome = {
            let options = &self.system_menu_plan.language_options;
            let config = &self.config;
            let Some(state) = self.language_list.as_mut() else {
                return;
            };
            match input.kind {
                abi::INPUT_KEY => {
                    let key = if input.physical_key.is_empty() {
                        input.logical_key.as_str()
                    } else {
                        input.physical_key.as_str()
                    };
                    state.handle_key(key, options)
                }
                abi::INPUT_POINTER_BUTTON if input.button == abi::BUTTON_PRIMARY => {
                    match self.interface.base_pointer_u32(input) {
                        Some((x, y)) => state.handle_pointer(x, y, config, options),
                        None => LanguageListOutcome::Unchanged,
                    }
                }
                abi::INPUT_POINTER_BUTTON if input.button == abi::BUTTON_SECONDARY => {
                    state.handle_key("Escape", options)
                }
                _ => LanguageListOutcome::Unchanged,
            }
        };
        match outcome {
            LanguageListOutcome::Closed => self.close_language_list(),
            LanguageListOutcome::Confirmed(code) => {
                self.close_language_list();
                self.apply_language_switch(code);
            }
            LanguageListOutcome::Unchanged
            | LanguageListOutcome::Focused(_)
            | LanguageListOutcome::ConfirmOpened(_)
            | LanguageListOutcome::ConfirmCancelled => {}
        }
    }

    fn apply_language_switch(&mut self, code: String) {
        let mut new_config = self.config.clone();
        new_config.language = code;
        self.language_switches = self.language_switches.saturating_add(1);
        self.apply_live_config(new_config);
        self.persist_configuration();
    }

    fn open_manual(&mut self) {
        if self.manual.is_some() {
            return;
        }
        self.manual = Some(ManualRuntime::default());
        self.manual_opened = self.manual_opened.saturating_add(1);
    }

    fn handle_manual_input(&mut self, input: &QueuedInput) {
        if !input.pressed || input.repeat {
            return;
        }
        let pages = self.system_menu_plan.manual_names.len();
        let Some(manual) = self.manual.as_mut() else {
            return;
        };
        match input.kind {
            abi::INPUT_KEY => {
                let key = if input.physical_key.is_empty() {
                    input.logical_key.as_str()
                } else {
                    input.physical_key.as_str()
                };
                match key {
                    "Escape" | "Backspace" => {
                        manual.closes = manual.closes.saturating_add(1);
                        self.manual = None;
                    }
                    "ArrowDown" | "ArrowRight" | "PageDown" | "Enter" | "NumpadEnter" | "Space"
                        if pages > 0 =>
                    {
                        manual.page = (manual.page + 1) % pages;
                        manual.moves = manual.moves.saturating_add(1);
                    }
                    "ArrowUp" | "ArrowLeft" | "PageUp" if pages > 0 => {
                        manual.page = if manual.page == 0 { pages - 1 } else { manual.page - 1 };
                        manual.moves = manual.moves.saturating_add(1);
                    }
                    _ => {}
                }
            }
            abi::INPUT_POINTER_BUTTON if input.button == abi::BUTTON_PRIMARY => {
                if pages > 0 {
                    manual.page = (manual.page + 1) % pages;
                    manual.moves = manual.moves.saturating_add(1);
                }
            }
            abi::INPUT_POINTER_BUTTON if input.button == abi::BUTTON_SECONDARY => {
                manual.closes = manual.closes.saturating_add(1);
                self.manual = None;
            }
            _ => {}
        }
    }

    fn return_to_title(&mut self) {
        if self.audio.is_started() {
            let _ = self.audio.stop_bgm(0);
            let _ = self.audio.stop_voice();
            let _ = self.audio.stop_all_se();
        }
        self.title_audio_source = None;
        self.save_manager = None;
        self.save_load = None;
        self.options = None;
        self.gallery = None;
        self.voice_collection = None;
        self.music_player = None;
        self.system_menu = None;
        self.language_list = None;
        self.manual = None;
        self.vm = None;
        self.pending_load = None;
        self.task_registry = None;
        self.script_done = false;
        self.scene = Scene::new();
        self.interface.reset();
        self.title_pending_task = None;
        self.title_transition = None;
        self.title_menu_action = None;
        if let Some(boot) = self.boot_template.clone() {
            self.pending_boot = Some(boot);
        }
        let has_title = self
            .ui
            .as_ref()
            .and_then(|pack| pack.title.as_ref())
            .is_some_and(|title| !title.items.is_empty() || title.background.is_some());
        if has_title {
            self.frontend = Some(Frontend::Title {
                state: Box::new(TitleState::new(true)),
            });
            self.back_to_title_count = self.back_to_title_count.saturating_add(1);
        } else {
            self.frontend = None;
            self.start_game();
        }
    }

    fn is_manual_task(name: &str) -> bool {
        let lower = name.to_ascii_lowercase();
        lower.contains("manual") || lower == "help" || lower.contains("helpviewer")
    }

    fn is_title_movie_task(name: &str) -> bool {
        name.eq_ignore_ascii_case("titlemovie")
    }

    fn render_system_menu_overlay(&self, canvas: &mut canvas::Canvas, _now_micros: u64) {
        let Some(state) = self.system_menu.as_ref() else {
            return;
        };
        self.system_menu_plan.draw(
            canvas,
            &self.config,
            state,
            self.interface.font.as_ref(),
        );
        if let Some(kind) = state.confirm() {
            SystemMenuPlan::draw_confirm(
                canvas,
                &self.config,
                &kind.prompt(),
                state.confirm_yes,
                self.interface.font.as_ref(),
            );
        }
    }

    fn render_language_list_overlay(&self, canvas: &mut canvas::Canvas) {
        let Some(state) = self.language_list.as_ref() else {
            return;
        };
        state.draw(
            canvas,
            &self.config,
            &self.system_menu_plan.language_options,
            self.interface.font.as_ref(),
        );
        SystemMenuPlan::draw_language_indicator(
            canvas,
            &self.config,
            self.interface.font.as_ref(),
        );
    }

    fn render_manual_overlay(&self, canvas: &mut canvas::Canvas) {
        let Some(manual) = self.manual.as_ref() else {
            return;
        };
        let background = self.ui.as_ref().map_or(
            crate::ui::boot_logo::BOOT_BACKGROUND,
            |pack| pack.boot_logo.background,
        );
        if let Some(image) = self.system_menu_plan.background.as_ref() {
            ui::draw_image(
                canvas,
                image,
                0,
                0,
                image.width,
                image.height,
                0,
                0,
                canvas.width,
                canvas.height,
                1.0,
            );
        } else {
            canvas.fill_rect(0, 0, canvas.width, canvas.height, background);
        }
        let names = &self.system_menu_plan.manual_names;
        if let Some(name) = names.get(manual.page)
            && let Some(resources) = self.resources.as_ref()
        {
            let image = {
                let index = resources
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                trace::with_purpose("system_menu", || index.image(name).ok())
            };
            if let Some(image) = image
                && image.width > 0
                && image.height > 0
            {
                let scale = (canvas.width as f32 / image.width as f32)
                    .min(canvas.height as f32 / image.height as f32)
                    .max(0.0001);
                let width = (image.width as f32 * scale).round().max(1.0) as u32;
                let height = (image.height as f32 * scale).round().max(1.0) as u32;
                let x = (canvas.width as i32 - width as i32) / 2;
                let y = (canvas.height as i32 - height as i32) / 2;
                ui::draw_image(
                    canvas,
                    &image,
                    0,
                    0,
                    image.width,
                    image.height,
                    x,
                    y,
                    width,
                    height,
                    1.0,
                );
            }
        }
        if let Some(font) = self.interface.font.as_ref() {
            let label = format!("{}/{}", manual.page + 1, names.len().max(1));
            let color = self
                .config
                .message
                .text_color
                .unwrap_or_else(|| self.interface.current_window_layout().text_color);
            let x = self
                .config
                .layout
                .message_text_left(self.config.screen.base_width);
            let y = self
                .config
                .layout
                .message_text_top(self.config.screen.base_height);
            font.draw_text(canvas, &label, x, y, color, 1.0);
        }
    }

    fn native_variant_hint(&self) -> Option<NativeVariant> {
        if let Some(variant) = self
            .engine
            .as_ref()
            .and_then(EngineProfile::native_save_variant)
        {
            return Some(variant);
        }
        if let Some(slot) = self.native_slots.values().next() {
            return Some(slot.container.variant);
        }
        let external = std::env::var_os("SHINKI_LUCA_NATIVE_SAVEDATA")?;
        let mut directories: Vec<PathBuf> = std::env::split_paths(&external)
            .filter(|path| path.is_dir())
            .collect();
        directories.sort();
        for directory in directories {
            if let Ok(report) = native_save::import_directory(&directory)
                && let Some(slot) = report.slots.first()
            {
                return Some(slot.container.variant);
            }
        }
        None
    }

    fn ensure_save_manager(&mut self) {
        if self.save_manager.is_some() {
            return;
        }
        let Some(directory) = self.save_directory.clone() else {
            return;
        };
        let declared = Directories {
            save_directory: directory,
            cache_directory: None,
            data_directory: None,
        };
        let environment = std::env::var_os(crate::save::NATIVE_SAVEDATA_ENV);
        let native_rules = crate::save::NativeSaveRootRules {
            executable_directory: self.executable_directory.clone(),
            appdata_directory: crate::save::host_appdata_directory(),
            engine_namespace: self
                .engine
                .as_ref()
                .and_then(|engine| engine.storage_namespace())
                .map(str::to_owned),
            title: self.native_save_title(),
            scan_appdata: true,
        };
        let plan = crate::save::resolve_save_roots(
            &declared,
            &self.config.save_root,
            environment.as_deref(),
            self.game_root.as_deref(),
            &native_rules,
        );
        self.save_ui_save_roots = plan.roots.len();
        self.save_ui_native_roots = plan
            .roots
            .iter()
            .filter(|root| {
                matches!(
                    root.source,
                    crate::save::SaveRootSource::ExecutableSavedata
                        | crate::save::SaveRootSource::AppDataSavedata
                        | crate::save::SaveRootSource::AppDataScanned
                )
            })
            .count();
        self.save_ui_read_only_roots = plan.read_only_roots().len();
        self.save_ui_save_root_invalid = plan
            .invalid_config
            .saturating_add(plan.invalid_environment)
            .saturating_add(plan.invalid_native);
        let hint = self.native_variant_hint();
        match SaveDataManager::load_with_plan(&plan, hint) {
            Ok(manager) => {
                if manager.rejected > 0 || manager.fallback_errors > 0 || manager.store_error {
                    self.save_ui_errors = self
                        .save_ui_errors
                        .saturating_add(manager.rejected)
                        .saturating_add(manager.fallback_errors)
                        .saturating_add(usize::from(manager.store_error));
                }
                self.save_ui_read_only_slots = manager.read_only_slot_count();
                for slot in manager.native_slots().values() {
                    self.track_native_slot(slot);
                }
                self.save_manager = Some(manager);
            }
            Err(_) => {
                self.save_ui_errors = self.save_ui_errors.saturating_add(1);
            }
        }
    }

    fn open_save_load(&mut self, mode: SaveLoadMode) {
        if self.save_load.is_some() {
            return;
        }
        self.ensure_save_manager();
        self.save_load = Some(SaveLoadState::new(mode));
    }

    fn close_save_load(&mut self) {
        self.save_load = None;
        self.save_manager = None;
        if matches!(self.interface.panel, Some(HudAction::Save | HudAction::Load)) {
            self.interface.panel = None;
        }
    }

    fn save_occupied(&self) -> BTreeSet<u32> {
        self.save_manager
            .as_ref()
            .map(SaveDataManager::occupancy)
            .unwrap_or_default()
    }

    fn capture_save_thumbnail(&self) -> Canvas {
        if let Some(published) = &self.published {
            let (width, height) = self.config.screen.frame_size();
            let expected = (width as usize)
                .saturating_mul(height as usize)
                .saturating_mul(4);
            if width > 0 && height > 0 && published.pixels.len() == expected {
                return Canvas {
                    width,
                    height,
                    pixels: published.pixels.as_ref().clone(),
                };
            }
        }
        Canvas {
            width: 1,
            height: 1,
            pixels: vec![0, 0, 0, 0],
        }
    }

    fn native_save_title(&self) -> Option<String> {
        crate::save::runtime_native_save_title(&self.config, self.engine.as_ref())
    }

    fn perform_save_slot(
        &mut self,
        slot: u32,
        overwrite_confirmed: bool,
        autosave: bool,
        now_micros: u64,
    ) {
        let state = self
            .vm
            .as_ref()
            .map(|vm| vm.state().clone())
            .unwrap_or_default();
        let scene = self
            .vm
            .as_ref()
            .map(|vm| vm.scene().clone())
            .unwrap_or_default();
        let thumbnail = self.capture_save_thumbnail();
        let (script_position, script_name) = match self.vm.as_ref() {
            Some(vm) => (vm.script_position(), vm.script_name()),
            None => (None, None),
        };
        let title = self.native_save_title();
        let trailer = self
            .save_trailer_override
            .unwrap_or_else(crate::save::native::system_time_trailer);
        let result = match self.save_manager.as_mut() {
            Some(manager) => manager.save_slot_at(
                slot,
                &state,
                &scene,
                thumbnail,
                crate::save::manager::SaveSlotContext {
                    script_position,
                    script_name,
                    confirmed_overwrite: overwrite_confirmed,
                    backup: true,
                    title,
                    trailer: Some(trailer),
                },
            ),
            None => {
                self.save_ui_errors = self.save_ui_errors.saturating_add(1);
                return;
            }
        };
        match result {
            Ok(outcome) => {
                let native_slots: Vec<NativeSlotImport> = self
                    .save_manager
                    .as_ref()
                    .map(|manager| manager.native_slots().values().cloned().collect())
                    .unwrap_or_default();
                for native in &native_slots {
                    self.track_native_slot(native);
                }
                self.save_ui_saved = self.save_ui_saved.saturating_add(1);
                self.save_ui_last_slot = Some(slot);
                if outcome.mode == crate::save::manager::SaveWriteMode::Native {
                    self.save_ui_native_writes = self.save_ui_native_writes.saturating_add(1);
                } else {
                    self.save_ui_fallbacks = self.save_ui_fallbacks.saturating_add(1);
                }
                if autosave {
                    self.save_ui_autosaves = self.save_ui_autosaves.saturating_add(1);
                    let duration = self.config.reading.auto_wait_micros;
                    self.autosave_indicator
                        .trigger(now_micros, duration, slot);
                }
            }
            Err(_) => {
                self.save_ui_errors = self.save_ui_errors.saturating_add(1);
            }
        }
    }

    fn resolve_script_position(&self, slot: u32, offset: u32) -> Option<String> {
        let resources = self.resources.as_ref()?;
        let index = resources
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        index.script_name_for_slot(slot, offset)
    }

    fn restored_native_state(
        &self,
        body: &NativeBodyState,
    ) -> (crate::vm::state::StateSnapshot, crate::scene::SceneSnapshot) {
        let mut state = State::new().snapshot();
        for (id, texts) in &body.string_vars {
            state.texts.insert(
                *id,
                StringVarSnapshot {
                    texts: texts.clone(),
                    capacities: [None; 3],
                },
            );
        }
        let mut scene = Scene::new();
        if !body.scene_layers.is_empty() {
            let resources = self.resources.as_ref().map(|resources| {
                resources
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
            });
            let info = |image: u16| match resources.as_deref() {
                Some(index) => {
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
                }
                None => ImageInfo::from_role(ImageRole::Base),
            };
            for layer in &body.scene_layers {
                crate::scene::restore_layer(
                    &mut scene,
                    LayerId::from_bytes(layer.low, layer.high),
                    layer.image,
                    layer.position,
                    layer.scale,
                    layer.opacity,
                    &info,
                );
            }
        }
        (state, scene.snapshot())
    }

    fn script_position_valid(
        &self,
        name: &str,
        position: Option<NativeScriptPosition>,
    ) -> bool {
        let Some(resources) = self.resources.as_ref() else {
            return false;
        };
        let index = resources
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        index.script_position_valid(name, position)
    }

    fn reject_save_load(&mut self) {
        self.save_ui_load_rejected = self.save_ui_load_rejected.saturating_add(1);
        self.save_ui_errors = self.save_ui_errors.saturating_add(1);
    }

    fn perform_load_slot(&mut self, slot: u32, now_micros: u64) {
        let occupied = self.save_occupied();
        if !occupied.contains(&slot) {
            self.save_ui_missing = self.save_ui_missing.saturating_add(1);
            return;
        }
        let load_state = self
            .save_manager
            .as_ref()
            .and_then(|manager| manager.slot_load_state(slot));
        if matches!(
            load_state,
            Some(
                crate::save::manager::SlotLoadState::BodyRejected
                    | crate::save::manager::SlotLoadState::System
            )
        ) {
            self.reject_save_load();
            return;
        }
        let restored: Result<SlotCoreState, ()> = (|| {
            let manager = self.save_manager.as_ref().ok_or(())?;
            let mut restored = if let Some(state) = manager.slot_state(slot) {
                Some(state.clone())
            } else if let Some(fallback) = manager.fallback_slot(slot) {
                Some(SlotCoreState {
                    state: fallback.state.clone(),
                    scene: fallback.scene.clone(),
                    script_position: fallback.script_position,
                    script_name: None,
                })
            } else if let Some(native) = manager.native_slot(slot) {
                match native.decode_body() {
                    Ok(body) => {
                        let position = body.script_position();
                        let (state, scene) = self.restored_native_state(&body);
                        if position.script_slot != 0 {
                            self.resolve_script_position(
                                position.script_slot,
                                position.script_offset,
                            )
                            .map(|name| SlotCoreState {
                                state: state.clone(),
                                scene: scene.clone(),
                                script_position: Some(position),
                                script_name: Some(name),
                            })
                        } else {
                            Some(SlotCoreState {
                                state,
                                scene,
                                script_position: None,
                                script_name: None,
                            })
                        }
                    }
                    Err(_) => None,
                }
            } else {
                None
            };
            if let Some(state) = restored.as_mut() {
                if state.script_name.is_none()
                    && let Some(position) = state.script_position
                    && position.script_slot != 0
                {
                    state.script_name = self.resolve_script_position(
                        position.script_slot,
                        position.script_offset,
                    );
                }
                if let Some(name) = state.script_name.as_deref() {
                    if !self.script_position_valid(name, state.script_position) {
                        return Err(());
                    }
                } else if let Some(position) = state.script_position {
                    if position.script_slot != 0 || position.script_offset != 0 {
                        return Err(());
                    }
                    state.script_position = None;
                }
            }
            restored.ok_or(())
        })();
        let Ok(state) = restored else {
            self.reject_save_load();
            return;
        };
        if let Some(vm) = self.vm.as_mut() {
            let next_state = State::from_snapshot(state.state.clone());
            let next_scene = Scene::from_snapshot(state.scene.clone());
            let fallback_position = vm.script_position();
            let fallback_name = vm.script_name();
            let use_saved = state.script_name.is_some() || state.script_position.is_some();
            let script_name = state.script_name.clone().or(fallback_name);
            let script_position = if use_saved {
                state.script_position
            } else {
                fallback_position
            };
            if vm
                .restore_snapshot(
                    next_state,
                    next_scene.clone(),
                    script_name.as_deref(),
                    script_position,
                )
                .is_err()
            {
                self.reject_save_load();
                return;
            }
            self.scene = next_scene;
            self.pending_load = None;
            self.script_done = false;
        } else {
            self.pending_load = Some(state.clone());
            if let Some(Frontend::Title { state: title }) = self.frontend.as_mut()
                && title.transition_to_game.is_none()
            {
                title.transition_to_game = Some(now_micros);
            }
        }
        self.last_loaded_state = Some(state);
        self.save_ui_loaded = self.save_ui_loaded.saturating_add(1);
        self.save_ui_loaded_slot = Some(slot);
        self.save_ui_last_slot = Some(slot);
        self.save_ui_restored = self.save_ui_restored.saturating_add(1);
        self.close_save_load();
    }

    fn perform_delete_slot(&mut self, slot: u32) {
        let result = match self.save_manager.as_mut() {
            Some(manager) => manager.delete_slot(slot, true, true),
            None => {
                self.save_ui_errors = self.save_ui_errors.saturating_add(1);
                return;
            }
        };
        match result {
            Ok(_) => {
                self.forget_native_slot(slot);
                self.save_ui_deleted = self.save_ui_deleted.saturating_add(1);
                self.save_ui_last_slot = Some(slot);
            }
            Err(_) => {
                self.save_ui_errors = self.save_ui_errors.saturating_add(1);
            }
        }
    }

    fn perform_clear_saves(&mut self) {
        let result = match self.save_manager.as_mut() {
            Some(manager) => manager.clear_all(true, true),
            None => {
                self.save_ui_errors = self.save_ui_errors.saturating_add(1);
                return;
            }
        };
        match result {
            Ok(_) => {
                self.clear_native_slots();
                self.save_ui_cleared = self.save_ui_cleared.saturating_add(1);
                self.save_ui_last_slot = None;
            }
            Err(_) => {
                self.save_ui_errors = self.save_ui_errors.saturating_add(1);
            }
        }
    }

    fn apply_save_load_outcome(&mut self, outcome: SaveLoadOutcome, now_micros: u64) {
        match outcome {
            SaveLoadOutcome::Unchanged
            | SaveLoadOutcome::PageChanged
            | SaveLoadOutcome::ModeChanged
            | SaveLoadOutcome::ConfirmOpened(_)
            | SaveLoadOutcome::ConfirmCancelled => {}
            SaveLoadOutcome::Closed => self.close_save_load(),
            SaveLoadOutcome::Saved {
                slot,
                overwrite,
                autosave,
            } => self.perform_save_slot(slot, overwrite, autosave, now_micros),
            SaveLoadOutcome::Loaded { slot } => self.perform_load_slot(slot, now_micros),
            SaveLoadOutcome::Deleted { slot } => self.perform_delete_slot(slot),
            SaveLoadOutcome::Missing { .. } => {
                self.save_ui_missing = self.save_ui_missing.saturating_add(1);
            }
            SaveLoadOutcome::Cleared => self.perform_clear_saves(),
        }
    }

    fn handle_save_load_input(&mut self, input: &QueuedInput, now_micros: u64) {
        let Some(state) = self.save_load.as_ref() else {
            return;
        };
        if !input.pressed || input.repeat {
            return;
        }
        let mode = state.mode;
        let page = state.page;
        let occupied = self.save_occupied();
        let layout = self
            .save_load_plan
            .layout(&self.config, mode, page, &occupied);
        let outcome = match input.kind {
            abi::INPUT_KEY => {
                let key = if input.physical_key.is_empty() {
                    input.logical_key.as_str()
                } else {
                    input.physical_key.as_str()
                };
                self.save_load
                    .as_mut()
                    .map(|state| {
                        state.handle_key(key, &layout, &occupied, &self.save_load_plan)
                    })
                    .unwrap_or(SaveLoadOutcome::Unchanged)
            }
            abi::INPUT_POINTER_BUTTON if input.button == abi::BUTTON_PRIMARY => {
                match self.interface.base_pointer_u32(input) {
                    Some((x, y)) => self
                        .save_load
                        .as_mut()
                        .map(|state| {
                            state.handle_pointer(
                                x,
                                y,
                                &layout,
                                &occupied,
                                &self.save_load_plan,
                            )
                        })
                        .unwrap_or(SaveLoadOutcome::Unchanged),
                    None => SaveLoadOutcome::Unchanged,
                }
            }
            abi::INPUT_POINTER_BUTTON if input.button == abi::BUTTON_SECONDARY => {
                self.save_load
                    .as_mut()
                    .map(|state| {
                        state.handle_action(
                            SaveLoadAction::Cancel,
                            &layout,
                            &occupied,
                            &self.save_load_plan,
                        )
                    })
                    .unwrap_or(SaveLoadOutcome::Unchanged)
            }
            abi::INPUT_WHEEL => {
                let action = if input.y > 0.0 {
                    SaveLoadAction::PrevPage
                } else {
                    SaveLoadAction::NextPage
                };
                self.save_load
                    .as_mut()
                    .map(|state| state.handle_action(action, &layout, &occupied, &self.save_load_plan))
                    .unwrap_or(SaveLoadOutcome::Unchanged)
            }
            _ => SaveLoadOutcome::Unchanged,
        };
        self.apply_save_load_outcome(outcome, now_micros);
    }

    fn render_save_load_overlay(&self, canvas: &mut canvas::Canvas, now_micros: u64) {
        let Some(state) = self.save_load.as_ref() else {
            return;
        };
        let occupied = self.save_occupied();
        let layout = self
            .save_load_plan
            .layout(&self.config, state.mode, state.page, &occupied);
        let slots: BTreeMap<u32, SaveSlotView> = self
            .save_manager
            .as_ref()
            .map(crate::ui::save_load::views_from_manager)
            .unwrap_or_default();
        self.save_load_plan.draw(
            canvas,
            &layout,
            state,
            &slots,
            self.interface.font.as_ref(),
            Some((&self.autosave_indicator, now_micros)),
        );
    }

    fn is_save_load_task(name: &str) -> bool {
        let lower = name.to_ascii_lowercase();
        lower.contains("saveload") || lower.contains("savedataman")
    }

    fn is_gallery_task(name: &str) -> bool {
        let lower = name.to_ascii_lowercase();
        lower.contains("gallery")
            || lower.contains("cgmode")
            || lower.contains("cgview")
            || lower == "extra"
            || lower.starts_with("extra")
    }

    fn open_gallery(&mut self) {
        if self.gallery.is_some() {
            return;
        }
        self.ensure_save_manager();
        self.gallery = Some(GalleryState::new());
        self.gallery_opened = self.gallery_opened.saturating_add(1);
        self.gallery_last_action = Some("open");
    }

    fn close_gallery(&mut self) {
        self.gallery = None;
        self.save_manager = None;
        self.gallery_closed = self.gallery_closed.saturating_add(1);
        self.gallery_last_action = Some("close");
    }

    fn apply_gallery_outcome(&mut self, outcome: GalleryOutcome) {
        if matches!(outcome, GalleryOutcome::Unchanged) {
            return;
        }
        self.gallery_last_action = Some(outcome.label());
        match outcome {
            GalleryOutcome::OpenedView { .. } => {
                self.gallery_views = self.gallery_views.saturating_add(1);
            }
            GalleryOutcome::ViewMemberChanged | GalleryOutcome::ViewItemChanged { .. } => {
                self.gallery_switches = self.gallery_switches.saturating_add(1);
            }
            GalleryOutcome::ZoomChanged => {
                self.gallery_zooms = self.gallery_zooms.saturating_add(1);
            }
            GalleryOutcome::Locked { .. } => {
                self.gallery_locked_attempts = self.gallery_locked_attempts.saturating_add(1);
            }
            GalleryOutcome::Closed => self.close_gallery(),
            GalleryOutcome::Unchanged
            | GalleryOutcome::Moved
            | GalleryOutcome::Scrolled
            | GalleryOutcome::PageChanged
            | GalleryOutcome::ClosedView => {}
        }
    }

    fn handle_gallery_input(&mut self, input: &QueuedInput, _now_micros: u64) {
        if self.gallery.is_none() || !input.pressed || input.repeat {
            return;
        }
        let outcome = {
            let fallback = SystemDataStore::default();
            let store = self
                .save_manager
                .as_ref()
                .map_or(&fallback, |manager| manager.store());
            match input.kind {
                abi::INPUT_KEY => {
                    let key = if input.physical_key.is_empty() {
                        input.logical_key.as_str()
                    } else {
                        input.physical_key.as_str()
                    };
                    match self.gallery.as_mut() {
                        Some(state) => {
                            state.handle_key(key, &self.gallery_plan, &self.config, store)
                        }
                        None => GalleryOutcome::Unchanged,
                    }
                }
                abi::INPUT_POINTER_BUTTON if input.button == abi::BUTTON_PRIMARY => {
                    let Some((x, y)) = self.interface.base_pointer_u32(input) else {
                        return;
                    };
                    let layout = match self.gallery.as_ref() {
                        Some(state) => self.gallery_plan.layout(&self.config, state, store),
                        None => return,
                    };
                    self.gallery
                        .as_mut()
                        .map(|state| {
                            state.handle_pointer(
                                x,
                                y,
                                &layout,
                                &self.gallery_plan,
                                &self.config,
                                store,
                            )
                        })
                        .unwrap_or(GalleryOutcome::Unchanged)
                }
                abi::INPUT_WHEEL => {
                    let action = if input.y > 0.0 {
                        gallery::GalleryAction::WheelUp
                    } else {
                        gallery::GalleryAction::WheelDown
                    };
                    self.gallery
                        .as_mut()
                        .map(|state| {
                            state.handle_action(
                                action,
                                &self.gallery_plan,
                                &self.config,
                                store,
                            )
                        })
                        .unwrap_or(GalleryOutcome::Unchanged)
                }
                _ => GalleryOutcome::Unchanged,
            }
        };
        self.apply_gallery_outcome(outcome);
    }

    fn render_gallery_overlay(&self, canvas: &mut canvas::Canvas, _now_micros: u64) {
        let Some(state) = self.gallery.as_ref() else {
            return;
        };
        let fallback = SystemDataStore::default();
        let store = self
            .save_manager
            .as_ref()
            .map_or(&fallback, |manager| manager.store());
        let layout = self.gallery_plan.layout(&self.config, state, store);
        let mut visuals = GalleryVisuals::default();
        if let Some(resources) = self.resources.as_ref() {
            let index = resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for global in gallery::visible_preview_globals(&layout) {
                if let Some(name) = self.gallery_plan.preview_name(global)
                    && let Ok(image) = trace::with_purpose("gallery", || index.image(name))
                {
                    visuals.previews.insert(global, image);
                }
            }
            if let Some(id) = gallery::view_image_id(&self.gallery_plan, state)
                && let Some(image) =
                    trace::with_purpose("gallery", || index.image_by_id(id))
            {
                visuals.full = Some(image);
            }
        }
        self.gallery_plan
            .draw(canvas, &layout, state, &visuals, self.interface.font.as_ref());
    }

    fn is_voice_collection_task(name: &str) -> bool {
        let lower = name.to_ascii_lowercase();
        lower.contains("voicecollection") || lower.contains("voice_collection")
    }

    fn is_music_task(name: &str) -> bool {
        let lower = name.to_ascii_lowercase();
        lower.contains("music") || lower.contains("bgmselect") || lower.contains("bgmove")
    }

    fn open_voice_collection(&mut self) {
        if self.voice_collection.is_some() {
            return;
        }
        self.ensure_save_manager();
        self.voice_collection =
            Some(VoiceCollectionState::new(&self.voice_music_plan.params.voice));
        self.audio_ui_opened = self.audio_ui_opened.saturating_add(1);
        self.audio_ui_last_action = Some("open_voice");
    }

    fn open_music_player(&mut self, kind: MusicTaskKind) {
        if self.music_player.is_some() {
            return;
        }
        self.ensure_save_manager();
        self.music_player = Some(MusicPlayerState::new(kind));
        self.audio_ui_opened = self.audio_ui_opened.saturating_add(1);
        self.audio_ui_last_action = Some("open_music");
    }

    fn audio_store_snapshot(&self) -> SystemDataStore {
        self.save_manager
            .as_ref()
            .map(|manager| manager.store().clone())
            .unwrap_or_else(|| self.voice_fallback_store.clone())
    }

    fn commit_audio_store(&mut self, store: SystemDataStore, persist: bool) {
        let mut persisted = false;
        let mut failed = false;
        if let Some(manager) = self.save_manager.as_mut() {
            *manager.store_mut() = store;
            if persist {
                match manager.persist_store() {
                    Ok(_) => persisted = true,
                    Err(_) => failed = true,
                }
            }
        } else {
            self.voice_fallback_store = store;
            if persist {
                failed = true;
            }
        }
        if persist {
            if persisted && !failed {
                self.audio_ui_saves = self.audio_ui_saves.saturating_add(1);
            }
            if failed {
                self.audio_ui_errors = self.audio_ui_errors.saturating_add(1);
            }
        }
    }

    fn handle_voice_collection_input(&mut self, input: &QueuedInput) {
        if self.voice_collection.is_none() || !input.pressed || input.repeat {
            return;
        }
        let mut store = self.audio_store_snapshot();
        let plan = &self.voice_music_plan;
        let config = &self.config;
        let outcome = match input.kind {
            abi::INPUT_KEY => {
                let key = if input.physical_key.is_empty() {
                    input.logical_key.as_str()
                } else {
                    input.physical_key.as_str()
                };
                match self.voice_collection.as_mut() {
                    Some(state) => state.handle_key(key, plan, config, &mut store),
                    None => return,
                }
            }
            abi::INPUT_POINTER_BUTTON if input.button == abi::BUTTON_PRIMARY => {
                let Some((x, y)) = pointer_to_base(config, input).and_then(|(x, y)| {
                    if !x.is_finite()
                        || !y.is_finite()
                        || x < 0.0
                        || y < 0.0
                        || x > f64::from(u32::MAX)
                        || y > f64::from(u32::MAX)
                    {
                        None
                    } else {
                        Some((x.round() as u32, y.round() as u32))
                    }
                }) else {
                    return;
                };
                let Some(state) = self.voice_collection.as_ref() else {
                    return;
                };
                let layout = plan.layout_voice(config, state, &store);
                match self.voice_collection.as_mut() {
                    Some(state) => state.handle_pointer(
                        x,
                        y,
                        &layout,
                        plan,
                        config,
                        &mut store,
                    ),
                    None => return,
                }
            }
            abi::INPUT_WHEEL => {
                let key = if input.y > 0.0 { "ArrowUp" } else { "ArrowDown" };
                match self.voice_collection.as_mut() {
                    Some(state) => state.handle_key(key, plan, config, &mut store),
                    None => return,
                }
            }
            _ => return,
        };
        self.apply_voice_collection_outcome(outcome, store);
    }

    fn apply_voice_collection_outcome(
        &mut self,
        outcome: VoiceCollectionOutcome,
        store: SystemDataStore,
    ) {
        let persist = matches!(
            outcome,
            VoiceCollectionOutcome::FavoriteAdded { .. }
                | VoiceCollectionOutcome::FavoriteRemoved { .. }
                | VoiceCollectionOutcome::Saved
        );
        if persist {
            self.commit_audio_store(store, true);
        }
        self.audio_ui_last_action = Some(outcome.label());
        match outcome {
            VoiceCollectionOutcome::Played { word } => match u16::try_from(word) {
                Ok(voice_id) => self.interface.request_voice(voice_id),
                Err(_) => {
                    self.audio_ui_errors = self.audio_ui_errors.saturating_add(1);
                }
            },
            VoiceCollectionOutcome::Stopped => {
                self.interface.stop_voice();
            }
            VoiceCollectionOutcome::Closed => {
                let was_playing = self
                    .voice_collection
                    .as_ref()
                    .is_some_and(|state| state.playing.is_some());
                if was_playing {
                    self.interface.stop_voice();
                }
                self.voice_collection = None;
                if self.music_player.is_none() && self.gallery.is_none() {
                    self.save_manager = None;
                }
                self.audio_ui_closed = self.audio_ui_closed.saturating_add(1);
            }
            VoiceCollectionOutcome::Unchanged
            | VoiceCollectionOutcome::Moved
            | VoiceCollectionOutcome::Scrolled
            | VoiceCollectionOutcome::CharacterChanged
            | VoiceCollectionOutcome::ModeChanged
            | VoiceCollectionOutcome::FavoriteAdded { .. }
            | VoiceCollectionOutcome::FavoriteRemoved { .. }
            | VoiceCollectionOutcome::Saved => {}
        }
    }

    fn handle_music_player_input(&mut self, input: &QueuedInput) {
        if self.music_player.is_none() || !input.pressed || input.repeat {
            return;
        }
        let mut store = self.audio_store_snapshot();
        let plan = &self.voice_music_plan;
        let config = &self.config;
        let outcome = match input.kind {
            abi::INPUT_KEY => {
                let key = if input.physical_key.is_empty() {
                    input.logical_key.as_str()
                } else {
                    input.physical_key.as_str()
                };
                match self.music_player.as_mut() {
                    Some(state) => state.handle_key(key, plan, config, &mut store),
                    None => return,
                }
            }
            abi::INPUT_POINTER_BUTTON if input.button == abi::BUTTON_PRIMARY => {
                let Some((x, y)) = pointer_to_base(config, input).and_then(|(x, y)| {
                    if !x.is_finite()
                        || !y.is_finite()
                        || x < 0.0
                        || y < 0.0
                        || x > f64::from(u32::MAX)
                        || y > f64::from(u32::MAX)
                    {
                        None
                    } else {
                        Some((x.round() as u32, y.round() as u32))
                    }
                }) else {
                    return;
                };
                let Some(state) = self.music_player.as_ref() else {
                    return;
                };
                let layout = plan.layout_music(config, state, &store);
                match self.music_player.as_mut() {
                    Some(state) => state.handle_pointer(
                        x,
                        y,
                        &layout,
                        plan,
                        &mut store,
                    ),
                    None => return,
                }
            }
            abi::INPUT_WHEEL => {
                let key = if input.y > 0.0 { "ArrowUp" } else { "ArrowDown" };
                match self.music_player.as_mut() {
                    Some(state) => state.handle_key(key, plan, config, &mut store),
                    None => return,
                }
            }
            _ => return,
        };
        self.apply_music_player_outcome(outcome, store);
    }

    fn apply_music_player_outcome(&mut self, outcome: MusicPlayerOutcome, store: SystemDataStore) {
        let persist = matches!(
            outcome,
            MusicPlayerOutcome::FavoriteAdded { .. }
                | MusicPlayerOutcome::FavoriteRemoved { .. }
                | MusicPlayerOutcome::Saved
        );
        if persist {
            self.commit_audio_store(store, true);
        }
        self.audio_ui_last_action = Some(outcome.label());
        let looping = self
            .music_player
            .as_ref()
            .is_none_or(|state| state.looping);
        match outcome {
            MusicPlayerOutcome::Played { word } | MusicPlayerOutcome::Switched { word } => {
                self.interface.audio_queue.push(AudioIntent::Bgm {
                    word,
                    fade_frames: 0,
                    looping,
                });
            }
            MusicPlayerOutcome::Stopped => {
                self.interface.audio_queue.push(AudioIntent::BgmStop);
            }
            MusicPlayerOutcome::LoopingChanged { looping } => {
                if let Some(word) = self
                    .music_player
                    .as_ref()
                    .and_then(|state| state.playing)
                {
                    self.interface.audio_queue.push(AudioIntent::Bgm {
                        word,
                        fade_frames: 0,
                        looping,
                    });
                }
            }
            MusicPlayerOutcome::Closed => {
                let was_playing = self
                    .music_player
                    .as_ref()
                    .is_some_and(|state| state.playing.is_some());
                if was_playing {
                    self.interface.audio_queue.push(AudioIntent::BgmStop);
                }
                self.music_player = None;
                if self.voice_collection.is_none() && self.gallery.is_none() {
                    self.save_manager = None;
                }
                self.audio_ui_closed = self.audio_ui_closed.saturating_add(1);
            }
            MusicPlayerOutcome::Unchanged
            | MusicPlayerOutcome::Moved
            | MusicPlayerOutcome::PageChanged
            | MusicPlayerOutcome::FavoriteAdded { .. }
            | MusicPlayerOutcome::FavoriteRemoved { .. }
            | MusicPlayerOutcome::Saved => {}
        }
    }

    fn render_voice_collection_overlay(&self, canvas: &mut canvas::Canvas) {
        let Some(state) = self.voice_collection.as_ref() else {
            return;
        };
        let store = self
            .save_manager
            .as_ref()
            .map_or(&self.voice_fallback_store, |manager| manager.store());
        let layout = self.voice_music_plan.layout_voice(&self.config, state, store);
        self.voice_music_plan
            .draw_voice(canvas, &layout, state, self.interface.font.as_ref());
    }

    fn render_music_overlay(&self, canvas: &mut canvas::Canvas) {
        let Some(state) = self.music_player.as_ref() else {
            return;
        };
        let store = self
            .save_manager
            .as_ref()
            .map_or(&self.voice_fallback_store, |manager| manager.store());
        let layout =
            self.voice_music_plan.layout_music(&self.config, state, store);
        self.voice_music_plan
            .draw_music(canvas, &layout, state, self.interface.font.as_ref());
    }

    /// Step the boot logo plates or the title screen. Choosing the first
    /// title item begins the title-to-game transition; other items route to
    /// their later system task entry points.
    fn advance_frontend(
        &mut self,
        inputs: &[QueuedInput],
        now_micros: u64,
    ) -> Result<(), NativeFailure> {
        let mut begin_game = false;
        self.render_stats = None;
        let mut start_audio = false;
        let mut start_movie = false;
        if let Some(Frontend::Title { state }) = self.frontend.as_mut() {
            if state.entered_us.is_none() {
                state.entered_us = Some(now_micros);
            }
            let elapsed_us = now_micros.saturating_sub(state.entered_us.unwrap_or(now_micros));
            let transition_us = self
                .ui
                .as_ref()
                .and_then(|pack| pack.title.as_ref())
                .map(|title| ticks_to_micros(title.transition_ticks))
                .unwrap_or(0);
            let in_boot_fade = state.transition_in && elapsed_us < transition_us;
            if !state.audio_attempted {
                state.audio_attempted = true;
                start_audio = true;
            }
            if !state.movie_attempted && !in_boot_fade {
                state.movie_attempted = true;
                start_movie = true;
            }
        }
        if start_audio {
            self.start_title_audio();
        }
        if start_movie {
            self.start_title_movie();
        }
        let boot_at_start = matches!(self.frontend, Some(Frontend::Boot { .. }));
        if let Some(frontend) = self.frontend.as_mut()
            && let Frontend::Boot { player } = frontend
        {
            let skip = inputs.iter().any(|input| {
                input.pressed
                    && !input.repeat
                    && (is_confirm_input(input) || is_primary_click(input))
            });
            if matches!(player.advance(now_micros, skip), BootStepOutcome::Finished) {
                let mut state = TitleState::new(true);
                state.entered_us = Some(now_micros);
                *frontend = Frontend::Title {
                    state: Box::new(state),
                };
            }
        }
        let mut route_event: Option<String> = None;
        let mut pending_task: Option<String> = None;
        let mut unrouted_event = false;
        let mut open_language_list = false;
        let menu_routes: Vec<TitleMenuAction> = self
            .ui
            .as_ref()
            .and_then(|pack| pack.title.as_ref())
            .map(|title| title.menu_routes.clone())
            .unwrap_or_default();
        if !boot_at_start {
            for input in inputs {
                if let Some(overlay) = self.active_overlay() {
                    self.route_overlay_input(overlay, input, now_micros);
                    continue;
                }
                if route_event.is_some() || pending_task.is_some() || open_language_list {
                    break;
                }
                let Some(Frontend::Title { state }) = self.frontend.as_mut() else {
                    break;
                };
                if state.transition_to_game.is_some() || !input.pressed || input.repeat {
                    continue;
                }
                let count = self
                    .ui
                    .as_ref()
                    .and_then(|pack| pack.title.as_ref())
                    .map_or(0, |title| title.items.len());
                if is_key(input, "KeyL") {
                    open_language_list = true;
                    break;
                }
                if count > 0
                    && (is_key(input, "ArrowLeft")
                        || is_key(input, "KeyA")
                        || is_key(input, "ArrowUp")
                        || is_key(input, "KeyW"))
                {
                    state.selection = if state.selection == 0 {
                        count - 1
                    } else {
                        state.selection - 1
                    };
                } else if count > 0
                    && (is_key(input, "ArrowRight")
                        || is_key(input, "KeyD")
                        || is_key(input, "ArrowDown")
                        || is_key(input, "KeyS"))
                {
                    state.selection = (state.selection + 1) % count;
                } else if is_confirm_input(input) {
                    Self::activate_title(
                        state,
                        &menu_routes,
                        state.selection,
                        now_micros,
                        &mut route_event,
                        &mut pending_task,
                        &mut unrouted_event,
                    );
                    break;
                } else if is_primary_click(input)
                    && let Some(title) = self.ui.as_ref().and_then(|pack| pack.title.as_ref())
                    && let Some((x, y)) = pointer_to_base(&self.config, input)
                    && let Some(index) = title_hit(title, x, y)
                {
                    state.selection = index;
                    Self::activate_title(
                        state,
                        &menu_routes,
                        index,
                        now_micros,
                        &mut route_event,
                        &mut pending_task,
                        &mut unrouted_event,
                    );
                    break;
                }
            }
        }
        if open_language_list {
            self.open_language_list();
        }
        if let Some(event) = route_event {
            self.title_menu_action = Some(event.clone());
            if let Some(task) = pending_task {
                *self.title_menu_actions.entry(task.clone()).or_insert(0) += 1;
                if Self::is_options_task(&task) {
                    self.open_options();
                } else if Self::is_save_load_task(&task) {
                    self.open_save_load(SaveLoadMode::Load);
                } else if Self::is_gallery_task(&task) {
                    self.open_gallery();
                } else if Self::is_voice_collection_task(&task) {
                    self.open_voice_collection();
                } else if Self::is_music_task(&task) {
                    self.open_music_player(MusicTaskKind::from_task_name(&task));
                } else if Self::is_manual_task(&task) {
                    self.open_manual();
                } else if Self::is_title_movie_task(&task) {
                    self.title_movie_requests = self.title_movie_requests.saturating_add(1);
                    if let Some(Frontend::Title { state }) = self.frontend.as_mut() {
                        state.movie = None;
                        state.movie_attempted = false;
                    }
                }
                self.title_pending_task = Some(task);
            } else if unrouted_event {
                self.title_unrouted = self.title_unrouted.saturating_add(1);
                self.title_pending_task = Some(event);
            }
        }
        let (mut canvas, _) = canvas::render(
            &self.scene,
            self.config.screen.base_width,
            self.config.screen.base_height,
            &NoTextures,
        )
        .map_err(|_| {
            NativeFailure::new(
                abi::CORE_ERROR,
                "LUCA_FRAME",
                "scene frame could not be rendered",
            )
        })?;
        let mut drawn_frame = false;
        let mut drawn_movie = false;
        let mut transition_label: Option<&'static str> = None;
        if let Some(frontend) = self.frontend.as_mut() {
            match frontend {
                Frontend::Boot { player } => {
                    if let Some(pack) = self.ui.as_ref() {
                        let background = pack.boot_logo.background;
                        if let Some(entry) = pack.boot_logo.entries.get(player.index()) {
                            let alpha = player.alpha(now_micros);
                            ui::draw_boot_logo(&mut canvas, &entry.image, alpha, background);
                        }
                    }
                }
                Frontend::Title { state } => {
                    let entered_us = state.entered_us.unwrap_or(now_micros);
                    let elapsed_us = now_micros.saturating_sub(entered_us);
                    let transition_us = self
                        .ui
                        .as_ref()
                        .and_then(|pack| pack.title.as_ref())
                        .map(|title| ticks_to_micros(title.transition_ticks))
                        .unwrap_or(1);
                    let mut blackout = 0.0f32;
                    let was_transition_in = state.transition_in;
                    if let Some(start) = state.transition_to_game {
                        let since = now_micros.saturating_sub(start);
                        if since >= transition_us {
                            begin_game = true;
                            blackout = 1.0;
                        } else {
                            blackout = since as f32 / transition_us.max(1) as f32;
                        }
                        transition_label = Some("title_to_game");
                    } else if was_transition_in {
                        if elapsed_us < transition_us {
                            blackout = 1.0 - elapsed_us as f32 / transition_us.max(1) as f32;
                            transition_label = Some("boot_to_title");
                        } else {
                            state.transition_in = false;
                        }
                    }
                    let animation_elapsed_us: Option<u64> =
                        if let Some(start) = state.transition_to_game {
                            let base = if was_transition_in { transition_us } else { 0 };
                            Some(
                                start
                                    .saturating_sub(entered_us)
                                    .saturating_sub(base),
                            )
                        } else if was_transition_in {
                            if elapsed_us < transition_us {
                                None
                            } else {
                                Some(elapsed_us.saturating_sub(transition_us))
                            }
                        } else {
                            Some(elapsed_us)
                        };
                    let mut frame: Option<Arc<Image>> = None;
                    if let Some(animation_elapsed_us) = animation_elapsed_us {
                        if let Some(movie) = state.movie.as_mut() {
                            match movie.advance_to(animation_elapsed_us) {
                                Ok(()) => {
                                    frame = Some(Arc::clone(movie.current()));
                                    drawn_movie = true;
                                }
                                Err(_) => {
                                    state.movie = None;
                                    self.title_movie_unsupported =
                                        self.title_movie_unsupported.saturating_add(1);
                                }
                            }
                        }
                        if frame.is_none()
                            && state.movie.is_none()
                            && let Some(title) =
                                self.ui.as_ref().and_then(|pack| pack.title.as_ref())
                            && !title.animation.frames.is_empty()
                            && let Some(resources) = self.resources.as_ref()
                        {
                            let interval_us =
                                ticks_to_micros(title.animation.frame_ticks.max(1)).max(1);
                            let index = usize::try_from(animation_elapsed_us / interval_us)
                                .unwrap_or(usize::MAX)
                                % title.animation.frames.len();
                            if let Some(reference) = title.animation.frames.get(index) {
                                let index_guard = resources
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                frame = index_guard.image(&reference.name).ok();
                            }
                            if frame.is_some() {
                                drawn_frame = true;
                            }
                        }
                    }
                    if let Some(title) = self.ui.as_ref().and_then(|pack| pack.title.as_ref()) {
                        ui::title::draw_title_animated(
                            &mut canvas,
                            title,
                            state.selection,
                            frame.as_ref(),
                            blackout,
                        );
                    }
                }
            }
        }
        if let Some(state) = self.options.as_ref() {
            let layout = self.options_plan.layout(
                &self.config,
                state.page,
                state.settings().len(),
            );
            self.options_plan.draw(
                &mut canvas,
                &layout,
                state,
                self.interface.font.as_ref(),
            );
        }
        self.render_save_load_overlay(&mut canvas, now_micros);
        self.render_gallery_overlay(&mut canvas, now_micros);
        self.render_voice_collection_overlay(&mut canvas);
        self.render_music_overlay(&mut canvas);
        self.render_system_menu_overlay(&mut canvas, now_micros);
        self.render_manual_overlay(&mut canvas);
        self.render_language_list_overlay(&mut canvas);
        self.publish(canvas, now_micros)?;
        self.title_transition = transition_label;
        if drawn_frame {
            self.title_frames_shown = self.title_frames_shown.saturating_add(1);
        }
        if drawn_movie {
            self.title_frames_shown = self.title_frames_shown.saturating_add(1);
            self.title_movie_frames = self.title_movie_frames.saturating_add(1);
        }
        if begin_game {
            self.frontend = None;
            self.title_transition = None;
            self.title_pending_task = None;
            self.stop_title_audio();
            self.start_game();
        }
        Ok(())
    }
    /// Advance the published generation and schedule the next 60 Hz tick.
    ///
    /// The frame is composed at the configured base resolution and mapped to
    /// the host frame; when both agree this is a straight copy.
    fn publish(
        &mut self,
        canvas: canvas::Canvas,
        now_micros: u64,
    ) -> Result<(), NativeFailure> {
        let (frame_width, frame_height) = self.config.screen.frame_size();
        let canvas = if canvas.width == frame_width && canvas.height == frame_height {
            canvas
        } else {
            let same_aspect = u64::from(self.config.screen.base_width.max(1))
                .saturating_mul(u64::from(frame_height.max(1)))
                == u64::from(self.config.screen.base_height.max(1))
                    .saturating_mul(u64::from(frame_width.max(1)));
            let scaled = if same_aspect {
                canvas::scale_canvas(&canvas, frame_width, frame_height)
            } else {
                let (x, y, width, height) = self.config.screen.content_rect();
                canvas::scale_canvas_fit(&canvas, frame_width, frame_height, x, y, width, height)
            };
            scaled.map_err(|_| {
                NativeFailure::new(
                    abi::CORE_ERROR,
                    "LUCA_FRAME",
                    "frame could not be scaled to the host size",
                )
            })?
        };
        let generation = self.generation.checked_add(1).ok_or_else(|| {
            NativeFailure::new(abi::CORE_ERROR, "LUCA_FRAME", "frame generation exhausted")
        })?;
        self.generation = generation;
        self.published = Some(Published {
            generation,
            timestamp_ns: now_micros.saturating_mul(1000),
            pixels: Arc::new(canvas.pixels),
        });
        self.next_tick = due_tick(now_micros).saturating_add(1);
        Ok(())
    }

    fn surface_info(&self) -> abi::SurfaceInfo {
        let (width, height) = self.config.screen.frame_size();
        abi::SurfaceInfo {
            kind: abi::SURFACE_CPU,
            pixel_format: abi::PIXEL_RGBA8,
            color: abi::COLOR_SRGB,
            // Complete game frames are opaque; the host ignores alpha bytes.
            alpha: abi::ALPHA_IGNORED,
            rows: abi::ROWS_TOP_DOWN,
            logical: abi::Extent { width, height },
            raster: abi::Extent { width, height },
            stride: u64::from(width) * 4,
        }
    }
}

fn request(message: &'static str) -> NativeFailure {
    NativeFailure::new(abi::INVALID_ARGUMENT, "LUCA_REQUEST", message)
}

fn state_failure(message: &'static str) -> NativeFailure {
    NativeFailure::new(abi::INVALID_STATE, "LUCA_STATE", message)
}

fn stale(message: &'static str) -> NativeFailure {
    NativeFailure::new(abi::STALE_CONTEXT, "LUCA_STALE", message)
}

fn cancelled() -> NativeFailure {
    NativeFailure::new(abi::CANCELLED, "LUCA_CANCELLED", "session was cancelled")
}

/// Per-session state owned by the ABI lifecycle.
pub struct Session {
    session_epoch: u64,
    context_epoch: u64,
    output_epoch: u64,
    cancelled: AtomicBool,
    audio_stop: Arc<AtomicBool>,
    leases: Arc<AtomicUsize>,
    directories: Option<Directories>,
    pump: Mutex<Pump>,
}

impl Session {
    /// Create a session for the host-provided epoch with a fixed RGBA8 raster.
    pub fn new(session_epoch: u64) -> Self {
        let clock = Box::new(MonotonicClock {
            origin: Instant::now(),
        });
        Self::build(session_epoch, clock, AudioDevice::Native)
    }

    /// Create a session driven by an injected host clock.
    pub fn with_clock<C>(session_epoch: u64, clock: C) -> Self
    where
        C: Clock + Send + Sync + 'static,
    {
        Self::build(session_epoch, Box::new(clock), AudioDevice::Native)
    }

    /// Create a session that uses the requested audio device.
    pub fn with_audio_device(session_epoch: u64, device: AudioDevice) -> Self {
        let clock = Box::new(MonotonicClock {
            origin: Instant::now(),
        });
        Self::build(session_epoch, clock, device)
    }

    /// Create a session driven by an injected clock and audio device.
    pub fn with_clock_and_audio<C>(
        session_epoch: u64,
        clock: C,
        device: AudioDevice,
    ) -> Self
    where
        C: Clock + Send + Sync + 'static,
    {
        Self::build(session_epoch, Box::new(clock), device)
    }

    /// Override the `.info` time tail written by save actions of this
    /// session. Tests use a fixed legal timestamp; production sessions use
    /// the host system clock when no override is set.
    pub fn set_native_save_trailer(&self, trailer: Option<[u16; 8]>) {
        self.lock_pump().save_trailer_override = trailer;
    }

    fn build(session_epoch: u64, clock: Box<dyn Clock + Send + Sync>, device: AudioDevice) -> Self {
        let clock: Arc<dyn Clock + Send + Sync> = Arc::from(clock);
        let audio_stop = Arc::new(AtomicBool::new(false));
        let audio = AudioOutput::new(device, Arc::clone(&audio_stop));
        Self {
            session_epoch,
            context_epoch: CONTEXT_EPOCH,
            output_epoch: OUTPUT_EPOCH,
            cancelled: AtomicBool::new(false),
            audio_stop,
            leases: Arc::new(AtomicUsize::new(0)),
            directories: None,
            pump: Mutex::new(Pump::new(clock, audio)),
        }
    }

    pub fn session_epoch(&self) -> u64 {
        self.session_epoch
    }

    pub fn context_epoch(&self) -> u64 {
        self.context_epoch
    }

    pub fn output_epoch(&self) -> u64 {
        self.output_epoch
    }

    pub fn surface(&self) -> abi::SurfaceInfo {
        self.lock_pump().surface_info()
    }

    /// Install the resolved save/cache directories for this session.
    pub fn with_directories(mut self, directories: Directories) -> Self {
        self.lock_pump().save_directory = Some(directories.save_directory.clone());
        self.directories = Some(directories);
        self
    }

    /// Record the game root used to resolve relative configured save roots.
    pub fn with_game_root(self, game_root: PathBuf) -> Self {
        self.lock_pump().game_root = Some(game_root);
        self
    }

    /// Record the directory holding the discovered engine executable so the
    /// original local save root beside it is discovered read-only.
    pub fn with_executable_directory(self, directory: PathBuf) -> Self {
        self.lock_pump().executable_directory = Some(directory);
        self
    }

    /// Resolved write-scoped directories, when the session was opened with them.
    pub fn directories(&self) -> Option<&Directories> {
        self.directories.as_ref()
    }

    /// Record the native and text configuration files discovered below the
    /// game root; confirmed option changes are written back to these paths
    /// only.
    pub fn set_config_targets(&self, native: Vec<PathBuf>, text: Option<PathBuf>) {
        let mut pump = self.lock_pump();
        pump.native_config_targets = native;
        pump.text_config_target = text;
    }

    /// Write a save container, thumbnail included, below the declared save root.
    pub fn write_save(&self, save: &crate::save::SaveFile, name: &str) -> Result<PathBuf, LucaError> {
        let directories = self.directories.as_ref().ok_or_else(|| {
            LucaError::Invalid("session has no declared save directory".to_string())
        })?;
        directories.save_path(Path::new(name))?;
        save.write(&directories.save_directory, name)
    }

    /// Write one native slot below the declared save directory only.
    pub fn write_native_slot(
        &self,
        draft: &native_save::NativeSlotWrite,
        options: native_save::NativeWriteOptions,
    ) -> Result<native_save::NativeWriteOutcome, LucaError> {
        let directories = self.directories.as_ref().ok_or_else(|| {
            LucaError::Invalid("session has no declared save directory".to_string())
        })?;
        native_save::write_slot(&directories.save_directory, draft, options)
    }

    /// Write a core snapshot back to a native slot below the declared save
    /// directory. The snapshot must carry the opaque original body.
    pub fn write_native_save(
        &self,
        save: &crate::save::SaveFile,
        options: native_save::NativeWriteOptions,
    ) -> Result<native_save::NativeWriteOutcome, LucaError> {
        let draft = native_save::NativeSlotWrite::from_core_save(save)?;
        self.write_native_slot(&draft, options)
    }

    /// Decode the imported system slot when one is present.
    pub fn native_system_data(
        &self,
    ) -> Option<Result<crate::save::system::SystemSaveData, native_save::NativeIssue>> {
        let pump = self.lock_pump();
        pump.native_slots
            .get(&native_save::SYSTEM_SLOT)
            .map(crate::save::system::SystemSaveData::from_import)
    }

    /// Write the native system slot below the declared save directory only.
    pub fn write_native_system(
        &self,
        system: &crate::save::system::SystemSaveData,
        options: native_save::NativeWriteOptions,
    ) -> Result<native_save::NativeWriteOutcome, LucaError> {
        let directories = self.directories.as_ref().ok_or_else(|| {
            LucaError::Invalid("session has no declared save directory".to_string())
        })?;
        system.write(&directories.save_directory, options)
    }

    /// Persist shared system progress (native system slot when loaded and the
    /// core sidecar) below the declared save directory only.
    pub fn persist_system_data(
        &self,
        store: &crate::save::system::SystemDataStore,
        options: native_save::NativeWriteOptions,
    ) -> Result<crate::save::system::SystemWriteOutcome, LucaError> {
        let directories = self.directories.as_ref().ok_or_else(|| {
            LucaError::Invalid("session has no declared save directory".to_string())
        })?;
        store.persist(&directories.save_directory, options)
    }

    /// Read original slot samples from `directory` without modifying them and
    /// import the valid slots into this session. Rejected or unsupported
    /// files are counted and leave any previously imported slot untouched;
    /// the running session continues with its state unchanged.
    pub fn import_native_saves(&self, directory: &Path) -> Result<native_save::NativeDirectoryImport, LucaError> {
        let report = native_save::import_directory(directory)?;
        let mut pump = self.lock_pump();
        pump.native_slots_rejected += report.rejected.len();
        pump.native_slots_ignored += report.ignored;
        pump.native_slots_skipped += report.skipped;
        for rejection in &report.rejected {
            *pump
                .native_reject_reasons
                .entry(rejection.kind.label())
                .or_insert(0) += 1;
        }
        for slot in &report.slots {
            pump.track_native_slot(slot);
        }
        Ok(report)
    }

    /// Verified native body fields recovered from imported slots, keyed by slot.
    pub fn native_body_states(&self) -> BTreeMap<u32, NativeBodyState> {
        self.lock_pump().native_bodies.clone()
    }

    /// Verified native body fields recovered for one imported slot.
    pub fn native_body_state(&self, slot: u32) -> Option<NativeBodyState> {
        self.lock_pump().native_bodies.get(&slot).cloned()
    }

    /// Core snapshot restored by the last save/load UI load, when the slot
    /// carried one (written natively by this core or a legacy fallback).
    pub fn last_loaded_state(&self) -> Option<SlotCoreState> {
        self.lock_pump().last_loaded_state.clone()
    }

    /// Verified script position of the running VM, when a script is active.
    pub fn current_script_position(&self) -> Option<NativeScriptPosition> {
        self.lock_pump()
            .vm
            .as_ref()
            .and_then(|vm| vm.script_position())
    }

    /// Name of the active scenario script, when one is running.
    pub fn current_script_name(&self) -> Option<String> {
        self.lock_pump()
            .vm
            .as_ref()
            .and_then(|vm| vm.script_name())
    }

    /// Centre of an interactive HUD action in base-resolution coordinates.
    pub fn hud_action_center(&self, action: HudAction) -> Option<(f64, f64)> {
        let pump = self.lock_pump();
        let layout = pump.interface.current_hud_layout();
        if !layout.interactive() {
            return None;
        }
        layout.button(action).map(|button| {
            (
                f64::from(button.rect.x) + f64::from(button.rect.width) / 2.0,
                f64::from(button.rect.y) + f64::from(button.rect.height) / 2.0,
            )
        })
    }

    /// Centre of a title-menu item matching the requested route in
    /// base-resolution coordinates. Returns `None` while not on the title or
    /// when the title exposes no matching item.
    pub fn title_action_center(&self, action: &TitleMenuAction) -> Option<(f64, f64)> {
        let pump = self.lock_pump();
        if !matches!(pump.frontend, Some(Frontend::Title { .. })) {
            return None;
        }
        let title = pump.ui.as_ref()?.title.as_ref()?;
        let index = title
            .menu_routes
            .iter()
            .position(|route| route == action)?;
        let item = title.items.get(index)?;
        Some((
            f64::from(item.x) + f64::from(item.width) / 2.0,
            f64::from(item.y) + f64::from(item.height) / 2.0,
        ))
    }

    /// Centre of a system-menu item in base-resolution coordinates.
    pub fn system_menu_action_center(&self, action: SystemMenuAction) -> Option<(f64, f64)> {
        let pump = self.lock_pump();
        pump.system_menu_plan
            .layout(&pump.config)
            .items
            .iter()
            .find(|item| item.action == action)
            .map(|item| {
                (
                    f64::from(item.rect.x) + f64::from(item.rect.width) / 2.0,
                    f64::from(item.rect.y) + f64::from(item.rect.height) / 2.0,
                )
            })
    }

    /// Centre of a save/load grid cell in base-resolution coordinates.
    pub fn save_load_cell_center(
        &self,
        mode: SaveLoadMode,
        page: usize,
        index: usize,
    ) -> Option<(f64, f64)> {
        let pump = self.lock_pump();
        let occupied = pump.save_occupied();
        let layout = pump
            .save_load_plan
            .layout(&pump.config, mode, page, &occupied);
        layout.cells.get(index).map(|cell| {
            (
                f64::from(cell.rect.x) + f64::from(cell.rect.width) / 2.0,
                f64::from(cell.rect.y) + f64::from(cell.rect.height) / 2.0,
            )
        })
    }

    /// Centre of the save/load overwrite/delete confirmation button in
    /// base-resolution coordinates.
    pub fn save_load_confirm_yes_center(&self) -> Option<(f64, f64)> {
        let pump = self.lock_pump();
        let state = pump.save_load.as_ref()?;
        state.confirm()?;
        let occupied = pump.save_occupied();
        let layout = pump
            .save_load_plan
            .layout(&pump.config, state.mode, state.page, &occupied);
        Some((
            f64::from(layout.dialog_yes.x) + f64::from(layout.dialog_yes.width) / 2.0,
            f64::from(layout.dialog_yes.y) + f64::from(layout.dialog_yes.height) / 2.0,
        ))
    }

    /// Slot number of a save/load grid cell.
    pub fn save_load_cell_slot(&self, mode: SaveLoadMode, page: usize, index: usize) -> Option<u32> {
        let pump = self.lock_pump();
        let occupied = pump.save_occupied();
        pump.save_load_plan
            .layout(&pump.config, mode, page, &occupied)
            .cells
            .get(index)
            .map(|cell| cell.slot)
    }

    fn lock_pump(&self) -> MutexGuard<'_, Pump> {
        self.pump
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Boot the scenario-flow VM on this session's pump.
    pub fn attach_boot_script(
        &self,
        resources: Arc<Mutex<ResourceIndex>>,
        boot: BootScript,
        profile: ScriptProfile,
    ) {
        self.attach_boot_script_with_engine(resources, boot, profile, None);
    }

    /// Boot the scenario-flow VM with the executable profile that drives the
    /// boot-logo plan.
    pub fn attach_boot_script_with_engine(
        &self,
        resources: Arc<Mutex<ResourceIndex>>,
        boot: BootScript,
        profile: ScriptProfile,
        engine: Option<&EngineProfile>,
    ) {
        self.attach_boot_script_with_config(resources, boot, profile, engine, None);
    }

    /// Boot the scenario-flow VM with an explicit global configuration; when
    /// absent the configuration is derived from the profile and resources.
    pub fn attach_boot_script_with_config(
        &self,
        resources: Arc<Mutex<ResourceIndex>>,
        boot: BootScript,
        profile: ScriptProfile,
        engine: Option<&EngineProfile>,
        config: Option<GlobalConfig>,
    ) {
        self.lock_pump()
            .install(resources, boot, profile, engine, config);
    }

    /// Record why boot discovery failed to select a script.
    ///
    /// The session stays alive without a scenario VM and exposes the failure
    /// through diagnostics instead of panicking.
    pub fn record_boot_failure(&self, failure: BootFailure) {
        self.lock_pump().boot_failure = Some(failure);
    }

    /// Snapshot the runtime boundaries, diagnostics and event categories
    /// reached by this session without changing its pump state.
    pub fn diagnostics(&self) -> RuntimeDiagnostics {
        let pump = self.lock_pump();
        let phase = match (&pump.frontend, &pump.vm) {
            (Some(Frontend::Boot { .. }), _) => RuntimePhase::Boot,
            (Some(Frontend::Title { .. }), _) => RuntimePhase::Title,
            (None, Some(_)) => RuntimePhase::Scenario,
            (None, None) => RuntimePhase::Idle,
        };
        let waiting = match pump.interface.pending {
            PendingWait::None => RuntimeWait::None,
            PendingWait::Message => RuntimeWait::Message,
            PendingWait::MessageWait => RuntimeWait::MessageWait,
            PendingWait::Select => RuntimeWait::Select,
        };
        let (
            records,
            unrecorded,
            unrecorded_by_opcode,
            unrecorded_reasons,
            unresolved_conditions,
            unimplemented,
            events,
        ) =
            if let Some(vm) = pump.vm.as_ref() {
                let mut events = RuntimeEvents::default();
                for event in vm.events() {
                    match &event.kind {
                        EventKind::Message(_) => events.messages += 1,
                        EventKind::Clear => events.clears += 1,
                        EventKind::MessageWait => events.message_waits += 1,
                        EventKind::MessageArSet(_) => events.message_ar_sets += 1,
                        EventKind::FadeWindow(_) => events.fade_windows += 1,
                        EventKind::Select(_) => events.selects += 1,
                        EventKind::CloseWindow(_) => events.close_windows += 1,
                        EventKind::LogBegin(_) => events.log_begin += 1,
                        EventKind::LogBreak => events.log_break += 1,
                        EventKind::LogEnd(_) => events.log_end += 1,
                        EventKind::Audio(command) => {
                            use crate::vm::audio::AudioCommand as VmAudio;
                            match command {
                                VmAudio::Bgm(_) => events.audio_bgm += 1,
                                VmAudio::Se(_) => events.audio_se += 1,
                                VmAudio::Voice { .. } => events.audio_voice += 1,
                                VmAudio::VoiceStop => events.audio_voice_stop += 1,
                                VmAudio::Volume(_) => events.audio_volume += 1,
                                VmAudio::SeStop
                                | VmAudio::BgmPush
                                | VmAudio::BgmPop
                                | VmAudio::BgmAsyncFadeStop => events.audio_other += 1,
                            }
                        }
                        EventKind::Control(command) => {
                            use crate::vm::flag::ControlEvent;
                            match command {
                                ControlEvent::Init { .. } => events.control_init += 1,
                                ControlEvent::Stop { .. } => events.control_stop += 1,
                                ControlEvent::SkipScopeBegin
                                | ControlEvent::SkipScopeEnd => events.control_skip_scope += 1,
                            }
                        }
                        EventKind::Movie(_) => events.movies += 1,
                    }
                }
                (
                    vm.trace().len(),
                    vm.unrecorded(),
                    vm.unrecorded_by_opcode().clone(),
                    vm.unrecorded_reasons().clone(),
                    vm.unresolved_conditions(),
                    vm.unimplemented().clone(),
                    events,
                )
            } else {
                (
                    0,
                    0,
                    BTreeMap::new(),
                    BTreeMap::new(),
                    0,
                    BTreeMap::new(),
                    RuntimeEvents::default(),
                )
            };
        let backlog_layout = pump.interface.backlog_layout();
        let (
            task_active,
            task_started,
            task_completed,
            task_ticks,
            task_registered,
            task_unimplemented,
            task_unimplemented_total,
            task_compat,
            task_compat_total,
        ) = match pump.task_registry.as_ref() {
            Some(registry) => (
                registry.active_tasks(),
                registry.started(),
                registry.completed(),
                registry.ticks(),
                registry.registered_handlers(),
                registry.unimplemented().clone(),
                registry.unimplemented_total(),
                registry.compat().clone(),
                registry.compat_total(),
            ),
            None => (
                Vec::new(),
                0,
                0,
                0,
                0,
                BTreeMap::new(),
                0,
                BTreeMap::new(),
                0,
            ),
        };
        let save_occupied = pump.save_occupied();
        let save_ui_layout = pump.save_load.as_ref().map(|state| {
            pump.save_load_plan
                .layout(&pump.config, state.mode, state.page, &save_occupied)
        });
        let save_ui_confirm = pump.save_load.as_ref().and_then(|state| {
            state.confirm().map(|confirm| match confirm {
                SaveConfirmKind::Overwrite(_) => "overwrite",
                SaveConfirmKind::Delete(_) => "delete",
                SaveConfirmKind::QuickSave(_) => "quick_save",
                SaveConfirmKind::ClearAll => "clear_all",
            })
        });
        let save_ui_slot_hash = pump.save_manager.as_ref().map_or(0, |manager| {
            let mut lines: Vec<String> = manager
                .native_slots()
                .values()
                .map(NativeSlotImport::summary_line)
                .collect();
            for slot in manager.fallback_slots().keys() {
                lines.push(format!("fallback={slot:03}"));
            }
            lines.sort();
            native_save::fnv1a64(lines.join("\n").as_bytes())
        });
        let gallery_fallback_store = SystemDataStore::default();
        let gallery_store = pump
            .save_manager
            .as_ref()
            .map_or(&gallery_fallback_store, |manager| manager.store());
        let gallery_unlocked = pump.gallery_plan.catalog.unlocked_count(gallery_store);
        let gallery_locked = pump
            .gallery_plan
            .catalog
            .item_count
            .saturating_sub(gallery_unlocked);
        let audio_store = pump
            .save_manager
            .as_ref()
            .map_or(&pump.voice_fallback_store, |manager| manager.store());
        let voice_favorites = audio_store.progress().voice_favorites.len();
        let music_favorites = audio_store.progress().music_favorites.len();
        let resource_trace = trace::global_summary();
        let parity_violations = parity::global_violation_count();
        let parity_categories = parity::global_categories();
        let body_totals = native_bodies_totals(&pump.native_bodies);
        RuntimeDiagnostics {
            phase,
            waiting,
            script_done: pump.script_done,
            records,
            unrecorded,
            unrecorded_by_opcode,
            unrecorded_reasons,
            unresolved_conditions,
            unimplemented,
            outcomes: pump.outcomes.clone(),
            events,
            window_visible: pump.interface.window_visible,
            message_visible: pump.interface.message.is_some(),
            message_frame: pump
                .interface
                .message
                .as_ref()
                .and_then(|view| view.window.frame_index),
            select_visible: pump.interface.select.is_some(),
            select_style: if pump.interface.select_plan.has_sheet() {
                "sheet"
            } else {
                "fallback"
            },
            select_items: pump
                .interface
                .select
                .as_ref()
                .map_or(0, |view| view.menu.items.len()),
            select_focus: pump
                .interface
                .select
                .as_ref()
                .map_or(0, |view| view.menu.focus),
            select_state_count: pump.interface.select_plan.diagnostics.states,
            audio_started: pump.audio.is_started(),
            render: pump.render_stats,
            title_items: pump
                .ui
                .as_ref()
                .and_then(|pack| pack.title.as_ref())
                .map_or(0, |title| title.items.len()),
            ui: pump.ui.as_ref().map(|pack| pack.diagnostics.clone()),
            title_animation_frames: pump.title_frames_shown,
            title_movie_frames: pump.title_movie_frames,
            title_movie_unsupported: pump.title_movie_unsupported,
            title_audio_source: pump.title_audio_source,
            title_menu_action: pump.title_menu_action.clone(),
            title_menu_actions: pump.title_menu_actions.clone(),
            title_unrouted: pump.title_unrouted,
            title_pending_task: pump.title_pending_task.clone(),
            title_transition: pump.title_transition,
            hud_visible: pump.interface.hud_visible(),
            hud_buttons: pump.interface.hud.buttons().len(),
            hud_skin: pump.interface.hud.skin().as_str(),
            hud_action: pump.interface.hud_action.map(HudAction::as_str),
            hud_panel: pump.interface.panel.map(HudAction::as_str),
            hud_requests: pump.interface.hud_requests.clone(),
            hud_blocked: pump.interface.hud_blocked,
            reading_auto: pump.interface.reading.auto,
            reading_skip: pump.interface.reading.skip,
            skip_scope_depth: pump.interface.reading.skip_scope_depth,
            auto_advances: pump.interface.reading.auto_advances,
            skip_advances: pump.interface.reading.skip_advances,
            skip_blocked: pump.interface.reading.skip_blocked,
            voice_active: pump.interface.voice.active,
            voice_started: pump.interface.voice.started,
            voice_interrupted: pump.interface.voice.interrupted,
            voice_dropped: pump.interface.voice.dropped,
            voice_stopped: pump.interface.voice.stopped,
            voice_missing: pump.interface.voice.missing,
            backlog_open: pump.interface.backlog.open,
            backlog_entries: pump.interface.backlog.entries.len(),
            backlog_lines: backlog_layout.total_lines,
            backlog_scroll: backlog_layout.scroll,
            backlog_pages: backlog_layout.pages,
            backlog_page: backlog_layout.page,
            backlog_chapters: pump.interface.backlog.chapter_count(),
            backlog_replays: pump.interface.backlog.replays,
            backlog_voice: pump.interface.backlog.last_replay,
            options_open: pump.options.is_some(),
            options_page: pump.options.as_ref().map_or(0, |state| state.page),
            options_pages: crate::ui::options::OPTIONS_PAGES.len(),
            options_focus: pump.options.as_ref().map_or(0, |state| state.focus),
            options_items: pump.options.as_ref().map_or(0, |state| state.settings().len()),
            options_dirty: pump.options.as_ref().is_some_and(|state| state.dirty),
            options_applied: pump.options_applied,
            options_cancelled: pump.options_cancelled,
            options_restored_defaults: pump.options_restored_defaults,
            save_ui_open: pump.save_load.is_some(),
            save_ui_mode: pump.save_load.as_ref().map(|state| state.mode.label()),
            save_ui_page: pump.save_load.as_ref().map_or(0, |state| state.page),
            save_ui_pages: pump.save_load_plan.diagnostics.pages,
            save_ui_focus: pump.save_load.as_ref().map_or(0, |state| state.focus),
            save_ui_slots: save_ui_layout.as_ref().map_or(0, |layout| layout.cells.len()),
            save_ui_occupied: save_occupied.len(),
            save_ui_confirm,
            save_ui_saved: pump.save_ui_saved,
            save_ui_native_writes: pump.save_ui_native_writes,
            save_ui_loaded: pump.save_ui_loaded,
            save_ui_deleted: pump.save_ui_deleted,
            save_ui_fallbacks: pump.save_ui_fallbacks,
            save_ui_autosaves: pump.save_ui_autosaves,
            save_ui_cleared: pump.save_ui_cleared,
            save_ui_missing: pump.save_ui_missing,
            save_ui_errors: pump.save_ui_errors,
            save_ui_load_rejected: pump.save_ui_load_rejected,
            save_ui_restored: pump.save_ui_restored,
            save_ui_last_slot: pump.save_ui_last_slot,
            save_ui_loaded_slot: pump.save_ui_loaded_slot,
            save_ui_save_roots: pump.save_ui_save_roots,
            save_ui_native_roots: pump.save_ui_native_roots,
            save_ui_read_only_roots: pump.save_ui_read_only_roots,
            save_ui_read_only_slots: pump.save_ui_read_only_slots,
            save_ui_save_root_invalid: pump.save_ui_save_root_invalid,
            autosave_active: pump.autosave_indicator.active,
            autosave_total: pump.autosave_indicator.total,
            save_ui_slot_hash,
            gallery_open: pump.gallery.is_some(),
            gallery_mode: pump.gallery.as_ref().map(|state| state.mode.label()),
            gallery_page: pump.gallery.as_ref().map_or(0, |state| state.page),
            gallery_pages: pump.gallery_plan.catalog.pages.len(),
            gallery_focus: pump.gallery.as_ref().map_or(0, |state| state.focus),
            gallery_scroll_row: pump.gallery.as_ref().map_or(0, |state| state.scroll_row),
            gallery_zoom: pump.gallery.as_ref().map_or(100, |state| state.zoom),
            gallery_item: pump
                .gallery
                .as_ref()
                .filter(|state| state.mode == GalleryMode::View)
                .map(|state| state.view_global),
            gallery_member: pump.gallery.as_ref().map_or(0, |state| state.view_member),
            gallery_items: pump.gallery_plan.catalog.item_count,
            gallery_unlocked,
            gallery_locked,
            gallery_opened: pump.gallery_opened,
            gallery_closed: pump.gallery_closed,
            gallery_views: pump.gallery_views,
            gallery_locked_attempts: pump.gallery_locked_attempts,
            gallery_switches: pump.gallery_switches,
            gallery_zooms: pump.gallery_zooms,
            gallery_last_action: pump.gallery_last_action,
            voice_open: pump.voice_collection.is_some(),
            voice_mode: pump.voice_collection.as_ref().map(|state| state.mode.label()),
            voice_character: pump.voice_collection.as_ref().and_then(|state| state.character),
            voice_voices: pump.voice_music_plan.params.voice.total_voices(),
            voice_favorites,
            voice_focus: pump.voice_collection.as_ref().map_or(0, |state| state.focus),
            voice_playing: pump
                .voice_collection
                .as_ref()
                .and_then(|state| state.playing),
            voice_plays: pump.voice_collection.as_ref().map_or(0, |state| state.plays),
            voice_stops: pump.voice_collection.as_ref().map_or(0, |state| state.stops),
            voice_favorites_added: pump
                .voice_collection
                .as_ref()
                .map_or(0, |state| state.favorites_added),
            voice_favorites_removed: pump
                .voice_collection
                .as_ref()
                .map_or(0, |state| state.favorites_removed),
            voice_saves: pump.voice_collection.as_ref().map_or(0, |state| state.saves),
            music_open: pump.music_player.is_some(),
            music_kind: pump.music_player.as_ref().map(|state| state.kind.label()),
            music_mode: pump.music_player.as_ref().map(|state| state.mode.label()),
            music_tracks: pump.voice_music_plan.music.len(),
            music_favorites,
            music_focus: pump.music_player.as_ref().map_or(0, |state| state.focus),
            music_playing: pump
                .music_player
                .as_ref()
                .and_then(|state| state.playing),
            music_looping: pump
                .music_player
                .as_ref()
                .is_some_and(|state| state.looping),
            music_plays: pump.music_player.as_ref().map_or(0, |state| state.plays),
            music_stops: pump.music_player.as_ref().map_or(0, |state| state.stops),
            music_switches: pump.music_player.as_ref().map_or(0, |state| state.switches),
            audio_ui_opened: pump.audio_ui_opened,
            audio_ui_closed: pump.audio_ui_closed,
            audio_ui_saves: pump.audio_ui_saves,
            audio_ui_errors: pump.audio_ui_errors,
            audio_ui_last_action: pump.audio_ui_last_action,
            system_menu_open: pump.system_menu.is_some(),
            system_menu_items: pump.system_menu_plan.items.len(),
            system_menu_focus: pump.system_menu.as_ref().map_or(0, |state| state.focus),
            system_menu_confirm: pump
                .system_menu
                .as_ref()
                .and_then(|state| state.confirm.as_ref().map(SystemMenuConfirmKind::label)),
            system_menu_opened: pump.system_menu_opened,
            system_menu_closed: pump.system_menu_closed,
            system_menu_routes: pump.system_menu_routes,
            system_menu_last_action: pump.system_menu_last_action,
            system_menu_actions: pump.system_menu_actions.clone(),
            system_menu_errors: pump.system_menu_errors,
            system_menu_quick_saves: pump.system_menu_quick_saves,
            system_menu_quick_loads: pump.system_menu_quick_loads,
            system_menu_clears: pump.system_menu_clears,
            system_menu_exits: pump.system_menu_exits,
            back_to_title: pump.back_to_title_count,
            language_list_open: pump.language_list.is_some(),
            language_list_focus: pump.language_list.as_ref().map_or(0, |state| state.focus),
            language_list_confirm: pump
                .language_list
                .as_ref()
                .is_some_and(|state| state.confirm.is_some()),
            language_list_languages: pump.system_menu_plan.language_options.len(),
            language_current: pump.config.language_tag(),
            language_indicator_visible: pump.language_list.is_some()
                || pump.system_menu.is_some(),
            language_switches: pump.language_switches,
            manual_open: pump.manual.is_some(),
            manual_page: pump.manual.map_or(0, |manual| manual.page),
            manual_pages: pump.system_menu_plan.manual_names.len(),
            manual_opened: pump.manual_opened,
            title_movie_requests: pump.title_movie_requests,
            native_slots_imported: pump.native_slots.len(),
            native_slots_rejected: pump.native_slots_rejected,
            native_slots_ignored: pump.native_slots_ignored,
            native_slots_skipped: pump.native_slots_skipped,
            native_reject_reasons: pump.native_reject_reasons.clone(),
            native_import_hash: native_slots_digest(&pump.native_slots),
            native_body_decoded: body_totals.decoded,
            native_body_verified_fields: body_totals.verified_fields,
            native_body_unknown_fields: body_totals.unknown_fields,
            native_body_unknown_bytes: body_totals.unknown_bytes,
            native_body_state_hash: body_totals.digest,
            task_active,
            task_started,
            task_completed,
            task_ticks,
            task_registered,
            task_unimplemented,
            task_unimplemented_total,
            task_compat,
            task_compat_total,
            boot_failure: pump.boot_failure.clone(),
            resource_trace_requests: resource_trace.requests,
            resource_trace_fallbacks: resource_trace.fallbacks,
            resource_trace_missing: resource_trace.missing,
            resource_trace_dropped: resource_trace.dropped,
            resource_trace_digest: resource_trace.digest_hex(),
            parity_violations,
            parity_categories,
            input_ignored: pump.input_ignored,
            input_debounced: pump.input_debounced,
        }
    }

    fn check_identity(&self, identity: abi::FrameIdentity) -> Result<(), NativeFailure> {
        if identity.session_epoch != 0 && identity.session_epoch != self.session_epoch {
            return Err(stale("frame identity belongs to another session"));
        }
        if identity.output_epoch != 0 && identity.output_epoch != self.output_epoch {
            return Err(stale("frame identity belongs to another output epoch"));
        }
        Ok(())
    }

    fn validate_event(&self, event: &abi::InputEvent) -> Result<QueuedInput, NativeFailure> {
        if !matches!(
            event.kind,
            abi::INPUT_KEY
                | abi::INPUT_POINTER_MOVE
                | abi::INPUT_POINTER_BUTTON
                | abi::INPUT_WHEEL
                | abi::INPUT_WINDOW
                | abi::INPUT_POINTER_CANCEL
        ) {
            return Err(request("input event kind is not supported"));
        }
        if event.pressed > 1 || event.repeat > 1 {
            return Err(request("pressed and repeat must be zero or one"));
        }
        if event.window.focused > 1 || event.window.suspended > 1 {
            return Err(request("window booleans must be zero or one"));
        }
        if !event.x.is_finite() || !event.y.is_finite() || !event.window.scale_factor.is_finite()
        {
            return Err(request("input coordinates must be finite"));
        }
        if matches!(event.kind, abi::INPUT_POINTER_BUTTON | abi::INPUT_POINTER_CANCEL)
            && !(abi::BUTTON_PRIMARY..=5).contains(&event.button)
        {
            return Err(request("pointer button is not supported"));
        }
        self.check_identity(event.displayed)?;
        let physical_key = unsafe { event.physical_key.text(PHYSICAL_KEY_LIMIT) }
            .map_err(|_| request("physical key is not valid UTF-8"))?
            .to_owned();
        let logical_key = unsafe { event.logical_key.text(LOGICAL_KEY_LIMIT) }
            .map_err(|_| request("logical key is not valid UTF-8"))?
            .to_owned();
        Ok(QueuedInput {
            kind: event.kind,
            pressed: event.pressed != 0,
            repeat: event.repeat != 0,
            button: event.button,
            physical_key,
            logical_key,
            x: event.x,
            y: event.y,
            displayed: event.displayed,
            window: QueuedWindow {
                drawable_width: event.window.drawable_width,
                drawable_height: event.window.drawable_height,
                focused: event.window.focused != 0,
                suspended: event.window.suspended != 0,
            },
        })
    }

    /// Copy host input events into the ordered session queue.
    pub fn input(&self, events: &[abi::InputEvent]) -> Result<(), NativeFailure> {
        if events.len() > MAX_INPUT_EVENTS {
            return Err(request("too many input events in one call"));
        }
        if self.is_cancelled() {
            return Err(cancelled());
        }
        let mut records = Vec::with_capacity(events.len());
        for event in events {
            records.push(self.validate_event(event)?);
        }
        let mut pump = self.lock_pump();
        if pump.inputs.len() + records.len() > INPUT_QUEUE_CAPACITY {
            return Err(NativeFailure::new(
                abi::CAPACITY,
                "LUCA_INPUT_QUEUE",
                "input queue is full",
            ));
        }
        pump.inputs.extend(records);
        Ok(())
    }

    /// Pause or resume the pump. Unknown controls are unsupported.
    pub fn control(&self, command: u32) -> Result<(), NativeFailure> {
        if self.is_cancelled() {
            return Err(cancelled());
        }
        let mut pump = self.lock_pump();
        match command {
            abi::CONTROL_PAUSE => {
                if pump.finished {
                    return Err(state_failure("session already finished"));
                }
                pump.paused = true;
                pump.audio.set_paused(true);
                Ok(())
            }
            abi::CONTROL_RESUME => {
                if pump.finished {
                    return Err(state_failure("session already finished"));
                }
                pump.paused = false;
                pump.audio.set_paused(false);
                Ok(())
            }
            _ => Err(NativeFailure::new(
                abi::UNSUPPORTED,
                "LUCA_UNSUPPORTED",
                "control command is not supported",
            )),
        }
    }

    /// Snapshot the ABI-visible session state.
    pub fn state(&self) -> abi::SessionState {
        let pump = self.lock_pump();
        let state = if self.is_cancelled() || pump.finished {
            abi::SESSION_FINISHED
        } else if pump.paused {
            abi::SESSION_PAUSED
        } else {
            abi::SESSION_RUNNING
        };
        abi::SessionState {
            state,
            flags: 0,
            context_epoch: self.context_epoch,
            output_epoch: self.output_epoch,
            error: abi::Error::default(),
        }
    }

    /// Step the pump on the host clock and return the current frame lease.
    ///
    /// `previous` names the frame the host already holds; an identity from a
    /// different session or output epoch is rejected as stale, and an exact
    /// match reports `FRAME_UNCHANGED` without granting another lease.
    pub fn frame(&self, previous: abi::FrameIdentity) -> Result<abi::FrameSurface, NativeFailure> {
        if self.is_cancelled() {
            return Err(cancelled());
        }
        self.check_identity(previous)?;
        let mut pump = self.lock_pump();
        let now = pump.clock.now_micros();
        pump.advance(now)?;
        if previous.generation > pump.generation {
            return Err(stale("frame identity is ahead of the published generation"));
        }
        let mut surface = abi::FrameSurface {
            state: abi::FRAME_PENDING,
            reserved: 0,
            identity: abi::FrameIdentity {
                session_epoch: self.session_epoch,
                output_epoch: self.output_epoch,
                generation: pump.generation,
            },
            timestamp_ns: 0,
            info: pump.surface_info(),
            cpu: abi::CpuLease {
                pixels: abi::Bytes::EMPTY,
                owner: ptr::null_mut(),
                release: None,
            },
        };
        if let Some(published) = &pump.published {
            surface.identity.generation = published.generation;
            surface.timestamp_ns = published.timestamp_ns;
            if previous == surface.identity {
                surface.state = abi::FRAME_UNCHANGED;
            } else {
                surface.cpu = lease_cpu(&published.pixels, &self.leases, |pixels| pixels.as_slice())
                    .ok_or_else(|| {
                        NativeFailure::new(
                            abi::CAPACITY,
                            "LUCA_FRAME_LEASES",
                            "too many unreleased CPU frame leases",
                        )
                    })?;
                surface.state = abi::FRAME_READY;
            }
        }
        Ok(surface)
    }

    /// Queue one playback operation on the session audio output.
    ///
    /// The audio worker starts lazily on the first playback command; pause
    /// stops mixing and `close` drains and joins the worker.
    pub fn send_audio(&self, command: AudioCommand) -> Result<(), NativeFailure> {
        if self.is_cancelled() {
            return Err(cancelled());
        }
        let mut pump = self.lock_pump();
        pump.audio.send(command).map_err(|_| {
            NativeFailure::new(
                abi::CORE_ERROR,
                "LUCA_AUDIO",
                "audio output is unavailable",
            )
        })
    }

    /// Drop the session's reference to the last published frame.
    ///
    /// Leases already handed to the host own their pixel buffer, so they stay
    /// readable and releasable after this call and after `close`.
    pub fn release_frame(&self) {
        let mut pump = self.lock_pump();
        pump.published = None;
    }

    /// Drain and stop session audio, then release the published frame.
    ///
    /// Called by the ABI `close` callback before the handle is forgotten.
    pub fn close(&self) -> Result<(), NativeFailure> {
        let mut pump = self.lock_pump();
        pump.published = None;
        pump.audio.close().map_err(|_| {
            NativeFailure::new(
                abi::CORE_ERROR,
                "LUCA_AUDIO",
                "audio output could not be drained",
            )
        })
    }

    /// Publish cancellation to the owner thread. Safe to call concurrently
    /// with ordinary lifecycle calls and on an already cancelled session.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.audio_stop.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn lease_count(&self) -> usize {
        self.leases.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn lease_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.leases)
    }
}

fn native_slots_digest(slots: &BTreeMap<u32, NativeSlotImport>) -> u64 {
    if slots.is_empty() {
        return 0;
    }
    let joined = slots
        .values()
        .map(NativeSlotImport::summary_line)
        .collect::<Vec<String>>()
        .join("\n");
    native_save::fnv1a64(joined.as_bytes())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct NativeBodyTotals {
    decoded: usize,
    verified_fields: usize,
    unknown_fields: usize,
    unknown_bytes: usize,
    digest: u64,
}

fn native_bodies_totals(bodies: &BTreeMap<u32, NativeBodyState>) -> NativeBodyTotals {
    let mut totals = NativeBodyTotals {
        decoded: bodies.len(),
        ..NativeBodyTotals::default()
    };
    let mut lines = Vec::with_capacity(bodies.len());
    for (slot, state) in bodies {
        totals.verified_fields += state.verified_fields;
        totals.unknown_fields += state.unknown_fields;
        totals.unknown_bytes += state.unknown_bytes;
        lines.push(format!("slot={slot:03} {}", state.summary_line()));
    }
    if !lines.is_empty() {
        totals.digest = native_save::fnv1a64(lines.join("\n").as_bytes());
    }
    totals
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::AtomicU64;
    use std::time::Duration;

    use crate::font::atlas::Atlas;
    use crate::font::metrics::MetricsTable;
    use crate::script;

    use super::*;

    const RASTER_WIDTH: u32 = crate::config::ENGINE_FALLBACK_WIDTH;
    const RASTER_HEIGHT: u32 = crate::config::ENGINE_FALLBACK_HEIGHT;

    struct FakeClock(Arc<AtomicU64>);

    impl Clock for FakeClock {
        fn now_micros(&self) -> u64 {
            self.0.load(Ordering::Acquire)
        }
    }

    fn clocked_session(epoch: u64) -> (Session, Arc<AtomicU64>) {
        let now = Arc::new(AtomicU64::new(0));
        let session = Session::with_clock(epoch, FakeClock(Arc::clone(&now)));
        (session, now)
    }

    fn key_event(physical: &'static str, logical: &'static str, pressed: u32) -> abi::InputEvent {
        abi::InputEvent {
            kind: abi::INPUT_KEY,
            pressed,
            repeat: 0,
            button: 0,
            physical_key: abi::Bytes::from_static(physical.as_bytes()),
            logical_key: abi::Bytes::from_static(logical.as_bytes()),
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
        }
    }

    fn adopt(surface: abi::FrameSurface, epoch: u64) -> abi::CpuFrame {
        unsafe { abi::CpuFrame::adopt(surface, epoch) }.expect("lease is valid")
    }

    fn code(error: &NativeFailure) -> String {
        let diagnostic = error.diagnostic();
        String::from_utf8_lossy(&diagnostic.code[..diagnostic.code_len as usize]).into_owned()
    }

    /// Frame publication advances only when the injected host clock reaches a
    /// 60 Hz tick; a frozen clock returns immediately without real-time waits.
    #[test]
    fn session_step_is_clock_driven() {
        let (session, now) = clocked_session(7);
        let first = session.frame(abi::FrameIdentity::default()).expect("first frame");
        assert_eq!(first.state, abi::FRAME_READY);
        assert_eq!(first.identity.session_epoch, 7);
        assert_eq!(first.identity.output_epoch, OUTPUT_EPOCH);
        assert_eq!(first.identity.generation, 1);
        assert_eq!(first.timestamp_ns, 0);
        assert_eq!(first.info.raster.width, RASTER_WIDTH);
        assert_eq!(first.info.raster.height, RASTER_HEIGHT);
        assert_eq!(first.info.stride, u64::from(RASTER_WIDTH) * 4);
        assert_eq!(first.info.pixel_format, abi::PIXEL_RGBA8);
        assert_eq!(first.validate_cpu(7), Ok(()));

        let lease = adopt(first, 7);
        let identity = lease.identity();
        assert_eq!(
            lease.pixels().len(),
            (RASTER_WIDTH as usize) * (RASTER_HEIGHT as usize) * 4
        );
        assert_eq!(session.lease_count(), 1);
        drop(lease);
        assert_eq!(session.lease_count(), 0);

        // Frozen clock: no new generation, no lease, no real-time sleep.
        let started = Instant::now();
        for _ in 0..100 {
            let surface = session.frame(identity).expect("frozen poll");
            assert_eq!(surface.state, abi::FRAME_UNCHANGED);
            assert_eq!(surface.identity, identity);
            assert!(surface.cpu.release.is_none());
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "frame polls on a frozen clock must not wait for real time"
        );
        assert_eq!(now.load(Ordering::Acquire), 0);

        // Reaching the next 60 Hz deadline publishes generation 2 stably.
        now.store(frame_micros(1), Ordering::Release);
        let second = session.frame(identity).expect("second tick");
        assert_eq!(second.state, abi::FRAME_READY);
        assert_eq!(second.identity.generation, 2);
        assert_ne!(second.identity, identity);
        assert_eq!(second.timestamp_ns, frame_micros(1) * 1000);
        let lease = adopt(second, 7);
        assert_eq!(lease.identity().generation, 2);
        let second_identity = lease.identity();
        drop(lease);
        let unchanged = session.frame(second_identity).expect("unchanged poll");
        assert_eq!(unchanged.state, abi::FRAME_UNCHANGED);
        assert_eq!(unchanged.identity, second_identity);
    }

    /// Identities from another session, output epoch or a future generation
    /// must be rejected instead of being reported as unchanged.
    #[test]
    fn stale_epoch_frames_are_rejected() {
        let (session, _now) = clocked_session(7);
        let first = session.frame(abi::FrameIdentity::default()).expect("first frame");
        let current = first.identity;
        drop(adopt(first, 7));

        for previous in [
            abi::FrameIdentity {
                session_epoch: 8,
                ..current
            },
            abi::FrameIdentity {
                output_epoch: current.output_epoch + 1,
                ..current
            },
            abi::FrameIdentity {
                generation: current.generation + 1,
                ..current
            },
        ] {
            let error = session.frame(previous).expect_err("stale identity");
            assert_eq!(error.status, abi::STALE_CONTEXT);
            assert_eq!(code(&error), "LUCA_STALE");
        }

        let mut event = key_event("Enter", "Enter", 1);
        event.displayed = abi::FrameIdentity {
            session_epoch: 8,
            ..current
        };
        let error = session.input(&[event]).expect_err("stale input frame");
        assert_eq!(error.status, abi::STALE_CONTEXT);

        // A surface from this session cannot be adopted under another epoch.
        let fresh = session
            .frame(abi::FrameIdentity::default())
            .expect("fresh request");
        assert_eq!(fresh.state, abi::FRAME_READY);
        assert_eq!(
            unsafe { abi::CpuFrame::adopt(fresh, 8) }.err(),
            Some(abi::STALE_CONTEXT)
        );
        assert_eq!(session.lease_count(), 0);
    }

    /// Each lease is released exactly once, at most three are outstanding,
    /// and outstanding leases survive `release_frame` and session close.
    #[test]
    fn frame_lease_released_once() {
        let (session, _now) = clocked_session(7);
        let first = session.frame(abi::FrameIdentity::default()).expect("first frame");
        assert_eq!(first.state, abi::FRAME_READY);
        assert_eq!(session.lease_count(), 1);
        let lease = adopt(first, 7);
        assert_eq!(session.lease_count(), 1);
        drop(lease);
        assert_eq!(session.lease_count(), 0);

        let mut surfaces = Vec::new();
        for _ in 0..3 {
            let surface = session.frame(abi::FrameIdentity::default()).expect("lease");
            assert_eq!(surface.state, abi::FRAME_READY);
            surfaces.push(surface);
        }
        assert_eq!(session.lease_count(), 3);
        let error = session.frame(abi::FrameIdentity::default()).expect_err("fourth lease");
        assert_eq!(error.status, abi::CAPACITY);
        assert_eq!(code(&error), "LUCA_FRAME_LEASES");

        let returned = surfaces.pop().expect("three surfaces");
        drop(adopt(returned, 7));
        assert_eq!(session.lease_count(), 2);
        let replacement = session.frame(abi::FrameIdentity::default()).expect("lease again");
        assert_eq!(replacement.state, abi::FRAME_READY);
        assert_eq!(session.lease_count(), 3);
        drop(adopt(replacement, 7));
        assert_eq!(session.lease_count(), 2);

        let leases = session.lease_counter();
        session.release_frame();
        drop(session);
        for surface in surfaces {
            let lease = adopt(surface, 7);
            assert_eq!(
                lease.pixels().len(),
                (RASTER_WIDTH as usize) * (RASTER_HEIGHT as usize) * 4
            );
            drop(lease);
        }
        assert_eq!(leases.load(Ordering::Acquire), 0);
    }

    /// Pause and resume move the reported state; a paused pump ignores clock
    /// advance until it resumes.
    #[test]
    fn control_pauses_and_resumes_the_pump() {
        let (session, now) = clocked_session(7);
        let first = session.frame(abi::FrameIdentity::default()).expect("first frame");
        let identity = first.identity;
        drop(adopt(first, 7));

        session.control(abi::CONTROL_PAUSE).expect("pause");
        assert_eq!(session.state().state, abi::SESSION_PAUSED);
        now.store(frame_micros(1), Ordering::Release);
        let held = session.frame(identity).expect("paused poll");
        assert_eq!(held.state, abi::FRAME_UNCHANGED);
        assert_eq!(held.identity, identity);

        session.control(abi::CONTROL_RESUME).expect("resume");
        assert_eq!(session.state().state, abi::SESSION_RUNNING);
        let next = session.frame(identity).expect("resumed poll");
        assert_eq!(next.state, abi::FRAME_READY);
        assert_eq!(next.identity.generation, 2);
        drop(adopt(next, 7));

        let error = session.control(abi::CONTROL_RETRY).expect_err("retry");
        assert_eq!(error.status, abi::UNSUPPORTED);

        session.cancel();
        assert_eq!(session.state().state, abi::SESSION_FINISHED);
        assert_eq!(
            session.frame(abi::FrameIdentity::default()).expect_err("cancelled frame").status,
            abi::CANCELLED
        );
        assert_eq!(
            session.control(abi::CONTROL_PAUSE).expect_err("cancelled control").status,
            abi::CANCELLED
        );
    }

    /// The queue keeps host event order and owns copies after the host memory
    /// goes away; malformed events and overflow are rejected.
    #[test]
    fn input_queue_preserves_order_and_copies_host_storage() {
        let (session, _now) = clocked_session(7);
        let expected = ["KeyA", "KeyB", "KeyC"];
        let mut events = Vec::new();
        {
            let physical = expected.map(str::to_owned);
            let logical = [String::from("a"), String::from("b"), String::from("c")];
            for index in 0..3 {
                events.push(abi::InputEvent {
                    kind: abi::INPUT_KEY,
                    pressed: 1,
                    repeat: 0,
                    button: 0,
                    physical_key: abi::Bytes::new(physical[index].as_bytes()),
                    logical_key: abi::Bytes::new(logical[index].as_bytes()),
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
                });
            }
            session.input(&events).expect("events queue");
        }
        drop(events);

        {
            let pump = session.lock_pump();
            let queued: Vec<_> = pump.inputs.iter().collect();
            assert_eq!(queued.len(), 3);
            for (index, item) in queued.iter().enumerate() {
                assert_eq!(item.physical_key, expected[index]);
                assert_eq!(item.logical_key, ["a", "b", "c"][index]);
                assert!(item.pressed);
                assert!(!item.repeat);
                assert!(item.window.focused);
            }
        }

        let mut bad = key_event("KeyA", "a", 1);
        bad.pressed = 2;
        assert_eq!(
            session.input(&[bad]).expect_err("bad pressed").status,
            abi::INVALID_ARGUMENT
        );
        let mut bad_kind = key_event("KeyA", "a", 1);
        bad_kind.kind = 99;
        assert_eq!(
            session.input(&[bad_kind]).expect_err("bad kind").status,
            abi::INVALID_ARGUMENT
        );
        let mut bad_utf8 = key_event("KeyA", "a", 1);
        let invalid = [0xffu8, 0xfe];
        bad_utf8.logical_key = abi::Bytes::new(&invalid);
        assert_eq!(
            session.input(&[bad_utf8]).expect_err("bad utf8").status,
            abi::INVALID_ARGUMENT
        );

        // The queue stays ordered and bounded.
        for _ in 0..15 {
            let batch: Vec<_> = (0..MAX_INPUT_EVENTS)
                .map(|_| key_event("KeyA", "a", 1))
                .collect();
            session.input(&batch).expect("batch queues");
        }
        let remaining = INPUT_QUEUE_CAPACITY - 3 - 15 * MAX_INPUT_EVENTS;
        let tail: Vec<_> = (0..remaining)
            .map(|_| key_event("KeyA", "a", 1))
            .collect();
        session.input(&tail).expect("tail fits");
        assert_eq!(
            session
                .input(&[key_event("KeyA", "a", 1)])
                .expect_err("queue full")
                .status,
            abi::CAPACITY
        );
        let pump = session.lock_pump();
        assert_eq!(pump.inputs.len(), INPUT_QUEUE_CAPACITY);
        assert_eq!(pump.inputs.front().expect("front").physical_key, "KeyA");
        assert_eq!(pump.inputs.back().expect("back").physical_key, "KeyA");
    }

    /// Repeated polls on a frozen clock must return immediately rather than
    /// sleeping or spinning for the next host tick.
    #[test]
    fn no_wallclock_sleep() {
        let (session, now) = clocked_session(7);
        let first = session.frame(abi::FrameIdentity::default()).expect("first frame");
        let identity = first.identity;
        drop(adopt(first, 7));

        let started = Instant::now();
        for _ in 0..100 {
            let surface = session.frame(identity).expect("frozen poll");
            assert_eq!(surface.state, abi::FRAME_UNCHANGED);
            let state = session.state();
            assert_eq!(state.state, abi::SESSION_RUNNING);
            session.input(&[key_event("Enter", "Enter", 1)]).expect("input");
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "pump polls must not sleep until the next deadline"
        );
        assert_eq!(now.load(Ordering::Acquire), 0);
    }

    /// Runtime diagnostics keep the identifiers and counts needed to report a
    /// gap; task yields, fast-forward stops and VM failures are never folded
    /// into an anonymous "unsupported" total.
    #[test]
    fn runtime_diagnostics_keep_yield_and_error_categories() {
        let mut outcomes = VmOutcomeCounts::default();
        outcomes.record(StepOutcome::Task { id: 2 });
        outcomes.record(StepOutcome::Task { id: 4 });
        outcomes.record(StepOutcome::Task { id: 2 });
        outcomes.record(StepOutcome::FastForwardStop { value: 255 });
        outcomes.record(StepOutcome::Waiting { until_micros: 42 });
        outcomes.record(StepOutcome::Message);
        outcomes.record(StepOutcome::Select);
        assert_eq!(outcomes.task_yields, BTreeMap::from([(2, 2), (4, 1)]));
        assert_eq!(outcomes.fast_forward_stops, BTreeMap::from([(255, 1)]));
        assert_eq!(outcomes.waiting, 1);
        assert_eq!(outcomes.last_wait_until_micros, Some(42));
        assert_eq!(outcomes.message_suspensions, 1);
        assert_eq!(outcomes.select_suspensions, 1);

        assert_eq!(
            RuntimeFailure::classify(&LucaError::Invalid("expression syntax".to_string())),
            RuntimeFailure::Expression
        );
        assert_eq!(
            RuntimeFailure::classify(&LucaError::Invalid(
                "return stack underflow".to_string()
            )),
            RuntimeFailure::ReturnStackUnderflow
        );
        assert_eq!(
            RuntimeFailure::classify(&LucaError::Unsupported("codec".to_string())).as_str(),
            "unsupported"
        );

        let mut events = RuntimeEvents {
            audio_bgm: 1,
            audio_se: 2,
            audio_voice: 3,
            audio_other: 4,
            ..RuntimeEvents::default()
        };
        assert_eq!(events.audio_total(), 10);
        events.messages += 1;
        assert_eq!(events.messages, 1);
    }

    fn fixture_font() -> FontFace {
        let cell = 5usize;
        let width = 10usize;
        let height = 11usize;
        let mut pixels = vec![0u8; width * height * 4];
        for row in 0..2usize {
            for column in 0..2usize {
                let id = (row * 2 + column) as u8;
                let alpha = if id == 0 { 0 } else { 255 };
                for line in 0..cell {
                    let start = ((row * cell + line) * width + column * cell) * 4;
                    for pixel in 0..cell {
                        let at = start + pixel * 4;
                        pixels[at..at + 4].copy_from_slice(&[255, 255, 255, alpha]);
                    }
                }
            }
        }
        let metrics = MetricsTable::parse(&crate::fixtures::metrics_table(
            4,
            &[[0, 4, 0], [0, 4, 0], [0, 4, 0], [0, 4, 0]],
            &[(u32::from('A') as u16, 1), (u32::from('B') as u16, 2)],
            &[],
        ))
        .expect("fixture metrics");
        let image = Image {
            width: width as u32,
            height: height as u32,
            pixels,
            anchor: [0, 0],
            canvas: None,
        };
        FontFace::from_atlas(Atlas::new(image, metrics).expect("fixture atlas"))
    }

    fn fixture_words(values: &[u16]) -> Vec<u8> {
        values.iter().flat_map(|value| value.to_le_bytes()).collect()
    }

    fn fixture_text16(body: &mut Vec<u8>, text: &str) {
        let units: Vec<u16> = text.encode_utf16().collect();
        body.extend_from_slice(&u16::try_from(units.len()).expect("short").to_le_bytes());
        for unit in units {
            body.extend_from_slice(&unit.to_le_bytes());
        }
        if !text.is_empty() {
            body.extend_from_slice(&0u16.to_le_bytes());
        }
    }

    fn fixture_message_voice(jp: &str, voice_id: u16) -> crate::fixtures::Instr {
        let mut body = voice_id.to_le_bytes().to_vec();
        fixture_text16(&mut body, jp);
        fixture_text16(&mut body, "");
        fixture_text16(&mut body, "");
        body.push(0x0b);
        let mut params = vec![0u8; 4];
        params.extend_from_slice(&body);
        crate::fixtures::Instr::new(36, 3, params)
    }

    fn fixture_message(jp: &str) -> crate::fixtures::Instr {
        fixture_message_voice(jp, 1)
    }

    fn fixture_hud_plan(root: &Path) -> (crate::config::GlobalConfig, crate::ui::hud::HudControlPlan) {
        fixture_package(
            root,
            "parts/hud.PAK",
            &[
                ("hud_skip_640", fixture_solid(20, 10, [200, 40, 40, 255])),
                ("hud_auto_640", fixture_solid(20, 10, [40, 200, 40, 255])),
                ("hud_voice_640", fixture_solid(20, 10, [40, 40, 200, 255])),
                ("hud_menu_640", fixture_solid(20, 10, [200, 200, 40, 255])),
                ("hud_backlog_640", fixture_solid(20, 10, [40, 200, 200, 255])),
                ("hud_save_640", fixture_solid(20, 10, [200, 40, 200, 255])),
                ("hud_load_640", fixture_solid(20, 10, [200, 120, 40, 255])),
                ("hud_close_640", fixture_solid(20, 10, [120, 120, 120, 255])),
            ],
        );
        let index = ResourceIndex::open(root).expect("hud index");
        let names = index.named_entries();
        let config = GlobalConfig::with_frame(640, 360);
        let hud = crate::ui::hud::discover_with_names(&index, &names, &config, None);
        (config, hud)
    }

    fn hud_button_click(
        interface: &Interface,
        action: crate::ui::hud::HudAction,
    ) -> QueuedInput {
        let layout = interface.current_hud_layout();
        let button = layout.button(action).expect("hud button present");
        let x = f64::from(button.rect.x) + f64::from(button.rect.width) / 2.0;
        let y = f64::from(button.rect.y) + f64::from(button.rect.height) / 2.0;
        let mut click = pointer_click(x, y);
        click.x = x;
        click.y = y;
        click
    }

    fn fixture_select_sheet() -> Vec<u8> {
        let width = 320usize;
        let height = 160usize;
        let mut pixels = vec![[0u8; 4]; width * height];
        for (y0, y1, color) in [
            (5usize, 45usize, [220u8, 220, 240, 255]),
            (55usize, 100usize, [20u8, 40, 90, 255]),
            (110usize, 150usize, [240u8, 200, 60, 255]),
        ] {
            for y in y0..y1 {
                for x in 20..300usize {
                    pixels[y * width + x] = color;
                }
            }
        }
        crate::fixtures::cz0_pixels(320, 160, move |x, y| {
            pixels[y as usize * width + x as usize]
        })
    }

    fn fixture_indicator_sheet() -> Vec<u8> {
        let width = 320usize;
        let height = 200usize;
        let cell_w = width / 4;
        let cell_h = height / 5;
        crate::fixtures::cz0_pixels(320, 200, move |x, y| {
            let cell_x = x as usize % cell_w;
            let cell_y = y as usize % cell_h;
            if cell_x >= 2 && cell_y >= 2 && cell_x + 2 < cell_w && cell_y + 2 < cell_h {
                let frame = (x as usize / cell_w) as u8;
                let tone = 240u8.saturating_sub(frame.saturating_mul(40));
                [tone, tone, 250, 255]
            } else {
                [0, 0, 0, 0]
            }
        })
    }

    fn fixture_select(variable: u16, jp: &str) -> crate::fixtures::Instr {
        let mut body = fixture_words(&[variable, 0, 0, 0]);
        fixture_text16(&mut body, jp);
        fixture_text16(&mut body, "");
        fixture_text16(&mut body, "");
        body.extend_from_slice(&fixture_words(&[0, 2]));
        let mut params = vec![0u8; 2];
        params.extend_from_slice(&body);
        crate::fixtures::Instr::new(40, 1, params)
    }

    fn pointer_click(x: f64, y: f64) -> QueuedInput {
        QueuedInput {
            kind: abi::INPUT_POINTER_BUTTON,
            pressed: true,
            repeat: false,
            button: abi::BUTTON_PRIMARY,
            physical_key: String::new(),
            logical_key: String::new(),
            x,
            y,
            displayed: abi::FrameIdentity::default(),
            window: QueuedWindow {
                drawable_width: RASTER_WIDTH,
                drawable_height: RASTER_HEIGHT,
                focused: true,
                suspended: false,
            },
        }
    }

    fn pointer_event(kind: u32, pressed: bool, button: u32, x: f64, y: f64) -> QueuedInput {
        QueuedInput {
            kind,
            pressed,
            repeat: false,
            button,
            physical_key: String::new(),
            logical_key: String::new(),
            x,
            y,
            displayed: abi::FrameIdentity::default(),
            window: QueuedWindow {
                drawable_width: RASTER_WIDTH,
                drawable_height: RASTER_HEIGHT,
                focused: true,
                suspended: false,
            },
        }
    }

    fn wheel_input(delta_y: f64) -> QueuedInput {
        QueuedInput {
            kind: abi::INPUT_WHEEL,
            pressed: false,
            repeat: false,
            button: 0,
            physical_key: String::new(),
            logical_key: String::new(),
            x: 0.0,
            y: delta_y,
            displayed: abi::FrameIdentity::default(),
            window: QueuedWindow {
                drawable_width: RASTER_WIDTH,
                drawable_height: RASTER_HEIGHT,
                focused: true,
                suspended: false,
            },
        }
    }

    fn fixture_log_begin(text: &str) -> crate::fixtures::Instr {
        let mut body = fixture_words(&[0]);
        body.push(0);
        fixture_text16(&mut body, text);
        fixture_text16(&mut body, "");
        fixture_text16(&mut body, "");
        body.push(0x10);
        let mut params = vec![0u8; 4];
        params.extend_from_slice(&body);
        crate::fixtures::Instr::new(43, 3, params)
    }

    fn fixture_log_break() -> crate::fixtures::Instr {
        crate::fixtures::Instr::new(44, 0, Vec::new())
    }

    fn fixture_log_end(code: u16) -> crate::fixtures::Instr {
        crate::fixtures::Instr::new(45, 0, code.to_le_bytes().to_vec())
    }

    fn fixture_backlog_plan(
        root: &Path,
        bar_width: u16,
        bar_height: u16,
        background: [u8; 4],
    ) -> (
        crate::config::GlobalConfig,
        crate::ui::hud::HudControlPlan,
        BacklogPlan,
    ) {
        let (config, hud) = fixture_hud_plan(root);
        let bar_name = format!("BackLogBar_{}", config.screen.base_width);
        fixture_package(
            root,
            "parts/backlog.PAK",
            &[
                (
                    bar_name.as_str(),
                    fixture_solid(bar_width, bar_height, [180, 180, 180, 255]),
                ),
                (
                    "backlog_texture",
                    fixture_solid(
                        fits_u16(config.screen.base_width),
                        fits_u16(config.screen.base_height),
                        background,
                    ),
                ),
            ],
        );
        let index = ResourceIndex::open(root).expect("backlog index");
        let names = index.named_entries();
        let backlog =
            crate::ui::backlog::discover_with_names(&index, &names, &config, None);
        (config, hud, backlog)
    }

    fn fits_u16(value: u32) -> u16 {
        u16::try_from(value).expect("fixture frame fits u16")
    }

    fn interface_canvas_hash(
        interface: &Interface,
        width: u32,
        height: u32,
    ) -> u64 {
        let mut canvas = canvas::Canvas::new(width, height).expect("canvas");
        interface.render(&mut canvas);
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for byte in &canvas.pixels {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }

    /// A message blocks until clicked: the first click completes the reveal and
    /// the second acknowledges the line. A choice menu waits for a pointer
    /// choice, writes the index into the destination variable and only then
    /// lets the script end.
    #[test]
    fn interface_waits_for_click_and_choice() {
        let script_bytes = crate::fixtures::script(&[
            fixture_message("A"),
            fixture_select(6001, "A$dB"),
            crate::fixtures::Instr::new(25, 0, Vec::new()),
        ]);
        let decoded = script::decode(&script_bytes).expect("fixture decodes");
        let mut vm = Vm::with_seed(1);
        vm.set_host_blocking(true);
        vm.begin("main", decoded);
        let mut interface = Interface::new(
            Some(fixture_font()),
            &GlobalConfig::with_frame(RASTER_WIDTH, RASTER_HEIGHT),
            MessageWindowPlan::empty(),
            HudControlPlan::empty(),
            SelectPlan::empty(),
            BacklogPlan::empty(),
    );

        assert_eq!(vm.step(64).expect("message suspends"), StepOutcome::Message);
        interface.consume(&mut vm, 0);
        assert_eq!(interface.pending, PendingWait::Message);
        assert!(interface.window_visible);
        let view = interface.message.as_ref().expect("message view");
        assert_eq!(view.layout.characters, 1);
        assert_eq!(view.feed.revealed(), 0);

        // First click finishes the reveal but keeps waiting for the next one.
        interface.handle_input(Some(&mut vm), &pointer_click(960.0, 540.0), 1_000);
        assert_eq!(interface.pending, PendingWait::Message);
        assert!(interface.message.as_ref().expect("view").feed.finished());
        interface.handle_input(Some(&mut vm), &pointer_click(960.0, 540.0), 1_000);
        assert_eq!(interface.pending, PendingWait::None);

        assert_eq!(vm.step(64).expect("select suspends"), StepOutcome::Select);
        interface.consume(&mut vm, 1_000);
        assert_eq!(interface.pending, PendingWait::Select);
        let menu = interface.select.as_ref().expect("select view");
        assert_eq!(menu.menu.items.len(), 2);
        assert_eq!(menu.menu.focus, 0);
        let second = menu.menu.items[1].rect;

        // Pointer input is already in base-frame coordinates and hits the
        // asset-derived rectangle; cancel keeps the menu open.
        let cancel_key = QueuedInput {
            kind: abi::INPUT_KEY,
            pressed: true,
            repeat: false,
            button: 0,
            physical_key: "Escape".to_string(),
            logical_key: "Escape".to_string(),
            x: 0.0,
            y: 0.0,
            displayed: abi::FrameIdentity::default(),
            window: QueuedWindow {
                drawable_width: RASTER_WIDTH,
                drawable_height: RASTER_HEIGHT,
                focused: true,
                suspended: false,
            },
        };
        interface.handle_input(Some(&mut vm), &cancel_key, 1_500);
        assert_eq!(interface.pending, PendingWait::Select);
        assert_eq!(interface.select.as_ref().expect("still open").menu.focus, 0);

        let (x, y) = second.center();
        assert!(x > 0 && y > 0, "fallback layout still places choices on the frame");
        interface.handle_input(Some(&mut vm), &pointer_click(f64::from(x), f64::from(y)), 2_000);
        assert_eq!(interface.pending, PendingWait::None);
        assert!(interface.select.is_none());
        assert_eq!(vm.state().int(6001), 1, "chosen index written to variable");

        assert_eq!(vm.step(64).expect("script ends"), StepOutcome::Ended);
    }

    fn select_driver(
        config: &GlobalConfig,
        plan: &SelectPlan,
        script_bytes: &[u8],
    ) -> (Vm, Interface) {
        let decoded = script::decode(script_bytes).expect("fixture decodes");
        let mut vm = Vm::with_seed(1);
        vm.set_host_blocking(true);
        vm.begin("main", decoded);
        let mut interface = Interface::new(
            Some(fixture_font()),
            config,
            MessageWindowPlan::empty(),
            HudControlPlan::empty(),
            plan.clone(),
            BacklogPlan::empty(),
    );
        assert_eq!(vm.step(64).expect("select suspends"), StepOutcome::Select);
        interface.consume(&mut vm, 0);
        assert_eq!(interface.pending, PendingWait::Select);
        (vm, interface)
    }

    fn key_input(name: &str, x: f64, y: f64) -> QueuedInput {
        QueuedInput {
            kind: abi::INPUT_KEY,
            pressed: true,
            repeat: false,
            button: 0,
            physical_key: name.to_string(),
            logical_key: name.to_string(),
            x,
            y,
            displayed: abi::FrameIdentity::default(),
            window: QueuedWindow {
                drawable_width: RASTER_WIDTH,
                drawable_height: RASTER_HEIGHT,
                focused: true,
                suspended: false,
            },
        }
    }

    /// Choice geometry, focus highlight and selection come from the sheet and
    /// a replayable input sequence leaves the same frames and variable state.
    #[test]
    fn select_interface_follows_assets_and_replays_input_deterministically() {
        let root = fixture_root("select-assets");
        fixture_package(
            &root,
            "parts/select.PAK",
            &[("SELECT", fixture_select_sheet())],
        );
        let index = ResourceIndex::open(&root).expect("index");
        let names = index.named_entries();
        let config = GlobalConfig::with_frame(640, 360);
        let plan = crate::ui::select::discover_with_names(&index, &names, &config, None);
        assert!(plan.has_sheet());
        let script_bytes = crate::fixtures::script(&[
            fixture_select(6001, "A$dB$dA"),
            crate::fixtures::Instr::new(25, 0, Vec::new()),
        ]);

        let run = || {
            let (mut vm, mut interface) = select_driver(&config, &plan, &script_bytes);
            let mut hashes = Vec::new();
            let render_hash = |interface: &Interface| {
                let mut canvas = canvas::Canvas::new(640, 360).expect("canvas");
                interface.render(&mut canvas);
                let mut hash = 0xcbf2_9ce4_8422_2325u64;
                for byte in &canvas.pixels {
                    hash ^= u64::from(*byte);
                    hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
                }
                (hash, canvas)
            };
            let (first_hash, first_canvas) = render_hash(&interface);
            assert!(
                first_canvas.pixels.as_chunks::<4>().0.iter().any(|pixel| {
                    pixel[0] == 20 && pixel[1] == 40 && pixel[2] == 90 && pixel[3] == 255
                }),
                "normal items paint the sheet band color"
            );
            assert!(
                !first_canvas.pixels.as_chunks::<4>().0.iter().any(|pixel| {
                    pixel[0] == 46 && pixel[1] == 126 && pixel[2] == 196
                }),
                "fixed selection color blocks are gone"
            );
            hashes.push(first_hash);
            {
                let view = interface.select.as_ref().expect("select view");
                assert_eq!(view.menu.items.len(), 3);
                assert_eq!(view.menu.focus, 0);
                let expected = plan.layout(&config, &view.menu);
                assert_eq!(view.layout, expected);
                assert_eq!(
                    view.layout.items[0].state,
                    crate::ui::select::SelectState::Focused
                );
                assert_eq!(
                    view.layout.items[1].state,
                    crate::ui::select::SelectState::Normal
                );
                assert_eq!(view.layout.items[1].rect.x, 180);
                assert_eq!(view.layout.items[1].rect.width, 280);
                assert_eq!(view.layout.items[1].rect.height, 45);
                assert_ne!(view.layout.items[0].rect.y, view.layout.items[1].rect.y);
            }
            for input in [
                key_input("Escape", 0.0, 0.0),
                key_input("ArrowDown", 0.0, 0.0),
                key_input("ArrowDown", 0.0, 0.0),
                key_input("ArrowUp", 0.0, 0.0),
                key_input("ArrowDown", 0.0, 0.0),
            ] {
                interface.handle_input(Some(&mut vm), &input, 10);
                hashes.push(render_hash(&interface).0);
            }
            interface.handle_input(
                Some(&mut vm),
                &key_input("Enter", 0.0, 0.0),
                20,
            );
            hashes.push(render_hash(&interface).0);
            assert_eq!(interface.pending, PendingWait::None);
            assert_eq!(vm.state().int(6001), 2);
            (hashes, vm.state().int(6001))
        };
        let first = run();
        let second = run();
        assert_eq!(first, second, "same inputs reproduce frames and state");
        assert!(first.0.windows(2).any(|pair| pair[0] != pair[1]));
        let _ = std::fs::remove_dir_all(&root);

        let scaled_root = fixture_root("select-scaled");
        fixture_package(
            &scaled_root,
            "parts/select.PAK",
            &[("SELECT", fixture_select_sheet())],
        );
        let scaled_index = ResourceIndex::open(&scaled_root).expect("scaled index");
        let scaled_names = scaled_index.named_entries();
        let scaled_config = GlobalConfig::with_frame(640, 360).with_scale(0.5);
        let scaled_plan =
            crate::ui::select::discover_with_names(&scaled_index, &scaled_names, &scaled_config, None);
        let (mut vm, mut interface) = select_driver(&scaled_config, &scaled_plan, &script_bytes);
        let last = interface
            .select
            .as_ref()
            .expect("select view")
            .layout
            .items[2]
            .rect;
        let (base_x, base_y) = last.center();
        let mut click = pointer_click(f64::from(base_x) * 0.5, f64::from(base_y) * 0.5);
        click.window.drawable_width = 320;
        click.window.drawable_height = 180;
        interface.handle_input(Some(&mut vm), &click, 30);
        assert_eq!(vm.state().int(6001), 2, "host pointer maps into base layout");
        let _ = std::fs::remove_dir_all(&scaled_root);
    }

    fn message_window_mask(width: u16, height: u16, tab: u16) -> Vec<u8> {
        let main_top = height / 3;
        let tab_top = height / 12;
        crate::fixtures::cz0_pixels(width, height, move |x, y| {
            let top = if x < tab { tab_top } else { main_top };
            let left = width / 10;
            let right = width - width / 10;
            if x >= left && x < right && y >= top && y < height {
                [255, 255, 255, 220]
            } else {
                [255, 255, 255, 0]
            }
        })
    }

    /// Message text layout, window geometry and the message-family opcodes
    /// are driven by resources, configuration and the injected host clock.
    #[test]
    fn message_window_family_and_layout_follow_assets_config_and_clock() {
        let root = fixture_root("message-window");
        fixture_package(
            &root,
            "parts/window.PAK",
            &[
                ("MWIN0", message_window_mask(320, 120, 0)),
                ("MWIN1", message_window_mask(320, 120, 80)),
                ("MWIN2", message_window_mask(320, 120, 200)),
            ],
        );
        let index = ResourceIndex::open(&root).expect("index");
        let names = index.named_entries();
        let mut config = GlobalConfig::with_frame(640, 360);
        config.text.reveal_micros = 2_000;
        config.message.window_alpha = 0.5;
        let plan = crate::ui::message_win::discover_with_names(&index, &names, &config, None);
        assert_eq!(plan.frames().len(), 3);

        let first_text = "@AB@A$d$[A$/A$]$(101)$w$dB";
        let script_bytes = crate::fixtures::script(&[
            fixture_message(first_text),
            crate::fixtures::Instr::new(37, 0, Vec::new()),
            fixture_message("AB"),
            crate::fixtures::Instr::new(39, 0, vec![2, 0]),
            crate::fixtures::Instr::new(42, 0, vec![0, 0, 10, 0]),
            crate::fixtures::Instr::new(38, 0, Vec::new()),
            crate::fixtures::Instr::new(41, 0, Vec::new()),
            crate::fixtures::Instr::new(25, 0, Vec::new()),
        ]);
        let decoded = script::decode(&script_bytes).expect("fixture decodes");
        let mut vm = Vm::with_seed(1);
        vm.set_host_blocking(true);
        vm.state_mut().set_int(101, 42);
        vm.begin("main", decoded);
        let mut interface =
            Interface::new(Some(fixture_font()), &config, plan.clone(), HudControlPlan::empty(), SelectPlan::empty(), BacklogPlan::empty());

        assert_eq!(vm.step(64).expect("message suspends"), StepOutcome::Message);
        interface.consume(&mut vm, 0);
        assert_eq!(interface.pending, PendingWait::Message);
        assert!(interface.window_visible);
        {
            let view = interface.message.as_ref().expect("message view");
            assert_eq!(view.speaker.as_deref(), Some("AB"));
            assert_eq!(view.window.frame_index, Some(1));
            assert_eq!(view.window.alpha, 0.5);
            assert_eq!(view.window.image_rect.x, 0);
            assert_eq!(view.window.image_rect.y, 120);
            assert_eq!(view.window.image_rect.width, 640);
            assert_eq!(view.window.image_rect.height, 240);
            assert_eq!(view.layout.pauses, vec![4]);
            assert!(view.layout.lines.len() >= 3, "breaks split wrapped lines");
            assert!(view.layout.glyphs().any(|glyph| glyph.ruby.is_some()));
            assert_eq!(view.layout.characters, 5);
        }

        interface.tick(Some(&mut vm), 10_000);
        {
            let view = interface.message.as_ref().expect("message view");
            assert_eq!(view.feed.revealed(), 4, "the pause holds the reveal");
            assert!(view.feed.paused());
        }
        let click = pointer_click(320.0, 180.0);
        interface.handle_input(Some(&mut vm), &click, 10_000);
        assert!(!interface.message.as_ref().expect("view").feed.paused());
        interface.tick(Some(&mut vm), 20_000);
        assert!(interface.message.as_ref().expect("view").feed.finished());
        interface.handle_input(Some(&mut vm), &click, 20_000);
        assert_eq!(interface.pending, PendingWait::None);

        assert!(matches!(
            vm.step(1).expect("clear advances"),
            StepOutcome::BudgetExhausted
        ));
        interface.consume(&mut vm, 20_000);
        assert!(interface.message.is_none(), "clear drops the line text");
        assert!(interface.window_visible, "clear keeps the window frame");

        assert_eq!(vm.step(64).expect("second message"), StepOutcome::Message);
        interface.consume(&mut vm, 20_000);
        assert!(interface.message.is_some());
        let mut before = canvas::Canvas::new(640, 360).expect("canvas");
        interface.render(&mut before);
        assert!(before.has_visible_pixel());
        interface.tick(Some(&mut vm), 30_000);
        assert!(interface.message.as_ref().expect("view").feed.finished());
        interface.handle_input(Some(&mut vm), &click, 30_000);
        assert_eq!(interface.pending, PendingWait::None);

        assert_eq!(
            vm.step(64).expect("fade and message wait suspend"),
            StepOutcome::Message
        );
        interface.consume(&mut vm, 30_000);
        assert_eq!(interface.pending, PendingWait::MessageWait);
        {
            let view = interface.message.as_ref().expect("message view");
            assert_eq!(interface.forced_frame, Some(2));
            assert_eq!(view.window.frame_index, Some(2));
        }
        assert!(interface.fade.is_some());
        let mut after = canvas::Canvas::new(640, 360).expect("canvas");
        interface.render(&mut after);
        assert_ne!(before.pixels, after.pixels, "AR set switches the window frame");

        interface.tick(Some(&mut vm), 30_000 + 80_000);
        assert!(interface.window_visible);
        assert!((interface.window_alpha - 0.5).abs() < 0.06);
        assert_eq!(interface.pending, PendingWait::MessageWait);
        interface.tick(Some(&mut vm), 30_000 + 200_000);
        assert!(!interface.window_visible);
        assert!(interface.message.is_none());
        assert_eq!(interface.pending, PendingWait::None);

        assert_eq!(vm.step(64).expect("close and end"), StepOutcome::Ended);
        interface.consume(&mut vm, 30_000 + 200_000);
        assert!(!interface.window_visible);
        let _ = fs::remove_dir_all(&root);
    }

    /// Reading modes advance only when the injected clock reaches their
    /// configured delay or when an explicit input acknowledges the line.
    #[test]
    fn reading_modes_advance_only_on_clock_and_input() {
        use crate::ui::hud::HudAction;

        let root = fixture_root("reading-modes");
        let (mut config, hud) = fixture_hud_plan(&root);
        config.text.reveal_micros = 1_000;
        config.reading.auto_wait_micros = 5_000;
        config.reading.skip_interval_micros = 3_000;
        config.reading.skip_unread = false;

        let script_bytes = crate::fixtures::script(&[
            fixture_message_voice("A", 0),
            crate::fixtures::Instr::new(104, 0, Vec::new()),
            fixture_message_voice("B", 0),
            crate::fixtures::Instr::new(105, 0, Vec::new()),
            fixture_message_voice("C", 0),
            crate::fixtures::Instr::new(25, 0, Vec::new()),
        ]);
        let decoded = script::decode(&script_bytes).expect("reading fixture decodes");
        let mut vm = Vm::with_seed(1);
        vm.set_host_blocking(true);
        vm.begin("main", decoded);
        let mut interface = Interface::new(
            Some(fixture_font()),
            &config,
            MessageWindowPlan::empty(),
            hud.clone(),
            SelectPlan::empty(),
            BacklogPlan::empty(),
    );

        assert_eq!(
            vm.step(64).expect("first message suspends"),
            StepOutcome::Message
        );
        interface.consume(&mut vm, 0);
        assert_eq!(interface.pending, PendingWait::Message);

        let auto = hud_button_click(&interface, HudAction::Auto);
        interface.handle_input(Some(&mut vm), &auto, 0);
        assert!(interface.reading.auto);
        assert!(!interface.reading.skip);
        assert_eq!(
            interface.pending,
            PendingWait::Message,
            "toggling auto does not advance the line"
        );
        assert_eq!(interface.reading.auto_advances, 0);

        interface.tick(Some(&mut vm), 500);
        assert_eq!(interface.pending, PendingWait::Message);
        assert!(!interface.message.as_ref().expect("view").feed.finished());
        interface.tick(Some(&mut vm), 1_000);
        assert!(interface.message.as_ref().expect("view").feed.finished());
        assert_eq!(interface.reading.auto_ready_at, Some(6_000));
        assert_eq!(
            interface.pending,
            PendingWait::Message,
            "auto waits the configured hold after reveal"
        );
        interface.tick(Some(&mut vm), 5_999);
        assert_eq!(interface.pending, PendingWait::Message);
        interface.tick(Some(&mut vm), 6_000);
        assert_eq!(interface.pending, PendingWait::None);
        assert_eq!(interface.reading.auto_advances, 1);

        assert_eq!(
            vm.step(64).expect("scoped message suspends"),
            StepOutcome::Message
        );
        interface.consume(&mut vm, 6_000);
        assert_eq!(interface.reading.skip_scope_depth, 1);
        assert_eq!(interface.pending, PendingWait::Message);

        let auto_off = hud_button_click(&interface, HudAction::Auto);
        interface.handle_input(Some(&mut vm), &auto_off, 6_000);
        assert!(!interface.reading.auto);
        let skip_on = hud_button_click(&interface, HudAction::Skip);
        interface.handle_input(Some(&mut vm), &skip_on, 6_000);
        assert!(interface.reading.skip);
        assert_eq!(interface.pending, PendingWait::Message);
        assert_eq!(interface.reading.skip_advances, 0);

        interface.tick(Some(&mut vm), 6_000);
        assert!(interface.message.as_ref().expect("view").feed.finished());
        assert_eq!(interface.reading.skip_ready_at, Some(9_000));
        assert_eq!(interface.pending, PendingWait::Message);
        interface.tick(Some(&mut vm), 8_999);
        assert_eq!(interface.pending, PendingWait::Message);
        interface.tick(Some(&mut vm), 9_000);
        assert_eq!(interface.pending, PendingWait::None);
        assert_eq!(interface.reading.skip_advances, 1);

        assert_eq!(
            vm.step(64).expect("unscoped message suspends"),
            StepOutcome::Message
        );
        interface.consume(&mut vm, 9_000);
        assert_eq!(interface.reading.skip_scope_depth, 0);
        assert!(interface.reading.skip);
        interface.tick(Some(&mut vm), 9_000);
        assert!(!interface.reading.skip);
        assert_eq!(interface.reading.skip_blocked, 1);
        assert_eq!(
            interface.pending,
            PendingWait::Message,
            "unread unscoped text blocks skip"
        );
        let click = pointer_click(100.0, 100.0);
        interface.handle_input(Some(&mut vm), &click, 9_000);
        assert_eq!(interface.pending, PendingWait::Message);
        interface.handle_input(Some(&mut vm), &click, 9_000);
        assert_eq!(interface.pending, PendingWait::None);

        let mut faster = config.clone();
        faster.text.reveal_micros = 2_000;
        faster.reading.auto_wait_micros = 9_000;
        let script_bytes = crate::fixtures::script(&[
            fixture_message_voice("Z", 0),
            crate::fixtures::Instr::new(25, 0, Vec::new()),
        ]);
        let decoded = script::decode(&script_bytes).expect("auto fixture decodes");
        let mut vm = Vm::with_seed(1);
        vm.set_host_blocking(true);
        vm.begin("main", decoded);
        let mut interface = Interface::new(
            Some(fixture_font()),
            &faster,
            MessageWindowPlan::empty(),
            hud.clone(),
            SelectPlan::empty(),
            BacklogPlan::empty(),
    );
        assert_eq!(
            vm.step(64).expect("second config message"),
            StepOutcome::Message
        );
        interface.consume(&mut vm, 0);
        let auto = hud_button_click(&interface, HudAction::Auto);
        interface.handle_input(Some(&mut vm), &auto, 0);
        interface.tick(Some(&mut vm), 1_999);
        assert_eq!(interface.pending, PendingWait::Message);
        interface.tick(Some(&mut vm), 2_000);
        assert_eq!(interface.reading.auto_ready_at, Some(11_000));
        interface.tick(Some(&mut vm), 10_999);
        assert_eq!(interface.pending, PendingWait::Message);
        interface.tick(Some(&mut vm), 11_000);
        assert_eq!(interface.pending, PendingWait::None);

        let mut unread = config.clone();
        unread.reading.skip_unread = true;
        unread.reading.skip_interval_micros = 7_000;
        let script_bytes = crate::fixtures::script(&[
            fixture_message_voice("U", 0),
            crate::fixtures::Instr::new(25, 0, Vec::new()),
        ]);
        let decoded = script::decode(&script_bytes).expect("skip fixture decodes");
        let mut vm = Vm::with_seed(1);
        vm.set_host_blocking(true);
        vm.begin("main", decoded);
        let mut interface = Interface::new(
            Some(fixture_font()),
            &unread,
            MessageWindowPlan::empty(),
            hud,
            SelectPlan::empty(),
            BacklogPlan::empty(),
    );
        assert_eq!(
            vm.step(64).expect("skip unread message"),
            StepOutcome::Message
        );
        interface.consume(&mut vm, 0);
        let skip = hud_button_click(&interface, HudAction::Skip);
        interface.handle_input(Some(&mut vm), &skip, 0);
        assert_eq!(interface.pending, PendingWait::Message);
        interface.tick(Some(&mut vm), 0);
        assert_eq!(interface.reading.skip_ready_at, Some(7_000));
        interface.tick(Some(&mut vm), 6_999);
        assert_eq!(interface.pending, PendingWait::Message);
        interface.tick(Some(&mut vm), 7_000);
        assert_eq!(interface.pending, PendingWait::None);
        let _ = fs::remove_dir_all(&root);
    }

    /// HUD buttons are mutually exclusive: skip/auto toggle each other and
    /// only one panel request can be open at a time.
    #[test]
    fn hud_buttons_are_mutually_exclusive_and_route_interfaces() {
        use crate::ui::hud::HudAction;

        let root = fixture_root("hud-buttons");
        let (config, hud) = fixture_hud_plan(&root);
        let script_bytes = crate::fixtures::script(&[
            fixture_message_voice("A", 0),
            crate::fixtures::Instr::new(25, 0, Vec::new()),
        ]);
        let decoded = script::decode(&script_bytes).expect("hud fixture decodes");
        let mut vm = Vm::with_seed(1);
        vm.set_host_blocking(true);
        vm.begin("main", decoded);
        let mut interface = Interface::new(
            Some(fixture_font()),
            &config,
            MessageWindowPlan::empty(),
            hud,
            SelectPlan::empty(),
            BacklogPlan::empty(),
    );
        assert_eq!(vm.step(64).expect("message"), StepOutcome::Message);
        interface.consume(&mut vm, 0);
        assert_eq!(interface.pending, PendingWait::Message);

        for action in [HudAction::Skip, HudAction::Auto, HudAction::Skip] {
            let click = hud_button_click(&interface, action);
            interface.handle_input(Some(&mut vm), &click, 0);
        }
        assert!(interface.reading.skip);
        assert!(!interface.reading.auto);
        assert_eq!(interface.pending, PendingWait::Message);

        let menu = hud_button_click(&interface, HudAction::Menu);
        interface.handle_input(Some(&mut vm), &menu, 0);
        assert_eq!(interface.panel, Some(HudAction::Menu));
        assert_eq!(interface.hud_requests.get("SystemMenu"), Some(&1));

        let backlog = hud_button_click(&interface, HudAction::Backlog);
        interface.handle_input(Some(&mut vm), &backlog, 0);
        assert_eq!(interface.panel, Some(HudAction::Menu));
        assert_eq!(interface.hud_blocked, 1);
        assert_eq!(interface.hud_requests.get("MessageLog"), None);

        let menu_again = hud_button_click(&interface, HudAction::Menu);
        interface.handle_input(Some(&mut vm), &menu_again, 0);
        assert_eq!(interface.panel, None);

        let backlog = hud_button_click(&interface, HudAction::Backlog);
        interface.handle_input(Some(&mut vm), &backlog, 0);
        assert_eq!(interface.panel, Some(HudAction::Backlog));
        assert_eq!(interface.hud_requests.get("MessageLog"), Some(&1));

        let close = hud_button_click(&interface, HudAction::Close);
        interface.handle_input(Some(&mut vm), &close, 0);
        assert_eq!(interface.panel, None);

        let save = hud_button_click(&interface, HudAction::Save);
        interface.handle_input(Some(&mut vm), &save, 0);
        assert_eq!(interface.panel, Some(HudAction::Save));
        let load = hud_button_click(&interface, HudAction::Load);
        interface.handle_input(Some(&mut vm), &load, 0);
        assert_eq!(interface.panel, Some(HudAction::Save));
        assert_eq!(interface.hud_blocked, 2);
        assert_eq!(interface.hud_requests.get("SaveLoad"), Some(&1));
        assert_eq!(interface.pending, PendingWait::Message);
        let _ = fs::remove_dir_all(&root);
    }

    /// Voice commands apply the configured interruption policy and stop
    /// cleanly, and the voice button replays the current line's voice.
    #[test]
    fn voice_playback_follows_policy_and_stops() {
        use crate::audio::mixer::VoiceInterrupt;
        use crate::ui::hud::HudAction;

        fn run(policy: VoiceInterrupt) -> (VoiceRuntime, Vec<AudioIntent>) {
            let root = fixture_root("voice-policy");
            let (mut config, hud) = fixture_hud_plan(&root);
            config.audio.voice_policy = policy;
            let script_bytes = crate::fixtures::script(&[
                fixture_message_voice("A", 1),
                fixture_message_voice("B", 2),
                crate::fixtures::Instr::new(47, 0, Vec::new()),
                fixture_message_voice("C", 3),
                crate::fixtures::Instr::new(47, 0, Vec::new()),
                crate::fixtures::Instr::new(25, 0, Vec::new()),
            ]);
            let decoded = script::decode(&script_bytes).expect("voice fixture decodes");
            let mut vm = Vm::with_seed(1);
            vm.set_host_blocking(true);
            vm.begin("main", decoded);
            let mut interface = Interface::new(
                Some(fixture_font()),
                &config,
                MessageWindowPlan::empty(),
                hud,
                SelectPlan::empty(),
                BacklogPlan::empty(),
        );
            let mut intents = Vec::new();
            assert_eq!(vm.step(64).expect("first voiced line"), StepOutcome::Message);
            interface.consume(&mut vm, 0);
            assert_eq!(interface.voice.active, 1);
            assert_eq!(interface.voice.current_id, Some(1));
            intents.append(&mut interface.audio_queue);
            let voice_button = hud_button_click(&interface, HudAction::Voice);
            interface.handle_input(Some(&mut vm), &voice_button, 0);
            intents.append(&mut interface.audio_queue);
            assert_eq!(interface.pending, PendingWait::Message);

            let confirm = pointer_click(100.0, 100.0);
            interface.handle_input(Some(&mut vm), &confirm, 0);
            interface.handle_input(Some(&mut vm), &confirm, 0);
            assert_eq!(interface.pending, PendingWait::None);
            assert_eq!(vm.step(64).expect("second voiced line"), StepOutcome::Message);
            interface.consume(&mut vm, 0);
            intents.append(&mut interface.audio_queue);

            interface.handle_input(Some(&mut vm), &confirm, 0);
            interface.handle_input(Some(&mut vm), &confirm, 0);
            assert_eq!(vm.step(64).expect("stop and third line"), StepOutcome::Message);
            interface.consume(&mut vm, 0);
            intents.append(&mut interface.audio_queue);

            interface.handle_input(Some(&mut vm), &confirm, 0);
            interface.handle_input(Some(&mut vm), &confirm, 0);
            assert_eq!(vm.step(64).expect("stop and end"), StepOutcome::Ended);
            interface.consume(&mut vm, 0);
            intents.append(&mut interface.audio_queue);
            let state = interface.voice.clone();
            let _ = fs::remove_dir_all(&root);
            (state, intents)
        }

        let (interrupt, intents) = run(VoiceInterrupt::Interrupt);
        assert_eq!(interrupt.started, 4);
        assert_eq!(interrupt.interrupted, 2);
        assert_eq!(interrupt.stopped, 2);
        assert_eq!(interrupt.active, 0);
        assert_eq!(
            intents.iter().filter(|intent| matches!(intent, AudioIntent::Voice { .. })).count(),
            4
        );
        assert_eq!(
            intents.iter().filter(|intent| matches!(intent, AudioIntent::VoiceStop)).count(),
            2
        );

        let (ignore, intents) = run(VoiceInterrupt::Ignore);
        assert_eq!(ignore.started, 2);
        assert_eq!(ignore.dropped, 2);
        assert_eq!(ignore.stopped, 2);
        assert_eq!(ignore.active, 0);
        assert_eq!(
            intents.iter().filter(|intent| matches!(intent, AudioIntent::Voice { .. })).count(),
            2
        );

        let (mix, intents) = run(VoiceInterrupt::Mix);
        assert_eq!(mix.started, 4);
        assert_eq!(mix.interrupted, 0);
        assert_eq!(mix.stopped, 2);
        assert_eq!(mix.active, 0);
        assert_eq!(
            intents.iter().filter(|intent| matches!(intent, AudioIntent::Voice { .. })).count(),
            4
        );
    }

    /// Frame output for the HUD and reading modes is deterministic for the
    /// same input and clock timeline.
    #[test]
    fn hud_reading_modes_and_draw_are_deterministic() {
        use crate::scene::capture::frame_hash;
        use crate::ui::hud::HudAction;

        let root = fixture_root("hud-determinism");
        let (config, hud) = fixture_hud_plan(&root);
        let script_bytes = crate::fixtures::script(&[
            fixture_message_voice("A", 0),
            crate::fixtures::Instr::new(25, 0, Vec::new()),
        ]);
        let decoded = script::decode(&script_bytes).expect("determinism fixture");

        let render = || {
            let mut vm = Vm::with_seed(1);
            vm.set_host_blocking(true);
            vm.begin("main", decoded.clone());
            let mut interface = Interface::new(
                Some(fixture_font()),
                &config,
                MessageWindowPlan::empty(),
                hud.clone(),
                SelectPlan::empty(),
                BacklogPlan::empty(),
        );
            assert_eq!(vm.step(64).expect("message"), StepOutcome::Message);
            interface.consume(&mut vm, 0);
            let auto = hud_button_click(&interface, HudAction::Auto);
            interface.handle_input(Some(&mut vm), &auto, 0);
            interface.tick(Some(&mut vm), 500);
            let mut canvas = canvas::Canvas::new(640, 360).expect("canvas");
            interface.render(&mut canvas);
            (frame_hash(&canvas), interface.pending, interface.reading)
        };
        let (first_hash, first_pending, first_reading) = render();
        let (second_hash, second_pending, second_reading) = render();
        assert_eq!(first_hash, second_hash);
        assert_eq!(first_pending, PendingWait::Message);
        assert_eq!(first_pending, second_pending);
        assert_eq!(first_reading, second_reading);
        let _ = fs::remove_dir_all(&root);
    }

    /// VM audio records become ordered resolution/volume intents for the
    /// pump; configuration volumes target the master, BGM, SE and voice buses.
    #[test]
    fn audio_records_become_ordered_bgm_se_and_volume_intents() {
        use crate::config::AudioConfig;
        use crate::vm::audio::Volume;

        let root = fixture_root("audio-intents");
        let (config, hud) = fixture_hud_plan(&root);
        let mut params = Vec::new();
        params.extend_from_slice(&100001u32.to_le_bytes());
        let bgm = crate::fixtures::Instr::new(107, 0, params);
        let mut se_body = vec![2u8];
        se_body.extend_from_slice(&200001u32.to_le_bytes());
        let se = crate::fixtures::Instr::new(113, 0, se_body);
        let mut volume_body = vec![0u8, 0u8];
        volume_body.extend_from_slice(&0x3400u16.to_le_bytes());
        volume_body.extend_from_slice(&60u16.to_le_bytes());
        let volume = crate::fixtures::Instr::new(118, 0, volume_body);
        let script_bytes = crate::fixtures::script(&[
            bgm,
            se,
            volume.clone(),
            crate::fixtures::Instr::new(25, 0, Vec::new()),
        ]);
        let decoded = script::decode(&script_bytes).expect("audio fixture decodes");
        let mut vm = Vm::with_seed(1);
        vm.set_host_blocking(true);
        vm.begin("main", decoded);
        let mut interface = Interface::new(
            Some(fixture_font()),
            &config,
            MessageWindowPlan::empty(),
            hud,
            SelectPlan::empty(),
            BacklogPlan::empty(),
    );
        assert!(matches!(
            vm.step(64).expect("audio script runs"),
            StepOutcome::Ended | StepOutcome::BudgetExhausted
        ));
        interface.consume(&mut vm, 0);
        assert_eq!(
            interface.audio_queue,
            vec![
                AudioIntent::Bgm {
                    word: 100001,
                    fade_frames: 0,
                    looping: false,
                },
                AudioIntent::Se {
                    channel: 2,
                    word: 200001
                },
                AudioIntent::Volume(Volume {
                    target: 0,
                    channel: 0,
                    level: 0x3400,
                    duration: Some(60),
                }),
            ]
        );
        let audio = AudioConfig::default();
        assert_eq!(
            (audio.master, audio.bgm, audio.se, audio.voice),
            (100, 100, 100, 100)
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// `$(id)` tags are replaced with the current variable value before
    /// layout so the digits are measured as ordinary characters.
    #[test]
    fn variable_substitution_keeps_numbers_in_layout() {
        let mut state = State::default();
        state.set_int(101, 42);
        assert_eq!(substitute_variables("値$(101)!", &state), "値42!");
        assert_eq!(substitute_variables("$(99999)", &state), "$(99999)");
    }

    /// Recorded messages, choices and log instructions append to the backlog;
    /// wheel/page/drag/keys scroll it, `LogVoice` replays stored voices and the
    /// same input sequence produces the same frames and state.
    #[test]
    fn backlog_records_history_scrolls_replays_voice_and_is_deterministic() {
        use crate::ui::hud::HudAction;

        let root = fixture_root("backlog-history");
        let (mut config, hud, backlog) =
            fixture_backlog_plan(&root, 160, 80, [20, 40, 80, 255]);
        config.text.reveal_micros = 1_000;
        assert!(backlog.has_bar() && backlog.has_background());
        let five = "A\nA\nA\nA\nA";
        let mut instructions = Vec::new();
        for voice in [11u16, 0, 12, 0, 0, 0, 0] {
            instructions.push(fixture_message_voice(five, voice));
        }
        instructions.push(fixture_select(6001, "A$dB"));
        instructions.push(fixture_log_begin("A"));
        instructions.push(fixture_log_end(0));
        instructions.push(fixture_log_break());
        instructions.push(fixture_log_begin("A"));
        instructions.push(fixture_log_end(0xffff));
        instructions.push(fixture_message_voice(five, 0));
        instructions.push(crate::fixtures::Instr::new(25, 0, Vec::new()));
        let script_bytes = crate::fixtures::script(&instructions);

        let run = || {
            let decoded = script::decode(&script_bytes).expect("backlog script decodes");
            let mut vm = Vm::with_seed(1);
            vm.set_host_blocking(true);
            vm.begin("main", decoded);
            let mut interface = Interface::new(
                Some(fixture_font()),
                &config,
                MessageWindowPlan::empty(),
                hud.clone(),
                SelectPlan::empty(),
                backlog.clone(),
            );
            let mut hashes = Vec::new();
            let mut now = 0u64;
            for _ in 0..7 {
                assert_eq!(vm.step(64).expect("message"), StepOutcome::Message);
                interface.consume(&mut vm, now);
                now = now.saturating_add(1_000);
                let confirm = key_input("Enter", 0.0, 0.0);
                interface.handle_input(Some(&mut vm), &confirm, now);
                interface.handle_input(Some(&mut vm), &confirm, now);
                assert_eq!(interface.pending, PendingWait::None);
                now = now.saturating_add(1_000);
            }
            assert_eq!(vm.step(64).expect("select"), StepOutcome::Select);
            interface.consume(&mut vm, now);
            assert_eq!(interface.pending, PendingWait::Select);
            interface.handle_input(Some(&mut vm), &key_input("Enter", 0.0, 0.0), now);
            assert_eq!(interface.pending, PendingWait::None);
            assert_eq!(vm.state().int(6001), 0);
            assert_eq!(
                vm.step(64).expect("logs and final message"),
                StepOutcome::Message
            );
            interface.consume(&mut vm, now);
            assert_eq!(interface.backlog.entries.len(), 11);
            assert_eq!(interface.backlog.entries[0].kind, BacklogKind::Message);
            assert_eq!(interface.backlog.entries[0].voice_id, 11);
            assert_eq!(interface.backlog.entries[2].voice_id, 12);
            assert_eq!(interface.backlog.entries[7].kind, BacklogKind::Choice);
            assert_eq!(interface.backlog.entries[7].text, "A");
            assert_eq!(interface.backlog.entries[8].kind, BacklogKind::Log);
            assert_eq!(interface.backlog.entries[8].log_header, Some(0));
            assert_eq!(interface.backlog.entries[8].log_end_code, Some(0));
            assert_eq!(interface.backlog.entries[8].chapter, 0);
            assert_eq!(interface.backlog.entries[9].kind, BacklogKind::Log);
            assert_eq!(interface.backlog.entries[9].log_end_code, Some(0xffff));
            assert_eq!(interface.backlog.entries[9].chapter, 1);
            assert_eq!(interface.backlog.chapter_count(), 2);
            assert_eq!(
                interface.backlog.entries[10].kind,
                BacklogKind::Message
            );
            interface.audio_queue.clear();

            let open = hud_button_click(&interface, HudAction::Backlog);
            interface.handle_input(Some(&mut vm), &open, now);
            assert_eq!(interface.panel, Some(HudAction::Backlog));
            assert!(interface.backlog.open);
            let layout = interface.backlog_layout();
            assert_eq!(layout.total_lines, 43);
            assert_eq!(layout.visible_lines, 40);
            assert_eq!(layout.max_scroll, 3);
            assert_eq!(interface.backlog.scroll, 3);
            assert_eq!(interface.backlog.focus, Some(2));
            hashes.push(interface_canvas_hash(&interface, 640, 360));

            interface.handle_input(Some(&mut vm), &key_input("Enter", 0.0, 0.0), now);
            assert_eq!(interface.backlog.replays, 1);
            assert_eq!(interface.backlog.last_replay, Some(12));
            interface.handle_input(Some(&mut vm), &wheel_input(1.0), now);
            assert_eq!(interface.backlog.scroll, 2);
            hashes.push(interface_canvas_hash(&interface, 640, 360));
            interface.handle_input(Some(&mut vm), &key_input("ArrowUp", 0.0, 0.0), now);
            assert_eq!(interface.backlog.scroll, 1);
            interface.handle_input(Some(&mut vm), &wheel_input(-1.0), now);
            assert_eq!(interface.backlog.scroll, 2);
            interface.handle_input(Some(&mut vm), &key_input("Home", 0.0, 0.0), now);
            assert_eq!(interface.backlog.scroll, 0);
            hashes.push(interface_canvas_hash(&interface, 640, 360));
            interface.handle_input(Some(&mut vm), &key_input("PageDown", 0.0, 0.0), now);
            assert_eq!(interface.backlog.scroll, 3);
            interface.handle_input(Some(&mut vm), &key_input("PageUp", 0.0, 0.0), now);
            assert_eq!(interface.backlog.scroll, 0);
            interface.handle_input(Some(&mut vm), &key_input("End", 0.0, 0.0), now);
            assert_eq!(interface.backlog.scroll, 3);
            interface.handle_input(Some(&mut vm), &key_input("Home", 0.0, 0.0), now);

            let layout = interface.backlog_layout();
            let bar = layout.bar;
            let grab_x = f64::from(bar.x) + f64::from(bar.width) / 2.0;
            let grab_y = f64::from(bar.y) + f64::from(bar.height) / 2.0;
            interface.handle_input(Some(&mut vm), &pointer_click(grab_x, grab_y), now);
            assert!(interface.backlog.drag.is_some());
            let bottom = f64::from(layout.track.bottom());
            interface.handle_input(
                Some(&mut vm),
                &pointer_event(abi::INPUT_POINTER_MOVE, false, 0, grab_x, bottom),
                now,
            );
            assert_eq!(interface.backlog.scroll, layout.max_scroll);
            interface.handle_input(
                Some(&mut vm),
                &pointer_event(
                    abi::INPUT_POINTER_BUTTON,
                    false,
                    abi::BUTTON_PRIMARY,
                    grab_x,
                    bottom,
                ),
                now,
            );
            assert!(interface.backlog.drag.is_none());
            hashes.push(interface_canvas_hash(&interface, 640, 360));

            let layout = interface.backlog_layout();
            let placed = layout
                .entries
                .iter()
                .find(|placed| placed.entry == 2)
                .expect("voiced entry is laid out");
            let entry_y = f64::from(layout.list.y)
                + (placed.first_line - layout.scroll) as f64 * f64::from(layout.line_height)
                + f64::from(layout.line_height) / 2.0;
            let entry_x = f64::from(layout.list.x) + 2.0;
            interface.handle_input(Some(&mut vm), &pointer_click(entry_x, entry_y), now);
            assert_eq!(interface.backlog.focus, Some(2));
            assert_eq!(interface.backlog.replays, 2);
            let placed = layout
                .entries
                .iter()
                .find(|placed| placed.entry == 3)
                .expect("unvoiced entry is laid out");
            let unvoiced_y = f64::from(layout.list.y)
                + (placed.first_line - layout.scroll) as f64 * f64::from(layout.line_height)
                + f64::from(layout.line_height) / 2.0;
            interface.handle_input(Some(&mut vm), &pointer_click(entry_x, unvoiced_y), now);
            assert_eq!(interface.backlog.focus, Some(3));
            assert_eq!(interface.backlog.replays, 2);
            interface.handle_input(Some(&mut vm), &key_input("Home", 0.0, 0.0), now);
            let layout = interface.backlog_layout();
            let placed = layout
                .entries
                .iter()
                .find(|placed| placed.entry == 0)
                .expect("first entry is laid out");
            let first_y = f64::from(layout.list.y)
                + (placed.first_line - layout.scroll) as f64 * f64::from(layout.line_height)
                + f64::from(layout.line_height) / 2.0;
            interface.handle_input(Some(&mut vm), &pointer_click(entry_x, first_y), now);
            assert_eq!(interface.backlog.focus, Some(0));
            assert_eq!(interface.backlog.replays, 3);
            assert_eq!(interface.backlog.last_replay, Some(11));

            interface.handle_input(
                Some(&mut vm),
                &key_input("Escape", 0.0, 0.0),
                now.saturating_add(500),
            );
            assert_eq!(interface.panel, None);
            assert!(!interface.backlog.open);
            assert_eq!(interface.pending, PendingWait::Message);
            let voices: Vec<u16> = interface
                .audio_queue
                .iter()
                .filter_map(|intent| match intent {
                    AudioIntent::Voice { voice_id } => Some(*voice_id),
                    _ => None,
                })
                .collect();
            (
                hashes,
                interface.backlog.entries.len(),
                interface.backlog.chapter_count(),
                interface.backlog.scroll,
                interface.backlog.replays,
                interface.backlog.focus,
                interface.backlog.last_replay,
                interface.backlog.open,
                voices,
            )
        };
        let first = run();
        let second = run();
        assert_eq!(first, second, "replayed inputs reproduce frames and state");
        assert_eq!(first.8, vec![12, 12, 11], "LogVoice replays recorded voices");
        assert!(first.0.windows(2).any(|pair| pair[0] != pair[1]));
        let _ = fs::remove_dir_all(&root);
    }

    /// Opening the backlog, scrolling or replaying it never advances, finishes
    /// or acknowledges the message behind it; the reveal resumes at the same
    /// character after the backlog closes.
    #[test]
    fn backlog_input_never_desyncs_message_reveal() {
        use crate::ui::hud::HudAction;

        let root = fixture_root("backlog-reveal");
        let (mut config, hud, backlog) =
            fixture_backlog_plan(&root, 160, 80, [30, 30, 50, 255]);
        config.text.reveal_micros = 1_000;
        let script_bytes = crate::fixtures::script(&[
            fixture_message_voice("A\nA\nA\nA\nA", 5),
            fixture_message_voice("B", 0),
            crate::fixtures::Instr::new(25, 0, Vec::new()),
        ]);
        let decoded = script::decode(&script_bytes).expect("script decodes");
        let mut vm = Vm::with_seed(1);
        vm.set_host_blocking(true);
        vm.begin("main", decoded);
        let mut interface = Interface::new(
            Some(fixture_font()),
            &config,
            MessageWindowPlan::empty(),
            hud,
            SelectPlan::empty(),
            backlog,
        );
        assert_eq!(vm.step(64).expect("first message"), StepOutcome::Message);
        interface.consume(&mut vm, 0);
        interface.tick(Some(&mut vm), 3_500);
        assert_eq!(interface.pending, PendingWait::Message);
        assert_eq!(
            interface.message.as_ref().expect("message").feed.revealed(),
            3
        );
        assert!(
            !interface.message.as_ref().expect("message").feed.finished(),
            "the reveal is mid-line before the backlog opens"
        );

        let open = hud_button_click(&interface, HudAction::Backlog);
        interface.handle_input(Some(&mut vm), &open, 3_500);
        assert!(interface.backlog.open);
        let layout = interface.backlog_layout();
        let list_center = (
            f64::from(layout.list.x) + f64::from(layout.list.width) / 2.0,
            f64::from(layout.list.y) + f64::from(layout.list.height) / 2.0,
        );
        let bar_center = (
            f64::from(layout.bar.x) + f64::from(layout.bar.width) / 2.0,
            f64::from(layout.bar.y) + f64::from(layout.bar.height) / 2.0,
        );
        let inputs: Vec<QueuedInput> = vec![
            wheel_input(-1.0),
            wheel_input(1.0),
            key_input("ArrowDown", 0.0, 0.0),
            key_input("PageDown", 0.0, 0.0),
            key_input("Enter", 0.0, 0.0),
            key_input("Space", 0.0, 0.0),
            pointer_click(list_center.0, list_center.1),
            pointer_click(bar_center.0, bar_center.1),
            pointer_event(
                abi::INPUT_POINTER_MOVE,
                false,
                0,
                bar_center.0,
                f64::from(layout.track.bottom()),
            ),
            pointer_event(
                abi::INPUT_POINTER_BUTTON,
                false,
                abi::BUTTON_PRIMARY,
                bar_center.0,
                f64::from(layout.track.bottom()),
            ),
        ];
        for (step, input) in inputs.iter().enumerate() {
            let now = 4_000 + step as u64 * 2_000;
            interface.handle_input(Some(&mut vm), input, now);
            assert!(interface.backlog.open, "backlog stays open during input");
            assert_eq!(interface.pending, PendingWait::Message);
            {
                let view = interface.message.as_ref().expect("message");
                assert_eq!(view.feed.revealed(), 3);
                assert!(!view.feed.finished());
            }
            if step % 3 == 0 {
                interface.tick(Some(&mut vm), now.saturating_add(1_000));
                let view = interface.message.as_ref().expect("message");
                assert_eq!(view.feed.revealed(), 3);
                assert!(!view.feed.finished());
                assert_eq!(interface.pending, PendingWait::Message);
            }
        }
        interface.handle_input(
            Some(&mut vm),
            &key_input("Escape", 0.0, 0.0),
            100_000,
        );
        assert!(!interface.backlog.open);
        assert_eq!(interface.panel, None);
        assert_eq!(interface.pending, PendingWait::Message);
        assert_eq!(
            interface.message.as_ref().expect("message").feed.revealed(),
            3
        );
        interface.tick(Some(&mut vm), 100_000);
        let view = interface.message.as_ref().expect("message");
        assert_eq!(
            view.feed.revealed(),
            3,
            "closing resumes at the character revealed before opening"
        );
        assert!(!view.feed.finished());
        assert_eq!(interface.pending, PendingWait::Message);
        interface.tick(Some(&mut vm), 102_000);
        assert!(
            interface.message.as_ref().expect("message").feed.finished(),
            "the remaining characters reveal after closing"
        );
        assert_eq!(
            interface.pending,
            PendingWait::Message,
            "finishing the reveal still waits for the player"
        );
        interface.handle_input(Some(&mut vm), &pointer_click(320.0, 180.0), 102_000);
        assert_eq!(interface.pending, PendingWait::None);
        assert_eq!(vm.step(64).expect("second message"), StepOutcome::Message);
        interface.consume(&mut vm, 102_000);
        assert_eq!(interface.backlog.entries.len(), 2);
        let _ = fs::remove_dir_all(&root);
    }

    fn fixture_package(root: &Path, relative: &str, entries: &[(&str, Vec<u8>)]) {
        fixture_package_from(root, relative, 1, entries);
    }

    fn fixture_package_from(
        root: &Path,
        relative: &str,
        id_start: u32,
        entries: &[(&str, Vec<u8>)],
    ) {
        use crate::fixtures::{PakEntry, PakPlan, build_pak};

        let bytes = build_pak(&PakPlan {
            flags: 0x0103_0603,
            block_size: 256,
            id_start,
            subdir: None,
            entries: entries
                .iter()
                .map(|(name, data)| PakEntry::new(*name, data.clone()))
                .collect(),
        });
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("parent");
        }
        std::fs::write(path, bytes).expect("package");
    }

    fn fixture_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "shinki-luca-session-{}-{}-{tag}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |value| value.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("root");
        root
    }

    fn fixture_solid(width: u16, height: u16, rgba: [u8; 4]) -> Vec<u8> {
        crate::fixtures::cz0_pixels(width, height, move |_, _| rgba)
    }

    fn fixture_horizontal_menu() -> Vec<u8> {
        let mut pixels = vec![[0u8; 4]; 320 * 40];
        for y in 8..20u16 {
            for range in [20..60u16, 130..175u16] {
                for x in range {
                    pixels[y as usize * 320 + x as usize] = [240, 240, 248, 255];
                }
            }
        }
        crate::fixtures::cz0_pixels(320, 40, move |x, y| pixels[y as usize * 320 + x as usize])
    }

    fn fixture_grid_menu() -> Vec<u8> {
        let mut pixels = vec![[0u8; 4]; 160 * 120];
        for row in 0..3u16 {
            let y0 = 10 + row * 30;
            let y1 = y0 + 12;
            for y in y0..y1 {
                for x in 10..40u16 {
                    pixels[y as usize * 160 + x as usize] = [225, 230, 240, 255];
                }
                for x in 70..140u16 {
                    pixels[y as usize * 160 + x as usize] = [120, 150, 210, 255];
                }
            }
        }
        crate::fixtures::cz0_pixels(160, 120, move |x, y| pixels[y as usize * 160 + x as usize])
    }

    fn fixture_boot_script() -> Vec<u8> {
        crate::fixtures::script(&[
            crate::fixtures::Instr::new(26, 0, Vec::new()),
            crate::fixtures::Instr::new(27, 0, Vec::new()),
            crate::fixtures::Instr::new(25, 0, Vec::new()),
        ])
    }

    fn fixture_helper_script() -> Vec<u8> {
        crate::fixtures::script(&[crate::fixtures::Instr::new(25, 0, Vec::new())])
    }

    fn published_hash(pump: &Pump) -> u64 {
        use crate::scene::canvas::Canvas;
        use crate::scene::capture::frame_hash;

        let published = pump.published.as_ref().expect("a published frame");
        let canvas = Canvas {
            width: RASTER_WIDTH,
            height: RASTER_HEIGHT,
            pixels: published.pixels.as_ref().clone(),
        };
        frame_hash(&canvas)
    }

    /// Boot entries and frontend assets are found from package contents, entry
    /// names, script references and pixel structure under two unrelated naming
    /// layouts, without any work-specific entry or asset names.
    #[test]
    fn boot_entry_and_ui_assets_are_discovered_by_data_not_work_name() {
        let cases = [
            (
                "first",
                "alpha.PAK",
                "story/ui.PAK",
                vec![
                    ("meta", b"metadata".to_vec()),
                    ("00_flow", fixture_boot_script()),
                    ("zz_helper", fixture_helper_script()),
                ],
                "alpha",
                "00_flow",
                1usize,
                vec![
                    ("title_bg", fixture_solid(320, 180, [30, 60, 90, 255])),
                    ("title_logo_banner", fixture_solid(80, 32, [220, 220, 220, 255])),
                    ("title_menu", fixture_horizontal_menu()),
                ],
                2usize,
                false,
            ),
            (
                "second",
                "story/flow.PAK",
                "skin/back.PAK",
                vec![
                    ("meta_a", b"metadata".to_vec()),
                    ("meta_b", b"metadata".to_vec()),
                    ("a000_helper", fixture_helper_script()),
                    ("a_main", fixture_boot_script()),
                    ("zz_tail", fixture_helper_script()),
                ],
                "story/flow",
                "a_main",
                3usize,
                vec![
                    ("title_background", fixture_solid(320, 180, [70, 40, 30, 255])),
                    ("title_logo_art", fixture_solid(80, 32, [230, 230, 230, 255])),
                    ("title_menu_sheet", fixture_grid_menu()),
                ],
                3usize,
                true,
            ),
        ];
        let mut hashes = Vec::new();
        for (
            tag,
            script_package,
            ui_package,
            scripts,
            package_label,
            entry_name,
            entry_index,
            assets,
            menu_items,
            grid,
        ) in cases
        {
            let root = fixture_root(tag);
            fixture_package(&root, script_package, &scripts);
            fixture_package(&root, ui_package, &assets);

            let profile = if grid {
                ScriptProfile::new(
                    crate::script::opcode::Table::default(),
                    crate::script::profile::ScriptLayout::SINGLE,
                )
            } else {
                ScriptProfile::default()
            };
            let discovery = discover_boot_script(&root, &profile);
            let boot = discovery.script.expect("boot script discovered");
            assert_eq!(boot.package, package_label);
            assert_eq!(boot.name, entry_name);
            assert_eq!(boot.entry, entry_index);
            assert_eq!(discovery.diagnostics.references_unresolved, 0);

            let resources = Arc::new(Mutex::new(
                ResourceIndex::open(&root).expect("resource index"),
            ));
            let now = Arc::new(AtomicU64::new(0));
            let session = Session::with_clock(3, FakeClock(Arc::clone(&now)));
            session.attach_boot_script(resources, boot, profile.clone());

            let first = session
                .frame(abi::FrameIdentity::default())
                .expect("title frame");
            assert_eq!(first.state, abi::FRAME_READY);
            drop(adopt(first, 3));
            let pump = session.lock_pump();
            assert!(matches!(pump.frontend, Some(Frontend::Title { .. })));
            let ui = pump.ui.as_ref().expect("ui pack");
            assert!(!ui.diagnostics.missing_title_background);
            assert!(!ui.diagnostics.missing_title_logo);
            assert!(!ui.diagnostics.missing_title_menu);
            let title = ui.title.as_ref().expect("title screen");
            let menu = title.menu.as_ref().expect("menu strip");
            assert_eq!(title.items.len(), menu_items);
            assert_eq!(menu.selection_box, !grid);
            assert_eq!(
                menu.items.iter().all(|item| item.selected.is_some()),
                grid
            );
            hashes.push(published_hash(&pump));
            drop(pump);

            // Selecting the first title item starts a clock-driven transition
            // and then hands over to the discovered boot script.
            now.store(20_000, Ordering::Release);
            session
                .input(&[key_event("Enter", "Enter", 1)])
                .expect("confirm input");
            let transition = session
                .frame(abi::FrameIdentity::default())
                .expect("transition frame");
            drop(adopt(transition, 3));
            {
                let pump = session.lock_pump();
                assert!(matches!(pump.frontend, Some(Frontend::Title { .. })));
                assert_eq!(pump.title_transition, Some("title_to_game"));
            }
            now.store(1_020_000, Ordering::Release);
            let handover = session
                .frame(abi::FrameIdentity::default())
                .expect("transition end frame");
            drop(adopt(handover, 3));
            now.store(1_040_000, Ordering::Release);
            let next = session
                .frame(abi::FrameIdentity::default())
                .expect("first script frame");
            drop(adopt(next, 3));
            let pump = session.lock_pump();
            assert!(pump.frontend.is_none());
            assert_eq!(
                pump.vm.as_ref().map(|vm| vm.profile()),
                Some(&profile),
                "the session hands the active profile to the VM"
            );
            assert!(pump.script_done, "boot script ran to its end record");
            drop(pump);
            let _ = std::fs::remove_dir_all(&root);
        }
        assert_eq!(hashes.len(), 2);
        assert_ne!(hashes[0], hashes[1], "asset configurations differ on screen");
    }

    /// A synthetic frame sequence drives the title animation from the
    /// injected clock; identical clock samples are reproducible, different
    /// samples change the frame, and non-START menu items route to the task
    /// entries named by the profile instead of being swallowed.
    #[test]
    fn title_animation_is_clock_driven_and_reproducible() {
        let root = fixture_root("title-animation");
        fixture_package(
            &root,
            "image/skin.PAK",
            &[
                ("title_bg", fixture_solid(320, 180, [20, 40, 80, 255])),
                ("title_logo", fixture_solid(80, 32, [230, 230, 230, 255])),
                ("title_menu", fixture_horizontal_menu()),
                ("ef_a", fixture_solid(320, 180, [200, 30, 30, 255])),
                ("ef_b", fixture_solid(320, 180, [30, 200, 30, 255])),
            ],
        );
        fixture_package(
            &root,
            "story/flow.PAK",
            &[("main", fixture_boot_script())],
        );
        let resources = Arc::new(Mutex::new(
            ResourceIndex::open(&root).expect("resource index"),
        ));
        let profile = EngineProfile::fixture_title_profile_extended(
            &[1, 2, 3, 4, 5],
            &[],
            &["SaveLoad", "Options"],
            Some(6),
        );
        let script_profile = ScriptProfile::default();
        let discovery =
            crate::discovery::discover_boot_script(&root, &script_profile);
        let boot = discovery.script.expect("boot script");

        let run = || -> (Vec<u64>, RuntimeDiagnostics) {
            let now = Arc::new(AtomicU64::new(0));
            let session = Session::with_clock_and_audio(
                5,
                FakeClock(Arc::clone(&now)),
                AudioDevice::Null,
            );
            session.attach_boot_script_with_engine(
                resources.clone(),
                boot.clone(),
                script_profile.clone(),
                Some(&profile),
            );
            let mut hashes = Vec::new();
            for time in [0u64, 20_000, 120_000, 240_000] {
                now.store(time, Ordering::Release);
                let surface = session
                    .frame(abi::FrameIdentity::default())
                    .expect("frame poll");
                if surface.state == abi::FRAME_READY {
                    drop(adopt(surface, 5));
                }
                let pump = session.lock_pump();
                hashes.push(published_hash(&pump));
            }
            let diagnostics = session.diagnostics();
            let _ = session.close();
            (hashes, diagnostics)
        };
        let (first, first_diagnostics) = run();
        let (second, _) = run();
        assert_eq!(first, second, "same clock samples produce same frames");
        assert_ne!(first[0], first[2], "animation advances at the tick interval");
        assert_eq!(first[1], first[0], "no frame change before the interval");
        assert_eq!(first_diagnostics.title_animation_frames, 4);
        assert_eq!(first_diagnostics.title_movie_unsupported, 0);
        let ui = first_diagnostics.ui.expect("ui diagnostics");
        assert!(!ui.missing_title_background);
        assert!(!ui.missing_title_logo);
        assert!(!ui.missing_title_menu);
        let discovery = crate::ui::title::discover(
            &resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            1920,
            1080,
            Some(&profile),
        );
        let screen = discovery.screen.as_ref().expect("synthetic title screen");
        assert_eq!(discovery.diagnostics.animation_frames, 2);
        assert_eq!(screen.menu_routes.len(), 2);
        assert_eq!(screen.menu_routes[0], TitleMenuAction::Start);
        assert_eq!(
            screen.menu_routes[1],
            TitleMenuAction::Task("SaveLoad".to_string())
        );

        // Non-START item routes to the profile task entry; START begins the
        // title-to-game transition and hands over after its clock length.
        let now = Arc::new(AtomicU64::new(0));
        let session = Session::with_clock_and_audio(
            5,
            FakeClock(Arc::clone(&now)),
            AudioDevice::Null,
        );
        session.attach_boot_script_with_engine(
            resources,
            boot,
            script_profile,
            Some(&profile),
        );
        let first = session
            .frame(abi::FrameIdentity::default())
            .expect("title frame");
        drop(adopt(first, 5));
        session
            .input(&[key_event("ArrowRight", "ArrowRight", 1)])
            .expect("move right");
        now.store(20_000, Ordering::Release);
        let moved = session
            .frame(abi::FrameIdentity::default())
            .expect("moved frame");
        drop(adopt(moved, 5));
        session
            .input(&[key_event("Enter", "Enter", 1)])
            .expect("route confirm");
        now.store(40_000, Ordering::Release);
        let routed = session
            .frame(abi::FrameIdentity::default())
            .expect("routed frame");
        drop(adopt(routed, 5));
        let diagnostics = session.diagnostics();
        assert_eq!(diagnostics.phase, RuntimePhase::Title);
        assert_eq!(diagnostics.title_menu_action.as_deref(), Some("SaveLoad"));
        assert_eq!(diagnostics.title_pending_task.as_deref(), Some("SaveLoad"));
        assert_eq!(
            diagnostics.title_menu_actions.get("SaveLoad").copied(),
            Some(1)
        );
        assert_eq!(diagnostics.title_unrouted, 0);
        assert!(diagnostics.save_ui_open, "the save/load route opens the UI");

        session
            .input(&[key_event("Escape", "Escape", 1)])
            .expect("close save/load");
        now.store(50_000, Ordering::Release);
        let closed = session
            .frame(abi::FrameIdentity::default())
            .expect("closed save/load frame");
        drop(adopt(closed, 5));
        assert!(!session.diagnostics().save_ui_open);

        session
            .input(&[key_event("ArrowLeft", "ArrowLeft", 1)])
            .expect("move left");
        now.store(60_000, Ordering::Release);
        let left = session
            .frame(abi::FrameIdentity::default())
            .expect("left frame");
        drop(adopt(left, 5));
        session
            .input(&[key_event("Enter", "Enter", 1)])
            .expect("start confirm");
        now.store(80_000, Ordering::Release);
        let transition = session
            .frame(abi::FrameIdentity::default())
            .expect("transition frame");
        drop(adopt(transition, 5));
        let diagnostics = session.diagnostics();
        assert_eq!(diagnostics.phase, RuntimePhase::Title);
        assert_eq!(diagnostics.title_transition, Some("title_to_game"));
        now.store(200_000, Ordering::Release);
        let handover = session
            .frame(abi::FrameIdentity::default())
            .expect("handover frame");
        drop(adopt(handover, 5));
        let diagnostics = session.diagnostics();
        assert_eq!(diagnostics.phase, RuntimePhase::Scenario);
        let _ = session.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    fn fixture_gallery_table_bytes() -> Vec<u8> {
        let words: Vec<u16> = vec![
            0, 0, 0, 2, 2,
            3, 100, 0xFFFF, 102, 0, 0, 0,
            2, 103, 104, 0, 0,
            1,
            2, 101, 105,
            100, 0, 6, 0, 1, 2, 3, 4, 5,
        ];
        let mut out = Vec::with_capacity(words.len() * 2);
        for word in words {
            out.extend_from_slice(&word.to_le_bytes());
        }
        out
    }

    #[test]
    fn gallery_opens_from_title_route_isolates_input_and_closes() {
        let root = fixture_root("gallery-route");
        fixture_package(
            &root,
            "image/skin.PAK",
            &[
                ("title_bg", fixture_solid(320, 180, [20, 40, 80, 255])),
                ("title_logo", fixture_solid(80, 32, [230, 230, 230, 255])),
                ("title_menu", fixture_horizontal_menu()),
                ("_cggallery", fixture_gallery_table_bytes()),
                ("CGTEST_CH01_001", fixture_solid(48, 27, [10, 20, 30, 255])),
                ("CGTEST_CH01_002", fixture_solid(48, 27, [20, 20, 30, 255])),
                ("CGTEST_CH01_003", fixture_solid(48, 27, [30, 20, 30, 255])),
                ("CGTEST_CH02_001", fixture_solid(48, 27, [40, 20, 30, 255])),
                ("CGTEST_CH02_002", fixture_solid(48, 27, [50, 20, 30, 255])),
                ("extra_bg", fixture_solid(320, 180, [8, 12, 20, 255])),
                ("extra_closed", fixture_solid(80, 50, [70, 30, 30, 255])),
                ("extra_cursor", fixture_solid(84, 54, [240, 240, 240, 255])),
            ],
        );
        fixture_package(
            &root,
            "story/flow.PAK",
            &[("main", fixture_boot_script())],
        );
        let resources = Arc::new(Mutex::new(
            ResourceIndex::open(&root).expect("resource index"),
        ));
        let profile = EngineProfile::fixture_title_gallery_profile(
            &[1, 2, 3, 4, 5],
            &["CGGallery"],
            &["cgtest_ch%02d_%03d"],
        );
        let script_profile = ScriptProfile::default();
        let discovery = crate::discovery::discover_boot_script(&root, &script_profile);
        let boot = discovery.script.expect("boot script");
        let now = Arc::new(AtomicU64::new(0));
        let session = Session::with_clock_and_audio(
            7,
            FakeClock(Arc::clone(&now)),
            AudioDevice::Null,
        );
        session.attach_boot_script_with_engine(
            resources,
            boot,
            script_profile,
            Some(&profile),
        );
        let first = session
            .frame(abi::FrameIdentity::default())
            .expect("title frame");
        drop(adopt(first, 7));
        session
            .input(&[key_event("ArrowRight", "ArrowRight", 1)])
            .expect("select gallery item");
        now.store(20_000, Ordering::Release);
        let moved = session
            .frame(abi::FrameIdentity::default())
            .expect("moved frame");
        drop(adopt(moved, 7));
        session
            .input(&[key_event("Enter", "Enter", 1)])
            .expect("route confirm");
        now.store(40_000, Ordering::Release);
        let routed = session
            .frame(abi::FrameIdentity::default())
            .expect("routed frame");
        drop(adopt(routed, 7));
        let diagnostics = session.diagnostics();
        assert_eq!(diagnostics.phase, RuntimePhase::Title);
        assert_eq!(diagnostics.title_menu_action.as_deref(), Some("CGGallery"));
        assert_eq!(diagnostics.title_pending_task.as_deref(), Some("CGGallery"));
        assert_eq!(
            diagnostics.title_menu_actions.get("CGGallery").copied(),
            Some(1)
        );
        assert!(diagnostics.gallery_open);
        assert_eq!(diagnostics.gallery_mode, Some("list"));
        assert_eq!(diagnostics.gallery_pages, 2);
        assert_eq!(diagnostics.gallery_items, 5);
        assert_eq!(diagnostics.gallery_unlocked, 0);
        assert_eq!(diagnostics.gallery_locked, 5);
        assert_eq!(diagnostics.gallery_opened, 1);

        session
            .input(&[key_event("ArrowRight", "ArrowRight", 1)])
            .expect("move gallery focus");
        now.store(60_000, Ordering::Release);
        let focus_frame = session
            .frame(abi::FrameIdentity::default())
            .expect("focus frame");
        drop(adopt(focus_frame, 7));
        let diagnostics = session.diagnostics();
        assert_eq!(diagnostics.gallery_focus, 1);
        {
            let pump = session.lock_pump();
            match pump.frontend.as_ref() {
                Some(Frontend::Title { state }) => assert_eq!(state.selection, 1),
                _ => panic!("title should stay behind the gallery overlay"),
            }
        }

        session
            .input(&[key_event("Enter", "Enter", 1)])
            .expect("locked confirm");
        now.store(80_000, Ordering::Release);
        let locked_frame = session
            .frame(abi::FrameIdentity::default())
            .expect("locked frame");
        drop(adopt(locked_frame, 7));
        let diagnostics = session.diagnostics();
        assert_eq!(diagnostics.gallery_mode, Some("list"));
        assert_eq!(diagnostics.gallery_locked_attempts, 1);

        session
            .input(&[key_event("Escape", "Escape", 1)])
            .expect("close gallery");
        now.store(100_000, Ordering::Release);
        let closed_frame = session
            .frame(abi::FrameIdentity::default())
            .expect("closed frame");
        drop(adopt(closed_frame, 7));
        let diagnostics = session.diagnostics();
        assert!(!diagnostics.gallery_open);
        assert_eq!(diagnostics.gallery_closed, 1);
        assert_eq!(diagnostics.gallery_last_action, Some("close"));
        assert_eq!(diagnostics.phase, RuntimePhase::Title);
        let _ = session.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    fn fixture_voice_param_bytes() -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        for name in ["Alpha", "Beta"] {
            out.extend_from_slice(name.as_bytes());
            out.push(0);
        }
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&[0u8, 1, 0, 0]);
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&[1u8, 2, 1, 2]);
        out.extend_from_slice(&8u32.to_le_bytes());
        for _ in 0..4 {
            out.extend_from_slice(&0u16.to_le_bytes());
        }
        out.extend_from_slice(&55001u32.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&[0xAA, 0xBB]);
        out
    }

    fn fixture_voice_sheet() -> Vec<u8> {
        crate::fixtures::cz0_pixels(64, 16, |x, _| {
            if x < 28 || (36..64).contains(&x) {
                [200, 200, 200, 255]
            } else {
                [0, 0, 0, 0]
            }
        })
    }

    fn fixture_audio_skin_package(root: &Path) {
        fixture_package(
            root,
            "image/skin.PAK",
            &[
                ("title_bg", fixture_solid(320, 180, [20, 40, 80, 255])),
                ("title_logo", fixture_solid(80, 32, [230, 230, 230, 255])),
                ("title_menu", fixture_horizontal_menu()),
                ("_voice_param", fixture_voice_param_bytes()),
                ("_char_volume", vec![1, 0, 0, 0, 0, 0, 0, 0]),
                ("record_bg", fixture_solid(320, 180, [25, 30, 40, 255])),
                ("record_frame1", fixture_solid(272, 12, [40, 50, 60, 255])),
                ("record_frame2", fixture_solid(272, 12, [60, 70, 80, 255])),
                ("record_number1", fixture_solid(30, 12, [90, 90, 90, 255])),
                ("record_number2", fixture_solid(30, 12, [150, 150, 150, 255])),
                ("voice_icon", fixture_voice_sheet()),
                ("speaker", fixture_solid(24, 24, [240, 240, 240, 255])),
                ("music_icon", fixture_solid(8, 8, [200, 100, 50, 255])),
                ("music_shadow", fixture_solid(40, 8, [10, 10, 10, 255])),
            ],
        );
    }

    fn fixture_music_package(root: &Path) {
        let bytes = crate::fixtures::build_pak(&crate::fixtures::PakPlan {
            flags: 0x0103_0603,
            block_size: 256,
            id_start: 100001,
            subdir: None,
            entries: vec![
                crate::fixtures::PakEntry::new("first", b"OggS-first".to_vec()),
                crate::fixtures::PakEntry::new("second", b"OggS-second".to_vec()),
            ],
        });
        let dir = root.join("music");
        std::fs::create_dir_all(&dir).expect("music dir");
        std::fs::write(dir.join("MUSIC.PAK"), bytes).expect("music package");
    }

    #[test]
    fn voice_collection_opens_from_title_route_persists_favorites() {
        let root = fixture_root("voice-route");
        fixture_audio_skin_package(&root);
        fixture_package(
            &root,
            "story/flow.PAK",
            &[("main", fixture_boot_script())],
        );
        std::fs::create_dir_all(root.join("savedata")).expect("savedata dir");
        let resources = Arc::new(Mutex::new(
            ResourceIndex::open(&root).expect("resource index"),
        ));
        let profile = EngineProfile::fixture_title_audio_profile(
            &[1, 2, 3, 4, 5],
            &["VoiceCollection"],
            &["TitleMenu", "VoiceCollection", "LogVoice"],
            &["cVoiceCollection", "cLogVoice"],
            &["PARTS/VOICE_ICONRB", "PARTS/SYSTEM_VOICE"],
        );
        let script_profile = ScriptProfile::default();
        let discovery = crate::discovery::discover_boot_script(&root, &script_profile);
        let boot = discovery.script.expect("boot script");
        let now = Arc::new(AtomicU64::new(0));
        let session = Session::with_clock_and_audio(
            9,
            FakeClock(Arc::clone(&now)),
            AudioDevice::Null,
        )
        .with_directories(crate::save::Directories {
            save_directory: root.join("savedata"),
            cache_directory: None,
            data_directory: None,
        });
        session.attach_boot_script_with_engine(
            resources,
            boot,
            script_profile,
            Some(&profile),
        );
        let first = session
            .frame(abi::FrameIdentity::default())
            .expect("title frame");
        drop(adopt(first, 9));
        session
            .input(&[key_event("ArrowRight", "ArrowRight", 1)])
            .expect("select route");
        now.store(20_000, Ordering::Release);
        let moved = session
            .frame(abi::FrameIdentity::default())
            .expect("moved frame");
        drop(adopt(moved, 9));
        session
            .input(&[key_event("Enter", "Enter", 1)])
            .expect("route confirm");
        now.store(40_000, Ordering::Release);
        let routed = session
            .frame(abi::FrameIdentity::default())
            .expect("routed frame");
        drop(adopt(routed, 9));
        let diagnostics = session.diagnostics();
        assert_eq!(diagnostics.phase, RuntimePhase::Title);
        assert_eq!(diagnostics.title_menu_action.as_deref(), Some("VoiceCollection"));
        assert_eq!(
            diagnostics.title_pending_task.as_deref(),
            Some("VoiceCollection")
        );
        assert!(diagnostics.voice_open);
        assert_eq!(diagnostics.voice_mode, Some("browse"));
        assert_eq!(diagnostics.voice_voices, 5);
        assert_eq!(diagnostics.voice_character, Some(0));
        assert_eq!(diagnostics.voice_favorites, 0);

        session
            .input(&[key_event("ArrowDown", "ArrowDown", 1)])
            .expect("move voice focus");
        session
            .input(&[key_event("KeyF", "KeyF", 1)])
            .expect("favorite voice");
        now.store(60_000, Ordering::Release);
        let favorite = session
            .frame(abi::FrameIdentity::default())
            .expect("favorite frame");
        drop(adopt(favorite, 9));
        let diagnostics = session.diagnostics();
        assert_eq!(diagnostics.voice_focus, 1);
        assert_eq!(diagnostics.voice_favorites, 1);
        assert_eq!(diagnostics.voice_favorites_added, 1);
        assert_eq!(diagnostics.audio_ui_saves, 1);
        {
            let pump = session.lock_pump();
            match pump.frontend.as_ref() {
                Some(Frontend::Title { state }) => assert_eq!(state.selection, 1),
                _ => panic!("title should stay behind the audio overlay"),
            }
        }
        let sidecar = root.join("savedata").join("system.luca");
        assert!(sidecar.is_file(), "favorite persists in the declared directory");
        let loaded =
            SystemDataStore::load_directory(&root.join("savedata")).expect("store reloads");
        assert!(loaded.voice_favorite(3));

        session
            .input(&[key_event("Escape", "Escape", 1)])
            .expect("close voice collection");
        now.store(80_000, Ordering::Release);
        let closed = session
            .frame(abi::FrameIdentity::default())
            .expect("closed frame");
        drop(adopt(closed, 9));
        let diagnostics = session.diagnostics();
        assert!(!diagnostics.voice_open);
        assert_eq!(diagnostics.audio_ui_closed, 1);
        assert_eq!(diagnostics.phase, RuntimePhase::Title);
        let _ = session.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn music_player_opens_from_title_route_and_loops_selected_track() {
        let root = fixture_root("music-route");
        fixture_audio_skin_package(&root);
        fixture_music_package(&root);
        fixture_package(
            &root,
            "story/flow.PAK",
            &[("main", fixture_boot_script())],
        );
        std::fs::create_dir_all(root.join("savedata")).expect("savedata dir");
        let resources = Arc::new(Mutex::new(
            ResourceIndex::open(&root).expect("resource index"),
        ));
        let profile = EngineProfile::fixture_title_audio_profile(
            &[1, 2, 3, 4, 5],
            &["Music"],
            &["TitleMenu", "Music", "BGMSelect", "BGMove"],
            &["cMusic", "cBGMSelect", "cBGMove"],
            &["PARTS/VOICE_PT"],
        );
        let script_profile = ScriptProfile::default();
        let discovery = crate::discovery::discover_boot_script(&root, &script_profile);
        let boot = discovery.script.expect("boot script");
        let now = Arc::new(AtomicU64::new(0));
        let session = Session::with_clock_and_audio(
            11,
            FakeClock(Arc::clone(&now)),
            AudioDevice::Null,
        )
        .with_directories(crate::save::Directories {
            save_directory: root.join("savedata"),
            cache_directory: None,
            data_directory: None,
        });
        session.attach_boot_script_with_engine(
            resources,
            boot,
            script_profile,
            Some(&profile),
        );
        let first = session
            .frame(abi::FrameIdentity::default())
            .expect("title frame");
        drop(adopt(first, 11));
        session
            .input(&[key_event("ArrowRight", "ArrowRight", 1)])
            .expect("select route");
        now.store(20_000, Ordering::Release);
        let moved = session
            .frame(abi::FrameIdentity::default())
            .expect("moved frame");
        drop(adopt(moved, 11));
        session
            .input(&[key_event("Enter", "Enter", 1)])
            .expect("route confirm");
        now.store(40_000, Ordering::Release);
        let routed = session
            .frame(abi::FrameIdentity::default())
            .expect("routed frame");
        drop(adopt(routed, 11));
        let diagnostics = session.diagnostics();
        assert_eq!(diagnostics.title_pending_task.as_deref(), Some("Music"));
        assert!(diagnostics.music_open);
        assert_eq!(diagnostics.music_kind, Some("music"));
        assert_eq!(diagnostics.music_mode, Some("all"));
        assert_eq!(diagnostics.music_tracks, 2);
        assert!(diagnostics.music_looping);

        session
            .input(&[key_event("Enter", "Enter", 1)])
            .expect("play track");
        now.store(60_000, Ordering::Release);
        let played = session
            .frame(abi::FrameIdentity::default())
            .expect("played frame");
        drop(adopt(played, 11));
        let diagnostics = session.diagnostics();
        assert_eq!(diagnostics.music_playing, Some(100001));
        assert_eq!(diagnostics.music_plays, 1);

        session
            .input(&[key_event("ArrowDown", "ArrowDown", 1)])
            .expect("move track focus");
        session
            .input(&[key_event("KeyF", "KeyF", 1)])
            .expect("favorite track");
        session
            .input(&[key_event("KeyL", "KeyL", 1)])
            .expect("toggle loop");
        now.store(80_000, Ordering::Release);
        let updated = session
            .frame(abi::FrameIdentity::default())
            .expect("updated frame");
        drop(adopt(updated, 11));
        let diagnostics = session.diagnostics();
        assert_eq!(diagnostics.music_focus, 1);
        assert_eq!(diagnostics.music_favorites, 1);
        assert!(!diagnostics.music_looping);
        assert_eq!(diagnostics.audio_ui_saves, 1);
        let loaded =
            SystemDataStore::load_directory(&root.join("savedata")).expect("store reloads");
        assert!(loaded.music_favorite(100002));

        session
            .input(&[key_event("Escape", "Escape", 1)])
            .expect("close music player");
        now.store(100_000, Ordering::Release);
        let closed = session
            .frame(abi::FrameIdentity::default())
            .expect("closed frame");
        drop(adopt(closed, 11));
        let diagnostics = session.diagnostics();
        assert!(!diagnostics.music_open);
        assert_eq!(diagnostics.audio_ui_closed, 1);
        let _ = session.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    fn engine_profile_with_references(names: &[&str]) -> crate::exe::EngineProfile {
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
        let image = crate::exe::ExeImage::parse(bytes).expect("synthetic executable parses");
        crate::exe::EngineProfile::from_exe(&image).expect("profile reads")
    }

    /// Attach a discovered boot script without any frontend assets and poll
    /// the first frame, returning the pump's script completion state.
    fn run_selected_boot(
        root: &Path,
        discovery: &crate::discovery::BootDiscovery,
        profile: ScriptProfile,
    ) -> bool {
        let boot = discovery.script.clone().expect("boot script selected");
        let resources = Arc::new(Mutex::new(
            ResourceIndex::open(root).expect("resource index opens"),
        ));
        let (session, _now) = clocked_session(9);
        session.attach_boot_script(resources, boot, profile);
        let surface = session
            .frame(abi::FrameIdentity::default())
            .expect("frame poll succeeds");
        assert_eq!(surface.state, abi::FRAME_READY);
        drop(adopt(surface, 9));
        let pump = session.lock_pump();
        let done = pump.script_done;
        drop(pump);
        let _ = session.close();
        done
    }

    /// Boot selection follows the executable profile, language tokens and
    /// explicit configuration rather than any fixed entry name or index: two
    /// unrelated configurations both resolve and run their script to its end.
    #[test]
    fn boot_entry_does_not_depend_on_fixed_name_or_index() {
        use crate::discovery::{
            BootConfig, BootFailure, EntryReason, PackageReason, discover_boot_script_with,
        };
        use crate::profile::VariantCatalog;

        let profile = ScriptProfile::default();

        // Configuration one: the executable references the earlier package by
        // name even though the later package sorts last; the entry sits at
        // index 1 under an arbitrary name.
        let first = fixture_root("boot-one");
        fixture_package(
            &first,
            "flow/first.PAK",
            &[
                ("unused", vec![0u8; 4]),
                ("x_entry", fixture_boot_script()),
            ],
        );
        fixture_package(
            &first,
            "flow/second.PAK",
            &[("a_entry", fixture_boot_script())],
        );
        let engine = engine_profile_with_references(&["FIRST.PAK"]);
        let discovery = discover_boot_script_with(
            &first,
            &profile,
            Some(&engine),
            &BootConfig::default(),
        );
        assert_eq!(discovery.package_reason, Some(PackageReason::ExeReference));
        assert_eq!(discovery.entry_reason, Some(EntryReason::StartupResolved));
        let boot = discovery.script.clone().expect("boot selected");
        assert_eq!(boot.package, "flow/first");
        assert_eq!(boot.entry, 1);
        assert_eq!(boot.name, "x_entry");
        assert!(
            run_selected_boot(&first, &discovery, profile.clone()),
            "selected boot script ran to its end record"
        );
        let _ = std::fs::remove_dir_all(&first);

        // Configuration two: language tokens choose the package and `#index`
        // chooses an entry whose name is not first in scan order.
        let second = fixture_root("boot-two");
        fixture_package(
            &second,
            "story/ja.PAK",
            &[("a_entry", fixture_boot_script())],
        );
        fixture_package(
            &second,
            "story/en.PAK",
            &[
                ("a_first", fixture_boot_script()),
                ("b_middle", fixture_boot_script()),
                ("z_third", fixture_boot_script()),
            ],
        );
        let catalog = VariantCatalog::new()
            .with_language("en", "en")
            .with_language("ja", "ja");
        let config = BootConfig::default()
            .with_language("en")
            .with_entry("#2")
            .with_catalog(catalog);
        let discovery =
            discover_boot_script_with(&second, &profile, None, &config);
        assert_eq!(discovery.package_reason, Some(PackageReason::Language));
        assert_eq!(discovery.entry_reason, Some(EntryReason::Config));
        let boot = discovery.script.clone().expect("boot selected");
        assert_eq!(boot.package, "story/en");
        assert_eq!(boot.entry, 2);
        assert_eq!(boot.name, "z_third");
        assert!(
            run_selected_boot(&second, &discovery, profile.clone()),
            "configured index ran to its end record"
        );

        // A missing entry is a recoverable failure with diagnostics, never a
        // panic, and the session records it when boot discovery fails.
        let missing = discover_boot_script_with(
            &second,
            &profile,
            None,
            &BootConfig::default().with_entry("#9"),
        );
        assert_eq!(missing.failure, Some(BootFailure::EntryNotFound));
        assert!(missing.script.is_none());
        let session = Session::with_clock(11, FakeClock(Arc::new(AtomicU64::new(0))));
        session.record_boot_failure(BootFailure::EntryNotFound);
        assert_eq!(
            session.diagnostics().boot_failure,
            Some(BootFailure::EntryNotFound)
        );
        let _ = session.close();
        let _ = std::fs::remove_dir_all(&second);
    }

    #[test]
    fn session_dispatches_engine_compat_and_unknown_tasks_without_hanging() {
        use crate::task::{TaskCompatEntry, TaskCompatConfig};

        let root = fixture_root("task-dispatch");
        let task_table = b"task::MessageWin\0task::GameEvent\0".to_vec();
        let task_script = crate::fixtures::script(&[
            crate::fixtures::Instr::new(124, 0, vec![1, 0, 0x00, 0x12]),
            crate::fixtures::Instr::new(124, 0, vec![2, 0, 0x01, 0x12]),
            crate::fixtures::Instr::new(124, 0, vec![99, 0, 0x02, 0x12]),
            crate::fixtures::Instr::new(25, 0, Vec::new()),
        ]);
        fixture_package(
            &root,
            "story/SCRIPT.PAK",
            &[("_task", task_table), ("00_flow", task_script)],
        );
        let script_profile = ScriptProfile::default();
        let discovery = crate::discovery::discover_boot_script(&root, &script_profile);
        let boot = discovery.script.expect("boot script discovered");
        let resources = Arc::new(Mutex::new(
            ResourceIndex::open(&root).expect("resource index opens"),
        ));
        let config = GlobalConfig {
            task: TaskCompatConfig {
                entries: BTreeMap::from([(
                    2,
                    TaskCompatEntry {
                        result: 17,
                        ticks: 0,
                    },
                )]),
            },
            ..GlobalConfig::with_frame(1920, 1080)
        };
        let now = Arc::new(AtomicU64::new(0));
        let session = Session::with_clock(41, FakeClock(Arc::clone(&now)));
        session.attach_boot_script_with_config(
            resources,
            boot,
            script_profile,
            None,
            Some(config),
        );
        for _ in 0..16 {
            now.fetch_add(20_000, Ordering::Release);
            let surface = session
                .frame(abi::FrameIdentity::default())
                .expect("frame poll succeeds");
            drop(adopt(surface, 41));
            session.release_frame();
            if session.diagnostics().script_done {
                break;
            }
        }
        let diagnostics = session.diagnostics();
        assert!(diagnostics.script_done, "the task script reaches END bounded");
        assert_eq!(diagnostics.outcomes.errors, 0);
        assert_eq!(diagnostics.task_registered, 1);
        assert_eq!(diagnostics.task_started, 3);
        assert_eq!(diagnostics.task_completed, 3);
        assert_eq!(
            diagnostics.task_unimplemented,
            BTreeMap::from([(99, 1)])
        );
        assert_eq!(diagnostics.task_unimplemented_total, 1);
        assert_eq!(diagnostics.task_compat, BTreeMap::from([(2, 1)]));
        assert_eq!(diagnostics.task_compat_total, 1);
        assert!(diagnostics.task_active.is_empty());
        let pump = session.lock_pump();
        let vm = pump.vm.as_ref().expect("scenario VM");
        assert_eq!(vm.state().int(0x1200), 0);
        assert_eq!(vm.state().int(0x1201), 17);
        assert_eq!(vm.state().int(0x1202), 0);
        drop(pump);
        let _ = session.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn options_changes_apply_live_and_confirm_cancel_defaults_are_tracked() {
        let root = fixture_root("options-apply");
        let script = crate::script::decode(&fixture_boot_script()).expect("fixture script");
        fixture_package(
            &root,
            "flow/script.PAK",
            &[("boot", fixture_boot_script())],
        );
        let resources = Arc::new(Mutex::new(
            ResourceIndex::open(&root).expect("resource index opens"),
        ));
        let boot = BootScript {
            package: "flow/script".to_string(),
            entry: 0,
            name: "boot".to_string(),
            script,
        };
        let (session, _now) = clocked_session(23);
        session.attach_boot_script(resources, boot, ScriptProfile::default());
        let original = session.lock_pump().config.clone();
        let native_path = root.join("savedata").join("config.dat");
        std::fs::create_dir_all(root.join("savedata")).expect("savedata dir");
        let mut document = crate::config::native::NativeConfigDocument::default();
        document.blocks.push(crate::config::native::NativeConfigBlock {
            tag: "config".to_string(),
            payload: vec![9, 1, 0, 0, 0xaa, 0xbb, 0xcc],
        });
        document.blocks.push(crate::config::native::NativeConfigBlock {
            tag: crate::config::native::CORE_SETTINGS_TAG.to_string(),
            payload: original.write_text().into_bytes(),
        });
        document.trailing = vec![7, 0, 0, 0, 0, 0, 1, 0];
        std::fs::write(
            &native_path,
            document.serialize().expect("fixture configuration"),
        )
        .expect("write fixture configuration");
        session.set_config_targets(vec![native_path.clone()], None);
        {
            let mut pump = session.lock_pump();
            pump.open_options();
            assert!(pump.options.is_some());
            // Display page, language cycle applies immediately.
            pump.route_options_key("ArrowRight");
            assert_eq!(pump.config.language, "en");
            assert_eq!(pump.interface.config.language, "en");
            // Audio page: BGM volume change reaches the live config.
            pump.route_options_key("Tab");
            pump.route_options_key("Tab");
            pump.route_options_key("ArrowDown");
            pump.route_options_key("ArrowLeft");
            assert_eq!(pump.config.audio.bgm, original.audio.bgm - 5);
            assert_eq!(pump.interface.config.audio.bgm, original.audio.bgm - 5);
            // Window page: alpha reaches the current window layout.
            pump.route_options_key("Tab");
            pump.route_options_key("ArrowLeft");
            let alpha = pump.interface.current_window_layout().alpha;
            assert!((alpha - 0.95).abs() < 0.001, "window alpha applied: {alpha}");
            // Text page: reveal speed reaches the live text configuration.
            pump.route_options_key("PageUp");
            pump.route_options_key("PageUp");
            pump.route_options_key("ArrowRight");
            assert_eq!(
                pump.interface.config.text.reveal_micros,
                original.text.reveal_micros + 2_000
            );
            // Cancel restores the original configuration and closes.
            pump.route_options_key("Escape");
            assert!(pump.options.is_none());
            assert_eq!(pump.config, original);
            assert_eq!(pump.options_cancelled, 1);

            // Editing then confirming keeps the change and counts the apply.
            pump.open_options();
            pump.route_options_key("Tab");
            pump.route_options_key("Tab");
            pump.route_options_key("ArrowDown");
            pump.route_options_key("ArrowLeft");
            let items = pump.options.as_ref().map_or(0, |state| state.settings().len());
            for _ in 0..items.saturating_sub(1) {
                pump.route_options_key("ArrowDown");
            }
            pump.route_options_key("Enter");
            assert!(pump.options.is_none());
            assert_eq!(pump.config.audio.bgm, original.audio.bgm - 5);
            assert_eq!(pump.options_applied, 1);
            let written = std::fs::read(&native_path).expect("configuration written back");
            let reread =
                crate::config::native::parse(&written).expect("written configuration parses");
            assert_eq!(reread.blocks[0].tag, "config");
            assert_eq!(reread.blocks[0].payload, vec![9, 1, 0, 0, 0xaa, 0xbb, 0xcc]);
            assert_eq!(reread.trailing, vec![7, 0, 0, 0, 0, 0, 1, 0]);
            let mut applied = GlobalConfig::with_frame(1920, 1080);
            assert!(reread
                .read_core_settings(&mut applied)
                .expect("core block reads")
                .is_empty());
            assert_eq!(applied.audio.bgm, original.audio.bgm - 5);

            // Restoring defaults emits a live change and counts the reset.
            pump.open_options();
            pump.route_options_key("ArrowRight");
            pump.route_options_key("Tab");
            pump.route_options_key("ArrowRight");
            let items = pump.options.as_ref().map_or(0, |state| state.settings().len());
            for _ in 0..(items + 2) {
                pump.route_options_key("ArrowDown");
            }
            pump.route_options_key("Enter");
            assert_eq!(pump.config.text.reveal_micros, 32_000);
            assert_eq!(pump.config.audio.bgm, 100);
            assert_eq!(pump.options_restored_defaults, 1);
            pump.route_options_key("Escape");
            assert!(pump.options.is_none());
        }
        let diagnostics = session.diagnostics();
        assert!(!diagnostics.options_open);
        assert_eq!(diagnostics.options_pages, 4);
        assert_eq!(diagnostics.options_applied, 1);
        assert_eq!(diagnostics.options_cancelled, 2);
        assert_eq!(diagnostics.options_restored_defaults, 1);
        let _ = session.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The runtime executable profile selects the native save container,
    /// metadata record and thumbnail generation even when no external sample
    /// root is declared. Manual, quick and autosave slots all use it.
    #[test]
    fn engine_profile_selects_native_save_variant_without_external_root() {
        use crate::save::native::{self as native_save, NativeInfoKind, NativeVariant};

        for (variant, info_len, expected_kind, expected_thumb) in [
            (NativeVariant::Xxh64, 3632usize, NativeInfoKind::Extended, (320u32, 180u32)),
            (NativeVariant::Md5, 1300usize, NativeInfoKind::Compact, (328u32, 184u32)),
        ] {
            let root = fixture_root("engine-native-variant");
            let declared = root.join("savedata");
            fs::create_dir_all(&declared).expect("declared dir");
            let (session, _) = clocked_session(61);
            let session = session.with_directories(Directories {
                save_directory: declared.clone(),
                cache_directory: None,
                data_directory: None,
            });
            session.set_native_save_trailer(Some([2026, 12, 20, 0, 6, 0, 0, 0]));
            {
                let engine = EngineProfile::fixture_save_profile_with_variant(
                    true,
                    true,
                    &[200, 201],
                    Some(variant),
                );
                let mut pump = session.lock_pump();
                pump.frontend = None;
                pump.pending_boot = None;
                pump.engine = Some(engine);
                pump.config
                    .extra
                    .insert("gamename".to_string(), "Probe Fixture".to_string());
                pump.save_load_plan = SaveLoadPlan::empty();
                assert_eq!(pump.native_variant_hint(), Some(variant));
                pump.open_save_load(SaveLoadMode::Save);
                pump.perform_save_slot(1, false, false, 0);
                pump.perform_save_slot(201, false, false, 1);
                pump.perform_save_slot(200, false, true, 2);
                assert_eq!(pump.save_ui_saved, 3);
                assert_eq!(pump.save_ui_native_writes, 3);
                assert_eq!(pump.save_ui_fallbacks, 0);
                assert_eq!(pump.save_ui_errors, 0);
            }
            let report = native_save::import_directory(&declared).expect("written slots import");
            assert!(report.rejected.is_empty(), "written slots decode");
            assert_eq!(report.slots.len(), 3);
            for slot in &report.slots {
                assert_eq!(slot.container.variant, variant);
                assert_eq!(
                    fs::metadata(declared.join(format!("data{:03}.info", slot.slot)))
                        .expect("info exists")
                        .len(),
                    info_len as u64
                );
                let info = slot.info.as_ref().expect("written info decodes");
                assert_eq!(info.kind, expected_kind);
                assert_eq!(info.texts.first().map(String::as_str), Some("Probe Fixture"));
                assert_eq!(info.trailer, [2026, 12, 20, 0, 6, 0, 0, 0]);
                let thumbnail = slot.thumbnail.as_ref().expect("thumbnail written");
                assert_eq!(
                    (thumbnail.canvas.width, thumbnail.canvas.height),
                    expected_thumb
                );
                let body = slot.decode_body().expect("written body decodes");
                assert_eq!(body.script_slot, 0);
                assert_eq!(body.script_offset, 0);
            }
            let _ = session.close();
            let _ = fs::remove_dir_all(&root);
        }
    }

    /// Save/load UI operations touch only the declared save directory; every
    /// write, overwrite, deletion, quick save, autosave and clear remains
    /// inside it and a session without a declared directory writes nothing.
    #[test]
    fn save_ui_never_writes_outside_declared_directory() {
        let root = fixture_root("save-ui-declared");
        let declared = root.join("declared");
        let outside = root.join("outside");
        fs::create_dir_all(&declared).expect("declared dir");
        fs::create_dir_all(&outside).expect("outside dir");
        fs::write(outside.join("keep.txt"), b"outside").expect("outside marker");
        fixture_package(
            &root,
            "image/save.PAK",
            &[
                ("save_bg_640", fixture_solid(640, 360, [1, 2, 3, 255])),
                ("load_bg_640", fixture_solid(640, 360, [4, 5, 6, 255])),
                ("SAVE_BLANK_640", fixture_solid(96, 54, [7, 8, 9, 255])),
                ("LOAD_BLANK_640", fixture_solid(96, 54, [10, 11, 12, 255])),
                ("SAVE_CURSOR_640", fixture_solid(100, 58, [13, 14, 15, 255])),
                ("LOAD_CURSOR_640", fixture_solid(100, 58, [16, 17, 18, 255])),
            ],
        );
        fixture_package(
            &root,
            "flow/script.PAK",
            &[("boot", fixture_boot_script())],
        );
        let resources = Arc::new(Mutex::new(
            ResourceIndex::open(&root).expect("resource index opens"),
        ));
        let script = script::decode(&fixture_boot_script()).expect("fixture script");
        let boot = BootScript {
            package: "flow/script".to_string(),
            entry: 0,
            name: "boot".to_string(),
            script,
        };
        let engine = EngineProfile::fixture_save_profile(true, true, &[201]);
        let snapshot = |dir: &Path| -> Vec<(String, Vec<u8>)> {
            let mut entries: Vec<(String, Vec<u8>)> = fs::read_dir(dir)
                .expect("dir readable")
                .flatten()
                .map(|entry| {
                    (
                        entry.file_name().to_string_lossy().into_owned(),
                        fs::read(entry.path()).expect("file readable"),
                    )
                })
                .collect();
            entries.sort();
            entries
        };
        let before_outside = snapshot(&outside);

        let (session, _now) = clocked_session(41);
        let session = session.with_directories(Directories {
            save_directory: declared.clone(),
            cache_directory: None,
            data_directory: None,
        });
        session.attach_boot_script_with_engine(
            resources.clone(),
            boot.clone(),
            ScriptProfile::default(),
            Some(&engine),
        );
        let now = 1_000u64;
        {
            let mut pump = session.lock_pump();
            pump.frontend = None;
            pump.pending_boot = None;
            pump.open_save_load(SaveLoadMode::Save);
            assert!(pump.save_load.is_some());

            // Empty slot saves as the original native container inside the
            // declared directory and persists the system sidecar there.
            pump.handle_save_load_input(&key_input("Enter", 0.0, 0.0), now);
            assert_eq!(pump.save_ui_saved, 1);
            assert_eq!(pump.save_ui_native_writes, 1);
            assert_eq!(pump.save_ui_fallbacks, 0);
            assert_eq!(pump.save_ui_errors, 0);
            assert!(declared.join("data001.dat").is_file());
            assert!(declared.join("data001.info").is_file());
            assert!(declared.join("data001.thm").is_file());
            assert!(!declared.join("data001.luca").exists());
            assert!(declared.join("system.luca").is_file());
            let original_bytes = fs::read(declared.join("data001.dat")).expect("saved slot");
            assert_eq!(fs::read_dir(&outside).expect("outside readable").count(), 1);

            // Overwrite asks for confirmation and changes nothing before the
            // confirmation; cancelling keeps the file, confirming backs it up.
            pump.handle_save_load_input(&key_input("Enter", 0.0, 0.0), now + 1);
            assert_eq!(
                pump.save_load.as_ref().and_then(|state| state.confirm()).and_then(|confirm| confirm.slot()),
                Some(1)
            );
            assert_eq!(fs::read(declared.join("data001.dat")).expect("slot unchanged"), original_bytes);
            pump.handle_save_load_input(&key_input("Escape", 0.0, 0.0), now + 2);
            assert!(pump
                .save_load
                .as_ref()
                .is_some_and(|state| state.confirm().is_none() && state.open));
            pump.handle_save_load_input(&key_input("Enter", 0.0, 0.0), now + 3);
            pump.handle_save_load_input(&key_input("Enter", 0.0, 0.0), now + 4);
            assert_eq!(pump.save_ui_saved, 2);
            assert!(declared.join("data001.dat.bak").is_file());

            // Delete requires confirmation, then removes the declared files.
            pump.handle_save_load_input(&key_input("Delete", 0.0, 0.0), now + 5);
            assert!(declared.join("data001.dat").is_file());
            pump.handle_save_load_input(&key_input("Enter", 0.0, 0.0), now + 6);
            assert_eq!(pump.save_ui_deleted, 1);
            assert!(!declared.join("data001.dat").exists());
            assert!(!declared.join("data001.info").exists());
            assert!(!declared.join("data001.thm").exists());
            assert!(declared.join("data001.dat.bak").is_file());
            assert!(pump
                .save_load
                .as_ref()
                .is_some_and(|state| state.confirm().is_none()));

            // Quick save writes the auxiliary native slot; quick load closes the UI.
            pump.handle_save_load_input(&key_input("F5", 0.0, 0.0), now + 7);
            assert_eq!(pump.save_ui_saved, 3);
            assert!(declared.join("data201.dat").is_file());
            assert!(declared.join("data201.info").is_file());
            assert!(declared.join("data201.thm").is_file());
            pump.handle_save_load_input(&key_input("F9", 0.0, 0.0), now + 8);
            assert_eq!(pump.save_ui_loaded, 1);
            assert_eq!(pump.save_ui_loaded_slot, Some(201));
            assert_eq!(pump.save_ui_restored, 1);
            assert!(pump.save_load.is_none());
            assert!(pump.save_manager.is_none());

            // Reopen for autosave: the indicator is clock driven and the slot
            // stays inside the declared directory.
            pump.open_save_load(SaveLoadMode::Save);
            pump.handle_save_load_input(&key_input("F8", 0.0, 0.0), now + 9);
            assert_eq!(pump.save_ui_saved, 4);
            assert_eq!(pump.save_ui_autosaves, 1);
            assert!(declared.join("data200.dat").is_file());
            assert!(declared.join("data200.info").is_file());
            assert!(declared.join("data200.thm").is_file());
            assert!(pump.autosave_indicator.is_active(now + 9));
            let duration = pump.config.reading.auto_wait_micros;
            pump.autosave_indicator.advance(now + 9 + duration);
            assert!(!pump.autosave_indicator.is_active(now + 9 + duration));

            // Clearing confirms first and then removes only declared slot files.
            pump.handle_save_load_input(&key_input("F6", 0.0, 0.0), now + 10);
            assert!(declared.join("data200.dat").is_file());
            pump.handle_save_load_input(&key_input("Enter", 0.0, 0.0), now + 11);
            assert_eq!(pump.save_ui_cleared, 1);
            assert!(!declared.join("data200.dat").exists());
            assert!(!declared.join("data201.dat").exists());
            assert_eq!(pump.save_ui_errors, 0);
        }
        assert_eq!(snapshot(&outside), before_outside, "outside directory is untouched");
        let root_entries: Vec<String> = fs::read_dir(&root)
            .expect("root readable")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(root_entries.contains(&"declared".to_string()));
        assert!(root_entries.contains(&"outside".to_string()));
        assert!(root_entries.contains(&"image".to_string()));
        assert!(root_entries.contains(&"flow".to_string()));
        let diagnostics = session.diagnostics();
        assert_eq!(diagnostics.save_ui_saved, 4);
        assert_eq!(diagnostics.save_ui_native_writes, 4);
        assert_eq!(diagnostics.save_ui_fallbacks, 0);
        assert_eq!(diagnostics.save_ui_loaded, 1);
        assert_eq!(diagnostics.save_ui_deleted, 1);
        assert_eq!(diagnostics.save_ui_autosaves, 1);
        assert_eq!(diagnostics.save_ui_cleared, 1);
        assert_eq!(diagnostics.save_ui_restored, 1);
        assert_eq!(diagnostics.save_ui_errors, 0);
        let _ = session.close();

        // Without a declared save directory the UI refuses writes and only
        // counts the failure.
        let (bare, _) = clocked_session(42);
        bare.attach_boot_script_with_engine(
            resources,
            boot,
            ScriptProfile::default(),
            Some(&engine),
        );
        {
            let mut pump = bare.lock_pump();
            pump.frontend = None;
            pump.pending_boot = None;
            pump.open_save_load(SaveLoadMode::Save);
            pump.handle_save_load_input(&key_input("Enter", 0.0, 0.0), now);
            assert!(pump.save_ui_errors >= 1);
            assert!(pump.save_manager.is_none());
        }
        let diagnostics = bare.diagnostics();
        assert!(diagnostics.save_ui_errors >= 1);
        let _ = bare.close();
        let _ = fs::remove_dir_all(&root);
    }

    fn fixture_system_menu_grid(cell: u16, shade: u8) -> Vec<u8> {
        let columns = 5u16;
        let counts = [5u16, 4u16];
        let width = columns * cell;
        let height = 4 * cell;
        let mut pixels = vec![[0u8; 4]; usize::from(width) * usize::from(height)];
        for (group, count) in counts.iter().enumerate() {
            for state in 0..2u16 {
                let row = group as u16 * 2 + state;
                for column in 0..*count {
                    let color = if state == 0 {
                        [70 + shade, 80, 100, 255]
                    } else {
                        [210, 110 + shade, 60, 255]
                    };
                    let x0 = column * cell + 4;
                    let y0 = row * cell + 4;
                    for y in y0..y0 + cell - 8 {
                        for x in x0..x0 + cell - 8 {
                            pixels[usize::from(y) * usize::from(width) + usize::from(x)] = color;
                        }
                    }
                }
            }
        }
        crate::fixtures::cz0_pixels(width, height, move |x, y| {
            pixels[usize::from(y) * usize::from(width) + usize::from(x)]
        })
    }

    fn fixture_message_texts(texts: [&str; 3], voice_id: u16) -> crate::fixtures::Instr {
        let mut body = voice_id.to_le_bytes().to_vec();
        fixture_text16(&mut body, texts[0]);
        if texts[1].is_empty() {
            body.extend_from_slice(&0u16.to_le_bytes());
        } else {
            let bytes = texts[1].as_bytes();
            let length = i16::try_from(bytes.len()).expect("short text");
            body.extend_from_slice(&(-length).to_le_bytes());
            body.extend_from_slice(bytes);
            body.push(0);
        }
        fixture_text16(&mut body, texts[2]);
        body.push(0x0b);
        let mut params = vec![0u8; 4];
        params.extend_from_slice(&body);
        crate::fixtures::Instr::new(36, 3, params)
    }

    fn pointer_abi_event(pressed: u32, button: u32, x: f64, y: f64) -> abi::InputEvent {
        abi::InputEvent {
            kind: abi::INPUT_POINTER_BUTTON,
            pressed,
            repeat: 0,
            button,
            physical_key: abi::Bytes::from_static(b""),
            logical_key: abi::Bytes::from_static(b""),
            x,
            y,
            displayed: abi::FrameIdentity::default(),
            window: abi::WindowState {
                drawable_width: 640,
                drawable_height: 360,
                scale_factor: 1.0,
                focused: 1,
                suspended: 0,
            },
        }
    }

    fn poll_session_frame(
        session: &Session,
        now: &Arc<AtomicU64>,
        time: &mut u64,
        epoch: u64,
    ) -> Option<u64> {
        *time = time.saturating_add(16_667);
        now.store(*time, Ordering::Release);
        let surface = session
            .frame(abi::FrameIdentity::default())
            .expect("frame poll succeeds");
        if surface.state != abi::FRAME_READY {
            return None;
        }
        let width = surface.info.raster.width;
        let height = surface.info.raster.height;
        let lease = adopt(surface, epoch);
        let canvas = Canvas {
            width,
            height,
            pixels: lease.pixels().to_vec(),
        };
        drop(lease);
        session.release_frame();
        Some(crate::scene::capture::frame_hash(&canvas))
    }

    fn fixture_system_menu_session_root(tag: &str, script: Vec<u8>) -> (PathBuf, GlobalConfig, Arc<Mutex<ResourceIndex>>) {
        let root = fixture_root(tag);
        let (config, _) = fixture_hud_plan(&root);
        fixture_package_from(
            &root,
            "image/skin.PAK",
            100,
            &[
                ("title_bg", fixture_solid(320, 180, [20, 40, 80, 255])),
                ("title_bg_zc", fixture_solid(320, 180, [21, 40, 80, 255])),
                ("title_logo", fixture_solid(80, 32, [230, 230, 230, 255])),
                ("title_menu", fixture_horizontal_menu()),
                ("systemmenu", fixture_system_menu_grid(64, 0)),
                ("systemmenuen", fixture_system_menu_grid(72, 30)),
                ("manual01", fixture_solid(160, 90, [90, 100, 120, 255])),
            ],
        );
        fixture_package(
            &root,
            "story/flow.PAK",
            &[("main", script)],
        );
        let resources = Arc::new(Mutex::new(
            ResourceIndex::open(&root).expect("resource index"),
        ));
        (root, config, resources)
    }

    #[test]
    fn interface_language_reload_reselects_message_text_slot() {
        let config = GlobalConfig::with_frame(640, 360);
        let mut interface = Interface::new(
            Some(fixture_font()),
            &config,
            MessageWindowPlan::empty(),
            HudControlPlan::empty(),
            SelectPlan::empty(),
            BacklogPlan::empty(),
        );
        let script_bytes = crate::fixtures::script(&[
            fixture_message_texts(["AAAAA", "BB", "ABC"], 0),
            crate::fixtures::Instr::new(25, 0, Vec::new()),
        ]);
        let decoded = script::decode(&script_bytes).expect("script decodes");
        let mut vm = Vm::with_seed(1);
        vm.set_host_blocking(true);
        vm.begin("main", decoded);
        assert_eq!(vm.step(64).expect("message"), StepOutcome::Message);
        interface.consume(&mut vm, 0);
        let view = interface.message.as_ref().expect("message view");
        assert_eq!(view.layout.characters, 5);
        assert_eq!(view.texts[1], "BB");
        interface.reload_language_text("en", Some(vm.state()), 1000);
        let view = interface.message.as_ref().expect("message view");
        assert_eq!(view.layout.characters, 2);
        interface.reload_language_text("zc", Some(vm.state()), 2000);
        let view = interface.message.as_ref().expect("message view");
        assert_eq!(view.layout.characters, 3);
        assert_eq!(interface.pending, PendingWait::Message);
    }

    #[test]
    fn system_menu_opens_from_hud_routes_items_and_returns_to_title() {
        let script_bytes = crate::fixtures::script(&[
            fixture_message("A"),
            crate::fixtures::Instr::new(25, 0, Vec::new()),
        ]);
        let (root, config, resources) = fixture_system_menu_session_root("menu-route", script_bytes);
        let profile = EngineProfile::fixture_title_profile(&[100, 101, 102, 103, 104]);
        let script_profile = ScriptProfile::default();
        let boot = crate::discovery::discover_boot_script(&root, &script_profile)
            .script
            .expect("boot script");
        let now = Arc::new(AtomicU64::new(0));
        let session = Session::with_clock_and_audio(
            11,
            FakeClock(Arc::clone(&now)),
            AudioDevice::Null,
        );
        session.attach_boot_script_with_config(
            resources,
            boot,
            script_profile,
            Some(&profile),
            Some(config.clone()),
        );
        let mut time = 0u64;
        poll_session_frame(&session, &now, &mut time, 11);
        assert_eq!(session.diagnostics().phase, RuntimePhase::Title);
        session
            .input(&[key_event("Enter", "Enter", 1)])
            .expect("start game");
        for _ in 0..200 {
            poll_session_frame(&session, &now, &mut time, 11);
            if session.diagnostics().phase == RuntimePhase::Scenario
                && session.diagnostics().window_visible
            {
                break;
            }
        }
        let diagnostics = session.diagnostics();
        assert_eq!(diagnostics.phase, RuntimePhase::Scenario);
        assert!(diagnostics.window_visible);
        assert_eq!(diagnostics.waiting, RuntimeWait::Message);

        let (hud_x, hud_y) = {
            let pump = session.lock_pump();
            let layout = pump.interface.current_hud_layout();
            let button = layout
                .button(HudAction::Menu)
                .expect("hud menu button");
            (
                f64::from(button.rect.x) + f64::from(button.rect.width) / 2.0,
                f64::from(button.rect.y) + f64::from(button.rect.height) / 2.0,
            )
        };
        session
            .input(&[pointer_abi_event(1, abi::BUTTON_PRIMARY, hud_x, hud_y)])
            .expect("hud menu click");
        poll_session_frame(&session, &now, &mut time, 11);
        let opened = session.diagnostics();
        assert!(opened.system_menu_open, "hud menu opens the system menu");
        assert_eq!(opened.system_menu_items, 9);
        assert_eq!(opened.system_menu_opened, 1);
        assert_eq!(opened.hud_requests.get("SystemMenu").copied(), Some(1));

        // Input is isolated while the menu is open; closing restores message input.
        session
            .input(&[key_event("ArrowDown", "ArrowDown", 1)])
            .expect("move menu focus");
        poll_session_frame(&session, &now, &mut time, 11);
        assert_eq!(session.diagnostics().system_menu_focus, 1);
        assert_eq!(session.diagnostics().waiting, RuntimeWait::Message);
        session
            .input(&[key_event("Escape", "Escape", 1)])
            .expect("close menu");
        poll_session_frame(&session, &now, &mut time, 11);
        let closed = session.diagnostics();
        assert!(!closed.system_menu_open);
        assert_eq!(closed.system_menu_closed, 1);
        for _ in 0..2 {
            session
                .input(&[key_event("Enter", "Enter", 1)])
                .expect("advance message");
            poll_session_frame(&session, &now, &mut time, 11);
        }
        assert_eq!(
            session.diagnostics().waiting,
            RuntimeWait::None,
            "input after closing the menu reaches the message window"
        );

        // Every menu item routes; Save opens the save/load screen.
        session
            .input(&[pointer_abi_event(1, abi::BUTTON_PRIMARY, hud_x, hud_y)])
            .expect("reopen menu");
        poll_session_frame(&session, &now, &mut time, 11);
        assert!(session.diagnostics().system_menu_open);
        session
            .input(&[key_event("Enter", "Enter", 1)])
            .expect("activate save");
        poll_session_frame(&session, &now, &mut time, 11);
        let saved = session.diagnostics();
        assert_eq!(saved.system_menu_last_action, Some("save"));
        assert_eq!(saved.system_menu_actions.get("save").copied(), Some(1));
        assert!(saved.save_ui_open);
        assert_eq!(saved.save_ui_mode, Some("save"));
        assert!(!saved.system_menu_open);
        session
            .input(&[key_event("Escape", "Escape", 1)])
            .expect("close save/load");
        poll_session_frame(&session, &now, &mut time, 11);
        assert!(!session.diagnostics().save_ui_open);

        // Options item routes to the options overlay.
        {
            let mut pump = session.lock_pump();
            pump.open_system_menu();
        }
        for _ in 0..3 {
            session
                .input(&[key_event("ArrowDown", "ArrowDown", 1)])
                .expect("move to options");
            poll_session_frame(&session, &now, &mut time, 11);
        }
        session
            .input(&[key_event("Enter", "Enter", 1)])
            .expect("activate options");
        poll_session_frame(&session, &now, &mut time, 11);
        let options = session.diagnostics();
        assert_eq!(options.system_menu_last_action, Some("options"));
        assert!(options.options_open);
        session
            .input(&[key_event("Escape", "Escape", 1)])
            .expect("close options");
        poll_session_frame(&session, &now, &mut time, 11);
        assert!(!session.diagnostics().options_open);

        // Back-to-title opens a confirmation; No cancels, Yes returns to title.
        {
            let mut pump = session.lock_pump();
            pump.open_system_menu();
        }
        for _ in 0..4 {
            session
                .input(&[key_event("ArrowDown", "ArrowDown", 1)])
                .expect("move to title item");
            poll_session_frame(&session, &now, &mut time, 11);
        }
        session
            .input(&[key_event("Enter", "Enter", 1)])
            .expect("request back to title");
        poll_session_frame(&session, &now, &mut time, 11);
        assert_eq!(session.diagnostics().system_menu_confirm, Some("back_to_title"));
        session
            .input(&[key_event("ArrowRight", "ArrowRight", 1)])
            .expect("focus no");
        session
            .input(&[key_event("Enter", "Enter", 1)])
            .expect("cancel back to title");
        poll_session_frame(&session, &now, &mut time, 11);
        assert_eq!(session.diagnostics().system_menu_confirm, None);
        assert!(session.diagnostics().system_menu_open);
        session
            .input(&[key_event("Enter", "Enter", 1)])
            .expect("request back to title again");
        poll_session_frame(&session, &now, &mut time, 11);
        session
            .input(&[key_event("Enter", "Enter", 1)])
            .expect("confirm back to title");
        poll_session_frame(&session, &now, &mut time, 11);
        let title = session.diagnostics();
        assert_eq!(title.phase, RuntimePhase::Title);
        assert_eq!(title.back_to_title, 1);
        assert!(!title.system_menu_open);
        assert_eq!(title.system_menu_last_action, Some("back_to_title"));
        assert_eq!(title.system_menu_actions.get("back_to_title").copied(), Some(1));
        assert_eq!(title.outcomes.errors, 0);

        // The scenario can start again from the restored boot script.
        session
            .input(&[key_event("Enter", "Enter", 1)])
            .expect("start again");
        for _ in 0..200 {
            poll_session_frame(&session, &now, &mut time, 11);
            if session.diagnostics().phase == RuntimePhase::Scenario {
                break;
            }
        }
        assert_eq!(session.diagnostics().phase, RuntimePhase::Scenario);
        let _ = session.close();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn system_menu_clear_save_language_switch_and_title_routes_are_not_swallowed() {
        let script_bytes = crate::fixtures::script(&[
            fixture_message_texts(["AAAAA", "BB", "ABC"], 0),
            crate::fixtures::Instr::new(25, 0, Vec::new()),
        ]);
        let (root, config, resources) = fixture_system_menu_session_root("menu-lang", script_bytes);
        let declared = root.join("savedata");
        fs::create_dir_all(&declared).expect("savedata dir");
        fs::write(declared.join("data001.dat"), b"opaque-slot").expect("slot file");
        let profile = EngineProfile::fixture_title_profile(&[100, 101, 102, 103, 104]);
        let script_profile = ScriptProfile::default();
        let boot = crate::discovery::discover_boot_script(&root, &script_profile)
            .script
            .expect("boot script");
        let now = Arc::new(AtomicU64::new(0));
        let session = Session::with_clock_and_audio(
            13,
            FakeClock(Arc::clone(&now)),
            AudioDevice::Null,
        )
        .with_directories(Directories {
            save_directory: declared.clone(),
            cache_directory: None,
            data_directory: None,
        });
        session.attach_boot_script_with_config(
            resources.clone(),
            boot.clone(),
            script_profile.clone(),
            Some(&profile),
            Some(config.clone()),
        );
        let mut time = 0u64;
        poll_session_frame(&session, &now, &mut time, 13);
        assert_eq!(session.diagnostics().phase, RuntimePhase::Title);

        // Language list opened from the title with the shortcut; selection needs confirmation.
        session
            .input(&[key_event("KeyL", "KeyL", 1)])
            .expect("open language list");
        poll_session_frame(&session, &now, &mut time, 13);
        let opened = session.diagnostics();
        assert!(opened.language_list_open);
        assert!(opened.language_indicator_visible);
        assert_eq!(opened.language_list_languages, 3);
        assert_eq!(opened.language_current, "ja");
        session
            .input(&[key_event("ArrowDown", "ArrowDown", 1)])
            .expect("select en");
        poll_session_frame(&session, &now, &mut time, 13);
        assert_eq!(session.diagnostics().language_list_focus, 1);
        session
            .input(&[key_event("Enter", "Enter", 1)])
            .expect("request language confirm");
        poll_session_frame(&session, &now, &mut time, 13);
        assert!(session.diagnostics().language_list_confirm);
        assert_eq!(session.diagnostics().language_current, "ja");
        session
            .input(&[key_event("Enter", "Enter", 1)])
            .expect("confirm language");
        poll_session_frame(&session, &now, &mut time, 13);
        let switched = session.diagnostics();
        assert!(!switched.language_list_open);
        assert_eq!(switched.language_current, "en");
        assert_eq!(switched.language_switches, 1);
        assert_eq!(switched.outcomes.errors, 0);
        {
            let pump = session.lock_pump();
            assert_eq!(pump.system_menu_plan.sheet_name(), Some("systemmenuen"));
            assert_eq!(
                pump.system_menu_plan.sheet.as_ref().map(|image| image.width),
                Some(360)
            );
        }
        // Input after the language list reaches the title menu again.
        session
            .input(&[key_event("ArrowRight", "ArrowRight", 1)])
            .expect("title input after language list");
        poll_session_frame(&session, &now, &mut time, 13);
        {
            let mut pump = session.lock_pump();

            if let Some(Frontend::Title { state }) = pump.frontend.as_ref() {
                assert_eq!(state.selection, 1);
            } else {
                panic!("title remains active after language switch");
            }
            pump.open_system_menu();
        }
        // Clear-save shortcut requires confirmation; cancelling keeps files.
        session
            .input(&[key_event("KeyC", "KeyC", 1)])
            .expect("clear-save request");
        poll_session_frame(&session, &now, &mut time, 13);
        assert_eq!(session.diagnostics().system_menu_confirm, Some("clear_save"));
        session
            .input(&[key_event("ArrowRight", "ArrowRight", 1)])
            .expect("focus no");
        session
            .input(&[key_event("Enter", "Enter", 1)])
            .expect("cancel clear");
        poll_session_frame(&session, &now, &mut time, 13);
        assert_eq!(session.diagnostics().system_menu_confirm, None);
        assert!(declared.join("data001.dat").exists());
        session
            .input(&[key_event("KeyC", "KeyC", 1)])
            .expect("clear-save request again");
        poll_session_frame(&session, &now, &mut time, 13);
        session
            .input(&[key_event("Enter", "Enter", 1)])
            .expect("confirm clear");
        poll_session_frame(&session, &now, &mut time, 13);
        let cleared = session.diagnostics();
        assert_eq!(cleared.system_menu_confirm, None);
        assert!(!cleared.system_menu_open);
        assert_eq!(cleared.system_menu_clears, 1);
        assert_eq!(cleared.system_menu_last_action, Some("clear_save"));
        assert_eq!(cleared.save_ui_cleared, 1);
        assert!(!declared.join("data001.dat").exists());

        // Manual and TitleMovie title items route instead of being swallowed.
        for (task, expected_manual, expected_movie) in [("Manual", true, false), ("TitleMovie", false, true)] {
            let route_root = fixture_root(&format!("title-route-{task}"));
            fixture_package(
                &route_root,
                "image/skin.PAK",
                &[
                    ("title_bg", fixture_solid(320, 180, [20, 40, 80, 255])),
                    ("title_logo", fixture_solid(80, 32, [230, 230, 230, 255])),
                    ("title_menu", fixture_horizontal_menu()),
                    ("manual01", fixture_solid(160, 90, [90, 100, 120, 255])),
                ],
            );
            fixture_package(
                &route_root,
                "story/flow.PAK",
                &[("main", fixture_boot_script())],
            );
            let route_resources = Arc::new(Mutex::new(
                ResourceIndex::open(&route_root).expect("route index"),
            ));
            let profile = EngineProfile::fixture_title_profile_extended(&[1, 2, 3, 4, 5], &[], &[task], None);
            let script_profile = ScriptProfile::default();
            let boot = crate::discovery::discover_boot_script(&route_root, &script_profile)
                .script
                .expect("boot script");
            let now = Arc::new(AtomicU64::new(0));
            let route_session = Session::with_clock_and_audio(
                15,
                FakeClock(Arc::clone(&now)),
                AudioDevice::Null,
            );
            route_session.attach_boot_script_with_engine(
                route_resources,
                boot,
                script_profile,
                Some(&profile),
            );
            let mut time = 0u64;
            poll_session_frame(&route_session, &now, &mut time, 15);
            route_session
                .input(&[key_event("ArrowRight", "ArrowRight", 1)])
                .expect("select item");
            poll_session_frame(&route_session, &now, &mut time, 15);
            route_session
                .input(&[key_event("Enter", "Enter", 1)])
                .expect("route item");
            poll_session_frame(&route_session, &now, &mut time, 15);
            let routed = route_session.diagnostics();
            assert_eq!(routed.phase, RuntimePhase::Title);
            assert_eq!(routed.title_menu_action.as_deref(), Some(task));
            assert_eq!(routed.manual_open, expected_manual);
            assert_eq!(routed.manual_opened, usize::from(expected_manual));
            assert_eq!(routed.title_movie_requests, usize::from(expected_movie));
            assert_eq!(routed.title_menu_actions.get(task).copied(), Some(1));
            if expected_manual {
                route_session
                    .input(&[key_event("Escape", "Escape", 1)])
                    .expect("close manual");
                poll_session_frame(&route_session, &now, &mut time, 15);
                assert!(!route_session.diagnostics().manual_open);
            }
            route_session
                .input(&[key_event("ArrowLeft", "ArrowLeft", 1)])
                .expect("title input after route");
            poll_session_frame(&route_session, &now, &mut time, 15);
            let selection = {
                let pump = route_session.lock_pump();
                match pump.frontend.as_ref() {
                    Some(Frontend::Title { state }) => state.selection,
                    _ => panic!("title stays active"),
                }
            };
            assert_eq!(selection, 0, "input after the routed item is not swallowed");
            let _ = route_session.close();
            let _ = fs::remove_dir_all(&route_root);
        }
        let _ = session.close();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn save_ui_discovers_roots_and_routes_buttons_without_overlap() {
        use crate::save::manager::{SaveDataManager, SlotLoadState};
        use crate::save::native::{
            self, CompressionKind, NativeScriptPosition, NativeSlotWrite, NativeVariant,
            NativeWriteOptions,
        };
        use crate::save::{
            Directories, SaveRootAccess, SaveRootSource, resolve_save_roots,
        };
        use crate::ui::save_load::{
            SaveLoadMode, SaveLoadPlan, SaveSlotView, views_from_manager,
        };

        // Layered root discovery: env > config > declared > game savedata.
        let root = fixture_root("save-ui-roots");
        let game_root = root.join("game");
        let declared = root.join("declared");
        let configured = root.join("configured");
        let external = root.join("external");
        let game_savedata = game_root.join("savedata");
        for directory in [&declared, &configured, &external, &game_savedata] {
            fs::create_dir_all(directory).expect("root directory");
        }
        let write_native = |directory: &Path, slot: u32, variant: NativeVariant, body: Vec<u8>| {
            native::write_slot(
                directory,
                &NativeSlotWrite {
                    slot,
                    body,
                    compression: CompressionKind::Raw,
                    variant,
                    info: Some(
                        native::default_info_for_variant(
                            variant,
                            "Fixture Title",
                            [2026, 12, 20, 0, 6, 0, 0, 0],
                        )
                        .expect("fixture slot info"),
                    ),
                    thumbnail: Some(Canvas::new(4, 4).expect("thumbnail")),
                },
                NativeWriteOptions::default(),
            )
            .expect("native slot writes");
        };
        let valid_body = |variant| {
            native::encode_native_body(
                variant,
                NativeScriptPosition {
                    script_slot: 1,
                    script_offset: 24,
                },
            )
            .expect("body encodes")
        };
        write_native(&external, 5, NativeVariant::Xxh64, valid_body(NativeVariant::Xxh64));
        write_native(
            &game_savedata,
            6,
            NativeVariant::Xxh64,
            valid_body(NativeVariant::Xxh64),
        );
        write_native(
            &configured,
            7,
            NativeVariant::Md5,
            valid_body(NativeVariant::Md5),
        );
        write_native(
            &configured,
            9,
            NativeVariant::Md5,
            b"malformed-body".to_vec(),
        );
        fs::write(configured.join("data008.dat"), b"SAVEDATA\0broken")
            .expect("corrupt container");
        let directories = Directories {
            save_directory: declared.clone(),
            cache_directory: None,
            data_directory: None,
        };
        let env = std::env::join_paths([external.clone()]).expect("env paths");
        let plan = resolve_save_roots(
            &directories,
            configured.to_str().expect("utf-8"),
            Some(env.as_os_str()),
            Some(&game_root),
            &crate::save::NativeSaveRootRules::default(),
        );
        assert_eq!(plan.roots.len(), 4);
        assert_eq!(plan.roots[0].source, SaveRootSource::Environment);
        assert_eq!(plan.roots[0].access, SaveRootAccess::ReadOnly);
        assert_eq!(plan.roots[1].source, SaveRootSource::Configured);
        assert_eq!(plan.roots[1].access, SaveRootAccess::Writable);
        assert_eq!(plan.roots[2].source, SaveRootSource::Declared);
        assert_eq!(plan.roots[3].source, SaveRootSource::GameSavedata);
        assert_eq!(plan.writable_root, configured);

        let manager = SaveDataManager::load_with_plan(&plan, None).expect("plan loads");
        let occupied = manager.occupancy();
        assert!(occupied.contains(&5), "read-only external slot is listed");
        assert!(occupied.contains(&6), "game savedata layer is listed");
        assert!(occupied.contains(&7), "configured writable slot is listed");
        assert!(occupied.contains(&9), "parsed container with bad body is listed");
        assert!(!occupied.contains(&8), "corrupt container is rejected, not listed");
        assert_eq!(manager.rejected, 1);
        assert_eq!(manager.slot_load_state(5), Some(SlotLoadState::Ready));
        assert_eq!(manager.slot_load_state(7), Some(SlotLoadState::Ready));
        assert_eq!(
            manager.slot_load_state(9),
            Some(SlotLoadState::BodyRejected),
            "body decoder rejection is distinguished from container rejection"
        );
        assert!(manager.read_only_slots().contains(&5));
        assert!(manager.read_only_slots().contains(&6));
        assert!(!manager.read_only_slots().contains(&7));

        // SaveLoad text is fitted and clipped inside each card with no overlap.
        let config = GlobalConfig::with_frame(640, 360);
        let font = fixture_font();
        let plan_empty = SaveLoadPlan::empty();
        let mut views = views_from_manager(&manager);
        let long_text = "長い説明文と日付のテスト".repeat(8);
        views.insert(
            5,
            SaveSlotView {
                slot: 5,
                occupied: true,
                thumbnail: views.get(&5).and_then(|view| view.thumbnail.clone()),
                texts: vec!["title".to_string(), long_text.clone(), "2026/12/19".to_string()],
                fallback: false,
            },
        );
        let summary = plan_empty.layout_summary(
            &config,
            SaveLoadMode::Load,
            &occupied,
            &views,
            Some(&font),
        );
        assert!(summary.contains("overlaps=0"), "{summary}");
        assert!(summary.contains("clipped=1") || summary.contains("clipped=2"), "{summary}");
        let layout = plan_empty.layout(&config, SaveLoadMode::Load, 0, &occupied);
        for cell in &layout.cells {
            let text_layout = plan_empty.slot_text_layout(cell, views.get(&cell.slot), &font);
            let cell_right = cell.rect.x + cell.rect.width as i32;
            let cell_bottom = cell.rect.y + cell.rect.height as i32;
            let check_rect = |rect: &crate::ui::save_load::SaveLoadRect| {
                assert!(rect.x >= cell.rect.x);
                assert!(rect.y >= cell.rect.y);
                assert!(rect.x + rect.width as i32 <= cell_right);
                assert!(rect.y + rect.height as i32 <= cell_bottom);
            };
            check_rect(&text_layout.label_rect);
            for line in &text_layout.lines {
                check_rect(&line.rect);
            }
            if let Some(strip) = text_layout.strip {
                for line in &text_layout.lines {
                    assert!(line.rect.y >= strip.y);
                    assert!(line.rect.y + line.rect.height as i32 <= strip.y + strip.height as i32);
                    assert!(font.text_width(&line.text) <= line.rect.width as i32);
                }
            }
        }

        // Session load route distinguishes body rejection from success.
        let script_root = fixture_root("save-ui-load-script");
        let instructions: Vec<_> = (0..7)
            .map(|_| crate::fixtures::Instr::new(25, 0, Vec::new()))
            .collect();
        fixture_package(
            &script_root,
            "flow/script.PAK",
            &[("main", crate::fixtures::script(&instructions))],
        );
        let load_resources = Arc::new(Mutex::new(
            ResourceIndex::open(&script_root).expect("load script index"),
        ));
        let (session, _) = clocked_session(51);
        let session = session.with_directories(Directories {
            save_directory: configured.clone(),
            cache_directory: None,
            data_directory: None,
        });
        {
            let mut pump = session.lock_pump();
            pump.frontend = None;
            pump.pending_boot = None;
            pump.resources = Some(Arc::clone(&load_resources));
            pump.open_save_load(SaveLoadMode::Load);
            pump.save_manager =
                Some(SaveDataManager::load_with_plan(&plan, None).expect("plan loads"));
            pump.save_ui_errors = 0;
            pump.perform_load_slot(9, 0);
            assert_eq!(pump.save_ui_load_rejected, 1);
            assert_eq!(pump.save_ui_errors, 1);
            assert_eq!(pump.save_ui_loaded, 0);
            assert!(pump.save_load.is_some(), "rejected body keeps the UI open");
            pump.perform_load_slot(7, 0);
            assert_eq!(pump.save_ui_loaded, 1);
            assert_eq!(pump.save_ui_load_rejected, 1);
            assert!(pump.save_load.is_none());
        }
        let _ = session.close();
        let _ = fs::remove_dir_all(&script_root);

        // Indicator sheets are display-only; named HUD buttons route Save and
        // the system-menu shortcut/action route reaches the SaveLoad screen.
        let script_bytes = crate::fixtures::script(&[
            fixture_message("A"),
            crate::fixtures::Instr::new(25, 0, Vec::new()),
        ]);
        let (route_root, route_config, resources) =
            fixture_system_menu_session_root("save-ui-route", script_bytes);
        let profile = EngineProfile::fixture_title_profile(&[100, 101, 102, 103, 104]);
        let script_profile = ScriptProfile::default();
        let boot = crate::discovery::discover_boot_script(&route_root, &script_profile)
            .script
            .expect("boot script");
        let now = Arc::new(AtomicU64::new(0));
        let route_session = Session::with_clock_and_audio(
            52,
            FakeClock(Arc::clone(&now)),
            AudioDevice::Null,
        );
        route_session.attach_boot_script_with_config(
            resources,
            boot,
            script_profile,
            Some(&profile),
            Some(route_config.clone()),
        );
        let mut time = 0u64;
        poll_session_frame(&route_session, &now, &mut time, 52);
        route_session
            .input(&[key_event("Enter", "Enter", 1)])
            .expect("start game");
        for _ in 0..200 {
            poll_session_frame(&route_session, &now, &mut time, 52);
            if route_session.diagnostics().phase == RuntimePhase::Scenario
                && route_session.diagnostics().window_visible
            {
                break;
            }
        }
        let hud_click = {
            let pump = route_session.lock_pump();
            let click = hud_button_click(&pump.interface, HudAction::Save);
            (click.x, click.y)
        };
        route_session
            .input(&[pointer_abi_event(1, abi::BUTTON_PRIMARY, hud_click.0, hud_click.1)])
            .expect("hud save click");
        poll_session_frame(&route_session, &now, &mut time, 52);
        let opened = route_session.diagnostics();
        assert!(opened.save_ui_open);
        assert_eq!(opened.save_ui_mode, Some("save"));
        route_session
            .input(&[key_event("Escape", "Escape", 1)])
            .expect("close save load");
        poll_session_frame(&route_session, &now, &mut time, 52);
        assert!(!route_session.diagnostics().save_ui_open);

        // A generic secondary click opens the system menu when the HUD exposes
        // no menu button; its Save item routes to the SaveLoad screen.
        route_session
            .input(&[pointer_abi_event(1, abi::BUTTON_SECONDARY, 1.0, 1.0)])
            .expect("system menu shortcut");
        poll_session_frame(&route_session, &now, &mut time, 52);
        assert!(route_session.diagnostics().system_menu_open);
        let save_item = {
            let pump = route_session.lock_pump();
            let layout = pump.system_menu_plan.layout(&pump.config);
            layout
                .items
                .iter()
                .find(|item| item.action == SystemMenuAction::Save)
                .map(|item| {
                    (
                        f64::from(item.rect.x) + f64::from(item.rect.width) / 2.0,
                        f64::from(item.rect.y) + f64::from(item.rect.height) / 2.0,
                    )
                })
        };
        let Some((save_x, save_y)) = save_item else {
            panic!("system menu exposes Save");
        };
        route_session
            .input(&[pointer_abi_event(1, abi::BUTTON_PRIMARY, save_x, save_y)])
            .expect("system menu save click");
        poll_session_frame(&route_session, &now, &mut time, 52);
        let routed = route_session.diagnostics();
        assert_eq!(routed.system_menu_last_action, Some("save"));
        assert!(routed.save_ui_open);
        assert_eq!(routed.save_ui_mode, Some("save"));
        let _ = route_session.close();

        let _ = fs::remove_dir_all(&route_root);
        let _ = fs::remove_dir_all(&root);
    }

    /// Native save loading accepts decodable body layouts, restores the
    /// verified script position into the VM, continues scenario flow (including
    /// LOG_BEGIN display), and rejects corrupt containers, malformed bodies and
    /// unresolved script positions without touching the source directory.
    #[test]
    fn native_save_load_accepts_valid_and_rejects_corrupt() {
        use crate::save::manager::{SaveDataManager, SlotLoadState};
        use crate::save::native::{
            self as native, CompressionKind, NativeScriptPosition, NativeSlotWrite,
            NativeVariant, NativeWriteOptions,
        };

        let script_bytes = crate::fixtures::script(&[
            fixture_log_begin("A"),
            fixture_log_end(0),
            crate::fixtures::Instr::new(72, 0, vec![2, 0]),
            fixture_message("B"),
            crate::fixtures::Instr::new(25, 0, Vec::new()),
        ]);
        let decoded = script::decode(&script_bytes).expect("fixture script decodes");
        let message_offset = decoded
            .instructions()
            .iter()
            .find(|instruction| instruction.opcode == 36)
            .map(|instruction| u32::try_from(instruction.pos).expect("offset fits"))
            .expect("fixture message offset");
        let (root, route_config, resources) =
            fixture_system_menu_session_root("native-save-load", script_bytes);
        let profile = EngineProfile::fixture_title_profile_extended(
            &[100, 101, 102, 103, 104],
            &[],
            &["SaveLoad"],
            None,
        );
        let script_profile = ScriptProfile::default();
        let boot = crate::discovery::discover_boot_script(&root, &script_profile)
            .script
            .expect("boot script");
        let savedata = root.join("savedata");
        fs::create_dir_all(&savedata).expect("savedata dir");

        let write_native = |slot: u32, variant: NativeVariant, body: Vec<u8>| {
            native::write_slot(
                &savedata,
                &NativeSlotWrite {
                    slot,
                    body,
                    compression: CompressionKind::Raw,
                    variant,
                    info: Some(
                        native::default_info_for_variant(
                            variant,
                            "Fixture Title",
                            [2026, 12, 20, 0, 6, 0, 0, 0],
                        )
                        .expect("fixture slot info"),
                    ),
                    thumbnail: Some(Canvas::new(4, 4).expect("thumbnail")),
                },
                NativeWriteOptions::default(),
            )
            .expect("native fixture writes");
        };
        write_native(
            1,
            NativeVariant::Xxh64,
            native::encode_native_body(
                NativeVariant::Xxh64,
                NativeScriptPosition {
                    script_slot: 1,
                    script_offset: 0,
                },
            )
            .expect("valid xxh64 body"),
        );
        write_native(
            2,
            NativeVariant::Md5,
            native::encode_native_body(
                NativeVariant::Md5,
                NativeScriptPosition {
                    script_slot: 1,
                    script_offset: message_offset,
                },
            )
            .expect("valid md5 body"),
        );
        write_native(0, NativeVariant::Md5, b"system-body".to_vec());
        write_native(9, NativeVariant::Md5, b"malformed-body".to_vec());
        write_native(
            10,
            NativeVariant::Md5,
            native::encode_native_body(
                NativeVariant::Md5,
                NativeScriptPosition {
                    script_slot: 1,
                    script_offset: 99_999,
                },
            )
            .expect("boundary body encodes"),
        );
        write_native(
            11,
            NativeVariant::Xxh64,
            native::encode_native_body(
                NativeVariant::Xxh64,
                NativeScriptPosition {
                    script_slot: 999,
                    script_offset: 0,
                },
            )
            .expect("missing-slot body encodes"),
        );
        let corrupt_dir = root.join("corrupt");
        fs::create_dir_all(&corrupt_dir).expect("corrupt dir");
        fs::write(corrupt_dir.join("data008.dat"), b"SAVEDATA\0broken")
            .expect("corrupt container");

        let manager = SaveDataManager::load(&savedata).expect("manager loads fixture");
        assert_eq!(manager.rejected, 0);
        assert_eq!(manager.slot_load_state(0), Some(SlotLoadState::System));
        assert_eq!(manager.slot_load_state(1), Some(SlotLoadState::Ready));
        assert_eq!(manager.slot_load_state(2), Some(SlotLoadState::Ready));
        assert_eq!(manager.slot_load_state(8), None);
        assert_eq!(manager.slot_load_state(9), Some(SlotLoadState::BodyRejected));
        assert_eq!(manager.slot_load_state(10), Some(SlotLoadState::Ready));
        assert_eq!(manager.slot_load_state(11), Some(SlotLoadState::Ready));
        let corrupt = SaveDataManager::load(&corrupt_dir).expect("corrupt directory loads");
        assert_eq!(corrupt.rejected, 1, "corrupt container is rejected");
        assert!(!corrupt.occupancy().contains(&8));
        assert_eq!(corrupt.slot_load_state(8), None);

        let now = Arc::new(AtomicU64::new(0));
        let session = Session::with_clock_and_audio(
            71,
            FakeClock(Arc::clone(&now)),
            AudioDevice::Null,
        )
        .with_directories(Directories {
            save_directory: savedata.clone(),
            cache_directory: None,
            data_directory: None,
        });
        session.attach_boot_script_with_config(
            resources.clone(),
            boot.clone(),
            script_profile.clone(),
            Some(&profile),
            Some(route_config.clone()),
        );
        let mut time = 0u64;
        let mut title = false;
        for _ in 0..200 {
            poll_session_frame(&session, &now, &mut time, 71);
            if session.diagnostics().phase == RuntimePhase::Title {
                title = true;
                break;
            }
        }
        assert!(title, "fixture reaches title");
        session
            .input(&[key_event("ArrowRight", "ArrowRight", 1)])
            .expect("select save/load route");
        poll_session_frame(&session, &now, &mut time, 71);
        session
            .input(&[key_event("Enter", "Enter", 1)])
            .expect("open save/load");
        poll_session_frame(&session, &now, &mut time, 71);
        let opened = session.diagnostics();
        assert!(opened.save_ui_open, "save/load screen opens");
        assert_eq!(opened.save_ui_mode, Some("load"));
        assert_eq!(opened.save_ui_errors, 0);
        session
            .input(&[key_event("Enter", "Enter", 1)])
            .expect("load native slot");
        poll_session_frame(&session, &now, &mut time, 71);
        let loaded = session.diagnostics();
        assert_eq!(loaded.save_ui_loaded, 1);
        assert_eq!(loaded.save_ui_loaded_slot, Some(1));
        assert_eq!(loaded.save_ui_restored, 1);
        assert_eq!(loaded.save_ui_load_rejected, 0);
        assert_eq!(loaded.save_ui_errors, 0);
        assert!(!loaded.save_ui_open);
        let restored = session.last_loaded_state().expect("restored state");
        assert_eq!(
            restored.script_position,
            Some(NativeScriptPosition {
                script_slot: 1,
                script_offset: 0,
            })
        );
        let mut scenario = false;
        for _ in 0..600 {
            poll_session_frame(&session, &now, &mut time, 71);
            if session.diagnostics().phase == RuntimePhase::Scenario {
                scenario = true;
                break;
            }
        }
        assert!(scenario, "title load enters the scenario");
        let mut log_visible = false;
        for _ in 0..8 {
            poll_session_frame(&session, &now, &mut time, 71);
            let diagnostics = session.diagnostics();
            if diagnostics.window_visible && diagnostics.events.log_begin == 1 {
                assert_eq!(diagnostics.waiting, RuntimeWait::None);
                assert_eq!(diagnostics.events.messages, 0);
                log_visible = true;
                break;
            }
        }
        assert!(log_visible, "LOG_BEGIN renders in the message window");
        let mut message_wait = false;
        for _ in 0..64 {
            poll_session_frame(&session, &now, &mut time, 71);
            if session.diagnostics().waiting == RuntimeWait::Message {
                message_wait = true;
                break;
            }
        }
        assert!(message_wait, "flow advances from LOG_BEGIN to MESSAGE");
        for _ in 0..4 {
            session
                .input(&[key_event("Enter", "Enter", 1)])
                .expect("acknowledge message");
            poll_session_frame(&session, &now, &mut time, 71);
            if session.diagnostics().script_done {
                break;
            }
        }
        let finished = session.diagnostics();
        assert!(finished.script_done, "scenario flow reaches END after load");
        assert_eq!(finished.outcomes.errors, 0);
        let _ = session.close();

        let (reject_session, _) = clocked_session(72);
        reject_session.attach_boot_script_with_config(
            resources,
            boot,
            script_profile,
            Some(&profile),
            Some(route_config),
        );
        {
            let mut pump = reject_session.lock_pump();
            pump.frontend = None;
            pump.pending_boot = None;
            pump.open_save_load(SaveLoadMode::Load);
            pump.save_manager = Some(SaveDataManager::load(&savedata).expect("manager loads"));
            pump.save_ui_errors = 0;
            pump.perform_load_slot(9, 0);
            assert_eq!(pump.save_ui_load_rejected, 1);
            assert_eq!(pump.save_ui_errors, 1);
            assert_eq!(pump.save_ui_loaded, 0);
            assert!(pump.save_load.is_some(), "malformed body keeps UI open");
            pump.perform_load_slot(10, 0);
            assert_eq!(pump.save_ui_load_rejected, 2);
            assert_eq!(pump.save_ui_errors, 2);
            assert_eq!(pump.save_ui_loaded, 0);
            assert!(pump.save_load.is_some(), "invalid offset keeps UI open");
            pump.perform_load_slot(11, 0);
            assert_eq!(pump.save_ui_load_rejected, 3);
            assert_eq!(pump.save_ui_errors, 3);
            assert_eq!(pump.save_ui_loaded, 0);
            assert!(pump.save_load.is_some(), "missing script slot keeps UI open");
            pump.perform_load_slot(2, 0);
            assert_eq!(pump.save_ui_loaded, 1);
            assert_eq!(pump.save_ui_restored, 1);
            assert_eq!(
                pump.last_loaded_state
                    .as_ref()
                    .and_then(|state| state.script_position),
                Some(NativeScriptPosition {
                    script_slot: 1,
                    script_offset: message_offset,
                })
            );
            assert!(pump.save_load.is_none());
        }
        let _ = reject_session.close();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn native_save_load_restores_background_and_scene_layers() {
        use std::collections::BTreeMap as Map;

        use crate::save::manager::{SaveDataManager, SlotLoadState};
        use crate::save::native::{
            self as native, CompressionKind, NativeBodyLayer, NativeScriptPosition, NativeSlotWrite,
            NativeVariant, NativeWriteOptions,
        };
        use crate::scene::{LayerId, Scene};
        use crate::ui::save_load::SaveLoadMode;

        let script_bytes = crate::fixtures::script(&[
            fixture_message("A"),
            crate::fixtures::Instr::new(25, 0, Vec::new()),
        ]);
        let (root, route_config, resources) =
            fixture_system_menu_session_root("native-restore-scene", script_bytes);
        let profile = EngineProfile::fixture_title_profile_extended(
            &[100, 101, 102, 103, 104],
            &[],
            &["SaveLoad"],
            None,
        );
        let script_profile = ScriptProfile::default();
        let boot = crate::discovery::discover_boot_script(&root, &script_profile)
            .script
            .expect("boot script");
        let savedata = root.join("savedata");
        fs::create_dir_all(&savedata).expect("savedata dir");

        let mut string_vars: Map<u16, [String; 3]> = Map::new();
        string_vars.insert(
            0x65,
            ["one".to_string(), "two".to_string(), "three".to_string()],
        );
        string_vars.insert(0x67, ["last".to_string(), String::new(), "end".to_string()]);
        let layers = vec![
            NativeBodyLayer {
                low: 0,
                high: 0,
                image: 0x1234,
                position: [12.0, 34.0],
                scale: [1.0, 1.0],
                opacity: 1.0,
            },
            NativeBodyLayer {
                low: 1,
                high: 0,
                image: 0x5678,
                position: [7.0, 11.0],
                scale: [0.5, 2.0],
                opacity: 0.5,
            },
        ];
        let position = NativeScriptPosition {
            script_slot: 1,
            script_offset: 0,
        };
        let body = native::encode_xxh64_body_with_restore(position, &string_vars, &layers)
            .expect("structured body encodes");
        let decoded =
            native::decode_native_body(NativeVariant::Xxh64, &body).expect("structured body decodes");
        assert_eq!(decoded.script_position(), position);
        assert_eq!(decoded.scene_layers, layers);
        assert_eq!(
            decoded.string_vars.get(&0x65).cloned(),
            string_vars.get(&0x65).cloned()
        );
        assert_eq!(
            decoded.string_vars.get(&0x67).cloned(),
            string_vars.get(&0x67).cloned()
        );
        let mut corrupt = body.clone();
        corrupt.truncate(corrupt.len() - 2);
        assert!(
            native::decode_native_body(NativeVariant::Xxh64, &corrupt).is_err(),
            "truncated structured body is rejected"
        );

        let write_native = |slot: u32, bytes: Vec<u8>| {
            native::write_slot(
                &savedata,
                &NativeSlotWrite {
                    slot,
                    body: bytes,
                    compression: CompressionKind::Raw,
                    variant: NativeVariant::Xxh64,
                    info: Some(
                        native::default_info_for_variant(
                            NativeVariant::Xxh64,
                            "Fixture Title",
                            [2026, 12, 20, 0, 6, 0, 0, 0],
                        )
                        .expect("fixture slot info"),
                    ),
                    thumbnail: Some(Canvas::new(4, 4).expect("thumbnail")),
                },
                NativeWriteOptions::default(),
            )
            .expect("native fixture writes");
        };
        write_native(1, body);
        write_native(2, corrupt);

        let manager = SaveDataManager::load(&savedata).expect("manager loads fixture");
        assert_eq!(manager.slot_load_state(1), Some(SlotLoadState::Ready));
        assert_eq!(manager.slot_load_state(2), Some(SlotLoadState::BodyRejected));
        drop(manager);

        let run = || {
            let (session, _) = clocked_session(73);
            session.attach_boot_script_with_config(
                resources.clone(),
                boot.clone(),
                script_profile.clone(),
                Some(&profile),
                Some(route_config.clone()),
            );
            let result = {
                let mut pump = session.lock_pump();
                pump.frontend = None;
                pump.pending_boot = None;
                pump.open_save_load(SaveLoadMode::Load);
                pump.save_manager =
                    Some(SaveDataManager::load(&savedata).expect("manager loads fixture"));
                pump.save_ui_errors = 0;
                pump.perform_load_slot(1, 0);
                assert_eq!(pump.save_ui_loaded, 1);
                assert_eq!(pump.save_ui_restored, 1);
                assert_eq!(pump.save_ui_load_rejected, 0);
                assert_eq!(pump.save_ui_errors, 0);
                let restored = pump.last_loaded_state.clone().expect("restored state");
                let scene = Scene::from_snapshot(restored.scene.clone());
                assert!(!scene.is_empty(), "background scene is restored");
                assert_eq!(scene.len(), layers.len());
                let background = scene
                    .layer(LayerId::from_bytes(0, 0))
                    .expect("background layer restored");
                assert_eq!(background.image, Some(0x1234));
                assert_eq!(background.position, [12.0, 34.0]);
                assert!(background.visible);
                let overlay = scene
                    .layer(LayerId::from_bytes(1, 0))
                    .expect("second layer restored");
                assert_eq!(overlay.image, Some(0x5678));
                assert_eq!(overlay.position, [7.0, 11.0]);
                assert_eq!(overlay.scale, [0.5, 2.0]);
                assert_eq!(overlay.opacity, 0.5);
                let textures = scene.texture_requests();
                assert!(
                    textures.iter().any(|request| {
                        request.layer == LayerId::from_bytes(0, 0) && request.image == 0x1234
                    }),
                    "background layer requests its saved image"
                );
                assert!(
                    textures.iter().any(|request| {
                        request.layer == LayerId::from_bytes(1, 0) && request.image == 0x5678
                    }),
                    "scene layer requests its saved image"
                );
                assert_eq!(
                    restored.state.texts.get(&0x65).map(|var| var.texts.clone()),
                    string_vars.get(&0x65).cloned()
                );
                assert_eq!(
                    restored.state.texts.get(&0x67).map(|var| var.texts.clone()),
                    string_vars.get(&0x67).cloned()
                );
                assert_eq!(restored.script_position, Some(position));
                assert!(restored.script_name.is_some());
                (
                    restored.state,
                    restored.scene,
                    restored.script_name,
                    restored.script_position,
                )
            };
            let _ = session.close();
            result
        };
        let first = run();
        let second = run();
        assert_eq!(first, second, "restored state is deterministic across loads");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn in_game_ui_buttons_route_all_actions_without_swallowing_input() {
        use crate::save::Directories;
        use crate::ui::hud::{HudAction, HudSkin};
        use crate::ui::save_load::SaveLoadMode;
        use crate::ui::system_menu::SystemMenuAction;

        // Aspect-fit letterbox transform and rejection of letterbox bars.
        let mut letterboxed = GlobalConfig::with_frame(640, 360);
        letterboxed.screen.frame_width = Some(800);
        letterboxed.screen.frame_height = Some(600);
        assert_eq!(letterboxed.screen.content_rect(), (0.0, 75.0, 800.0, 450.0));
        assert_eq!(letterboxed.screen.pointer_to_base(400.0, 300.0), Some((320.0, 180.0)));
        assert_eq!(letterboxed.screen.pointer_to_base(400.0, 10.0), None);
        assert_eq!(letterboxed.screen.pointer_to_base(f64::NAN, 300.0), None);

        // Display-only indicator sheet: not split into fake buttons; its area
        // passes clicks through to the message window.
        let root = fixture_root("in-game-ui");
        let config = GlobalConfig::with_frame(640, 360);
        fixture_package(
            &root,
            "parts/hud.PAK",
            &[("INDICATOR_ICON_640", fixture_indicator_sheet())],
        );
        fixture_package_from(
            &root,
            "image/skin.PAK",
            100,
            &[
                ("title_bg", fixture_solid(320, 180, [20, 40, 80, 255])),
                ("title_bg_zc", fixture_solid(320, 180, [21, 40, 80, 255])),
                ("title_logo", fixture_solid(80, 32, [230, 230, 230, 255])),
                ("title_menu", fixture_horizontal_menu()),
                ("systemmenu", fixture_system_menu_grid(64, 0)),
                ("systemmenuen", fixture_system_menu_grid(72, 30)),
                ("manual01", fixture_solid(160, 90, [90, 100, 120, 255])),
            ],
        );
        let script_bytes = crate::fixtures::script(&[
            fixture_message("A"),
            fixture_message("B"),
            crate::fixtures::Instr::new(25, 0, Vec::new()),
        ]);
        fixture_package(&root, "story/flow.PAK", &[("main", script_bytes)]);
        let resources = Arc::new(Mutex::new(
            ResourceIndex::open(&root).expect("resource index"),
        ));
        let profile = EngineProfile::fixture_title_profile(&[100, 101, 102, 103, 104]);
        let boot = crate::discovery::discover_boot_script(&root, &ScriptProfile::default())
            .script
            .expect("boot script");
        let declared = root.join("saves");
        fs::create_dir_all(&declared).expect("declared save directory");
        let now = Arc::new(AtomicU64::new(0));
        let session = Session::with_clock_and_audio(
            81,
            FakeClock(Arc::clone(&now)),
            AudioDevice::Null,
        )
        .with_directories(Directories {
            save_directory: declared.clone(),
            cache_directory: None,
            data_directory: None,
        });
        session.set_native_save_trailer(Some([2026, 12, 20, 0, 6, 0, 0, 0]));
        session.attach_boot_script_with_config(
            resources,
            boot,
            ScriptProfile::default(),
            Some(&profile),
            Some(config.clone()),
        );
        let make_event = |kind: u32,
                          pressed: u32,
                          button: u32,
                          key: &'static str,
                          x: f64,
                          y: f64,
                          focused: u32,
                          suspended: u32| {
            abi::InputEvent {
                kind,
                pressed,
                repeat: 0,
                button,
                physical_key: abi::Bytes::from_static(key.as_bytes()),
                logical_key: abi::Bytes::from_static(key.as_bytes()),
                x,
                y,
                displayed: abi::FrameIdentity::default(),
                window: abi::WindowState {
                    drawable_width: 640,
                    drawable_height: 360,
                    scale_factor: 1.0,
                    focused,
                    suspended,
                },
            }
        };
        let click = |x: f64, y: f64| {
            make_event(abi::INPUT_POINTER_BUTTON, 1, abi::BUTTON_PRIMARY, "", x, y, 1, 0)
        };
        let mut time = 0u64;
        poll_session_frame(&session, &now, &mut time, 81);
        session
            .input(&[make_event(abi::INPUT_KEY, 1, 0, "Enter", 0.0, 0.0, 1, 0)])
            .expect("start game");
        let mut reached = false;
        for _ in 0..240 {
            poll_session_frame(&session, &now, &mut time, 81);
            let diagnostics = session.diagnostics();
            if diagnostics.phase == RuntimePhase::Scenario
                && diagnostics.window_visible
                && diagnostics.waiting == RuntimeWait::Message
            {
                reached = true;
                break;
            }
        }
        assert!(reached, "scenario reaches the message window");
        let (skin, indicator_layout) = {
            let pump = session.lock_pump();
            assert!(pump.interface.hud.display_only());
            assert!(pump.interface.hud.buttons().is_empty());
            assert!(pump.interface.hud.actions().is_empty());
            (
                pump.interface.hud.skin(),
                pump.interface.current_hud_layout(),
            )
        };
        assert_eq!(skin, HudSkin::IndicatorIcons);
        assert!(indicator_layout.visible);
        assert!(!indicator_layout.interactive());
        let indicator_center = (
            f64::from(indicator_layout.bar.x)
                + f64::from(indicator_layout.bar.width) / 2.0,
            f64::from(indicator_layout.bar.y)
                + f64::from(indicator_layout.bar.height) / 2.0,
        );

        // Inactive window input is ignored without consuming the message.
        session
            .input(&[make_event(abi::INPUT_KEY, 1, 0, "Enter", 0.0, 0.0, 0, 0)])
            .expect("unfocused key");
        poll_session_frame(&session, &now, &mut time, 81);
        session
            .input(&[make_event(abi::INPUT_KEY, 1, 0, "Enter", 0.0, 0.0, 1, 1)])
            .expect("suspended key");
        poll_session_frame(&session, &now, &mut time, 81);
        let gated = session.diagnostics();
        assert_eq!(gated.waiting, RuntimeWait::Message);
        assert_eq!(gated.events.messages, 1);
        assert!(gated.input_ignored >= 2);

        // A click over the display-only indicator advances the message; the
        // indicator does not swallow it.
        session
            .input(&[click(indicator_center.0, indicator_center.1)])
            .expect("indicator click");
        poll_session_frame(&session, &now, &mut time, 81);
        let after_click = session.diagnostics();
        assert!(
            after_click.events.messages >= 2,
            "the click reached the message window instead of being swallowed"
        );
        assert_eq!(after_click.waiting, RuntimeWait::Message);

        // Pointer release and repeat edges do not activate a second item.
        let edge_messages = after_click.events.messages;
        let edge_debounced = after_click.input_debounced;
        session
            .input(&[make_event(
                abi::INPUT_POINTER_BUTTON,
                0,
                abi::BUTTON_PRIMARY,
                "",
                indicator_center.0,
                indicator_center.1,
                1,
                0,
            )])
            .expect("pointer release");
        poll_session_frame(&session, &now, &mut time, 81);
        assert_eq!(session.diagnostics().events.messages, edge_messages);
        let mut repeated = click(indicator_center.0, indicator_center.1);
        repeated.repeat = 1;
        session.input(&[repeated]).expect("repeated pointer press");
        poll_session_frame(&session, &now, &mut time, 81);
        let after_edge = session.diagnostics();
        assert_eq!(after_edge.events.messages, edge_messages);
        assert!(after_edge.input_debounced > edge_debounced);

        // Secondary click opens the system menu; while it is open, other
        // pointer input cannot reach the message window or HUD.
        session
            .input(&[make_event(
                abi::INPUT_POINTER_BUTTON,
                1,
                abi::BUTTON_SECONDARY,
                "",
                1.0,
                1.0,
                1,
                0,
            )])
            .expect("system menu shortcut");
        poll_session_frame(&session, &now, &mut time, 81);
        assert!(session.diagnostics().system_menu_open);
        let messages_before = session.diagnostics().events.messages;
        session
            .input(&[click(10.0, 350.0)])
            .expect("isolated menu click");
        poll_session_frame(&session, &now, &mut time, 81);
        let isolated = session.diagnostics();
        assert!(isolated.system_menu_open);
        assert_eq!(isolated.events.messages, messages_before);
        assert_eq!(isolated.waiting, RuntimeWait::Message);

        // Duplicate presses in the same frame are debounced into one Save
        // activation, which routes to the SaveLoad screen.
        let save_item = {
            let pump = session.lock_pump();
            pump.system_menu_plan
                .layout(&pump.config)
                .items
                .iter()
                .find(|item| item.action == SystemMenuAction::Save)
                .map(|item| item.rect.center())
                .expect("system menu Save item")
        };
        let save_x = f64::from(save_item.0.max(0));
        let save_y = f64::from(save_item.1.max(0));
        session
            .input(&[
                click(save_x, save_y),
                click(save_x, save_y),
            ])
            .expect("debounced save click");
        poll_session_frame(&session, &now, &mut time, 81);
        let routed = session.diagnostics();
        assert_eq!(routed.system_menu_last_action, Some("save"));
        assert_eq!(routed.system_menu_actions.get("save").copied(), Some(1));
        assert!(routed.save_ui_open);
        assert_eq!(routed.save_ui_mode, Some("save"));
        assert!(routed.input_debounced >= 1);

        // A single pointer click on a save cell activates it immediately and
        // writes the native slot into the declared directory.
        let (cell_x, cell_y, slot) = {
            let pump = session.lock_pump();
            let occupied = pump.save_occupied();
            let layout =
                pump.save_load_plan
                    .layout(&pump.config, SaveLoadMode::Save, 0, &occupied);
            let cell = layout.cells.first().expect("save cell");
            let center = cell.rect.center();
            (center.0, center.1, cell.slot)
        };
        session
            .input(&[click(f64::from(cell_x), f64::from(cell_y))])
            .expect("save cell click");
        poll_session_frame(&session, &now, &mut time, 81);
        let saved = session.diagnostics();
        assert_eq!(saved.save_ui_saved, 1);
        assert_eq!(saved.save_ui_native_writes, 1);
        assert_eq!(saved.save_ui_errors, 0);
        assert_eq!(saved.save_ui_last_slot, Some(slot));
        assert_eq!(saved.waiting, RuntimeWait::Message);
        assert!(declared.join(format!("data{slot:03}.dat")).is_file());
        assert!(declared.join(format!("data{slot:03}.info")).is_file());
        assert!(declared.join(format!("data{slot:03}.thm")).is_file());

        // Closing the overlay restores input to the message window instead of
        // swallowing the next click.
        session
            .input(&[make_event(abi::INPUT_KEY, 1, 0, "Escape", 0.0, 0.0, 1, 0)])
            .expect("close save load");
        poll_session_frame(&session, &now, &mut time, 81);
        assert!(!session.diagnostics().save_ui_open);
        let before_close_click = session.diagnostics().events.messages;
        session
            .input(&[click(indicator_center.0, indicator_center.1)])
            .expect("advance after closing overlay");
        poll_session_frame(&session, &now, &mut time, 81);
        let after_close_click = session.diagnostics();
        assert_eq!(after_close_click.waiting, RuntimeWait::None);
        assert_eq!(after_close_click.events.messages, before_close_click);
        let _ = session.close();

        // Named HUD buttons route every action with letterbox-aware pointer
        // coordinates and ignore letterbox bars/inactive windows.
        let button_root = fixture_root("ui-letterbox-buttons");
        let (mut button_config, hud) = fixture_hud_plan(&button_root);
        button_config.screen.frame_width = Some(800);
        button_config.screen.frame_height = Some(600);
        let script_bytes = crate::fixtures::script(&[
            fixture_message_voice("A", 5),
            crate::fixtures::Instr::new(25, 0, Vec::new()),
        ]);
        let decoded = script::decode(&script_bytes).expect("fixture script");
        let mut vm = Vm::with_seed(1);
        vm.set_host_blocking(true);
        vm.begin("main", decoded);
        let mut interface = Interface::new(
            Some(fixture_font()),
            &button_config,
            MessageWindowPlan::empty(),
            hud,
            SelectPlan::empty(),
            BacklogPlan::empty(),
        );
        assert_eq!(vm.step(64).expect("message"), StepOutcome::Message);
        interface.consume(&mut vm, 0);
        assert_eq!(interface.pending, PendingWait::Message);
        let layout = interface.current_hud_layout();
        assert!(layout.interactive());
        for button in &layout.buttons {
            let center = (
                f64::from(button.rect.x) + f64::from(button.rect.width) / 2.0,
                f64::from(button.rect.y) + f64::from(button.rect.height) / 2.0,
            );
            assert_eq!(layout.hit(center.0, center.1), Some(button.action));
        }
        let (offset_x, offset_y, content_w, content_h) = button_config.screen.content_rect();
        let to_frame = |x: f64, y: f64| {
            (
                offset_x + x * content_w / f64::from(button_config.screen.base_width),
                offset_y + y * content_h / f64::from(button_config.screen.base_height),
            )
        };
        let click_at = |base: (f64, f64)| {
            let (fx, fy) = to_frame(base.0, base.1);
            let mut input = pointer_click(fx, fy);
            input.window.drawable_width = 800;
            input.window.drawable_height = 600;
            input
        };
        let hud_center = |action: HudAction| {
            let button = layout.button(action).expect("HUD button present");
            (
                f64::from(button.rect.x) + f64::from(button.rect.width) / 2.0,
                f64::from(button.rect.y) + f64::from(button.rect.height) / 2.0,
            )
        };
        let skip_center = hud_center(HudAction::Skip);
        interface.handle_input(Some(&mut vm), &click_at(skip_center), 10);
        assert!(interface.reading.skip);
        let mut bar_click = click_at((skip_center.0, skip_center.1));
        bar_click.x = to_frame(skip_center.0, 0.0).0;
        bar_click.y = 10.0;
        interface.handle_input(Some(&mut vm), &bar_click, 20);
        assert!(interface.reading.skip, "letterbox bar clicks are ignored");
        let mut unfocused = click_at(skip_center);
        unfocused.window.focused = false;
        interface.handle_input(Some(&mut vm), &unfocused, 30);
        assert!(interface.reading.skip, "unfocused clicks are ignored");

        interface.handle_input(Some(&mut vm), &click_at(hud_center(HudAction::Auto)), 40);
        assert!(interface.reading.auto && !interface.reading.skip);
        interface.handle_input(Some(&mut vm), &click_at(hud_center(HudAction::Menu)), 50);
        assert_eq!(interface.panel, Some(HudAction::Menu));
        interface.handle_input(Some(&mut vm), &click_at(hud_center(HudAction::Menu)), 60);
        assert_eq!(interface.panel, None);
        interface.handle_input(Some(&mut vm), &click_at(hud_center(HudAction::Backlog)), 70);
        assert_eq!(interface.panel, Some(HudAction::Backlog));
        let close_center = hud_center(HudAction::Close);
        interface.handle_input(Some(&mut vm), &click_at(close_center), 80);
        assert_eq!(interface.panel, None);
        interface.handle_input(Some(&mut vm), &click_at(hud_center(HudAction::Save)), 90);
        assert_eq!(interface.panel, Some(HudAction::Save));
        interface.handle_input(Some(&mut vm), &click_at(hud_center(HudAction::Load)), 100);
        assert_eq!(interface.panel, Some(HudAction::Save));
        assert_eq!(interface.hud_blocked, 1);
        interface.handle_input(Some(&mut vm), &click_at(close_center), 110);
        assert_eq!(interface.panel, None);
        interface.audio_queue.clear();
        interface.handle_input(Some(&mut vm), &click_at(hud_center(HudAction::Voice)), 120);
        assert!(
            interface
                .audio_queue
                .iter()
                .any(|intent| matches!(intent, AudioIntent::Voice { voice_id: 5 }))
        );
        assert_eq!(interface.pending, PendingWait::Message);
        let _ = fs::remove_dir_all(&button_root);
        let _ = fs::remove_dir_all(&root);
    }
}