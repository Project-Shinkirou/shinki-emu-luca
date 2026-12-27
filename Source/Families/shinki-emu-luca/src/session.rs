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

mod controls;
mod history;
mod question;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
#[cfg(not(target_os = "emscripten"))]
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use serde_json::{Value, json};
use shinki_emu_abi as abi;
use shinki_emu_sdk::native::{NativeFailure, lease_cpu};

use crate::audio::output::{AudioCommand, AudioDevice, AudioOutput, SourceFactory};
use crate::config::GlobalConfig;
use crate::cz::Image;
use crate::discovery::{BootFailure, BootScript, discover_boot_script};
use crate::error::LucaError;
use crate::exe::EngineProfile;
#[cfg(not(target_os = "emscripten"))]
use crate::mvt::{MvtDecoder, MvtFrame, MvtLoop};
use crate::oracle::behavior_trace::TraceSink;
use crate::profile::{AudioWordKind, ResourceIndex};
use crate::profile_model::{DateCardModel, PrologueDialogModel};
use crate::ui::{DateEyeCatchState, PrologueDialogState};
use crate::ui::scenario_map::ScenarioMap;

/// Placement anchor for an image word when its decoded size matches the
/// header canvas. Headerless frames return `None` so the layer retains a
/// previously placed canvas anchor.
fn resolved_image_anchor(
    index: &ResourceIndex,
    image: u16,
    canvas: Option<[u16; 4]>,
) -> Option<[i32; 2]> {
    let [width, height, anchor_x, anchor_y] = canvas?;
    let resolved = index.image_by_id(image)?;
    (resolved.width == u32::from(width) && resolved.height == u32::from(height))
        .then(|| [-i32::from(anchor_x), -i32::from(anchor_y)])
}
use crate::save::Directories;
use crate::save::format::SlotCoreState;
use crate::save::manager::SaveDataManager;
use crate::save::native::{
    self as native_save, NativeBodyFrame, NativeBodyState, NativeScriptPosition, NativeSlotImport,
    NativeVariant,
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
use crate::ui::message_win::{
    MESSAGE_ELEMENT_SLOTS, MessageElementState, MessageWindowLayout, MessageWindowPlan,
    element_alphas,
    window_fade_curve,
};
use crate::ui::options::{OptionsOutcome, OptionsPlan, OptionsState};
use crate::ui::save_load::{
    AutosaveIndicator, SaveConfirmKind, SaveLoadAction, SaveLoadMode, SaveLoadOutcome,
    SaveLoadPlan, SaveLoadState, SaveSlotView,
};
use crate::ui::select::{SelectLayout, SelectPlan};
use crate::ui::input::SelectorDispatchGate;
use crate::ui::system_menu::{
    LanguageListOutcome, LanguageListState, SystemMenuAction, SystemMenuConfirmKind,
    SystemMenuOutcome, SystemMenuPlan, SystemMenuState, confirm_layout, language_list_layout,
};
use crate::ui::title::TitleMenuAction;
use crate::ui::voice_music::{
    self, AudioArchivePlan, MusicPlayerOutcome, MusicPlayerState, MusicTaskKind,
    VoiceCollectionOutcome, VoiceCollectionState,
};
use crate::ui::{self, TitleScreen, UiDiagnostics, UiPack};
use crate::vm::audio::{
    AudioCommand as VmAudioCommand, Bgm, Se, SeChannel, SeStop, Volume, allocate_se_channel,
    decode_se_channel, ticks_to_frames,
};
use crate::vm::exec::{Clock, StepOutcome, Vm, VmScriptFrame};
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
    TextFeed,
    Select,
}

impl RuntimeWait {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Message => "message",
            Self::MessageWait => "message_wait",
            Self::TextFeed => "textfeed",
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

/// Aggregate evidence retained across a scripted return to the title.
/// This distinguishes a real END from a player-initiated menu transition.
#[derive(Clone,Debug,PartialEq,Eq,serde::Serialize)]
pub struct Terminal {
    pub slot:u32,
    pub offset:u32,
    pub instructions:usize,
    pub unimplemented:usize,
    pub unresolved:usize,
    pub reasons:BTreeMap<&'static str,usize>,
    pub missing_voice:usize,
    pub media_failures:u64,
    pub message_count:usize,
    pub choice_count:usize,
    pub movie_count:usize,
    pub playback: Vec<crate::scene::movie::Playback>,
    pub missing_textures: BTreeSet<u16>,
    pub surface_backdrops: BTreeSet<u16>,
    pub script_sites:usize,
    #[serde(skip)]
    pub sites:Arc<[(u32,usize)]>,
}

/// What bounded VM steps returned while the scenario was running.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VmOutcomeCounts {
    pub terminal: Option<Terminal>,
    pub missing_textures: BTreeSet<u16>,
    pub surface_backdrops: BTreeSet<u16>,
    pub ended: usize,
    pub budget_exhausted: usize,
    pub waiting: usize,
    pub last_wait_until_micros: Option<u64>,
    pub task_yields: BTreeMap<u16, usize>,
    pub fast_forward_stops: BTreeMap<u8, usize>,
    pub message_suspensions: usize,
    pub textfeed_suspensions: usize,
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
            StepOutcome::TextFeed => self.textfeed_suspensions += 1,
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
    pub log_pause: usize,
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
    pub window_element_alphas: [u8; MESSAGE_ELEMENT_SLOTS],
    pub message_frame: Option<usize>,
    pub select_visible: bool,
    pub select_style: &'static str,
    pub select_items: usize,
    pub select_focus: usize,
    pub select_state_count: usize,
    pub audio_started: bool,
    pub pcm_blocks: u64,
    pub non_silent_blocks: u64,
    pub render: Option<RenderStats>,
    pub title_items: usize,
    pub ui: Option<UiDiagnostics>,
    pub title_animation_frames: u64,
    pub title_movie_frames: u64,
    pub title_movie_unsupported: usize,
    pub animated_layer_frames: u64,
    pub animated_layer_failures: u64,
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
    pub wait_skips: usize,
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
    pub input_ignored: usize,
    pub input_debounced: usize,
}

/// Default host clock: monotonic elapsed time since session creation.
/// Fixed 60 Hz virtual clock for deterministic headless oracle captures.
struct FrameClock {
    now_micros: AtomicU64,
}

struct FrameClockSource(Arc<FrameClock>);

impl FrameClock {
    #[cfg(not(target_os = "emscripten"))]
    fn tick(&self) {
        self.now_micros
            .fetch_add(frame_micros(1), Ordering::Relaxed);
    }
}

impl Clock for FrameClockSource {
    fn now_micros(&self) -> u64 {
        self.0.now_micros.load(Ordering::Relaxed)
    }
}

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

/// A surface can also occur before a movie, after EOF or as a standalone
/// matte. Only use the profile's static backdrop when no texture is active.
struct SceneTextures<'a> {
    resources: &'a ResourceIndex,
    animated: &'a crate::scene::animated::AnimatedLayers,
    movie: &'a crate::scene::movie::MovieStage,
    backdrops: Option<&'a BTreeMap<u16, u16>>,
    missing: std::cell::RefCell<&'a mut BTreeSet<u16>>,
    used_backdrops: std::cell::RefCell<&'a mut BTreeSet<u16>>,
}

impl TextureSource for SceneTextures<'_> {
    fn resolve(&self, image: u16) -> Option<Arc<Image>> {
        let resolved = self.resources.image_by_id(image)
            .or_else(|| self.animated.resolve(image))
            .or_else(|| self.movie.resolve(image))
            .or_else(|| {
                let pixels = self.resources.image_by_id(*self.backdrops?.get(&image)?)?;
                self.used_backdrops.borrow_mut().insert(image);
                Some(pixels)
            });
        if resolved.is_none() && self.resources.animated_header(image).is_none()
            && !self.movie.player().is_some_and(|p|p.target_image()==Some(image))
        {
            self.missing.borrow_mut().insert(image);
        }
        resolved
    }

    fn display_extent(&self, image: u16) -> Option<[u32; 2]> {
        self.animated.display_extent(image)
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
        let files = game_root.join(crate::profile::default_resource_subdir());
        if files.is_dir() {
            if game_root
                .join(crate::profile::locale_patch_dir())
                .is_dir()
            {
                game_root.to_path_buf()
            } else {
                files
            }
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

/// Only full-surface replacements with no extra UI can reuse a published raster.
#[derive(PartialEq)]
enum HeldPicture {
    Boot { background: [u8; 4], alpha: f32 },
    ScaledMovie,
}

struct HeldSource {
    source: std::sync::Weak<Image>,
    kind: HeldPicture,
    base: (u32, u32),
}

/// One immutable raster published to the host.
struct Published {
    held: Option<HeldSource>,
    generation: u64,
    timestamp_ns: u64,
    image: Arc<Image>,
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
    TextFeed,
    Select,
}

/// Topmost input-consuming overlay, in draw order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OverlaySurface {
    Records,
    Question,
    Language,
    Manual,
    SystemMenu,
    Music,
    Voice,
    Gallery,
    SaveLoad,
    Options,
}
/// Item kinds within one selector surface, folded into the dispatch gate id
/// so equally numbered items on different overlays do not share a throttle.
const SELECTOR_SURFACE_CHOICE: u32 = 1;
const SELECTOR_SURFACE_SYSTEM_MENU: u32 = 2;
const SELECTOR_SURFACE_OPTIONS: u32 = 3;
const SELECTOR_SURFACE_LANGUAGE: u32 = 4;
const SELECTOR_SURFACE_GALLERY: u32 = 5;
const SELECTOR_SURFACE_SAVE_LOAD: u32 = 6;

fn selector_pointer_dispatch(
    gate: &mut SelectorDispatchGate,
    surface: u32,
    item: u32,
    now_micros: u64,
) -> bool {
    let id = ((surface & 0xff) << 24) | (item & 0x00ff_ffff);
    gate.try_dispatch(id, now_micros as f64 / 1000.0)
}

fn system_menu_pointer_target(
    state: &SystemMenuState,
    plan: &SystemMenuPlan,
    config: &GlobalConfig,
    x: u32,
    y: u32,
) -> Option<u32> {
    let fx = f64::from(x);
    let fy = f64::from(y);
    if state.confirm().is_some() {
        let layout = confirm_layout(config);
        if layout.yes.contains(fx, fy) {
            return Some(0x10_0000);
        }
        if layout.no.contains(fx, fy) {
            return Some(0x10_0001);
        }
        return None;
    }
    plan.layout(config).hit(fx, fy).map(|index| index as u32)
}

/// One message line currently shown in the window.
struct MessageView {
    key: ReadKey,
    was_seen: bool,
    seen_marked: bool,
    speaker: Option<String>,
    speaker_width: u32,
    layout: Layout,
    feed: TextFeed,
    window: MessageWindowLayout,
    voice_id: u16,
    texts: [String; 3],
    shown_micros: u64,
}

/// Manual viewer navigation state; images load from the resource index.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ManualRuntime {
    page: usize,
    hover: Option<usize>,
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
    BgmStop {
        fade_frames: u64,
    },
    Se {
        channel: Option<u8>,
        word: u32,
        looping: bool,
        gain: u16,
        frames: u64,
    },
    FadeSe { channel: u8, frames: u64 },
    Voice { voice_id: u16 },
    VoiceStop,
    SeStop(SeStop),
    StopAllSe,
    Volume(Volume),
}

const AUDIO_SE_OBJECT_SLOTS: usize = crate::vm::audio::SE_CHANNEL_SLOTS as usize;

fn bgm_fade_frames(duration: Option<u16>) -> u64 {
    ticks_to_frames(u64::from(duration.unwrap_or(0)))
}

fn bgm_audio_intent(bgm: &Bgm) -> Option<AudioIntent> {
    let fade_frames = bgm_fade_frames(bgm.duration);
    if bgm.is_control() || (bgm.op0.is_none() && bgm.id.is_none()) {
        Some(AudioIntent::BgmStop { fade_frames })
    } else {
        bgm.id.map(|word| AudioIntent::Bgm {
            word,
            fade_frames,
            looping: false,
        })
    }
}

fn se_audio_intent(se: &Se) -> Option<AudioIntent> {
    let word = se.id.unwrap_or_default();
    if word == 0 {
        let Some(channel) = se.channel else {
            return Some(AudioIntent::StopAllSe);
        };
        let duration = match se.tail.as_slice() {
            [low, high, ..] => u16::from_le_bytes([*low, *high]),
            _ => 0,
        };
        return Some(AudioIntent::FadeSe { channel, frames: ticks_to_frames(u64::from(duration)) });
    }
    let (gain, duration) = match se.tail.as_slice() {
        [_, lo, hi, _, t0, t1] =>
            (u16::from_le_bytes([*lo, *hi]), u16::from_le_bytes([*t0, *t1])),
        _ => (0x3c00, 0),
    };
    Some(AudioIntent::Se {
        channel: se.channel,
        word,
        looping: se.tail.first().is_some_and(|flags| flags & 2 != 0),
        gain,
        frames: ticks_to_frames(u64::from(duration)),
    })
}

fn se_used_mask(slots: &[Option<u32>; AUDIO_SE_OBJECT_SLOTS]) -> u32 {
    slots
        .iter()
        .enumerate()
        .fold(0u32, |mask, (channel, slot)| {
            if slot.is_some() {
                mask | (1u32 << channel)
            } else {
                mask
            }
        })
}

fn resolve_se_channel(
    raw: Option<u8>,
    slots: &[Option<u32>; AUDIO_SE_OBJECT_SLOTS],
) -> Option<usize> {
    match raw.map(decode_se_channel).unwrap_or(SeChannel::Auto) {
        SeChannel::Fixed(channel) => Some(usize::from(channel)),
        SeChannel::Auto => allocate_se_channel(se_used_mask(slots)).map(usize::from),
        SeChannel::Invalid(_) => None,
    }
}

/// `None` means the legacy wildcard (`chOrId < 0`) stop-all path.
fn se_stop_channels(
    stop: &SeStop,
    slots: &[Option<u32>; AUDIO_SE_OBJECT_SLOTS],
) -> Option<Vec<usize>> {
    let first = stop.channel_or_id_or_default();
    if first < 0 {
        return None;
    }
    if first < 1000 {
        let channel = usize::try_from(first).ok()?;
        return Some(if channel < AUDIO_SE_OBJECT_SLOTS {
            vec![channel]
        } else {
            Vec::new()
        });
    }
    let sound_id = u32::try_from(first).ok()?;
    Some(
        slots
            .iter()
            .enumerate()
            .filter_map(|(channel, slot)| (*slot == Some(sound_id)).then_some(channel))
            .collect(),
    )
}

/// Match declared message addresses across instantiations, but never
/// confuse a script instance id with a package slot or a byte offset with a tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ReadKey {
    Declared(u16, u16),
    Package(u32, usize),
    Instance(u32, usize),
}

impl ReadKey {
    fn of(event: &Event) -> Self {
        match (u16::try_from(event.script_slot), event.flag_tag) {
            (Ok(slot), Some(tag)) if slot != 0 && tag < 0x4000 => Self::Declared(slot, tag),
            _ if event.script_slot != 0 => Self::Package(event.script_slot, event.pos),
            _ => Self::Instance(event.script, event.pos),
        }
    }
}

/// Reading modes, read history and skip-scope nesting.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ReadingRuntime {
    auto: bool,
    skip: bool,
    held: u8,
    jump: bool,
    hidden_at: Option<u64>,
    skip_scope_depth: usize,
    auto_ready_at: Option<u64>,
    skip_ready_at: Option<u64>,
    seen: BTreeSet<ReadKey>,
    pending_read: BTreeSet<(u16, u16)>,
    choices:BTreeSet<(u16,u16,u16)>,
    read_override: Option<bool>,
    all_read: bool,
    auto_advances: usize,
    skip_advances: usize,
    skip_blocked: usize,
    wait_skips: usize,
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
        let linear = (self.from + (self.to - self.from) * progress.clamp(0.0, 1.0))
            .clamp(0.0, 1.0);
        let byte = (linear * 255.0).round() as u8;
        f32::from(window_fade_curve(byte)) / 255.0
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
    tag:Option<(u16,u16)>,
    original: crate::vm::message::Select,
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

const MAX_BACKLOG_ENTRIES: usize = 500;

/// Recorded message-log history and the backlog view state.
#[derive(Clone, Debug, Default)]
struct BacklogRuntime {
    marks: VecDeque<history::Mark>,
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
    subtitles: crate::ui::display::Subtitles,
    processed_events: usize,
    message: Option<MessageView>,
    window_visible: bool,
    window_alpha: f32,
    fade: Option<WindowFade>,
    elements: [MessageElementState; MESSAGE_ELEMENT_SLOTS],
    element_start_micros: u64,
    element_duration_ticks: u32,
    forced_frame: Option<usize>,
    now_micros: u64,
    select: Option<SelectView>,
    // Only for the matching reissued SELECT. The authored alternative ID
    // survives hidden rows and a different text language.
    restore_focus: Option<(u16, u16, usize)>,
    pending: PendingWait,
    reading: ReadingRuntime,
    voice: VoiceRuntime,
    panel: Option<HudAction>,
    hud_action: Option<HudAction>,
    hud_requests: BTreeMap<&'static str, usize>,
    hud_blocked: usize,
    audio_queue: Vec<AudioIntent>,
    selector_gate: SelectorDispatchGate,
    trace: Option<TraceSink>,
}

impl Interface {
    fn new(
        font: Option<FontFace>,
        config: &GlobalConfig,
        message_window: MessageWindowPlan,
        hud: HudControlPlan,
        select_plan: SelectPlan,
        backlog_plan: BacklogPlan,
        trace: Option<TraceSink>,
    ) -> Self {
        Self {
            font,
            config: config.clone(),
            message_window,
            hud,
            select_plan,
            backlog_plan,
            backlog: BacklogRuntime::default(),
            subtitles: Default::default(),
            processed_events: 0,
            message: None,
            window_visible: false,
            window_alpha: 1.0,
            fade: None,
            elements: [MessageElementState::default(); MESSAGE_ELEMENT_SLOTS],
            element_start_micros: 0,
            element_duration_ticks: 0,
            forced_frame: None,
            now_micros: 0,
            select: None,
            restore_focus: None,
            pending: PendingWait::None,
            reading: ReadingRuntime::default(),
            voice: VoiceRuntime::default(),
            panel: None,
            hud_action: None,
            hud_requests: BTreeMap::new(),
            hud_blocked: 0,
            audio_queue: Vec::new(),
            selector_gate: SelectorDispatchGate::default(),
            trace,
        }
    }

    /// Drop per-script view state when a new scenario run begins.
    fn reset(&mut self) {
        self.processed_events = 0;
        self.message = None;
        self.window_visible = false;
        self.window_alpha = 1.0;
        self.fade = None;
        self.elements = [MessageElementState::default(); MESSAGE_ELEMENT_SLOTS];
        self.element_start_micros = 0;
        self.element_duration_ticks = 0;
        self.forced_frame = None;
        self.now_micros = 0;
        self.select = None;
        self.restore_focus = None;
        self.pending = PendingWait::None;
        self.reading = ReadingRuntime::default();
        self.voice = VoiceRuntime::default();
        self.panel = None;
        self.hud_action = None;
        self.hud_requests.clear();
        self.hud_blocked = 0;
        self.backlog = BacklogRuntime::default();
        self.subtitles=Default::default();
        self.audio_queue.clear();
        self.selector_gate = SelectorDispatchGate::default();
    }

    fn window_idle(&self) -> bool {
        self.fade.is_none()
            && self
                .message
                .as_ref()
                .is_none_or(|view| view.feed.finished())
    }

    fn show_elements(&mut self) {
        self.elements = [MessageElementState {
            state: 2,
            progress: 0,
            duration: 0,
            alpha_max: 255,
            visible: true,
            aux: 0,
        }; MESSAGE_ELEMENT_SLOTS];
        self.element_start_micros = 0;
        self.element_duration_ticks = 0;
    }

    fn hide_elements(&mut self) {
        self.elements = [MessageElementState::default(); MESSAGE_ELEMENT_SLOTS];
        self.element_start_micros = 0;
        self.element_duration_ticks = 0;
    }

    fn begin_element_fade(&mut self, now_micros: u64, duration_micros: u64, show: bool) {
        if duration_micros == 0 {
            if show {
                self.show_elements();
            } else {
                self.hide_elements();
            }
            return;
        }
        let ticks = u32::try_from(
            duration_micros
                .saturating_mul(FRAMES_PER_SECOND)
                .div_ceil(1_000_000)
                .max(1),
        )
        .unwrap_or(u32::MAX);
        self.element_start_micros = now_micros;
        self.element_duration_ticks = ticks;
        self.elements = [MessageElementState {
            state: if show { 1 } else { 3 },
            progress: 0,
            duration: ticks,
            alpha_max: 255,
            visible: true,
            aux: 0,
        }; MESSAGE_ELEMENT_SLOTS];
    }

    fn advance_elements(&mut self, now_micros: u64) {
        let first = self.elements[0];
        if !matches!(first.state, 1 | 3) || self.element_duration_ticks == 0 {
            return;
        }
        let elapsed = now_micros.saturating_sub(self.element_start_micros);
        let ticks = elapsed
            .saturating_mul(FRAMES_PER_SECOND)
            / 1_000_000;
        let progress = u32::try_from(ticks)
            .unwrap_or(u32::MAX)
            .min(self.element_duration_ticks);
        let done = progress >= self.element_duration_ticks;
        let state = if done {
            if first.state == 1 { 2 } else { 0 }
        } else {
            first.state
        };
        for element in &mut self.elements {
            element.progress = progress;
            element.duration = self.element_duration_ticks;
            element.state = state;
        }
    }

    fn window_element_alphas(&self) -> [u8; MESSAGE_ELEMENT_SLOTS] {
        element_alphas(255, &self.elements)
    }

    fn confirm_or_pointer(&self, input: &QueuedInput) -> bool {
        let confirm = is_confirm_input(input) || is_key(input, "ArrowRight");
        let click = input.kind == abi::INPUT_POINTER_BUTTON
            && input.button == abi::BUTTON_PRIMARY
            && self.base_pointer(input).is_some();
        let wheel = input.kind == abi::INPUT_WHEEL && input.y < 0.0;
        confirm || click || wheel
    }

    /// Finish or resume the visible text feed for a confirm input.
    /// Returns `true` when the input was consumed by the feed.
    fn advance_text_feed(&mut self, input: &QueuedInput, now_micros: u64) -> bool {
        if !self.confirm_or_pointer(input) {
            return false;
        }
        let Some(view) = self.message.as_mut() else {
            return false;
        };
        if view.feed.paused() {
            view.feed.resume(now_micros);
            self.reading.auto_ready_at = None;
            self.reading.skip_ready_at = None;
            return true;
        }
        if !view.feed.finished() {
            view.feed.reveal_span();
            self.reading.auto_ready_at = None;
            self.reading.skip_ready_at = None;
            if view.feed.finished() { self.mark_seen(); }
            return true;
        }
        false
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
        let substituted = substitute_variables(&raw, state, language);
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
        let wrapped = font.wrap(&document, window_layout.text_width);
        let was_finished = self
            .message
            .as_ref()
            .is_some_and(|view| view.feed.finished());
        let mut feed = TextFeed::new(&wrapped, self.config.text_delay());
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
            self.backlog.evict_mark();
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
            font.wrap(document, self.backlog_plan.wrap_width(&self.config))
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
        let expanded = substitute_variables(raw, state, &self.config.language);
        let resolved = crate::text::markup::expand_conditions(&expanded, state);
        let document = layout::parse(&resolved);
        let speaker = document.speaker.clone();
        self.append_backlog(
            kind,
            speaker,
            resolved,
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
            self.delay_reading(now_micros.saturating_sub(opened));
        }
    }

    fn delay_reading(&mut self, delta: u64) {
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
        let active=if self.pending==PendingWait::Select {
            self.select_plan.keep_shortcuts()
        }else{self.window_visible};
        active && self.config.options.shortcut_menu!="hide"
            && self.hud.has_surface()
            && (self.hud.has_buttons()
                || self.config.options.jump_forward != "disable"
                || self.config.options.jump_backward != "disable")
    }

    fn refresh_select_layout(&mut self) {
        if let Some(view) = self.select.as_mut() {
            view.layout = self.select_plan.layout(&self.config, &view.menu);
            if let Some((slot,tag))=view.tag
                && let Some(color)=self.select_plan.read_color(&self.config,true)
            {
                for (item,layout) in view.menu.items.iter().zip(view.layout.items.iter_mut()) {
                    if self.reading.all_read || u16::try_from(item.choice).ok()
                        .is_some_and(|choice|self.reading.choices.contains(&(slot,tag,choice)))
                    { layout.text_color=color; }
                }
            }
            self.select_plan.apply_rects(&view.layout, &mut view.menu);
        }
    }

    fn reload_choice_text(&mut self, state: &State) {
        let (Some(view), Some(font)) = (self.select.as_mut(), self.font.as_ref()) else {
            return;
        };
        let selected = view.menu.items.get(view.menu.focus).map(|item| item.choice);
        let labels = select_slot_text(&view.original.texts, &self.config.language);
        let mut menu = SelectMenu::localized(
            &view.original, labels, state, font.metrics(),
            self.select_plan.wrap_width(&self.config), font.ruby_size(),
        );
        menu.focus = menu.items.iter().position(|item| Some(item.choice) == selected).unwrap_or(0);
        view.menu = menu;
    }

    fn mark_seen(&mut self) {
        let Some(key) = self.message.as_ref().map(|view| view.key) else {
            return;
        };
        if self.reading.seen.insert(key)
            && !self.reading.all_read
            && let ReadKey::Declared(slot, tag) = key
        {
            self.reading.pending_read.insert((slot, tag));
        }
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

    fn page_advanced(&mut self) {
        if self.config.audio.stop_on_page && self.voice.active!=0 {
            self.stop_voice();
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
        if self.pending==PendingWait::Select && action==HudAction::Voice {
            self.hud_blocked=self.hud_blocked.saturating_add(1);
            return;
        }
        if let Some(trace) = self.trace.as_ref() {
            trace.emit(
                "ui_action",
                None,
                None,
                json!({
                    "surface": "hud",
                    "action": action.as_str(),
                }),
            );
        }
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
    fn consume(&mut self, vm: &mut Vm, now_micros: u64, resources:Option<&Mutex<ResourceIndex>>) {
        self.now_micros = now_micros;
        if let Some(enabled) = vm.state_mut().read_override.take() {
            self.reading.seen.clear();
            self.reading.choices.clear();
            self.reading.pending_read.clear();
            self.reading.all_read=enabled;
            self.reading.read_override=Some(enabled);
        }
        let events: Vec<Event> = vm.events()[self.processed_events..].to_vec();
        self.processed_events = vm.events().len();
        for event in events {
            let (script, pos) = (event.script, event.pos);
            let key = (script, pos);
            let read_key = ReadKey::of(&event);
            let texts=match &event.kind {
                EventKind::Message(line)=>Some(&line.texts),
                EventKind::LogBegin(log)=>Some(&log.texts),
                _=>None,
            };
            if let (Some(texts),Some(font),Some(resources))=(texts,self.font.as_mut(),resources) {
                let raw=select_slot_text(texts,&self.config.language);
                if raw.contains("$S") {
                    let index=resources.lock().unwrap_or_else(|e|e.into_inner());
                    font.prepare_inline(raw,&index,&self.config.language);
                }
            }
            match event.kind {
                EventKind::Message(message) => {
                    self.restore_focus = None;
                    let raw = select_message_text(&message, &self.config.language).to_string();
                    self.reading.auto_ready_at = None;
                    self.reading.skip_ready_at = None;
                    if raw.trim().is_empty() {
                        // A line without text carries no content to read.
                        self.window_visible = false;
                        self.message = None;
                        self.fade = None;
                        self.hide_elements();
                        let _ = vm.acknowledge();
                        continue;
                    }
                    self.window_visible = true;
                    self.window_alpha = 1.0;
                    self.fade = None;
                    self.show_elements();
                    if let Some(font) = &self.font {
                        let substituted = substitute_variables(&raw, vm.state(), &self.config.language);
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
                        let wrapped = font.wrap(&document, window_layout.text_width);
                        let mut feed =
                            TextFeed::new(&wrapped, self.config.text_delay());
                        feed.start(now_micros);
                        let voice_id = message.voice_id;
                        let was_seen = self.reading.all_read || self.reading.seen.contains(&read_key);
                        let backlog_layout = font.wrap(&document, self.backlog_plan.wrap_width(&self.config));
                        let backlog_speaker = document.speaker.clone();
                        let backlog_text = resolved;
                        self.message = Some(MessageView {
                            key: read_key,
                            was_seen,
                            seen_marked: false,
                            speaker: document.speaker,
                            speaker_width,
                            layout: wrapped,
                            feed,
                            window: window_layout,
                            voice_id,
                            texts: message.texts.clone(),
                            shown_micros: now_micros,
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
                        self.begin_element_fade(now_micros, 0, show);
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
                        self.begin_element_fade(now_micros, duration, show);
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
                    self.hide_elements();
                    self.reading.auto_ready_at = None;
                    self.reading.skip_ready_at = None;
                }
                EventKind::Select(select) => {
                    self.reading.held = 0;
                    self.reading.jump = false;
                    self.reading.auto = false;
                    self.reading.skip = false;
                    self.reading.auto_ready_at = None;
                    self.reading.skip_ready_at = None;
                    let labels = select_slot_text(&select.texts, &self.config.language);
                    let mut menu = if let Some(font) = &self.font {
                        let width = self.select_plan.wrap_width(&self.config);
                        SelectMenu::localized(
                            &select,
                            labels,
                            vm.state(),
                            font.metrics(),
                            width,
                            font.ruby_size(),
                        )
                    } else {
                        SelectMenu::without_metrics(&select,labels,vm.state())
                    };
                    let tag = u16::try_from(event.script_slot).ok()
                        .zip(event.flag_tag.filter(|n|n>>14==1));
                    if let Some((slot, saved_tag, choice)) = self.restore_focus.take()
                        && tag == Some((slot, saved_tag))
                        && let Some(index) = menu.items.iter().position(|item| item.choice == choice)
                    {
                        menu.focus = index;
                    }
                    let layout = self.select_plan.layout(&self.config, &menu);
                    self.select_plan.apply_rects(&layout, &mut menu);
                    self.select = Some(SelectView {
                        tag,
                        original: select, menu, layout, script: key.0, pos: key.1,
                    });
                    self.refresh_select_layout();
                    self.pending = PendingWait::Select;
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
                    if let Some(line)=index.and_then(|i|self.backlog.entries.get(i))
                        && self.subtitles.show(&line.text,self.font.as_ref(),self.config.screen.base_width)
                    {
                        // This text is drawn on the subtitle plane and retained
                        // in the log. The regular message HUD must stay hidden.
                        self.window_visible=false;
                        self.message=None;
                        self.fade=None;
                        continue;
                    }
                    if !raw.trim().is_empty() {
                        self.reading.auto_ready_at = None;
                        self.reading.skip_ready_at = None;
                        self.window_visible = true;
                        self.window_alpha = 1.0;
                        self.fade = None;
                        self.show_elements();
                        if let Some(font) = &self.font {
                            let substituted = substitute_variables(&raw, vm.state(), &self.config.language);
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
                            let wrapped = font.wrap(&document, window_layout.text_width);
                            let mut feed =
                                TextFeed::new(&wrapped, self.config.text_delay());
                            feed.start(now_micros);
                            let was_seen = self.reading.all_read || self.reading.seen.contains(&read_key);
                            self.message = Some(MessageView {
                                key: read_key,
                                was_seen,
                                seen_marked: false,
                                speaker: document.speaker,
                                speaker_width: 0,
                                layout: wrapped,
                                feed,
                                window: window_layout,
                                voice_id: 0,
                                texts: log.texts.clone(),
                                shown_micros: now_micros,
                            });
                        } else {
                            self.message = None;
                        }
                    }
                }
                EventKind::LogBreak | EventKind::LogPause => {
                    self.backlog.chapter = self.backlog.chapter.saturating_add(1);
                    self.backlog.pending_log = None;
                }
                EventKind::LogEnd(log) => {
                    if let Some(index) = self.backlog.pending_log.take()
                        && let Some(entry) = self.backlog.entries.get_mut(index)
                    {
                        entry.log_end_code = Some(log.code);
                    }
                    if vm.auto_skip_cleanup_before_log_end(key.0, key.1) {
                        self.reading.stop_modes();
                    }
                }
                EventKind::Audio(command) => {
                    if let Some(trace) = self.trace.as_ref() {
                        trace.emit(
                            "audio_command",
                            None,
                            None,
                            vm_audio_trace_fields(&command, script, pos),
                        );
                    }
                    match command {
                    VmAudioCommand::Bgm(bgm) => {
                        if let Some(intent) = bgm_audio_intent(&bgm) {
                            self.audio_queue.push(intent);
                        }
                    }
                    VmAudioCommand::Se(se) => {
                        if let Some(intent) = se_audio_intent(&se) {
                            self.audio_queue.push(intent);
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
                    VmAudioCommand::SeStopAt(stop) => {
                        self.audio_queue.push(AudioIntent::SeStop(stop));
                    }
                    VmAudioCommand::BgmPush
                    | VmAudioCommand::BgmPop
                    | VmAudioCommand::BgmAsyncFadeStop => {}
                    }
                }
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
        if self.backlog.open || self.reading.hidden_at.is_some() {
            return;
        }
        self.advance_elements(now_micros);
        if let Some(fade) = self.fade {
            self.window_alpha = fade.alpha_at(now_micros);
            if fade.done(now_micros) {
                self.fade = None;
                if fade.to <= 0.0 {
                    self.window_visible = false;
                    self.window_alpha = 1.0;
                    self.message = None;
                    self.hide_elements();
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
            if self.reading.auto && view.feed.paused() {
                let deadline = self.reading.auto_ready_at.get_or_insert_with(||
                    now_micros.saturating_add(self.config.reading.auto_wait_micros));
                if now_micros>=*deadline {
                    view.feed.resume(now_micros);
                    self.reading.auto_ready_at=None;
                }
            }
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
            let skip_eligible = was_seen || (!self.reading.jump && (
                self.config.reading.skip_unread || self.reading.skip_scope_depth > 0));
            let mut acknowledge = false;
            if self.reading.skipping() {
                if !skip_eligible && !self.reading.force_skip() {
                    self.reading.skip = false;
                    self.reading.held = 0;
                    self.reading.jump = false;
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
                                .saturating_add(self.config.fast_delay(self.reading.force_skip())),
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
                            now_micros.saturating_add(self.config.reading.auto_delay(self.message.as_ref().map_or(0,|v|v.layout.characters))),
                        );
                    }
                    if self
                        .reading
                        .auto_ready_at
                        .is_some_and(|ready| now_micros >= ready)
                        && self.voice.active == 0
                    {
                        acknowledge = true;
                        self.reading.auto_advances =
                            self.reading.auto_advances.saturating_add(1);
                    }
                }
            }
            if acknowledge {
                self.page_advanced();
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
        if self.pending == PendingWait::TextFeed && self.window_idle() {
            if let Some(vm) = vm.as_mut() {
                let _ = vm.finish_textfeed();
            }
            self.pending = PendingWait::None;
        }
        if self.pending == PendingWait::None && self.reading.skip {
            if let Some(view) = self.message.as_mut() {
                if view.feed.paused() {
                    view.feed.resume(now_micros);
                }
                if !view.feed.finished() {
                    view.feed.finish();
                    self.mark_seen();
                }
            }
            if let Some(vm) = vm.as_mut()
                && vm.skip_wait()
            {
                self.reading.wait_skips = self.reading.wait_skips.saturating_add(1);
            }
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
                if let Some(trace) = self.trace.as_ref() {
                    trace.emit(
                        "ui_hit",
                        None,
                        None,
                        json!({
                            "surface": "hud",
                            "action": action.as_str(),
                            "x": x,
                            "y": y,
                        }),
                    );
                }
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
            abi::INPUT_KEY if input.pressed => {
                if is_key(input, "Escape") || is_key(input, "Backspace") || is_key(input, "KeyX") || is_key(input, "KeyM") {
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
        if input.kind==abi::INPUT_POINTER_MOVE && self.pending==PendingWait::Select
            && let Some((x,y))=self.base_pointer_u32(input)
            && let Some(view)=self.select.as_mut()
            && let Some(index)=view.menu.hit_test(x,y)
            && view.menu.focus!=index
        {
            view.menu.focus=index;
            self.refresh_select_layout();
            return;
        }
        if (!input.pressed && input.kind != abi::INPUT_WHEEL) || input.repeat {
            return;
        }
        if self.hud_visible()
            && input.kind == abi::INPUT_POINTER_BUTTON
            && input.button == abi::BUTTON_PRIMARY
            && let Some((x, y)) = self.base_pointer(input)
        {
            let layout = self.current_hud_layout();
            if layout.visible
                && let Some(action) = layout.hit(x, y)
            {
                if let Some(trace) = self.trace.as_ref() {
                    trace.emit(
                        "ui_hit",
                        None,
                        None,
                        json!({
                            "surface": "hud",
                            "action": action.as_str(),
                            "x": x,
                            "y": y,
                        }),
                    );
                }
                self.activate_hud(action, now_micros);
                return;
            }
        }
        match self.pending {
            PendingWait::None => {
                if self.advance_text_feed(input, now_micros) {
                    return;
                }
                if self.confirm_or_pointer(input)
                    && let Some(vm) = vm
                    && vm.skip_wait()
                {
                    self.reading.wait_skips = self.reading.wait_skips.saturating_add(1);
                    self.reading.auto_ready_at = None;
                    self.reading.skip_ready_at = None;
                }
            }
            PendingWait::MessageWait | PendingWait::TextFeed => {
                if !self.confirm_or_pointer(input) {
                    return;
                }
                if self.advance_text_feed(input, now_micros) {
                    return;
                }
                if self.window_idle() {
                    if let Some(vm) = vm {
                        if self.pending == PendingWait::TextFeed {
                            let _ = vm.finish_textfeed();
                        } else {
                            let _ = vm.acknowledge();
                        }
                    }
                    self.pending = PendingWait::None;
                }
            }
            PendingWait::Message => {
                let confirm = is_confirm_input(input) || is_key(input, "ArrowRight");
                let click = input.kind == abi::INPUT_POINTER_BUTTON
                    && input.button == abi::BUTTON_PRIMARY
                    && self.base_pointer(input).is_some();
                let wheel = input.kind == abi::INPUT_WHEEL && input.y < 0.0;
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
                        view.feed.reveal_span();
                        self.reading.auto_ready_at = None;
                        self.reading.skip_ready_at = None;
                        if view.feed.finished() { self.mark_seen(); }
                        return;
                    }
                }
                self.page_advanced();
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
                let action = if is_key(input, "ArrowUp") || is_key(input, "KeyW") {
                    Some(SelectAction::MoveUp)
                } else if is_key(input, "ArrowDown") || is_key(input, "KeyS") {
                    Some(SelectAction::MoveDown)
                } else if is_confirm_input(input) {
                    Some(SelectAction::Confirm)
                } else if is_key(input, "Escape")
                    || is_key(input, "KeyX")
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
                if let SelectAction::Pointer { x, y } = action {
                    let hit = self
                        .select
                        .as_ref()
                        .and_then(|view| view.menu.hit_test(x, y));
                    if let Some(index) = hit
                        && !selector_pointer_dispatch(
                            &mut self.selector_gate,
                            SELECTOR_SURFACE_CHOICE,
                            index as u32,
                            now_micros,
                        )
                    {
                        return;
                    }
                    if let Some(index) = hit
                        && let Some(trace) = self.trace.as_ref()
                    {
                        trace.emit(
                            "ui_hit",
                            None,
                            None,
                            json!({
                                "surface": "select",
                                "index": index,
                                "x": x,
                                "y": y,
                            }),
                        );
                    }
                }
                let Some(view) = self.select.as_mut() else {
                    return;
                };
                let outcome = view.menu.apply(action);
                if let Some(trace) = self.trace.as_ref() {
                    let (action_label, pointer) = match action {
                        SelectAction::MoveUp => ("move_up", None),
                        SelectAction::MoveDown => ("move_down", None),
                        SelectAction::Confirm => ("confirm", None),
                        SelectAction::Cancel => ("cancel", None),
                        SelectAction::Pointer { x, y } => ("pointer", Some((x, y))),
                    };
                    let (outcome_label, index) = match outcome {
                        SelectOutcome::Focus(index) => ("focus", Some(index)),
                        SelectOutcome::Chosen(index) => ("chosen", Some(index)),
                        SelectOutcome::Cancelled => ("cancelled", None),
                        SelectOutcome::Ignored => ("ignored", None),
                    };
                    let mut fields = json!({
                        "surface": "select",
                        "action": action_label,
                        "outcome": outcome_label,
                    });
                    if let Some(index) = index {
                        fields["index"] = json!(index);
                    }
                    if let Some((x, y)) = pointer {
                        fields["x"] = json!(x);
                        fields["y"] = json!(y);
                    }
                    trace.emit("ui_action", None, None, fields);
                }
                match outcome {
                    SelectOutcome::Chosen(index) => {
                        let chosen = view.menu.items.get(index).map(|item| item.text.clone());
                        let (script, pos) = (view.script, view.pos);
                        if let Some(vm) = vm.as_deref_mut() {
                            if let Some(choice)=view.menu.commit(vm.state_mut())
                                && let Some((slot,tag))=view.tag
                                && let Ok(choice)=u16::try_from(choice)
                            {
                                self.reading.choices.insert((slot,tag,choice));
                            }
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
        if self.reading.hidden_at.is_some() {return;}
        self.subtitles.draw(canvas,self.font.as_ref());
        if self.window_visible && !(self.select.is_some() && self.select_plan.hide_dialogue()) {
            if let Some(view) = &self.message {
                self.message_window
                    .draw_window(canvas, &view.window, self.window_alpha);
                if let Some(font) = &self.font {
                    let shadow = self.config.message.text_shadow.as_ref();
                    if let Some(speaker) = &view.speaker {
                        font.draw_text_with_shadow(
                            canvas,
                            speaker,
                            view.window.speaker_x,
                            view.window.speaker_y,
                            view.window.speaker_color,
                            self.window_alpha,
                            shadow,
                        );
                    }
                    font.draw_layout_with_color_and_shadow(
                        canvas,
                        &view.layout,
                        view.window.text_x,
                        view.window.text_y,
                        view.feed.revealed(),
                        self.window_alpha,
                        (view.was_seen.then(||self.select_plan.read_color(&self.config,false)))
                            .flatten().unwrap_or(view.window.text_color),
                        shadow,
                    );
                    if view.feed.finished() {
                        self.message_window.draw_cursor(
                            canvas,
                            &view.window,
                            self.window_alpha,
                            self.now_micros.saturating_sub(view.shown_micros),
                        );
                    }
                    if view.voice_id != 0 && !self.hud.buttons().iter().any(|b| b.action == HudAction::Voice) {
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
                    has_voice: self.select.is_none() && self.message.as_ref().is_some_and(|view| view.voice_id != 0),
                    auto: self.reading.auto,
                    skip: self.reading.skipping(),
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

fn modal_command(
    config: &GlobalConfig, input: &QueuedInput, reference: [u16; 2],
) -> Option<crate::ui::modal::Command> {
    use crate::ui::modal::Command;
    if !input_active(input) { return None; }
    if input.kind == abi::INPUT_POINTER_BUTTON && input.button == abi::BUTTON_SECONDARY
        && input.pressed && !input.repeat {
        return Some(Command::Cancel);
    }
    if input.kind == abi::INPUT_WHEEL && input.y != 0. {
        return Some(if input.y > 0. { Command::Up } else { Command::Down });
    }
    let click = input.kind == abi::INPUT_POINTER_BUTTON
        && input.pressed && !input.repeat && input.button == abi::BUTTON_PRIMARY;
    if click || input.kind == abi::INPUT_POINTER_MOVE {
        let (x, y) = pointer_to_base(config, input)?;
        if !x.is_finite() || !y.is_finite() {return None;}
        return Some(Command::Point {
            x: (x * f64::from(reference[0]) / f64::from(config.screen.base_width.max(1))).round() as i32,
            y: (y * f64::from(reference[1]) / f64::from(config.screen.base_height.max(1))).round() as i32,
            click,
        });
    }
    if !input.pressed || input.kind != abi::INPUT_KEY {return None;}
    match input.physical_key.as_str() {
        "KeyW" | "ArrowUp" => Some(Command::Up),
        "KeyS" | "ArrowDown" => Some(Command::Down),
        "KeyA" | "ArrowLeft" => Some(Command::Left),
        "KeyD" | "ArrowRight" => Some(Command::Right),
        "Escape" | "Backspace" | "KeyX" if !input.repeat => Some(Command::Cancel),
        _ if is_confirm_input(input) && !input.repeat => Some(Command::Confirm),
        _ => None,
    }
}

fn is_confirm_input(input: &QueuedInput) -> bool {
    matches!(
        input.physical_key.as_str(),
        "Enter" | "NumpadEnter" | "Space"
    ) && input.kind == abi::INPUT_KEY
}

/// Resolve declared strings and numeric variables before measuring the text.
fn substitute_variables(raw: &str, state: &State, language: &str) -> String {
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
                if let Some(var) = state.string(id) {
                    out.push_str(select_slot_text(var.variants(), language));
                } else {
                    out.push_str(&state.int(id).to_string());
                }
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

/// One decoded frame plus the decoder's completed-loop count at delivery.
#[cfg(not(target_os = "emscripten"))]
struct PrefetchedTitleFrame {
    frame: MvtFrame,
    loops_completed: u32,
}

#[cfg(not(target_os = "emscripten"))]
type TitleMovieMessage = Result<PrefetchedTitleFrame, String>;

/// Deterministic clock-sampled reader over one looping `MVT` title movie.
///
/// Decoding runs on a small prefetch worker so software video decode overlaps
/// with title compositing instead of blocking every rendered frame.
#[cfg(not(target_os = "emscripten"))]
struct TitleMoviePlayer {
    receiver: Option<Receiver<TitleMovieMessage>>,
    worker: Option<std::thread::JoinHandle<()>>,
    current: Arc<Image>,
    next: Option<MvtFrame>,
    next_pts_abs: u64,
    cycle_offset_us: u64,
    cycle_duration_us: u64,
    decoder_loops: u32,
    frames_shown: u64,
}

#[cfg(not(target_os = "emscripten"))]
impl TitleMoviePlayer {
    fn open(bytes: &[u8]) -> Result<Self, LucaError> {
        let mut decoder = MvtDecoder::open(bytes, MvtLoop::Forever)?;
        let Some(first) = decoder.next_blocking()? else {
            return Err(LucaError::Invalid(
                "title movie stream yielded no frames".to_string(),
            ));
        };
        let loops_completed = decoder.loops_completed();
        let end = first.pts_us.saturating_add(first.duration_us);
        let (sender, receiver): (SyncSender<TitleMovieMessage>, Receiver<TitleMovieMessage>) =
            sync_channel(2);
        let worker = std::thread::Builder::new()
            .name("luca-title-movie".to_string())
            .spawn(move || {
                loop {
                    let message = match decoder.next_blocking() {
                        Ok(Some(frame)) => Ok(PrefetchedTitleFrame {
                            frame,
                            loops_completed: decoder.loops_completed(),
                        }),
                        Ok(None) => Err("title movie ended without a loop".to_string()),
                        Err(error) => Err(error.to_string()),
                    };
                    let failed = message.is_err();
                    if sender.send(message).is_err() || failed {
                        break;
                    }
                }
            })
            .map_err(|_| LucaError::Invalid("title movie worker could not start".to_string()))?;
        Ok(Self {
            receiver: Some(receiver),
            worker: Some(worker),
            current: first.image,
            next: None,
            next_pts_abs: 0,
            cycle_offset_us: 0,
            cycle_duration_us: end,
            decoder_loops: loops_completed,
            frames_shown: 0,
        })
    }

    fn fill_next(&mut self) -> Result<(), LucaError> {
        if self.next.is_some() {
            return Ok(());
        }
        let receiver = self
            .receiver
            .as_ref()
            .ok_or_else(|| LucaError::Invalid("title movie worker is closed".to_string()))?;
        let received = receiver
            .recv()
            .map_err(|_| LucaError::Invalid("title movie worker stopped".to_string()))?
            .map_err(LucaError::Invalid)?;
        let frame = received.frame;
        let loops_after = received.loops_completed;
        if loops_after > self.decoder_loops {
            let wrapped = loops_after.saturating_sub(self.decoder_loops);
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
    ///
    /// Catch up by at most two prefetched frames per rendered frame so a slow
    /// decoder never makes one title frame chase an unbounded wall clock.
    fn advance_to(&mut self, target_us: u64) -> Result<(), LucaError> {
        const MAX_FRAMES_PER_CALL: u32 = 2;
        let mut advanced = 0;
        while advanced < MAX_FRAMES_PER_CALL {
            if self.next.is_none() {
                self.fill_next()?;
            }
            if self.next_pts_abs > target_us {
                break;
            }
            if let Some(frame) = self.next.take() {
                self.current = frame.image;
                self.frames_shown = self.frames_shown.saturating_add(1);
                advanced += 1;
            }
        }
        Ok(())
    }

    fn current(&self) -> &Arc<Image> {
        &self.current
    }
}

#[cfg(not(target_os = "emscripten"))]
impl Drop for TitleMoviePlayer {
    fn drop(&mut self) {
        self.receiver.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Idle ticks before the title attract movie starts advancing (T30-A 15000).
const TITLE_ATTRACT_IDLE_TICKS: u64 = 15_000;

/// Live title-screen state: clock origin, animation player, transitions and
/// the last routed menu action.
struct TitleState {
    selection: Option<usize>,
    entry:Option<(u16,i32)>,
    entered_us: Option<u64>,
    snow: crate::ui::snow::SnowSystem,
    transition_in: bool,
    transition_to_game: Option<u64>,
    idle_ticks: u64,
    animation_ticks: u64,
    movie: Option<TitleMoviePlayer>,
    movie_attempted: bool,
    audio_attempted: bool,
}

impl TitleState {
    fn new(transition_in: bool, selection: Option<usize>) -> Self {
        Self {
            selection,
            entry:None,
            entered_us: None,
            snow: crate::ui::snow::SnowSystem::new(),
            transition_in,
            transition_to_game: None,
            idle_ticks: 0,
            animation_ticks: 0,
            movie: None,
            movie_attempted: false,
            audio_attempted: false,
        }
    }
}

fn normalized_key_name(key: &str) -> Option<&'static str> {
    Some(match key {
        "Escape" => "escape",
        "Enter" | "NumpadEnter" => "enter",
        "Tab" => "tab",
        "Backspace" => "backspace",
        "Space" => "space",
        "Insert" => "insert",
        "Delete" => "delete",
        "Home" => "home",
        "End" => "end",
        "PageUp" => "page_up",
        "PageDown" => "page_down",
        "ArrowLeft" => "arrow_left",
        "ArrowRight" => "arrow_right",
        "ArrowUp" => "arrow_up",
        "ArrowDown" => "arrow_down",
        "ControlLeft" | "ControlRight" => "control",
        "ShiftLeft" | "ShiftRight" => "shift",
        "AltLeft" | "AltRight" => "alt",
        "Minus" => "minus",
        "Equals" => "equals",
        "Comma" => "comma",
        "Period" => "period",
        "Slash" => "slash",
        "Semicolon" => "semicolon",
        "Apostrophe" => "apostrophe",
        "BracketLeft" => "bracket_left",
        "BracketRight" => "bracket_right",
        "Backslash" => "backslash",
        "Grave" => "grave",
        "NumpadAdd" => "numpad_add",
        "NumpadSubtract" => "numpad_subtract",
        "NumpadMultiply" => "numpad_multiply",
        "NumpadDivide" => "numpad_divide",
        _ => return normalized_key_token(key),
    })
}

fn normalized_key_token(key: &str) -> Option<&'static str> {
    match key {
        "KeyA" => Some("key_a"),
        "KeyB" => Some("key_b"),
        "KeyC" => Some("key_c"),
        "KeyD" => Some("key_d"),
        "KeyE" => Some("key_e"),
        "KeyF" => Some("key_f"),
        "KeyG" => Some("key_g"),
        "KeyH" => Some("key_h"),
        "KeyI" => Some("key_i"),
        "KeyJ" => Some("key_j"),
        "KeyK" => Some("key_k"),
        "KeyL" => Some("key_l"),
        "KeyM" => Some("key_m"),
        "KeyN" => Some("key_n"),
        "KeyO" => Some("key_o"),
        "KeyP" => Some("key_p"),
        "KeyQ" => Some("key_q"),
        "KeyR" => Some("key_r"),
        "KeyS" => Some("key_s"),
        "KeyT" => Some("key_t"),
        "KeyU" => Some("key_u"),
        "KeyV" => Some("key_v"),
        "KeyW" => Some("key_w"),
        "KeyX" => Some("key_x"),
        "KeyY" => Some("key_y"),
        "KeyZ" => Some("key_z"),
        "Digit0" | "Numpad0" => Some("digit_0"),
        "Digit1" | "Numpad1" => Some("digit_1"),
        "Digit2" | "Numpad2" => Some("digit_2"),
        "Digit3" | "Numpad3" => Some("digit_3"),
        "Digit4" | "Numpad4" => Some("digit_4"),
        "Digit5" | "Numpad5" => Some("digit_5"),
        "Digit6" | "Numpad6" => Some("digit_6"),
        "Digit7" | "Numpad7" => Some("digit_7"),
        "Digit8" | "Numpad8" => Some("digit_8"),
        "Digit9" | "Numpad9" => Some("digit_9"),
        "F1" => Some("f1"),
        "F2" => Some("f2"),
        "F3" => Some("f3"),
        "F4" => Some("f4"),
        "F5" => Some("f5"),
        "F6" => Some("f6"),
        "F7" => Some("f7"),
        "F8" => Some("f8"),
        "F9" => Some("f9"),
        "F10" => Some("f10"),
        "F11" => Some("f11"),
        "F12" => Some("f12"),
        _ => None,
    }
}

fn input_key_digest(key: &str) -> u64 {
    native_save::fnv1a64(key.as_bytes())
}

fn input_trace_fields(input: &QueuedInput) -> Value {
    let key = if input.physical_key.is_empty() {
        input.logical_key.as_str()
    } else {
        input.physical_key.as_str()
    };
    json!({
        "kind": input.kind,
        "pressed": input.pressed,
        "repeat": input.repeat,
        "button": input.button,
        "x": input.x,
        "y": input.y,
        "key": normalized_key_name(key),
        "key_hash": input_key_digest(key),
        "key_len": key.len(),
    })
}

fn vm_audio_trace_fields(command: &VmAudioCommand, script: u32, pos: usize) -> Value {
    let mut fields = match command {
        VmAudioCommand::Bgm(bgm) => json!({
            "command": "bgm",
            "op0": bgm.op0,
            "id": bgm.id,
            "duration": bgm.duration,
            "flag": bgm.flag,
            "control": bgm.is_control(),
            "tail_len": bgm.tail.len(),
        }),
        VmAudioCommand::Se(se) => json!({
            "command": "se",
            "channel": se.channel,
            "id": se.id,
            "tail_len": se.tail.len(),
        }),
        VmAudioCommand::Voice {
            voice_id,
            operand,
            duration,
            tail,
            ..
        } => json!({
            "command": "voice",
            "voice_id": voice_id,
            "operand": operand,
            "duration": duration,
            "tail_len": tail.len(),
        }),
        VmAudioCommand::VoiceStop => json!({"command": "voice_stop"}),
        VmAudioCommand::Volume(volume) => json!({
            "command": "volume",
            "target": volume.target,
            "channel": volume.channel,
            "level": volume.level,
            "duration": volume.duration,
        }),
        VmAudioCommand::SeStop => json!({"command": "se_stop"}),
        VmAudioCommand::SeStopAt(stop) => json!({
            "command": "se_stop_at",
            "channel_or_id": stop.channel_or_id,
            "id": stop.id,
        }),
        VmAudioCommand::BgmPush => json!({"command": "bgm_push"}),
        VmAudioCommand::BgmPop => json!({"command": "bgm_pop"}),
        VmAudioCommand::BgmAsyncFadeStop => json!({"command": "bgm_async_fade_stop"}),
    };
    if let Some(object) = fields.as_object_mut() {
        object.insert("script".to_string(), json!(script));
        object.insert("pos".to_string(), json!(pos));
    }
    fields
}

fn output_audio_trace_fields(command: &AudioCommand) -> Value {
    match command {
        AudioCommand::Restore(saved) => json!({"command":"restore","snapshot":saved.is_some()}),
        AudioCommand::Movie(_) => json!({"command":"movie_audio"}),
        AudioCommand::FadeAllEffects {frames} => json!({"command":"fade_all_effects","frames":frames}),
        AudioCommand::PlayBgm {
            loop_point,
            fade_frames,
            ..
        } => json!({
            "command": "play_bgm",
            "fade_frames": fade_frames,
            "loop_point": loop_point.is_some(),
        }),
        AudioCommand::StopBgm { fade_frames } => json!({
            "command": "stop_bgm",
            "fade_frames": fade_frames,
        }),
        AudioCommand::PlaySe { channel, .. } => json!({
            "command": "play_se",
            "channel": channel,
        }),
        AudioCommand::PlaySeObject { channel, .. } => json!({
            "command": "play_se_object",
            "channel": channel,
        }),
        AudioCommand::Effect { channel, region, volume, frames, .. } => json!({
            "command": "start_effect", "channel": channel, "looping": region.is_some(),
            "volume": volume, "fade_frames": frames,
        }),
        AudioCommand::FadeEffect { channel, frames } => json!({
            "command": "fade_effect", "channel": channel, "fade_frames": frames,
        }),
        AudioCommand::StopSe { channel } => json!({
            "command": "stop_se",
            "channel": channel,
        }),
        AudioCommand::StopSeObject { channel } => json!({
            "command": "stop_se_object",
            "channel": channel,
        }),
        AudioCommand::StopAllSe => json!({"command": "stop_all_se"}),
        AudioCommand::PlayVoice { .. } => json!({"command": "play_voice"}),
        AudioCommand::StopVoice => json!({"command": "stop_voice"}),
        AudioCommand::SetVoicePolicy(_) => json!({"command": "set_voice_policy"}),
        AudioCommand::SetMasterVolume(gain) => json!({
            "command": "set_master_volume",
            "gain": f64::from(*gain),
        }),
        AudioCommand::SetBgmVolume(gain) => json!({
            "command": "set_bgm_volume",
            "gain": f64::from(*gain),
        }),
        AudioCommand::SetSeVolume(gain) => json!({
            "command": "set_se_volume",
            "gain": f64::from(*gain),
        }),
        AudioCommand::SetVoiceVolume(gain) => json!({
            "command": "set_voice_volume",
            "gain": f64::from(*gain),
        }),
        AudioCommand::ApplyVolume(volume) => json!({
            "command": "apply_volume",
            "target": volume.target,
            "channel": volume.channel,
            "level": volume.level,
            "duration": volume.duration,
        }),
    }
}

fn vm_step_fields(mut fields: Value, vm: Option<&Vm>) -> Value {
    let Some(vm) = vm else {
        return fields;
    };
    if let Some(object) = fields.as_object_mut() {
        if let Some(last) = vm.trace().last() {
            object.insert("script".to_string(), json!(last.script));
            object.insert("pos".to_string(), json!(last.pos));
            object.insert("opcode".to_string(), json!(last.opcode));
        }
        if let Some(position) = vm.script_position() {
            object.insert("script_slot".to_string(), json!(position.script_slot));
            object.insert("script_offset".to_string(), json!(position.script_offset));
        }
        object.insert("trace_len".to_string(), json!(vm.trace().len()));
    }
    fields
}

fn is_primary_click(input: &QueuedInput) -> bool {
    input.pressed && !input.repeat && input.kind == abi::INPUT_POINTER_BUTTON
        && input.button == abi::BUTTON_PRIMARY && input_active(input)
}

fn title_hit(title: &TitleScreen, x: f64, y: f64) -> Option<usize> {
    ui::title::hit_test(title, x, y)
}

struct PreparedLoad {
    slot: u32,
    state: SlotCoreState,
    history: Option<history::Restored>,
    stage: crate::ui::stage::Stage,
    vm: Vm,
    audio: Option<Box<crate::audio::mixer::AudioResume>>,
}

struct Pump {
    clock: Arc<dyn Clock + Send + Sync>,
    trace: Option<TraceSink>,
    profile: ScriptProfile,
    engine: Option<EngineProfile>,
    task_registry: Option<TaskRegistry>,
    paused: bool,
    finished: bool,
    devices: controls::Devices,
    rewind: history::Rewind,
    pending_mark_audio: bool,
    question: Option<question::Question>,
    records:crate::ui::records::Viewer,
    inputs: VecDeque<controls::Event>,
    input_ignored: usize,
    input_debounced: usize,
    scene: Scene,
    animated: crate::scene::animated::AnimatedLayers,
    presentation: crate::scene::presentation::Presentation,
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
    prologue_dialog: Option<PrologueDialogState>,
    scenario_map: Option<ScenarioMap>,
    calendar: Option<crate::ui::calendar::Calendar>,
    panel_task: Option<crate::ui::panel::Panel>,
    panel_background: Option<crate::ui::panel::Panel>,
    stage: crate::ui::stage::Stage,
    stage_skip: bool,
    prologue_model: Option<Arc<PrologueDialogModel>>,
    date_card_model: Option<Arc<DateCardModel>>,
    startup_model: Option<crate::profile_model::StartupModel>,
    date_eye: Option<DateEyeCatchState>,
    save_trailer_override: Option<[u16; 8]>,
    autosave_indicator: AutosaveIndicator,
    save_ui_saved: usize,
    progress_dirty: bool,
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
    // The title transition owns a fully validated replacement. The running
    // VM and UI never see a partially decoded stack or a rejected position.
    pending_load: Option<Box<PreparedLoad>>,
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
    se_slots: [Option<u32>; AUDIO_SE_OBJECT_SLOTS],
    audio_config_applied: bool,
    published: Option<Published>,
    // Last unobscured raster independent of subsequent host leases.
    story_frame:Option<Arc<Image>>,
    next_tick: u64,
    generation: u64,
}

impl Pump {
    fn new(
        clock: Arc<dyn Clock + Send + Sync>,
        audio: AudioOutput,
        trace: Option<TraceSink>,
    ) -> Self {
        Self {
            clock,
            trace: trace.clone(),
            profile: ScriptProfile::default(),
            engine: None,
            task_registry: None,
            paused: false,
            finished: false,
            devices: controls::Devices::default(),
            rewind: history::Rewind::default(),
            pending_mark_audio: false,
            question: None,
            records:Default::default(),
            inputs: VecDeque::new(),
            input_ignored: 0,
            input_debounced: 0,
            scene: Scene::new(),
            animated: Default::default(),
            presentation: Default::default(),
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
                trace,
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
            prologue_dialog: None,
            scenario_map: None,
            calendar: None,
            panel_task: None,
            panel_background:None,
            stage: Default::default(),
            stage_skip: false,
            prologue_model: None,
            date_card_model: None,
            startup_model: None,
            date_eye: None,
            save_trailer_override: None,
            autosave_indicator: AutosaveIndicator::default(),
            save_ui_saved: 0,
            progress_dirty: false,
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
            se_slots: [None; AUDIO_SE_OBJECT_SLOTS],
            audio_config_applied: false,
            published: None,
            story_frame:None,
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
            let mut config =
                config.unwrap_or_else(|| GlobalConfig::engine_defaults(engine, &index));
            if let Some(root)=self.save_directory.as_deref()
                && let Ok(Some(fields))=SystemDataStore::confirmed_preferences(root){
                config.apply_preferences(&fields);
            }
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
        if let Some(trace) = self.trace.as_ref() {
            trace.emit(
                "config_load",
                None,
                None,
                json!({
                    "base_width": self.config.screen.base_width,
                    "base_height": self.config.screen.base_height,
                    "window_mode": self.config.options.window_mode,
                    "language": self.config.language_tag(),
                    "native_config_files": self.config.diagnostics.native_config_files,
                    "native_config_blocks": self.config.diagnostics.native_config_blocks,
                    "native_config_trailing_bytes": self.config.diagnostics.native_config_trailing_bytes,
                    "resolution_from_assets": self.config.diagnostics.resolution_from_assets,
                    "language_from_profile": self.config.diagnostics.language_from_profile,
                }),
            );
        }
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
        self.progress_dirty = false;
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
        self.animated = Default::default();
        self.presentation = Default::default();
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
        self.prologue_dialog = None;
        self.scenario_map = None;
        self.calendar = None;
        self.panel_task = None;
        self.stage = Default::default();
        self.stage_skip = false;
        let behavior = engine.and_then(EngineProfile::behavior);
        self.date_card_model = behavior
            .as_ref()
            .and_then(|profile| profile.date_card_model.clone())
            .map(Arc::new);
        self.prologue_model = behavior
            .as_ref()
            .and_then(|profile| profile.prologue_dialog_model.clone())
            .map(Arc::new);
        self.startup_model = behavior.and_then(|profile| profile.startup_model.clone());
        self.date_eye = None;
        self.title_transition = None;
        self.interface = Interface::new(
            font,
            &self.config,
            message_window,
            hud,
            select,
            backlog,
            self.trace.clone(),
        );
        let has_boot = !ui.boot_logo.entries.is_empty();
        let boot_player = BootLogoPlayer::new(&ui.boot_logo);
        let has_title = ui
            .title
            .as_ref()
            .is_some_and(|title| !title.items.is_empty() || title.background.is_some());
        let ui_diagnostics = ui.diagnostics.clone();
        let boot_timing = ui.boot_logo.timing;
        let boot_logo_id = ui.boot_logo.entries.first().map(|entry| entry.image_id);
        let title_background_id = ui.title.as_ref().and_then(|title| title.background_id);
        let title_transition_ticks = ui
            .title
            .as_ref()
            .map_or(0, |title| title.transition_ticks);
        let title_has_logo = ui
            .title
            .as_ref()
            .is_some_and(|title| title.logo.is_some());
        let boot_order_fallback = ui.boot_logo.diagnostics.order_fallback;
        let boot_hold_from_code = ui.boot_logo.diagnostics.hold_from_code;
        let boot_hold_from_data = ui.boot_logo.diagnostics.hold_from_data;
        let boot_timing_fallback = ui.boot_logo.diagnostics.timing_fallback;
        self.ui = Some(ui);
        self.refresh_title(false);
        let title_item_count = self.ui.as_ref().and_then(|ui|ui.title.as_ref()).map_or(0,|t|t.items.len());
        if let Some(trace) = self.trace.as_ref() {
            trace.emit(
                "ui_pack",
                None,
                None,
                json!({
                    "boot_logos": ui_diagnostics.boot_logos,
                    "boot_logo_id": boot_logo_id,
                    "boot_hold_ticks": boot_timing.hold_ticks,
                    "boot_fade_ticks": boot_timing.fade_ticks,
                    "boot_skip_fade_ticks": boot_timing.skip_fade_ticks,
                    "boot_order_fallback": boot_order_fallback,
                    "boot_hold_from_code": boot_hold_from_code,
                    "boot_hold_from_data": boot_hold_from_data,
                    "boot_timing_fallback": boot_timing_fallback,
                    "title_background_id": title_background_id,
                    "title_transition_ticks": title_transition_ticks,
                    "title_has_logo": title_has_logo,
                    "title_item_count": title_item_count,
                    "title_references": ui_diagnostics.title_references,
                    "title_fallback": ui_diagnostics.title_fallback,
                    "missing_title_background": ui_diagnostics.missing_title_background,
                    "missing_title_logo": ui_diagnostics.missing_title_logo,
                    "missing_title_menu": ui_diagnostics.missing_title_menu,
                    "missing_title_bar": ui_diagnostics.missing_title_bar,
                    "missing_message_window": ui_diagnostics.missing_message_window,
                    "missing_options": ui_diagnostics.missing_options,
                    "missing_save_load": ui_diagnostics.missing_save_load,
                    "missing_system_menu": ui_diagnostics.missing_system_menu,
                    "missing_body_font": ui_diagnostics.missing_body_font,
                    "missing_count": ui_diagnostics.missing_count(),
                }),
            );
        }
        if has_boot {
            self.frontend = Some(Frontend::Boot {
                player: boot_player,
            });
            if let Some(trace) = self.trace.as_ref() {
                trace.emit("ui_task_enter", None, None, json!({"task": "boot"}));
            }
        } else if has_title {
            self.frontend = Some(Frontend::Title {
                state: Box::new(TitleState::new(
                    false,
                    self.title_initial_selection(
                        self.ui
                            .as_ref()
                            .and_then(|pack| pack.title.as_ref())
                            .map_or(0, |title| title.items.len()),
                    ),
                )),
            });
            if let Some(trace) = self.trace.as_ref() {
                trace.emit("ui_task_enter", None, None, json!({"task": "title"}));
            }
        } else {
            self.frontend = None;
            self.start_game();
        }
    }

    fn new_vm(&self, resources: &Arc<Mutex<ResourceIndex>>) -> Result<Vm, LucaError> {
        let clock = SharedClock(Arc::clone(&self.clock));
        let tables = if let Some(current) = &self.vm {
            Arc::clone(&current.state().tables)
        } else {
            let index = resources.lock().unwrap_or_else(|err| err.into_inner());
            let mut tables = crate::vm::tables::ScriptTables::load(&index, &self.profile)?;
            if let Some(profile) = self.engine.as_ref().and_then(EngineProfile::behavior) {
                tables.scissor_first = profile.scissor_first;
                tables.mask_source_group = profile.mask_source_group;
                tables.motion_presets.clone_from(&profile.motion_presets);
                for (package,&hz) in &profile.frame_packages {
                    tables.strips.extend(index.animation_strips(package,hz));
                }
                if let Some(table)=&profile.motion_table {
                    tables.motion_programs.clone_from(&table.bound);
                }
            }
            if let Some(extension) = self.engine.as_ref()
                .and_then(EngineProfile::behavior).and_then(|profile|profile.extension)
            {
                tables.bind_extension(extension, &index.entry_bytes("_varname")?)?;
                if let Ok(encoded) = index.entry_bytes("_scr_label") {
                    tables.read_labels(&encoded)?;
                }
                extension.read_labels(&mut tables,&index,&self.profile)?;
            }
            if let Some(model) = &self.startup_model
                && !model.shared_banks.is_empty()
            {
                tables.add_shared_banks(&index.entry_bytes("_varnum")?, &model.shared_banks)?;
                tables.completion_counter.clone_from(&model.completion_counter);
                tables.live_skip = model.live_skip;
            }
            Arc::new(tables)
        };
        let mut state = State::with_seed(VM_SEED);
        state.bind_tables(tables);
        let mut vm = Vm::with_clock(state, clock);
        vm.set_host_blocking(true);
        vm.set_task_blocking(true);
        vm.set_profile(self.profile.clone());
        vm.set_trace_sink(self.trace.clone());
        let loader_resources = Arc::clone(resources);
        vm.set_loader(move |name: &str| {
            let index = loader_resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            index.script(name)
        });
        if !self.config.skip_movies {
            Self::bind_movie_loader(&mut vm, resources, self.config.language_tag());
        }
        let info_resources = Arc::clone(resources);
        vm.set_image_info(move |image: u16| {
            let index = info_resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let class = index.image_class(image);
            let anchor = resolved_image_anchor(&index, image, class.canvas);
            ImageInfo {
                role: if class.base.is_some() {
                    ImageRole::Overlay
                } else {
                    ImageRole::Base
                },
                canvas: class.canvas,
                anchor,
                default_base: None,
                base: class.base,
                second_base: class.second_base,
                layers: Some(class.layers),
            }
        });
        let slot_resources = Arc::clone(resources);
        vm.set_script_slot_resolver(move |name: &str| {
            let index = slot_resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            index.script_slot(name)
        });
        let meta_resources = Arc::clone(resources);
        vm.set_script_metadata_resolver(move |slot| {
            let index = meta_resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                native_save::script_build_time(&index, slot).unwrap_or(0),
                native_save::script_script_handle(&index, slot).unwrap_or(0),
            )
        });
        Ok(vm)
    }

    fn bind_movie_loader(vm:&mut Vm, resources:&Arc<Mutex<ResourceIndex>>, language:String) {
        let movie_resources = Arc::clone(resources);
        vm.set_movie_loader(move |name: &str| {
            let index = movie_resources.lock().unwrap_or_else(|p| p.into_inner());
            if !language.is_empty() && language != "ja" {
                match index.movie(&format!("{name}_{language}")) {
                    Err(LucaError::NotFound) => {}
                    result => return result,
                }
            }
            index.movie(name)
        });
    }

    /// Merge only the profile's shared banks. In particular, selecting a
    /// save slot or merely detecting one never marks any scene as complete.
    fn collect_progress(&mut self) {
        let Some(vm) = self.vm.as_ref() else { return };
        let store = match self.save_manager.as_mut() {
            Some(manager) => manager.store_mut(),
            None => &mut self.voice_fallback_store,
        };
        if let Some(read) = self.interface.reading.read_override.take() {
            store.replace_read_history(read);
            self.progress_dirty=true;
        }
        let pending = &mut self.interface.reading.pending_read;
        self.progress_dirty |=store.merge_choices(&self.interface.reading.choices);
        self.progress_dirty |= store.merge_unlocks(vm.state());
        if !pending.is_empty() {
            store.merge_read_messages(pending);
            self.progress_dirty = true;
        }
        for (id, value) in vm.state().ints() {
            if vm.state().tables.shared(id) {
                self.progress_dirty |= store.set_global(id, value);
            }
        }
    }

    fn persist_progress(&mut self) {
        self.collect_progress();
        if self.progress_dirty
            && let Some(manager) = &self.save_manager
            && manager.is_writable() && !manager.store_error
        {
            match manager.persist_store() {
                Ok(_) => self.progress_dirty = false,
                Err(_) => self.save_ui_errors = self.save_ui_errors.saturating_add(1),
            }
        }
    }

    fn activate_vm(&mut self, mut vm: Vm) {
        self.story_frame=None;
        self.question=None;
        self.panel_background=None;
        self.records=Default::default();
        self.ensure_save_manager();
        self.pending_mark_audio=false;
        self.interface.reset();
        let store = self.save_manager.as_mut()
            .map_or(&mut self.voice_fallback_store, |manager| manager.store_mut());
        if let Some(id)=self.engine.as_ref().and_then(EngineProfile::behavior)
            .filter(|p|p.compatibility_root.is_some()).and_then(|p|p.exe_sha256.as_deref())
        {
            store.select_read_edition(id);
        }
        for (&id, &value) in &store.progress().globals {
            if vm.state().tables.shared(id) {
                vm.state_mut().set_int(id, value);
            }
        }
        for &word in &store.progress().gallery_unlocked {
            if let Ok(id) = u16::try_from(word) { vm.state_mut().set_cg_flag(id); }
        }
        for &word in &store.progress().music_unlocked { vm.state_mut().set_bgm_flag(word); }
        for &word in &store.progress().gallery_locked { vm.state_mut().clear_cg_flag(word); }
        for &word in &store.progress().music_locked { vm.state_mut().clear_bgm_flag(word); }
        self.interface.reading.all_read=store.progress().all_messages_read;
        self.interface.reading.choices.extend(store.progress().selected_choices.iter().copied()
            .filter(|&(slot,tag,_)| tag>>14==1 && vm.state().tables.contains_tag(slot,tag)));
        vm.state_mut().trophies.extend(store.progress().trophies.iter().copied());
        for &(slot, tag) in &store.progress().read_messages {
            if tag < 0x4000 && vm.state().tables.contains_tag(slot, tag) {
                self.interface.reading.seen.insert(ReadKey::Declared(slot, tag));
            }
        }
        self.vm = Some(vm);
        self.script_done = false;
        self.outcomes = VmOutcomeCounts::default();
        self.render_stats = None;
        self.animated = Default::default();
        self.presentation = Default::default();
        self.date_eye = None;
        self.prologue_dialog = None;
        self.scenario_map = None;
        self.calendar = None;
        self.panel_task = None;
        self.stage = Default::default();
        self.stage_skip = false;
        if let Some(registry) = &mut self.task_registry {
            registry.reset();
        }
    }

    fn stage_snapshot(&self,now:u64)->Option<crate::ui::stage::StageSnapshot>{
        self.stage.snapshot(now,self.animated.positions(now),self.interface.subtitles.snapshot())
    }

    fn prepare_stage(&self,vm:&Vm,saved:Option<&crate::ui::stage::StageSnapshot>)->Result<crate::ui::stage::Stage,LucaError>{
        let Some(stamp)=saved else{return Ok(Default::default());};
        let index=self.resources.as_ref().ok_or(LucaError::NotFound)?
            .lock().unwrap_or_else(|err|err.into_inner());
        crate::ui::stage::Stage::restore(stamp,&index,self.engine.as_ref().and_then(EngineProfile::behavior),
            vm.state(),&self.config.language,|text|substitute_variables(text,vm.state(),&self.config.language))
    }

    fn install_stage(&mut self, mut stage:crate::ui::stage::Stage,saved:Option<&crate::ui::stage::StageSnapshot>){
        stage.rebase(self.clock.now_micros());
        self.stage=stage;
        if let Some(stamp)=saved {
            self.animated=crate::scene::animated::AnimatedLayers::resume(stamp.textures.clone());
            self.interface.subtitles.restore(stamp.subtitle.clone(),self.interface.font.as_ref(),self.config.screen.base_width);
        }
    }

    fn commit_load(&mut self, mut load: PreparedLoad) -> bool {
        // The history companion deliberately omits the current line. Load
        // it into the staged VM now so the first input after title-to-game
        // can open history or focus a choice without seeing a partial scene.
        let now = self.clock.now_micros();
        load.vm.scene_mut().resume_at(now);
        let prompt = if load.vm.at_prompt(false) || load.vm.at_prompt(true) {
            match load.vm.step(1) {
                Ok(step @ (StepOutcome::Message | StepOutcome::Select)) => Some(step),
                _ => {
                    self.reject_save_load();
                    return false;
                }
            }
        } else { None };
        if self.audio.is_started() || load.audio.is_some() {
            self.ensure_audio_config();
            if self.audio.send(AudioCommand::Restore(load.audio.take())).is_err() {
                self.reject_save_load();
                return false;
            }
        }
        self.collect_progress();
        self.se_slots = load.state.audio.as_ref()
            .map_or([None; AUDIO_SE_OBJECT_SLOTS], |audio|audio.channel_words());
        self.scene = load.vm.scene().clone();
        let seen = std::mem::take(&mut self.interface.reading.seen);
        self.cancel_controls();
        self.activate_vm(load.vm);
        self.install_stage(load.stage,load.state.stage.as_ref());
        if let Some(history) = load.history {
            history.apply(&mut self.interface, self.resources.as_deref());
        }
        self.interface.reading.seen.extend(seen.into_iter().filter(|key| matches!(key, ReadKey::Package(..))));
        if let Some(step) = prompt {
            self.outcomes.record(step);
            if let Some(vm) = self.vm.as_mut() {
                self.interface.consume(vm, now, self.resources.as_deref());
            }
            self.remember_prompt();
        }
        self.last_loaded_state = Some(load.state);
        self.save_ui_loaded = self.save_ui_loaded.saturating_add(1);
        self.save_ui_loaded_slot = Some(load.slot);
        self.save_ui_last_slot = Some(load.slot);
        self.save_ui_restored = self.save_ui_restored.saturating_add(1);
        true
    }

    /// Start the scenario-flow VM on this pump with the stored resources.
    fn start_game(&mut self) {
        self.start_game_at(None)
    }

    fn start_game_at(&mut self,entry:Option<(u16,i32)>) {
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
        if let Some(load) = self.pending_load.take() {
            if !self.commit_load(*load) {
                self.pending_boot=Some(boot);
                self.return_to_title();
            }
            return;
        }
        let mut vm = match self.new_vm(&resources) {
            Ok(vm) => vm,
            Err(error) => {
                self.outcomes.errors += 1;
                self.outcomes.last_error = Some(RuntimeFailure::classify(&error));
                self.pending_boot = Some(boot);
                self.script_done = true;
                return;
            }
        };
        let boot_slot = u32::try_from(boot.entry)
            .ok()
            .and_then(|entry| entry.checked_add(1))
            .unwrap_or(0);
        vm.begin_at(boot_slot, &boot.name, boot.script);
        if let Some((variable,value))=entry { vm.state_mut().set_int(variable,value); }
        self.activate_vm(vm);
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
            let fade = timing.fade_ticks;
            let entries = &pack.boot_logo.entries;
            if entries.is_empty() {
                timing.hold_ticks.saturating_add(fade).max(1)
            } else {
                entries
                    .iter()
                    .map(|entry| entry.hold_ticks.unwrap_or(timing.hold_ticks).saturating_add(fade))
                    .fold(0u32, u32::saturating_add)
                    .max(1)
            }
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
        if let Some(request) = self.vm.as_ref().and_then(|vm| vm.pending_task().cloned()) {
            let task_name = self
                .task_registry
                .as_ref()
                .and_then(|registry| registry.table().name(request.id))
                .map(str::to_owned);
            if let Some(model)=self.engine.as_ref().and_then(EngineProfile::behavior)
                .and_then(|p|p.records.as_ref()).filter(|r|Some(r.task.as_str())==task_name.as_deref())
                && let Some(vm)=self.vm.as_mut()
                && self.records.notify(model,vm.state_mut(),&request.payload(),self.clock.now_micros())
            {
                if let Err(error)=vm.finish_pending_task(None) {
                    self.outcomes.errors+=1;
                    self.outcomes.last_error=Some(RuntimeFailure::classify(&error));
                }
                return;
            }
            if let Some(display)=self.engine.as_ref().and_then(EngineProfile::behavior)
                .and_then(|p|p.display_tasks.get(task_name.as_deref()?))
                && let Some(vm)=self.vm.as_mut()
                && self.interface.subtitles.dispatch(display,&request.payload(),vm)
            {
                if let Err(error)=vm.finish_pending_task(None) {
                    self.outcomes.errors+=1;
                    self.outcomes.last_error=Some(RuntimeFailure::classify(&error));
                }
                return;
            }
            if let Some(program) = self.engine.as_ref().and_then(EngineProfile::behavior)
                .and_then(|p|p.presentations.get(task_name.as_deref()?))
                && let (Some(vm),Some(resources)) = (self.vm.as_mut(),self.resources.as_ref())
            {
                let now = self.clock.now_micros();
                let handled = if self.stage.blocking() {
                    if !self.stage.release(now, std::mem::take(&mut self.stage_skip)) {
                        return;
                    }
                    true
                } else {
                    let index = resources.lock().unwrap_or_else(|p|p.into_inner());
                    let state = vm.state();
                    let language=&self.config.language;
                    let context=crate::ui::stage::Context {
                        tracks:self.engine.as_ref().and_then(EngineProfile::behavior)
                            .and_then(|p|p.task_tracks.get(task_name.as_deref()?)),
                        index: &index, language, now, names: &state.tables.titles,
                    };
                    match self.stage.start(program, &request, context,
                        |text|substitute_variables(text, state, language))
                    {
                        Ok(value) => value,
                        Err(error) => {
                            self.outcomes.errors += 1;
                            self.outcomes.last_error = Some(RuntimeFailure::classify(&error));
                            false
                        }
                    }
                };
                if handled {
                    if !self.stage.blocking()
                        && let Err(error) = vm.finish_pending_task(None)
                    {
                        self.outcomes.errors += 1;
                        self.outcomes.last_error = Some(RuntimeFailure::classify(&error));
                    }
                    return;
                }
            }
            if let (Some(name), Some(vm)) = (task_name.as_deref(), self.vm.as_mut())
                && let Some(extension) = vm.state().tables.extension
                && extension.notify(vm.state_mut(), name, &request.payload())
            {
                if let Err(error) = vm.finish_pending_task(None) {
                    self.outcomes.errors += 1;
                    self.outcomes.last_error = Some(RuntimeFailure::classify(&error));
                }
                return;
            }
            if let (Some(profile), Some(name), Some(vm)) = (
                self.engine.as_ref().and_then(EngineProfile::behavior),
                task_name.as_deref(), self.vm.as_mut(),
            ) {
                if self.panel_task.is_none() {
                    match crate::ui::panel::Panel::open(profile, name, &request, vm.state()) {
                        Ok(mut panel) => {
                            if let (Some(next),Some(last))=(panel.as_mut(),self.panel_background.as_ref()) {
                                next.resume(last);
                            }
                            self.panel_task = panel;
                        }
                        Err(error) => {
                            self.outcomes.errors += 1;
                            self.outcomes.last_error = Some(RuntimeFailure::classify(&error));
                            self.script_done = true;
                            return;
                        }
                    }
                }
                if let Some(panel) = self.panel_task.as_ref() {
                    self.interface.reading.skip = false;
                    if let Some(result) = panel.finish(vm.state_mut()) {
                        let completed=if panel.dismiss() {vm.dismiss_task()} else {vm.finish_pending_task(result)};
                        self.panel_background=self.panel_task.take().filter(|panel|panel.retain());
                        if let Err(error) = completed {
                            self.outcomes.errors += 1;
                            self.outcomes.last_error = Some(RuntimeFailure::classify(&error));
                            self.script_done = true;
                        }
                    }
                    return;
                }
            }
            if let Some(model) = self.engine.as_ref().and_then(EngineProfile::behavior)
                .and_then(|profile| profile.calendars.get(task_name.as_deref()?))
                && let Some(resources) = self.resources.as_ref()
            {
                let index = resources.lock().unwrap_or_else(|e| e.into_inner());
                match crate::ui::calendar::Calendar::new(
                    &index, model, &request.payload(), self.clock.now_micros(),
                ) {
                    Ok(card) => self.calendar = Some(card),
                    Err(error) => {
                        self.outcomes.errors += 1;
                        self.outcomes.last_error = Some(RuntimeFailure::classify(&error));
                    }
                }
                if let Some(vm) = self.vm.as_mut() {
                    let _ = vm.finish_pending_task(None);
                }
                return;
            }
            if let Some(model) = self.engine.as_ref()
                .and_then(EngineProfile::behavior)
                .and_then(|profile| profile.scenario_map.as_ref())
                .filter(|model| task_name.as_deref() == Some(model.task.as_str()))
            {
                let result = if let Some(map) = &self.scenario_map {
                    let Some(value) = map.confirmed else { return };
                    self.scenario_map = None;
                    self.vm.as_mut().expect("pending task has a VM").finish_pending_task(Some(value))
                } else {
                    self.open_scenario_map(model, &request).map(|map| {
                        if let Some(trace) = &self.trace {
                            trace.emit("map_open", None, None, json!({
                                "task":request.id, "targets":map.targets()
                            }));
                        }
                        self.interface.reading.skip = false;
                        self.scenario_map = Some(map);
                    })
                };
                if let Err(error) = result {
                    self.outcomes.errors += 1;
                    self.outcomes.last_error = Some(RuntimeFailure::classify(&error));
                    self.script_done = true;
                }
                return;
            }
            if task_name
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case("DateEyeCatch"))
            {
                let raw = &request.arguments;
                let date_bytes = raw
                    .split(|byte| *byte == 0)
                    .next()
                    .unwrap_or(raw);
                let date = String::from_utf8_lossy(date_bytes).into_owned();
                self.date_eye = Some(DateEyeCatchState::new(date, self.date_card_model.clone()));
                // Original TASK is asynchronous: the card owns its opaque
                // background while the script continues to its short WAIT and
                // loads the following room underneath.
                if let Some(vm) = self.vm.as_mut() {
                    let _ = vm.finish_pending_task(None);
                }
                return;
            }
            let is_prologue = task_name
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case("PrologueDialog"));
            let prompt = self.engine.as_ref().and_then(EngineProfile::behavior)
                .and_then(|p| p.prompts.get(task_name.as_deref()?));
            if prompt.is_some() || (is_prologue && self.prologue_model.is_some()) {
                let output = prompt.and_then(|p| p.style.output).or_else(|| {
                    if is_prologue { self.startup_model.as_ref()?.prologue_result_var } else { None }
                });
                if self.prologue_dialog.is_none() {
                    self.prologue_dialog = Some(PrologueDialogState::new(
                        prompt.map(|m| Arc::new(m.clone())).or_else(|| self.prologue_model.clone()),
                    ));
                }
                if let Some(result) = self
                    .prologue_dialog
                    .as_ref()
                    .and_then(|dialog| dialog.confirmed)
                {
                    self.prologue_dialog = None;
                    if let Some(vm) = self.vm.as_mut() {
                        // Some dialogs declare their destination in the task
                        // record. Others use a profile-selected script global.
                        if let Some(var) = output {
                            vm.state_mut().set_int(var, result);
                        }
                        if let Err(error) = vm.finish_pending_task(Some(result)) {
                            self.outcomes.errors += 1;
                            self.outcomes.last_error = Some(RuntimeFailure::classify(&error));
                        }
                    }
                }
                return;
            }
        }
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
            vm.mark_missing_task(None);
            let _ = vm.finish_pending_task(None);
            return;
        };
        if let Err(error) = registry.poll_vm(vm) {
            outcomes.errors += 1;
            outcomes.last_error = Some(RuntimeFailure::classify(&error));
            outcomes.last_error_opcode = vm.trace().last().map(|step| step.opcode);
            let _ = vm.finish_pending_task(None);
        }
    }

    fn open_scenario_map(
        &self,
        model: &crate::profile_model::MapModel,
        request: &crate::task::TaskRequest,
    ) -> Result<ScenarioMap, LucaError> {
        let vm = self.vm.as_ref().ok_or(LucaError::NotFound)?;
        let (fields, rest) = request.arguments.split_at_checked(14)
            .ok_or_else(|| LucaError::Invalid("map task header is truncated".into()))?;
        let menu = u16::from_le_bytes([fields[2], fields[3]]);
        let (label, tail) = crate::vm::exec::decode_signed_label(rest)?;
        if !matches!(tail, [] | [0, 0]) {
            return Err(LucaError::Invalid("unexpected map task trailer".into()));
        }
        let date = substitute_variables(&label, vm.state(), "ja");
        let destinations = vm.task_destinations();
        let index = self.resources.as_ref().ok_or(LucaError::NotFound)?
            .lock().unwrap_or_else(|e| e.into_inner());
        let mut map=ScenarioMap::new(
            model, &index, vm.state(), &self.config.language, menu, &date, &destinations,
        )?;
        map.start(&index,self.clock.now_micros());
        Ok(map)
    }

    fn handle_scenario_map_input(&mut self, input: &QueuedInput) {
        let Some(map) = self.scenario_map.as_mut() else { return };
        if !input_active(input) { return; }
        let click = input.kind == abi::INPUT_POINTER_BUTTON
            && input.button == abi::BUTTON_PRIMARY && input.pressed && !input.repeat;
        if click || input.kind == abi::INPUT_POINTER_MOVE {
            if let Some(pos) = self.interface.base_pointer(input) {
                let screen = &self.config.screen;
                map.pointer(pos, [screen.base_width, screen.base_height], click);
            }
        } else if input.pressed {
            if ["ArrowUp", "ArrowLeft", "KeyW", "KeyA"].iter().any(|k| is_key(input, k)) {
                map.cycle(true);
            } else if ["ArrowDown", "ArrowRight", "KeyS", "KeyD"].iter().any(|k| is_key(input, k)) {
                map.cycle(false);
            } else if is_confirm_input(input) && !input.repeat {
                map.confirm();
            }
        }
    }

    fn handle_prologue_dialog_input(&mut self, input: &QueuedInput) {
        if !input_active(input) || input.repeat {
            return;
        }
        let Some(dialog) = self.prologue_dialog.as_mut() else {
            return;
        };
        let click = input.kind == abi::INPUT_POINTER_BUTTON && input.button == abi::BUTTON_PRIMARY && input.pressed;
        if click || input.kind == abi::INPUT_POINTER_MOVE {
            if let Some((x, y)) = self.interface.base_pointer(input)
                && let Some(index) = dialog.hit_in(x, y, &self.config.language,
                    [self.config.screen.base_width,self.config.screen.base_height])
            {
                if click {
                    dialog.activate(index);
                } else if dialog.confirmed.is_none() {
                    dialog.selection = Some(index);
                }
            }
            return;
        }
        if !input.pressed {return;}
        if is_key(input, "ArrowLeft") || is_key(input, "KeyA") || is_key(input, "ArrowUp") {
            dialog.select_previous();
        } else if is_key(input, "ArrowRight") || is_key(input, "KeyD") || is_key(input, "ArrowDown") {
            dialog.select_next();
        } else if is_confirm_input(input) {
            dialog.activate_selected();
        }
    }

    fn filter_inputs(&mut self, inputs: Vec<QueuedInput>) -> Vec<QueuedInput> {
        let mut accepted = Vec::with_capacity(inputs.len());
        let mut primary_pressed = false;
        let mut secondary_pressed = false;
        for input in inputs {
            if !input_active(&input) {
                // A lost focus packet still clears held keys and live drags, in order.
                accepted.push(QueuedInput {kind: abi::INPUT_WINDOW, pressed: false, ..input});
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
            if input.kind == abi::INPUT_POINTER_CANCEL
                || (input.kind == abi::INPUT_POINTER_BUTTON && !input.pressed) {
                match input.button {
                    abi::BUTTON_PRIMARY => primary_pressed = false,
                    abi::BUTTON_SECONDARY => secondary_pressed = false,
                    _ => {}
                }
            }
            accepted.push(input);
        }
        accepted
    }

    fn active_overlay(&self) -> Option<OverlaySurface> {
        if self.question.is_some() {
            Some(OverlaySurface::Question)
        } else if self.records.visible() {
            Some(OverlaySurface::Records)
        } else if self.language_list.is_some() {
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
            OverlaySurface::Records => self.records_input(input),
            OverlaySurface::Question => self.question_input(input, now_micros),
            OverlaySurface::Language => self.handle_language_list_input(input, now_micros),
            OverlaySurface::Manual => self.handle_manual_input(input),
            OverlaySurface::SystemMenu => self.handle_system_menu_input(input, now_micros),
            OverlaySurface::Music => self.handle_music_player_input(input),
            OverlaySurface::Voice => self.handle_voice_collection_input(input),
            OverlaySurface::Gallery => self.handle_gallery_input(input, now_micros),
            OverlaySurface::SaveLoad => self.handle_save_load_input(input, now_micros),
            OverlaySurface::Options => self.handle_options_input(input, now_micros),
        }
    }

    /// Sample the scene and publish a frame when the host clock reached the
    /// next 60 Hz tick. Paused or finished pumps hold their last frame.
    fn advance(&mut self, now_micros: u64) -> Result<(), NativeFailure> {
        if self.paused || self.finished || now_micros < frame_micros(self.next_tick) {
            return Ok(());
        }
        if self.audio.failed() {
            return Err(NativeFailure::new(abi::CORE_ERROR, "LUCA_AUDIO", "audio output worker stopped"));
        }
        if let Some((effects, voices)) = self.audio.playback() {
            for (index, slot) in self.se_slots.iter_mut().enumerate() {
                if effects & (1 << index) == 0 {
                    *slot = None;
                }
            }
            self.interface.voice.active = voices;
            if voices == 0 {
                self.interface.voice.current_id = None;
            }
        }
        self.sync_prompt_audio();
        let raw_inputs = std::mem::take(&mut self.inputs);
        let translated = self.translate_inputs(raw_inputs);
        let inputs = self.filter_inputs(translated);
        self.autosave_indicator.advance(now_micros);
        if self.frontend.is_some() {
            return self.advance_frontend(&inputs, now_micros);
        }
        for input in &inputs {
            if input.kind == abi::INPUT_WINDOW && !input_active(input) {
                self.interface.reading.held = 0;
                self.rewind=Default::default();
                self.interface.backlog.drag = None;
                continue;
            }
            if input.kind == abi::INPUT_POINTER_CANCEL {
                if input.button == abi::BUTTON_PRIMARY { self.interface.backlog.drag = None; }
                continue;
            }
            if input.kind == abi::INPUT_KEY && !input.pressed {
                self.rewind.release(input);
                self.interface.reading.set_held(input, false);
                continue;
            }
            if let Some(overlay) = self.active_overlay() {
                self.route_overlay_input(overlay, input, now_micros);
                continue;
            }
            if let Some(vm) = self.vm.as_mut().filter(|vm| vm.movie_wait()) {
                if input.pressed && !input.repeat && (is_confirm_input(input)
                    || is_key(input, "Escape")
                    || (input.kind == abi::INPUT_POINTER_BUTTON && input.button == abi::BUTTON_PRIMARY))
                {
                    vm.skip_movie().map_err(|_| state_failure("movie could not resume the script"))?;
                }
                continue;
            }
            if self.stage.blocking() {
                if input.pressed && !input.repeat && (is_confirm_input(input)
                    || is_key(input,"Escape")
                    || input.kind == abi::INPUT_POINTER_BUTTON && input.button == abi::BUTTON_PRIMARY)
                {
                    self.stage_skip = true;
                }
                continue;
            }
            if let Some(panel) = self.panel_task.as_mut()
                && let Some(command) = modal_command(&self.config, input, panel.reference())
            {
                panel.handle(command);
                continue;
            }
            if self.history_input(input, now_micros) { continue; }
            if self.script_shortcut(input, now_micros) { continue; }
            if self.system_menu_shortcut(input) {
                self.open_system_menu();
                continue;
            }
            if self.panel_task.is_some() { continue; }
            if self.scenario_map.is_some() {
                self.handle_scenario_map_input(input);
                continue;
            }
            if self.prologue_dialog.is_some() {
                self.handle_prologue_dialog_input(input);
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
        self.repeat_rewind(now_micros);
        if self.prologue_dialog.is_none()
            && !self.stage.blocking()
            && self.scenario_map.is_none()
            && self.panel_task.is_none()
            && self.save_load.is_none()
            && self.gallery.is_none()
            && self.voice_collection.is_none()
            && self.music_player.is_none()
            && self.system_menu.is_none()
            && self.language_list.is_none()
            && self.manual.is_none()
            && self.question.is_none()
            && !self.records.visible()
            && self.options.is_none()
        {
            self.interface.tick(self.vm.as_mut(), now_micros);
        }
        if self.vm.is_some() {
            if let Some(vm) = self.vm.as_mut() {
                vm.set_auto_skip_modes(self.interface.reading.auto, self.interface.reading.skipping());
                if let Some(id)=self.startup_model.as_ref().and_then(|m|m.live_voice){
                    vm.state_mut().set_int(id, i32::from(self.config.audio.voice != 0));
                }
                let _ = vm.scan_wait_current();
            }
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
                && self.question.is_none()
                && !self.records.visible()
                && self.options.is_none()
            {
                if self
                    .vm
                    .as_ref()
                    .is_some_and(|vm| vm.pending_task().is_some())
                {
                    self.poll_host_task();
                }
                let mut textfeed_wait = false;
                // Consecutive effect starts and stops belong to the same
                // script slice. A task left pending still gets one poll at
                // most per tick. Never renew the budget at a task boundary.
                let mut remaining=VM_BUDGET_PER_FRAME;
                while remaining!=0 && !self.script_done && self.active_overlay().is_none()
                    && self.interface.pending==PendingWait::None
                    && self.vm.as_ref().is_some_and(|vm|vm.pending_task().is_none())
                {
                    if let (Some(vm), Some(registry)) =
                        (self.vm.as_mut(), self.task_registry.as_ref())
                    {
                        vm.wait_scan_mut().active_tasks =
                            registry.active_ids().into_iter().collect();
                        vm.set_effect_channels(se_used_mask(&self.se_slots));
                    }
                    let result = self.vm.as_mut().map(|vm|{
                        let start=vm.trace().len();
                        let result=vm.step(remaining);
                        let used=vm.trace().len().saturating_sub(start).max(1);
                        remaining=remaining.saturating_sub(used);
                        result
                    });
                    if let Some(trace) = self.trace.as_ref() {
                        let fields = match &result {
                            Some(Ok(StepOutcome::Ended)) => json!({"outcome": "ended"}),
                            Some(Ok(StepOutcome::BudgetExhausted)) => {
                                json!({"outcome": "budget_exhausted"})
                            }
                            Some(Ok(StepOutcome::Waiting { until_micros })) => json!({
                                "outcome": "waiting",
                                "until_micros": until_micros,
                            }),
                            Some(Ok(StepOutcome::TextFeed)) => json!({"outcome": "text_feed"}),
                            Some(Ok(StepOutcome::Task { id })) => json!({
                                "outcome": "task",
                                "task_id": id,
                            }),
                            Some(Ok(StepOutcome::FastForwardStop { value })) => json!({
                                "outcome": "fast_forward_stop",
                                "value": value,
                            }),
                            Some(Ok(StepOutcome::Message)) => json!({"outcome": "message"}),
                            Some(Ok(StepOutcome::Select)) => json!({"outcome": "select"}),
                            Some(Err(error)) => json!({
                                "outcome": "error",
                                "error": RuntimeFailure::classify(error).as_str(),
                            }),
                            None => json!({"outcome": "none"}),
                        };
                        trace.emit("vm_state", None, None, vm_step_fields(fields, self.vm.as_ref()));
                    }
                    let task=matches!(&result,Some(Ok(StepOutcome::Task{..})));
                    // Deliver previous commands before the task can alter the
                    // scene or open a different input surface.
                    if let Some(vm)=self.vm.as_mut(){
                        self.interface.consume(vm,now_micros,self.resources.as_deref());
                    }
                    match result {
                        Some(Ok(StepOutcome::Ended)) => {
                            if let Some(vm)=self.vm.as_ref() && let Some(position)=vm.script_position() {
                                let mut sites:Vec<_>=vm.trace().iter().map(|r|(r.script_slot,r.pos)).collect();
                                sites.sort_unstable();
                                sites.dedup();
                                self.outcomes.terminal=Some(Terminal{
                                    slot:position.script_slot,
                                    offset:position.script_offset,
                                    instructions:vm.trace().len(),
                                    unimplemented:vm.unimplemented().values().sum(),
                                    unresolved:vm.unresolved_conditions(),
                                    reasons:vm.unrecorded_reasons().clone(),
                                    missing_voice:self.interface.voice.missing,
                                    media_failures:self.animated.failed.saturating_add(self.stage.failures),
                                    message_count:self.outcomes.message_suspensions,
                                    choice_count:self.outcomes.select_suspensions,
                                    movie_count:vm.events().iter().filter(|e|matches!(e.kind,EventKind::Movie(_))).count(),
                                    playback: vm.movie().playback.clone(),
                                    missing_textures: self.outcomes.missing_textures.clone(),
                                    surface_backdrops: self.outcomes.surface_backdrops.clone(),
                                    script_sites:sites.len(),
                                    sites:sites.into(),
                                })
                            }
                            self.script_done = true;
                            self.outcomes.record(StepOutcome::Ended);
                            self.persist_progress();
                            if self.startup_model.as_ref().is_some_and(|m| m.return_on_end)
                                && self.boot_template.is_some()
                                && self.ui.as_ref().and_then(|p|p.title.as_ref()).is_some()
                            {
                                self.return_to_title();
                                return self.advance_frontend(&[], now_micros);
                            }
                        }
                        Some(Ok(outcome)) => {
                            textfeed_wait = outcome == StepOutcome::TextFeed;
                            self.outcomes.record(outcome)
                        }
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
                    if !task {break;}
                    self.poll_host_task();
                    if self.interface.backlog.open { break; }
                }
                self.remember_prompt();
                if textfeed_wait {
                    if self.interface.window_idle() {
                        if let Some(vm) = self.vm.as_mut() {
                            let _ = vm.finish_textfeed();
                        }
                    } else {
                        self.interface.pending = PendingWait::TextFeed;
                    }
                }
            }
            if let Some(vm) = self.vm.as_mut() {
                if !vm.movie_wait() { let _ = vm.movie_mut().poll(); }
                vm.scene_mut().sample(now_micros);
            }
        } else {
            self.scene.sample(now_micros);
        }
        self.flush_audio();
        if let Some(mix) = self.vm.as_mut().and_then(|vm|vm.movie_mut().take_mix()) {
            self.ensure_audio_config();
            self.audio.play_movie(mix).map_err(|_| NativeFailure::new(
                abi::CORE_ERROR, "LUCA_MOVIE_AUDIO", "movie PCM could not be queued",
            ))?;
        }
        let (base_width, base_height) = (self.config.screen.base_width, self.config.screen.base_height);
        // Both movie decoders expand BGRA into opaque RGBA. At native
        // size an unobstructed fullscreen frame covers the whole scene,
        // so do not composite the same image once per layer and again
        // over the message window. Keep layer decoders and audio ticking.
        if let Some(vm) = self.vm.as_ref()
            && let Some(frame) = vm.movie().fullscreen()
            && (frame.width, frame.height) == (base_width, base_height)
            && self.stage.idle() && self.calendar.is_none() && self.date_eye.is_none()
            && self.panel_task.is_none() && self.prologue_dialog.is_none()
            && self.scenario_map.is_none() && self.active_overlay().is_none()
            && !self.records.notifying()
        {
            if let Some(resources) = self.resources.as_deref() {
                let index = resources.lock().unwrap_or_else(|p| p.into_inner());
                self.animated.update(vm.scene(), &index, now_micros);
            }
            self.render_stats = Some(RenderStats { layers: 1, drawn: 1, missing: 0 });
            if self.config.screen.frame_size() == (frame.width, frame.height) {
                return self.publish_image(Arc::clone(frame), now_micros);
            }
            let held = HeldSource {
                source: Arc::downgrade(frame),
                kind: HeldPicture::ScaledMovie,
                base: (base_width, base_height),
            };
            let frame = Arc::clone(frame);
            if self.reuse_picture(&held, now_micros) {
                return Ok(());
            }
            self.publish(Canvas {
                width: frame.width,
                height: frame.height,
                pixels: frame.pixels.clone(),
            }, now_micros)?;
            if let Some(last) = &mut self.published {
                last.held = Some(held);
            }
            return Ok(());
        }
        let rendered = match (self.vm.as_ref(), self.resources.as_deref()) {
            (Some(vm), Some(resources)) => {
                let index = resources.lock().unwrap_or_else(|p| p.into_inner());
                self.animated.update(vm.scene(), &index, now_micros);
                let textures = SceneTextures {
                    resources: &index,
                    animated: &self.animated,
                    movie: vm.movie(),
                    backdrops: self.engine.as_ref().and_then(EngineProfile::behavior)
                        .map(|profile| &profile.surface_backdrops),
                    missing: std::cell::RefCell::new(&mut self.outcomes.missing_textures),
                    used_backdrops: std::cell::RefCell::new(&mut self.outcomes.surface_backdrops),
                };
                self.presentation.render(
                    vm.scene(), [base_width, base_height], &textures,
                    self.animated.presented, now_micros, vm.movie().player().is_some(),
                )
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
        if let Some(resources) = self.resources.as_ref() {
            let index = resources.lock().unwrap_or_else(|p|p.into_inner());
            if let Some(vm)=&self.vm {vm.scene().ambient.draw(&mut canvas,&index);}
            self.stage.draw(&mut canvas, &index, self.interface.font.as_ref(), now_micros);
        }
        // A modal destination or a new interactive message takes ownership
        // of the screen. Never obscure a live prompt behind the transition.
        if self.calendar.as_mut().is_some_and(|card| {
            self.interface.pending != PendingWait::None || self.scenario_map.is_some() || self.panel_task.is_some()
                || self.prologue_dialog.is_some() || !card.draw(&mut canvas, now_micros)
        }) {
            self.calendar = None;
        }
        if let Some(panel)=self.panel_background.as_ref().filter(|_|self.panel_task.is_none())
            && let Some(resources)=self.resources.as_ref()
        {
            let index=resources.lock().unwrap_or_else(|e|e.into_inner());
            panel.draw(&mut crate::ui::modal::Surface{
                canvas:&mut canvas,index:&index,language:&self.config.language,reference:panel.reference(),
            },self.interface.font.as_ref());
        }
        self.interface.render(&mut canvas);
        if let Some(frame) = self.vm.as_ref().and_then(|vm|vm.movie().fullscreen()) {
            let (w,h) = (canvas.width,canvas.height);
            crate::ui::draw_image(&mut canvas,frame,0,0,frame.width,frame.height,0,0,w,h,1.0);
        }
        if let Some(panel) = self.panel_task.as_ref()
            && let Some(resources) = self.resources.as_deref()
        {
            let index = resources.lock().unwrap_or_else(|p| p.into_inner());
            panel.draw(&mut crate::ui::modal::Surface {
                canvas: &mut canvas, index: &index, language: &self.config.language,
                reference: panel.reference(),
            }, self.interface.font.as_ref());
        }
        if let Some(map) = self.scenario_map.as_mut()
            && let Some(resources) = self.resources.as_deref()
        {
            let index = resources.lock().unwrap_or_else(|p| p.into_inner());
            map.language(&index, &self.config.language);
            if let Err(error)=map.draw(&mut canvas,now_micros){
                self.outcomes.errors+=1;
                self.outcomes.last_error=Some(RuntimeFailure::classify(&error));
            }
        }
        if let Some(dialog) = self.prologue_dialog.as_ref()
            && let Some(resources) = self.resources.as_deref()
        {
            let index = resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            dialog.draw(&mut canvas, &index, &self.config.language);
        }
        if let Some(state) = self.date_eye.as_mut()
            && let Some(resources) = self.resources.as_deref()
        {
            let index = resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !state.draw(&mut canvas, &index, now_micros) {
                self.date_eye = None;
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
        if let (Some(model),Some(vm),Some(resources))=(
            self.engine.as_ref().and_then(EngineProfile::behavior).and_then(|p|p.records.as_ref()),
            self.vm.as_ref(),self.resources.as_ref()
        ){
            let index=resources.lock().unwrap_or_else(|p|p.into_inner());
            self.records.draw(model,vm.state(),&mut crate::ui::modal::Surface{
                canvas:&mut canvas,index:&index,language:&self.config.language,reference:[1920,1080]
            },self.interface.font.as_ref(),now_micros);
        }
        self.render_save_load_overlay(&mut canvas, now_micros);
        self.render_gallery_overlay(&mut canvas, now_micros);
        self.render_voice_collection_overlay(&mut canvas);
        self.render_music_overlay(&mut canvas);
        self.render_system_menu_overlay(&mut canvas, now_micros);
        self.render_manual_overlay(&mut canvas);
        self.render_language_list_overlay(&mut canvas);
        self.draw_question(&mut canvas);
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
                        index.audio_bytes_for(word, AudioWordKind::Music)
                    };
                    if let Some(bytes) = bytes {
                        let shared = Arc::new(bytes);
                        let loop_point = if looping {
                            voice_music::loop_point_for_track(&shared)
                        } else {
                            crate::audio::embedded_loop(&shared)
                        };
                        let _ = self.audio.play_bgm(SourceFactory::indexed(word,shared),loop_point,fade_frames);
                    }
                }
                AudioIntent::BgmStop { fade_frames } => {
                    let _ = self.audio.stop_bgm(fade_frames);
                }
                AudioIntent::FadeSe { channel, frames } => {
                    match decode_se_channel(channel) {
                        SeChannel::Fixed(channel) => {
                            let channel = usize::from(channel);
                            let _ = self.audio.send(AudioCommand::FadeEffect { channel, frames });
                            if frames == 0 {
                                self.se_slots[channel] = None;
                            }
                        }
                        SeChannel::Auto => {
                            let _ = self.audio.send(AudioCommand::FadeAllEffects {frames});
                            if frames == 0 {self.se_slots.fill(None);}
                        }
                        SeChannel::Invalid(_) => {}
                    }
                }
                AudioIntent::Se { channel, word, looping, gain, frames } => {
                    if word == 0 {
                        continue;
                    }
                    let Some(channel) = resolve_se_channel(channel, &self.se_slots) else {
                        continue;
                    };
                    let bytes = {
                        let index = resources
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        index.audio_bytes_for(word, AudioWordKind::Se)
                    };
                    if let Some(bytes) = bytes {
                        let bytes = Arc::new(bytes);
                        let region = if looping { voice_music::loop_point_for_track(&bytes) } else { None };
                        let command = AudioCommand::Effect {
                            channel, region, frames,
                            source: SourceFactory::indexed(word,bytes),
                            volume: crate::audio::mixer::half_float(gain),
                        };
                        if self.audio.send(command).is_ok() {
                            self.se_slots[channel] = Some(word);
                        }
                    }
                }
                AudioIntent::Voice { voice_id } => {
                    let bytes = {
                        let index = resources
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        index.audio_bytes_for(u32::from(voice_id), AudioWordKind::Voice)
                    };
                    if let Some(bytes) = bytes {
                        if self.audio.play_voice(SourceFactory::bytes(Arc::new(bytes))).is_err() {
                            missing_voice.push(voice_id);
                        }
                    } else {
                        missing_voice.push(voice_id);
                    }
                }
                AudioIntent::VoiceStop => {
                    let _ = self.audio.stop_voice();
                }
                AudioIntent::SeStop(stop) => {
                    match se_stop_channels(&stop, &self.se_slots) {
                        None => {
                            let _ = self.audio.stop_all_se();
                            self.se_slots = [None; AUDIO_SE_OBJECT_SLOTS];
                        }
                        Some(channels) => {
                            for channel in channels {
                                let _ = self.audio.stop_se_object(channel);
                                if let Some(slot) = self.se_slots.get_mut(channel) {
                                    *slot = None;
                                }
                            }
                        }
                    }
                }
                AudioIntent::StopAllSe => {
                    let _ = self.audio.stop_all_se();
                    self.se_slots = [None; AUDIO_SE_OBJECT_SLOTS];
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
            index.audio_bytes_for(word.word, word.kind)
        };
        let Some(bytes) = bytes else {
            return;
        };
        let bytes = Arc::new(bytes);
        let loop_point = voice_music::loop_point_for_track(&bytes);
        if self
            .audio
            .play_bgm_bytes(bytes, loop_point, 0)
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
        if self.config.skip_movies {return;}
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
            index.movie(&movie.name)
        };
        #[cfg(target_os = "emscripten")]
        let opened = source.and_then(|source| TitleMoviePlayer::open(&source));
        #[cfg(not(target_os = "emscripten"))]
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

    fn refresh_title(&mut self,keep_extra:bool){
        if !self.engine.as_ref().and_then(EngineProfile::behavior)
            .and_then(|p|p.title_assets.as_ref()).is_some_and(|a|a.pages.is_some()){return}
        self.ensure_save_manager();
        let Some(pages)=self.engine.as_ref().and_then(EngineProfile::behavior)
            .and_then(|p|p.title_assets.as_ref()).and_then(|m|m.pages.as_ref()) else{return};
        let (Some(start),Some(title))=(&self.startup_model,self.ui.as_mut().and_then(|u|u.title.as_mut())) else{return};
        let store=self.save_manager.as_ref().map_or(&self.voice_fallback_store,|manager|manager.store());
        let Some(rule)=pages.choose(start,&store.progress().globals) else{return};
        if ui::title::pages::bind(title,pages,rule,keep_extra).is_none(){
            self.title_unrouted=self.title_unrouted.saturating_add(1);
        }
        if let Some(Frontend::Title{state})=&mut self.frontend
            && state.selection.is_some_and(|v|v>=title.items.len()){
            state.selection=Some(0);
        }
    }

    fn open_title_records(&mut self){
        self.ensure_save_manager();
        let (Some(resources),Some(model))=(&self.resources,self.engine.as_ref()
            .and_then(EngineProfile::behavior).and_then(|p|p.records.as_ref()))else{return};
        let store=self.save_manager.as_ref().map_or(&self.voice_fallback_store,|manager|manager.store());
        let index=resources.lock().unwrap_or_else(|e|e.into_inner());
        if self.records.open_progress(model,&index,&store.progress().globals).is_err(){
            self.title_unrouted=self.title_unrouted.saturating_add(1);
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
    ) -> TitleMenuAction {
        let action = routes
            .get(index)
            .cloned()
            .unwrap_or(TitleMenuAction::Unmapped);
        match &action {
            TitleMenuAction::Start|TitleMenuAction::Scenario{..} => {
                if state.transition_to_game.is_none() {
                    state.entry=match &action{
                        TitleMenuAction::Scenario{variable,value}=>Some((*variable,*value)),
                        _=>None
                    };
                    state.transition_to_game = Some(now_micros);
                }
            }
            TitleMenuAction::Task(task) => {
                *route_event = Some(task.clone());
                *pending_task = Some(task.clone());
            }
            TitleMenuAction::Unmapped => {
                *route_event = Some(format!("unmapped:{index}"));
                *unrouted = true;
            }
        }
        action
    }

    fn emit_title_action_trace(
        trace: Option<&TraceSink>,
        index: usize,
        action: &TitleMenuAction,
    ) {
        let Some(trace) = trace else {
            return;
        };
        let fields = match action {
            TitleMenuAction::Scenario{variable,value}=>json!({
                "surface":"title","selection":index,"route":"scenario","variable":variable,"value":value
            }),
            TitleMenuAction::Start => json!({
                "surface": "title",
                "selection": index,
                "route": "start",
            }),
            TitleMenuAction::Task(task) => json!({
                "surface": "title",
                "selection": index,
                "route": "task",
                "route_len": task.len(),
                "route_hash": native_save::fnv1a64(task.as_bytes()),
            }),
            TitleMenuAction::Unmapped => json!({
                "surface": "title",
                "selection": index,
                "route": "unmapped",
            }),
        };
        trace.emit("ui_action", None, None, fields);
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
        let label = match outcome {
            OptionsOutcome::Unchanged => "unchanged",
            OptionsOutcome::Changed => "changed",
            OptionsOutcome::Applied => "applied",
            OptionsOutcome::Cancelled => "cancelled",
        };
        if label != "unchanged"
            && let Some(trace) = self.trace.as_ref()
        {
            trace.emit(
                "ui_action",
                None,
                None,
                json!({"surface": "options", "outcome": label}),
            );
        }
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

    fn handle_options_input(&mut self, input: &QueuedInput, now_micros: u64) {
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
                let fx = f64::from(x);
                let fy = f64::from(y);
                let target = layout
                    .hit_tab(fx, fy)
                    .map(|index| 0x10_0000 + index as u32)
                    .or_else(|| {
                        layout
                            .hit_row(fx, fy)
                            .map(|index| 0x20_0000 + index as u32)
                    })
                    .or_else(|| {
                        layout
                            .hit_action(fx, fy)
                            .map(|index| 0x30_0000 + index as u32)
                    });
                if let Some(target) = target
                    && !selector_pointer_dispatch(
                        &mut self.interface.selector_gate,
                        SELECTOR_SURFACE_OPTIONS,
                        target,
                        now_micros,
                    )
                {
                    return;
                }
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

    /// Called only on acceptance. The ordinary host path persists changes in
    /// core progress. Embedders can explicitly provide native export targets.
    fn persist_configuration(&mut self) {
        self.ensure_save_manager();
        let prefs=self.config.preferences();
        let store=self.save_manager.as_mut().map_or(&mut self.voice_fallback_store,|m|m.store_mut());
        self.progress_dirty |= store.set_preferences(prefs);
        self.persist_progress();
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
            let wrote_core = matches!(
                document.write_core_settings(&self.config),
                Ok(true)
            );
            let wrote_native = self
                .engine
                .as_ref()
                .and_then(|engine| engine.native_save_variant())
                .is_some_and(|variant| {
                    let fullscreen = self.config.options.window_mode == "fullscreen";
                    matches!(
                        document.write_native_screen_mode(variant, fullscreen),
                        Ok(true)
                    )
                });
            if !wrote_core && !wrote_native {
                continue;
            }
            let Ok(written) = document.serialize() else {
                continue;
            };
            let _ = std::fs::write(target, written);
        }
    }

    /// Apply a changed configuration to the live session: font, text speed,
    /// audio volumes, window layout and language take effect immediately.
    fn apply_live_config(&mut self, mut new_config: GlobalConfig) {
        let old = self.config.clone();
        new_config.font_fallback=old.font_fallback;
        new_config.skip_movies=old.skip_movies;
        let language_changed = old.language != new_config.language
            || old.catalog != new_config.catalog
            || old.screen.base_width != new_config.screen.base_width
            || old.screen.base_height != new_config.screen.base_height;
        let font_changed = language_changed
            || old.font_family != new_config.font_family
            || old.options.font_style != new_config.options.font_style
            || old.text.font_size != new_config.text.font_size
            || old.text.font_fraction != new_config.text.font_fraction;
        if old.reading!=new_config.reading || old.options.fast_forward_speed!=new_config.options.fast_forward_speed {
            self.interface.reading.auto_ready_at=None;
            self.interface.reading.skip_ready_at=None;
        }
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
                let extra=self.ui.as_ref().and_then(|u|u.title.as_ref())
                    .and_then(|title|title.alternate.as_ref()).is_some_and(|f|f.extra());
                self.ui = Some(ui);
                self.refresh_title(extra);
            } else if font_changed {
                self.interface.font = font;
            }
        } else if font_changed {
            self.interface.font = None;
        }
        self.interface.refresh_window_layout();
        if (font_changed || language_changed) && let Some(vm) = &self.vm {
            self.interface.reload_choice_text(vm.state());
        }
        self.interface.refresh_select_layout();
        if font_changed || language_changed {
            if let (Some(view), Some(font), Some(resources)) = (
                self.interface.message.as_ref(), self.interface.font.as_mut(), self.resources.as_ref(),
            ) {
                let raw=select_slot_text(&view.texts,&self.config.language);
                if raw.contains("$S") {
                    let index=resources.lock().unwrap_or_else(|e|e.into_inner());
                    font.prepare_inline(raw,&index,&self.config.language);
                }
            }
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
                .set_micros_per_character(new_config.text_delay());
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
        {
            return false;
        }
        match input.kind {
            abi::INPUT_POINTER_BUTTON => match input.button {
                abi::BUTTON_SECONDARY => self.config.options.mouse_system_menu == "right_click",
                abi::BUTTON_MIDDLE => self.config.options.mouse_wheel_button == "system_menu",
                _ => false,
            },
            abi::INPUT_KEY => {
                let key = if input.physical_key.is_empty() {
                    input.logical_key.as_str()
                } else {
                    input.physical_key.as_str()
                };
                matches!(key, "Escape" | "Backquote" | "KeyW")
            }
            _ => false,
        }
    }

    fn open_system_menu(&mut self) {
        if self.system_menu.is_some() {
            return;
        }
        self.interface.reading.held = 0;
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
        if let Some(trace) = self.trace.as_ref() {
            trace.emit(
                "ui_action",
                None,
                None,
                json!({"surface": "system_menu", "action": label}),
            );
        }
        self.system_menu_routes = self.system_menu_routes.saturating_add(1);
        self.system_menu_last_action = Some(label);
        *self.system_menu_actions.entry(label).or_insert(0) += 1;
    }

    fn handle_system_menu_input(&mut self, input: &QueuedInput, now_micros: u64) {
        if !input.pressed || input.repeat {
            return;
        }
        if input.kind == abi::INPUT_POINTER_BUTTON
            && input.button == abi::BUTTON_PRIMARY
            && let Some((x, y)) = self.interface.base_pointer_u32(input)
        {
            let target = self.system_menu.as_ref().and_then(|state| {
                system_menu_pointer_target(
                    state,
                    &self.system_menu_plan,
                    &self.config,
                    x,
                    y,
                )
            });
            if let Some(target) = target
                && !selector_pointer_dispatch(
                    &mut self.interface.selector_gate,
                    SELECTOR_SURFACE_SYSTEM_MENU,
                    target,
                    now_micros,
                )
            {
                return;
            }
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
        let label = outcome.label();
        if label != "unchanged"
            && let Some(trace) = self.trace.as_ref()
        {
            trace.emit(
                "ui_action",
                None,
                None,
                json!({"surface": "system_menu", "outcome": label}),
            );
        }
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
            SystemMenuAction::Records=>{
                self.close_system_menu();
                self.records.open();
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

    fn handle_language_list_input(&mut self, input: &QueuedInput, now_micros: u64) {
        if !input.pressed || input.repeat {
            return;
        }
        if input.kind == abi::INPUT_POINTER_BUTTON
            && input.button == abi::BUTTON_PRIMARY
            && let Some((x, y)) = self.interface.base_pointer_u32(input)
        {
            let fx = f64::from(x);
            let fy = f64::from(y);
            let target = self.language_list.as_ref().and_then(|state| {
                if state.confirm.is_some() {
                    let layout = confirm_layout(&self.config);
                    if layout.yes.contains(fx, fy) {
                        Some(0x10_0000)
                    } else if layout.no.contains(fx, fy) {
                        Some(0x10_0001)
                    } else {
                        None
                    }
                } else {
                    let layout = language_list_layout(
                        &self.config,
                        self.system_menu_plan.language_options.len(),
                    );
                    layout
                        .rows
                        .iter()
                        .position(|rect| rect.contains(fx, fy))
                        .map(|index| index as u32)
                }
            });
            if let Some(target) = target
                && !selector_pointer_dispatch(
                    &mut self.interface.selector_gate,
                    SELECTOR_SURFACE_LANGUAGE,
                    target,
                    now_micros,
                )
            {
                return;
            }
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
        if let Some(trace) = self.trace.as_ref() {
            trace.emit(
                "ui_action",
                None,
                None,
                json!({
                    "surface": "language",
                    "outcome": "switched",
                    "language_len": code.len(),
                    "language_hash": native_save::fnv1a64(code.as_bytes()),
                }),
            );
        }
        let mut new_config = self.config.clone();
        new_config.language = code;
        if !self.config.skip_movies
            && let (Some(vm), Some(resources)) = (self.vm.as_mut(), self.resources.as_ref()) {
            Self::bind_movie_loader(vm,resources,new_config.language_tag());
        }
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
        if !input_active(input) || input.repeat {return;}
        let pages = self.system_menu_plan.manual_names.len();
        let Some(manual) = self.manual.as_mut() else {return;};
        if input.kind == abi::INPUT_POINTER_MOVE || is_primary_click(input) {
            let Some((x,y))=pointer_to_base(&self.config,input) else {
                manual.hover=None;
                return;
            };
            let [width,height]=[self.config.screen.base_width,self.config.screen.base_height];
            manual.hover=self.resources.as_ref().and_then(|resources| {
                let index=resources.lock().unwrap_or_else(|e|e.into_inner());
                self.system_menu_plan.book.hit(&index,manual.page,[width,height],x,y)
            });
            if !is_primary_click(input) || pages==0 { return; }
            manual.page=manual.hover.unwrap_or_else(|| {
                if x<f64::from(width)*0.5 {(manual.page+pages-1)%pages}
                else {(manual.page+1)%pages}
            });
        } else if input.pressed &&
            (matches!(input.physical_key.as_str(),"Escape"|"Backspace"|"KeyX"|"KeyH")
            || (input.kind==abi::INPUT_POINTER_BUTTON && input.button==abi::BUTTON_SECONDARY))
        {
            manual.closes=manual.closes.saturating_add(1);
            self.manual=None;
            return;
        } else if pages>0 && (input.pressed && input.kind==abi::INPUT_KEY || input.kind==abi::INPUT_WHEEL) {
            let key=input.physical_key.as_str();
            if matches!(key,"ArrowDown"|"ArrowRight"|"PageDown"|"Enter"|"NumpadEnter"|"Space")
                || input.kind==abi::INPUT_WHEEL && input.y<0.0 {
                manual.page=(manual.page+1)%pages;
            } else if matches!(key,"ArrowUp"|"ArrowLeft"|"PageUp")
                || input.kind==abi::INPUT_WHEEL && input.y>0.0 {
                manual.page=(manual.page+pages-1)%pages;
            } else {return;}
        } else {return;}
        manual.moves=manual.moves.saturating_add(1);
        manual.hover=None;
    }

    fn return_to_title(&mut self) {
        self.persist_progress();
        self.story_frame=None;
        self.panel_background=None;
        self.records=Default::default();
        self.question=None;
        self.cancel_controls();
        self.scenario_map = None;
        self.calendar = None;
        self.panel_task = None;
        self.stage = Default::default();
        self.stage_skip = false;
        self.date_eye = None;
        self.prologue_dialog = None;
        self.animated = Default::default();
        self.presentation = Default::default();
        if self.audio.is_started() {
            let _ = self.audio.stop_bgm(0);
            let _ = self.audio.stop_voice();
            let _ = self.audio.stop_all_se();
        }
        self.se_slots = [None; AUDIO_SE_OBJECT_SLOTS];
        self.title_audio_source = None;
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
        self.pending_mark_audio=false;
        self.interface.reset();
        self.title_pending_task = None;
        self.title_transition = None;
        self.title_menu_action = None;
        if let Some(boot) = self.boot_template.clone() {
            self.pending_boot = Some(boot);
        }
        self.refresh_title(false);
        let has_title = self
            .ui
            .as_ref()
            .and_then(|pack| pack.title.as_ref())
            .is_some_and(|title| !title.items.is_empty() || title.background.is_some());
        if has_title {
            self.frontend = Some(Frontend::Title {
                state: Box::new(TitleState::new(
                    true,
                    self.title_initial_selection(
                        self.ui
                            .as_ref()
                            .and_then(|pack| pack.title.as_ref())
                            .map_or(0, |title| title.items.len()),
                    ),
                )),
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
            let generic=kind.prompt();
            let prompt=if matches!(kind,SystemMenuConfirmKind::BackToTitle) {
                self.label("title").unwrap_or(&generic)
            }else{&generic};
            SystemMenuPlan::draw_labeled_confirm(
                canvas,
                &self.config,
                prompt,
                state.confirm_yes,
                self.interface.font.as_ref(),
                self.answers(),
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
        if let (Some(manual),Some(resources)) = (self.manual,self.resources.as_ref()) {
            let index=resources.lock().unwrap_or_else(|p|p.into_inner());
            self.system_menu_plan.book.draw(&index,canvas,manual.page,manual.hover);
        }
    }

    fn title_initial_selection(&self, item_count: usize) -> Option<usize> {
        let preferred = self.config.layout.title_initial_selection?;
        (item_count > 0).then(|| preferred.min(item_count - 1))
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
        // Shared progress and slot companions live for the game session.
        // Dropping this on a panel close sent later updates to the fallback store.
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
        if let Some(frame)=&self.story_frame {
            return Canvas {
                width:frame.width,height:frame.height,pixels:frame.pixels.clone(),
            };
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
        self.collect_progress();
        let mut trace_fields = json!({
            "event": "ui_save_slot",
            "slot": slot,
            "overwrite": overwrite_confirmed,
            "autosave": autosave,
            "ok": false,
        });
        let state = self
            .vm
            .as_ref()
            .map(|vm| vm.state().clone())
            .unwrap_or_default();
        let mut scene = self
            .vm
            .as_ref()
            .map(|vm| vm.scene().clone())
            .unwrap_or_default();
        self.presentation.prepare_save(&mut scene);
        let thumbnail = self.capture_save_thumbnail();
        let (script_position, script_name, script_frames) = match self.vm.as_ref() {
            Some(vm) => (
                vm.script_position(),
                vm.script_name(),
                Some(vm.return_stack()),
            ),
            None => (None, None, None),
        };
        if script_frames.as_ref().is_some_and(|frames| frames.len()>8 ||
            frames.iter().any(|frame| frame.slot==0 || u16::try_from(frame.slot).is_err()))
        {
            self.save_ui_errors = self.save_ui_errors.saturating_add(1);
            if let Some(trace)=self.trace.as_ref() {
                trace_fields["reason"]=json!("native_return_stack_not_representable");
                trace.emit("save_event",None,None,trace_fields);
            }
            return;
        }
        let script_depth = script_frames.as_ref().map(|frames| frames.len() as u16);
        let script_frames = script_frames.map(|frames| {
            let resources = self
                .resources
                .as_ref()
                .map(|resources| {
                    resources
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                });
            frames
                .into_iter()
                .map(|frame| {
                    let build_time = resources
                        .as_deref()
                        .and_then(|index| native_save::script_build_time(index, frame.slot))
                        .unwrap_or(frame.build_time);
                    let handle = resources
                        .as_deref()
                        .and_then(|index| native_save::script_script_handle(index, frame.slot))
                        .unwrap_or(frame.handle);
                    NativeBodyFrame {
                        slot: frame.slot as u16,
                        aux: frame.aux,
                        offset: frame.return_offset,
                        build_time,
                        handle,
                    }
                })
                .collect()
        });
        let (script_build_count, script_build_time, script_var_counts, script_handle) =
            script_position
                .and_then(|position| {
                    let resources = self.resources.as_ref()?;
                    let index = resources
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    Some((
                        native_save::script_build_count(&index, position.script_slot),
                        native_save::script_build_time(&index, position.script_slot),
                        native_save::script_var_counts(&index),
                        native_save::script_script_handle(&index, position.script_slot),
                    ))
                })
                .unwrap_or((None, None, None, None));
        let title = self.native_save_title();
        let trailer = self
            .save_trailer_override
            .unwrap_or_else(crate::save::native::system_time_trailer);
        let history = match self.interface.encode_history(self.vm.as_ref()) {
            Ok(data) => data,
            Err(_) => {
                self.save_ui_errors = self.save_ui_errors.saturating_add(1);
                if let Some(trace)=self.trace.as_ref(){
                    trace.emit("save_event",None,None,json!({"event":"history_encode_failed","slot":slot}));
                }
                return;
            }
        };
        let continuation=match (self.engine.as_ref().and_then(EngineProfile::behavior),
            self.vm.as_ref(),self.resources.as_ref()) {
            (Some(profile),Some(vm),Some(index))=>{
                let index=index.lock().unwrap_or_else(|e|e.into_inner());
                crate::save::continuation::Continuation::capture(vm,&index,profile)
            }
            _=>None,
        };
        let stage=self.stage_snapshot(now_micros);
        let result = match self.save_manager.as_mut() {
            Some(manager) => manager.save_slot_at(
                slot,
                &state,
                &scene,
                thumbnail,
                crate::save::manager::SaveSlotContext {
                    stage,
                    continuation,
                    history,
                    audio: self.audio.snapshot(),
                    script_position,
                    script_name,
                    script_build_count,
                    script_build_time,
                    script_handle,
                    script_var_counts,
                    script_depth,
                    script_frames,
                    confirmed_overwrite: overwrite_confirmed,
                    backup: true,
                    title,
                    trailer: Some(trailer),
                },
            ),
            None => {
                self.save_ui_errors = self.save_ui_errors.saturating_add(1);
                if let Some(trace) = self.trace.as_ref() {
                    trace.emit("save_event", None, None, trace_fields);
                }
                return;
            }
        };
        if let Some(trace) = self.trace.as_ref() {
            if let Some(object) = trace_fields.as_object_mut() {
                object.insert("ok".to_string(), json!(result.is_ok()));
                if let Ok(outcome) = &result {
                    object.insert("mode".to_string(), json!(outcome.mode.label()));
                }
            }
            trace.emit("save_event", None, None, trace_fields);
        }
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

    fn native_script_frames(&self, body: &NativeBodyState) -> Option<Vec<VmScriptFrame>> {
        let depth = usize::from(body.script_array_index);
        if depth == 0 {
            return Some(Vec::new());
        }
        if depth > body.script_frames.len() {
            return None;
        }
        let resources = self.resources.as_ref()?;
        let index = resources
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut frames = Vec::with_capacity(depth);
        for frame in body.script_frames.iter().take(depth) {
            let slot = u32::from(frame.slot);
            if slot == 0 {
                return None;
            }
            let name = index.script_name_for_slot(slot, frame.offset)?;
            if body.variant==NativeVariant::Xxh64 &&
                (frame.build_time!=0 && native_save::script_build_time(&index,slot)!=Some(frame.build_time)
                 || frame.handle!=0 && index.script_handle(slot)!=Some(frame.handle))
            {
                return None;
            }
            frames.push(VmScriptFrame {
                slot,
                name,
                return_offset: frame.offset,
                aux: frame.aux,
                build_time: frame.build_time,
                handle: frame.handle,
            });
        }
        Some(frames)
    }

    fn restored_native_state(
        &self,
        body: &NativeBodyState,
    ) -> (crate::vm::state::StateSnapshot, crate::scene::SceneSnapshot) {
        let mut state = State::new().snapshot();
        state.ints.extend(
            body.script_vars
                .iter()
                .map(|(id, value)| (*id, *value)),
        );
        for (id, texts) in &body.string_vars {
            state.texts.insert(
                *id,
                StringVarSnapshot {
                    texts: texts.clone(),
                    capacities: [None; 3],
                },
            );
        }
        for (index, pair) in body.script_pairs.iter().enumerate() {
            if pair.script_slot == 0 && pair.text_id == 0 {
                continue;
            }
            if let Ok(id) = u16::try_from(index + 1) {
                state
                    .pairs
                    .insert(id, (pair.script_slot, pair.text_id));
            }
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
                        anchor: resolved_image_anchor(index, image, class.canvas),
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

    fn native_body_build_count_valid(&self, body: &NativeBodyState) -> bool {
        if body.script_slot == 0 {
            return true;
        }
        let Some(resources) = self.resources.as_ref() else {
            return true;
        };
        let index = resources
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match body.variant {
            NativeVariant::Md5 => native_save::script_build_count_matches(
                body,
                native_save::script_build_count(&index, body.script_slot),
            ),
            NativeVariant::Xxh64 => {
                native_save::script_build_time_matches(
                    body,
                    native_save::script_build_time(&index, body.script_slot),
                ) && native_save::script_script_handle_matches(
                    body,
                    native_save::script_script_handle(&index, body.script_slot),
                )
            }
        }
    }

    fn reject_save_load(&mut self) {
        self.save_ui_load_rejected = self.save_ui_load_rejected.saturating_add(1);
        self.save_ui_errors = self.save_ui_errors.saturating_add(1);
    }

    fn perform_load_slot(&mut self, slot: u32, now_micros: u64) {
        let ok = self.perform_load_slot_inner(slot, now_micros);
        if let Some(trace) = self.trace.as_ref() {
            trace.emit(
                "save_event",
                None,
                None,
                json!({"event": "ui_load_slot", "slot": slot, "ok": ok}),
            );
        }
    }

    fn perform_load_slot_inner(&mut self, slot: u32, now_micros: u64) -> bool {
        let occupied = self.save_occupied();
        if !occupied.contains(&slot) {
            self.save_ui_missing = self.save_ui_missing.saturating_add(1);
            return false;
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
            return false;
        }
        let mut related=false;
        let restored: Result<SlotCoreState, ()> = (|| {
            let manager = self.save_manager.as_ref().ok_or(())?;
            if let Some(body) = manager
                .native_slot(slot)
                .and_then(|native| native.decode_body().ok())
                && !self.native_body_build_count_valid(&body)
            {
                // Only a paired core snapshot can supply a portable
                // continuation. Never reinterpret a foreign native body.
                let profile=self.engine.as_ref().and_then(EngineProfile::behavior).ok_or(())?;
                let snapshot=manager.slot_state(slot).ok_or(())?;
                let anchor=snapshot.continuation.as_ref().ok_or(())?;
                if !anchor.sibling(profile) || snapshot.script_position!=Some(body.script_position()){
                    return Err(());
                }
                related=true;
            }
            let mut restored = if let Some(state) = manager.slot_state(slot) {
                Some(state.clone())
            } else if let Some(fallback) = manager.fallback_slot(slot) {
                Some(SlotCoreState {
                    stage: None,
                    continuation: None,
                    history_hash: None,
                    audio: None,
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
                                stage: None,
                                continuation: None,
                                history_hash: None,
                                audio: None,
                                state: state.clone(),
                                scene: scene.clone(),
                                script_position: Some(position),
                                script_name: Some(name),
                            })
                        } else {
                            Some(SlotCoreState {
                                stage: None,
                                continuation: None,
                                history_hash: None,
                                audio: None,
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
            return false;
        };
        let Some(resources) = self.resources.as_ref() else {
            self.reject_save_load();
            return false;
        };
        let position = if state.script_name.is_none() && state.script_position.is_none() {
            self.vm.as_ref().and_then(Vm::script_position)
        } else {
            state.script_position
        };
        let name = state.script_name.clone()
            .or_else(|| self.vm.as_ref().and_then(Vm::script_name))
            .or_else(|| self.pending_boot.as_ref().map(|boot| boot.name.clone()));
        let Some(name) = name else {
            self.reject_save_load();
            return false;
        };
        let Ok(mut vm) = self.new_vm(resources) else {
            self.reject_save_load();
            return false;
        };
        let portable=state.continuation.as_ref().filter(|_|related);
        let frames=if let Some(anchor)=portable {
            let index=resources.lock().unwrap_or_else(|e|e.into_inner());
            self.engine.as_ref().and_then(EngineProfile::behavior).and_then(|profile|
                anchor.resolve(&vm,&index,profile,&name,position?))
        } else {
            match self.save_manager.as_ref().and_then(|m|m.native_slot(slot)){
                Some(native)=>native.decode_body().ok().and_then(|body|self.native_script_frames(&body)),
                None=>Some(Vec::new()),
            }
        };
        let Some(script_frames)=frames else {
            self.reject_save_load();
            return false;
        };
        if vm.restore_snapshot(
            State::from_snapshot(state.state.clone()),
            Scene::from_snapshot(state.scene.clone()),
            Some(&name),
            position,
        ).and_then(|_| vm.restore_return_stack(&script_frames)).is_err()
            || portable.is_some_and(|p|!p.is_prompt(&vm))
        {
            self.reject_save_load();
            return false;
        }
        let audio=if let Some(snapshot)=state.audio.as_ref() {
            let loaded={
                let index=resources.lock().unwrap_or_else(|err|err.into_inner());
                snapshot.load(&index)
            };
            let Ok(ready)=loaded else {
                self.reject_save_load();
                return false;
            };
            Some(Box::new(ready))
        }else{None};
        // A stale or damaged optional history cannot invalidate an otherwise
        // valid save. Ignore it and report the reason separately.
        // Other historical branches can have different control flow even
        // when all callers of the saved position were verified equivalent.
        let history = state.history_hash.filter(|_|!related).and_then(|expected| {
            match self.save_manager.as_ref()?.history_bytes(slot, expected)
                .and_then(|b| history::Restored::decode(&b))
            {
                Ok(history) => Some(history),
                Err(_) => {
                    self.save_ui_errors = self.save_ui_errors.saturating_add(1);
                    if let Some(trace)=self.trace.as_ref(){
                        trace.emit("save_event",None,None,json!({"event":"history_rejected","slot":slot}));
                    }
                    None
                }
            }
        });
        let Ok(stage)=self.prepare_stage(&vm,state.stage.as_ref()) else {
            self.reject_save_load();
            return false;
        };
        let prepared = PreparedLoad { slot, state, vm, audio, history, stage };
        if self.vm.is_some() {
            if !self.commit_load(prepared){return false;}
        } else if let Some(Frontend::Title { state: title }) = self.frontend.as_mut()
            && self.pending_boot.is_some()
        {
            self.pending_load = Some(Box::new(prepared));
            title.transition_to_game.get_or_insert(now_micros);
        } else {
            self.reject_save_load();
            return false;
        }
        self.close_save_load();
        true
    }

    fn perform_delete_slot(&mut self, slot: u32) {
        let ok = match self.save_manager.as_mut() {
            Some(manager) => match manager.delete_slot(slot, true, true) {
                Ok(_) => {
                    self.forget_native_slot(slot);
                    self.save_ui_deleted = self.save_ui_deleted.saturating_add(1);
                    self.save_ui_last_slot = Some(slot);
                    true
                }
                Err(_) => {
                    self.save_ui_errors = self.save_ui_errors.saturating_add(1);
                    false
                }
            },
            None => {
                self.save_ui_errors = self.save_ui_errors.saturating_add(1);
                false
            }
        };
        if let Some(trace) = self.trace.as_ref() {
            trace.emit(
                "save_event",
                None,
                None,
                json!({"event": "ui_delete_slot", "slot": slot, "ok": ok}),
            );
        }
    }

    fn perform_clear_saves(&mut self) {
        let ok = match self.save_manager.as_mut() {
            Some(manager) => match manager.clear_all(true, true) {
                Ok(_) => {
                    self.clear_native_slots();
                    self.interface.reading.seen.clear();
                    self.interface.reading.pending_read.clear();
                    self.interface.reading.read_override=None;
                    self.interface.reading.all_read=false;
                    self.progress_dirty = false;
                    self.save_ui_cleared = self.save_ui_cleared.saturating_add(1);
                    self.save_ui_last_slot = None;
                    true
                }
                Err(_) => {
                    self.save_ui_errors = self.save_ui_errors.saturating_add(1);
                    false
                }
            },
            None => {
                self.save_ui_errors = self.save_ui_errors.saturating_add(1);
                false
            }
        };
        if let Some(trace) = self.trace.as_ref() {
            trace.emit(
                "save_event",
                None,
                None,
                json!({"event": "ui_clear_saves", "ok": ok}),
            );
        }
    }

    fn apply_save_load_outcome(&mut self, outcome: SaveLoadOutcome, now_micros: u64) {
        let label = match &outcome {
            SaveLoadOutcome::Unchanged => "unchanged",
            SaveLoadOutcome::PageChanged => "page_changed",
            SaveLoadOutcome::ModeChanged => "mode_changed",
            SaveLoadOutcome::ConfirmOpened(_) => "confirm_opened",
            SaveLoadOutcome::ConfirmCancelled => "confirm_cancelled",
            SaveLoadOutcome::Closed => "closed",
            SaveLoadOutcome::Saved { .. } => "saved",
            SaveLoadOutcome::Loaded { .. } => "loaded",
            SaveLoadOutcome::Deleted { .. } => "deleted",
            SaveLoadOutcome::Missing { .. } => "missing",
            SaveLoadOutcome::Cleared => "cleared",
        };
        if label != "unchanged"
            && let Some(trace) = self.trace.as_ref()
        {
            let slot = match &outcome {
                SaveLoadOutcome::Saved { slot, .. }
                | SaveLoadOutcome::Loaded { slot }
                | SaveLoadOutcome::Deleted { slot }
                | SaveLoadOutcome::Missing { slot } => Some(*slot),
                _ => None,
            };
            let mut fields = json!({"surface": "save_load", "outcome": label});
            if let Some(slot) = slot {
                fields["slot"] = json!(slot);
            }
            trace.emit("ui_action", None, None, fields);
        }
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
        if input.kind == abi::INPUT_POINTER_BUTTON
            && input.button == abi::BUTTON_PRIMARY
            && let Some((x, y)) = self.interface.base_pointer_u32(input)
        {
            let fx = f64::from(x);
            let fy = f64::from(y);
            let confirming = self
                .save_load
                .as_ref()
                .is_some_and(|state| state.confirm().is_some());
            let target = if confirming {
                if layout.dialog_yes.contains(fx, fy) {
                    Some(0x40_0000)
                } else if layout.dialog_no.contains(fx, fy) {
                    Some(0x40_0001)
                } else {
                    None
                }
            } else if layout.prev_arrow.contains(fx, fy) {
                Some(0x10_0000)
            } else if layout.next_arrow.contains(fx, fy) {
                Some(0x10_0001)
            } else if let Some(tab) = layout.hit_tab(fx, fy) {
                Some(0x20_0000 + tab as u32)
            } else {
                layout
                    .hit_cell(fx, fy)
                    .map(|index| 0x30_0000 + index as u32)
            };
            if let Some(target) = target
                && !selector_pointer_dispatch(
                    &mut self.interface.selector_gate,
                    SELECTOR_SURFACE_SAVE_LOAD,
                    target,
                    now_micros,
                )
            {
                return;
            }
        }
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
        self.gallery_closed = self.gallery_closed.saturating_add(1);
        self.gallery_last_action = Some("close");
    }

    fn apply_gallery_outcome(&mut self, outcome: GalleryOutcome) {
        if matches!(outcome, GalleryOutcome::Unchanged) {
            return;
        }
        let label = outcome.label();
        if let Some(trace) = self.trace.as_ref() {
            let mut fields = json!({"surface": "gallery", "outcome": label});
            match &outcome {
                GalleryOutcome::OpenedView { item } | GalleryOutcome::Locked { item } => {
                    fields["item"] = json!(item);
                }
                GalleryOutcome::ViewItemChanged { item } => {
                    fields["item"] = json!(item);
                }
                _ => {}
            }
            trace.emit("ui_action", None, None, fields);
        }
        self.gallery_last_action = Some(label);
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

    fn handle_gallery_input(&mut self, input: &QueuedInput, now_micros: u64) {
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
                    let fx = f64::from(x);
                    let fy = f64::from(y);
                    let target = layout
                        .hit_tab(fx, fy)
                        .map(|index| 0x10_0000 + index as u32)
                        .or_else(|| {
                            layout.hit_cell(fx, fy).map(|index| {
                                let global = layout
                                    .cells
                                    .get(index)
                                    .map_or(index, |cell| cell.global);
                                0x20_0000 + u32::try_from(global).unwrap_or(u32::MAX)
                            })
                        });
                    if let Some(target) = target
                        && !selector_pointer_dispatch(
                            &mut self.interface.selector_gate,
                            SELECTOR_SURFACE_GALLERY,
                            target,
                            now_micros,
                        )
                    {
                        return;
                    }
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
                    && let Ok(image) = index.image(name)
                {
                    visuals.previews.insert(global, image);
                }
            }
            if let Some(id) = gallery::view_image_id(&self.gallery_plan, state)
                && let Some(image) = index.image_by_id(id)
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
        let label = outcome.label();
        if let Some(trace) = self.trace.as_ref() {
            let mut fields = json!({"surface": "voice_collection", "outcome": label});
            match &outcome {
                VoiceCollectionOutcome::Played { word }
                | VoiceCollectionOutcome::FavoriteAdded { word }
                | VoiceCollectionOutcome::FavoriteRemoved { word } => {
                    fields["word"] = json!(word);
                }
                _ => {}
            }
            trace.emit("ui_action", None, None, fields);
        }
        self.audio_ui_last_action = Some(label);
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
        let label = outcome.label();
        if let Some(trace) = self.trace.as_ref() {
            let mut fields = json!({"surface": "music_player", "outcome": label});
            match &outcome {
                MusicPlayerOutcome::Played { word }
                | MusicPlayerOutcome::Switched { word }
                | MusicPlayerOutcome::FavoriteAdded { word }
                | MusicPlayerOutcome::FavoriteRemoved { word } => {
                    fields["word"] = json!(word);
                }
                MusicPlayerOutcome::LoopingChanged { looping } => {
                    fields["looping"] = json!(looping);
                }
                _ => {}
            }
            trace.emit("ui_action", None, None, fields);
        }
        self.audio_ui_last_action = Some(label);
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
                self.interface
                    .audio_queue
                    .push(AudioIntent::BgmStop { fade_frames: 0 });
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
                    self.interface.audio_queue.push(AudioIntent::BgmStop {
                        fade_frames: 0,
                    });
                }
                self.music_player = None;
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
        let title_trace = self.trace.clone();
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
            if !state.movie_attempted
                && !in_boot_fade
                && state.idle_ticks >= TITLE_ATTRACT_IDLE_TICKS
            {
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
        let title_selection = self.title_initial_selection(
            self.ui
                .as_ref()
                .and_then(|pack| pack.title.as_ref())
                .map_or(0, |title| title.items.len()),
        );
        let mut entered_title = false;
        if let Some(frontend) = self.frontend.as_mut()
            && let Frontend::Boot { player } = frontend
        {
            let skip = inputs.iter().any(|input| {
                input.pressed
                    && !input.repeat
                    && (is_confirm_input(input) || is_primary_click(input))
            });
            if matches!(player.advance(now_micros, skip), BootStepOutcome::Finished) {
                let mut state = TitleState::new(true, title_selection);
                state.entered_us = Some(now_micros);
                *frontend = Frontend::Title {
                    state: Box::new(state),
                };
                entered_title = true;
            }
        }
        if entered_title && let Some(trace) = self.trace.as_ref() {
            trace.emit("ui_task_exit", None, None, json!({"task": "boot"}));
            trace.emit("ui_task_enter", None, None, json!({"task": "title"}));
        }
        let mut route_event: Option<String> = None;
        let mut pending_task: Option<String> = None;
        let mut unrouted_event = false;
        let mut open_language_list = false;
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
                if state.transition_to_game.is_some() {continue;}
                let Some(title)=self.ui.as_mut().and_then(|pack|pack.title.as_mut()) else {continue};
                if let Some(flip)=title.alternate.as_ref(){
                    let keyboard=input.pressed && !input.repeat && (is_key(input,"Tab")
                        || is_key(input,"PageDown") || is_key(input,"PageUp")
                        || (flip.extra() && is_key(input,"Escape")));
                    let click=is_primary_click(input) && title.arrow.as_ref().is_some_and(|arrow|
                        pointer_to_base(&self.config,input).is_some_and(|(x,y)|flip.hit(arrow,x,y)));
                    if (keyboard || click) && ui::title::pages::turn(title){
                        state.selection=Some(0);
                        state.idle_ticks=0;
                        continue;
                    }
                }
                if input.kind == abi::INPUT_POINTER_MOVE {
                    if let Some((x,y)) = pointer_to_base(&self.config,input) {
                        state.selection = title_hit(title, x, y);
                    }
                    continue;
                }
                if state.transition_to_game.is_some() || !input.pressed || input.repeat {
                    continue;
                }
                let count=title.items.len();
                let menu_routes=&title.menu_routes;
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
                    state.selection = Some(match state.selection {
                        Some(0) => count - 1,
                        Some(index) => index - 1,
                        None => count - 1,
                    });
                } else if count > 0
                    && (is_key(input, "ArrowRight")
                        || is_key(input, "KeyD")
                        || is_key(input, "ArrowDown")
                        || is_key(input, "KeyS"))
                {
                    state.selection = Some(match state.selection {
                        Some(index) => (index + 1) % count,
                        None => 0,
                    });
                } else if is_confirm_input(input) {
                    let Some(index) = state.selection.or((count != 0).then_some(0)) else {
                        continue;
                    };
                    state.selection = Some(index);
                    let action = Self::activate_title(
                        state,
                        menu_routes,
                        index,
                        now_micros,
                        &mut route_event,
                        &mut pending_task,
                        &mut unrouted_event,
                    );
                    Self::emit_title_action_trace(title_trace.as_ref(), index, &action);
                    break;
                } else if is_primary_click(input)
                    && let Some((x, y)) = pointer_to_base(&self.config, input)
                    && let Some(index) = title_hit(title, x, y)
                {
                    state.selection = Some(index);
                    let action = Self::activate_title(
                        state,
                        menu_routes,
                        index,
                        now_micros,
                        &mut route_event,
                        &mut pending_task,
                        &mut unrouted_event,
                    );
                    Self::emit_title_action_trace(title_trace.as_ref(), index, &action);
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
                } else if task.eq_ignore_ascii_case("RecordList") {
                    self.open_title_records();
                } else if task.eq_ignore_ascii_case("Exit") {
                    // ABI v4 has no host quit request. Use the same bookkeeping
                    // as the system menu without terminating the host process.
                    self.system_menu_exits = self.system_menu_exits.saturating_add(1);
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
        // Input, scene clocks and boot transitions have already advanced. Only
        // skip drawing when the logo completely covers the underlying scene.
        let boot = match (&self.frontend, &self.ui) {
            (Some(Frontend::Boot { player }), Some(ui))
                if ui.boot_logo.background[3] == 255 && self.active_overlay().is_none() =>
            {
                ui.boot_logo.entries.get(player.index()).map(|entry| HeldSource {
                    source: Arc::downgrade(&entry.image),
                    kind: HeldPicture::Boot {
                        background: ui.boot_logo.background,
                        alpha: player.alpha(now_micros),
                    },
                    base: (self.config.screen.base_width, self.config.screen.base_height),
                })
            }
            _ => None,
        };
        if boot.as_ref().is_some_and(|key| self.reuse_picture(key, now_micros)) {
            return Ok(());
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
        let title_snow_enabled = self.config.layout.title_snow;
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
                        } else if was_transition_in && elapsed_us < transition_us {
                            None
                        } else {
                            state.idle_ticks = state.idle_ticks.saturating_add(1);
                            if state.idle_ticks <= TITLE_ATTRACT_IDLE_TICKS {
                                None
                            } else {
                                let elapsed = state
                                    .animation_ticks
                                    .saturating_mul(ticks_to_micros(1));
                                state.animation_ticks = state.animation_ticks.saturating_add(1);
                                Some(elapsed)
                            }
                        };
                    let mut frame: Option<Arc<Image>> = None;
                    if let Some(animation_elapsed_us) = animation_elapsed_us {
                        if let Some(movie) = state.movie.as_mut() {
                            match movie.advance_to(animation_elapsed_us) {
                                Ok(()) => {
                                    #[cfg(not(target_os = "emscripten"))]
                                    { frame = Some(Arc::clone(movie.current())); }
                                    #[cfg(target_os = "emscripten")]
                                    { frame = movie.current().cloned(); }
                                    drawn_movie = frame.is_some();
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
                    state.snow.advance_frame();
                    let snow_image = if title_snow_enabled {
                        self.ui.as_ref().and_then(|pack| pack.snow.as_ref())
                    } else {
                        None
                    };
                    if let Some(title) = self.ui.as_ref().and_then(|pack| pack.title.as_ref()) {
                        ui::title::draw_title_animated_with_snow(
                            &mut canvas,
                            title,
                            state.selection.unwrap_or(usize::MAX),
                            frame.as_ref(),
                            blackout,
                            snow_image.map(|sheet| (&state.snow, sheet)),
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
        if self.records.visible() && let (Some(model),Some(resources))=(
            self.engine.as_ref().and_then(EngineProfile::behavior).and_then(|p|p.records.as_ref()),&self.resources)
        {
            let index=resources.lock().unwrap_or_else(|e|e.into_inner());
            self.records.draw_progress(model,&mut ui::modal::Surface{
                canvas:&mut canvas,index:&index,language:&self.config.language,reference:[1920,1080]
            },self.interface.font.as_ref());
        }
        self.publish(canvas, now_micros)?;
        if let Some(last) = &mut self.published {
            last.held = boot;
        }
        self.title_transition = transition_label;
        if drawn_frame {
            self.title_frames_shown = self.title_frames_shown.saturating_add(1);
        }
        if drawn_movie {
            self.title_frames_shown = self.title_frames_shown.saturating_add(1);
            self.title_movie_frames = self.title_movie_frames.saturating_add(1);
        }
        if begin_game {
            if let Some(trace) = self.trace.as_ref() {
                trace.emit("ui_task_exit", None, None, json!({"task": "title"}));
            }
            let entry=match self.frontend.as_ref() {
                Some(Frontend::Title{state})=>state.entry,
                _=>None
            };
            self.frontend = None;
            self.title_transition = None;
            self.title_pending_task = None;
            self.stop_title_audio();
            self.start_game_at(entry);
        }
        Ok(())
    }
    fn reuse_picture(&mut self, source: &HeldSource, now_micros: u64) -> bool {
        let Some(last) = self.published.as_ref() else { return false };
        let Some(held) = last.held.as_ref() else { return false };
        if held.kind != source.kind || held.base != source.base
            || !held.source.ptr_eq(&source.source)
            || self.config.screen.frame_size() != (last.image.width, last.image.height)
        {
            return false;
        }
        self.next_tick = due_tick(now_micros).saturating_add(1);
        true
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
        self.publish_image(Arc::new(Image {
            width: canvas.width,
            height: canvas.height,
            pixels: canvas.pixels,
            anchor: [0, 0],
            canvas: None,
        }), now_micros)
    }

    // Keep decoded pixels alive in the same immutable allocation while the
    // decoder advances. Multiple host ticks can show the very same picture.
    fn publish_image(&mut self, image: Arc<Image>, now_micros: u64) -> Result<(), NativeFailure> {
        if self.published.as_ref().is_some_and(|p| Arc::ptr_eq(&p.image, &image)) {
            self.next_tick = due_tick(now_micros).saturating_add(1);
            return Ok(());
        }
        let generation = self.generation.checked_add(1).ok_or_else(|| {
            NativeFailure::new(abi::CORE_ERROR, "LUCA_FRAME", "frame generation exhausted")
        })?;
        self.generation = generation;
        if self.vm.is_some() && self.frontend.is_none() && self.active_overlay().is_none()
            && !self.interface.backlog.open && self.interface.reading.hidden_at.is_none()
        {
            self.story_frame=Some(Arc::clone(&image));
        }
        self.published = Some(Published {
            held: None,
            generation,
            timestamp_ns: now_micros.saturating_mul(1000),
            image,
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
    trace: Option<TraceSink>,
    frame_clock: Option<Arc<FrameClock>>,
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
        if cfg!(target_os="emscripten") || std::env::var_os("SHINKI_LUCA_FRAME_CLOCK").is_some() {
            let clock = Arc::new(FrameClock {
                now_micros: AtomicU64::new(0),
            });
            let mut session = Self::build(
                session_epoch,
                Box::new(FrameClockSource(Arc::clone(&clock))),
                device,
            );
            session.frame_clock = Some(clock);
            return session;
        }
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
        Self::build_with_trace(session_epoch, clock, device, TraceSink::from_env())
    }

    fn build_with_trace(
        session_epoch: u64,
        clock: Box<dyn Clock + Send + Sync>,
        device: AudioDevice,
        trace: Option<TraceSink>,
    ) -> Self {
        let clock: Arc<dyn Clock + Send + Sync> = Arc::from(clock);
        let audio_stop = Arc::new(AtomicBool::new(false));
        let audio = AudioOutput::new(device, Arc::clone(&audio_stop));
        let session = Self {
            session_epoch,
            context_epoch: CONTEXT_EPOCH,
            output_epoch: OUTPUT_EPOCH,
            cancelled: AtomicBool::new(false),
            audio_stop,
            leases: Arc::new(AtomicUsize::new(0)),
            directories: None,
            trace: trace.clone(),
            frame_clock: None,
            pump: Mutex::new(Pump::new(clock, audio, trace)),
        };
        if let Some(trace) = session.trace.as_ref() {
            trace.emit(
                "session_start",
                None,
                None,
                json!({
                    "session_epoch": session.session_epoch,
                    "context_epoch": session.context_epoch,
                    "output_epoch": session.output_epoch,
                }),
            );
        }
        session
    }

    /// Emit a checkpoint marker on the behavior trace when tracing is enabled.
    pub fn emit_checkpoint(&self, checkpoint: &str) {
        if let Some(trace) = self.trace.as_ref() {
            trace.emit(
                "checkpoint",
                None,
                Some(checkpoint),
                json!({"session_epoch": self.session_epoch}),
            );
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

    /// Request a new host-frame extent. The canvas keeps its logical base
    /// resolution and is scaled into this frame on the next publication.
    pub fn request_render_extent(&self, width: u32, height: u32) -> Result<(), NativeFailure> {
        if width == 0 || height == 0 || width > 16_384 || height > 16_384 {
            return Err(NativeFailure::new(
                abi::INVALID_ARGUMENT,
                "LUCA_EXTENT",
                "render extent is outside its range",
            ));
        }
        let mut pump = self.lock_pump();
        pump.config.screen.frame_width = Some(width);
        pump.config.screen.frame_height = Some(height);
        pump.interface.config = pump.config.clone();
        if let Some(trace) = self.trace.as_ref() {
            trace.emit(
                "render_extent",
                None,
                None,
                json!({
                    "width": width,
                    "height": height,
                }),
            );
        }
        Ok(())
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

    /// Register explicit native export files for an embedding application.
    pub fn set_config_targets(&self, native: Vec<PathBuf>) {
        let mut pump = self.lock_pump();
        pump.native_config_targets = native;
    }

    /// Write a save container, thumbnail included, below the declared save root.
    pub fn write_save(&self, save: &crate::save::SaveFile, name: &str) -> Result<PathBuf, LucaError> {
        let result = match self.directories.as_ref() {
            Some(directories) => directories
                .save_path(Path::new(name))
                .and_then(|_| save.write(&directories.save_directory, name)),
            None => Err(LucaError::Invalid(
                "session has no declared save directory".to_string(),
            )),
        };
        if let Some(trace) = self.trace.as_ref() {
            trace.emit(
                "save_event",
                None,
                None,
                json!({
                    "event": "write_save",
                    "ok": result.is_ok(),
                    "name_len": name.len(),
                    "name_hash": native_save::fnv1a64(name.as_bytes()),
                }),
            );
        }
        result
    }

    /// Write one native slot below the declared save directory only.
    pub fn write_native_slot(
        &self,
        draft: &native_save::NativeSlotWrite,
        options: native_save::NativeWriteOptions,
    ) -> Result<native_save::NativeWriteOutcome, LucaError> {
        self.write_native_slot_event("write_native_slot", draft, options)
    }

    fn write_native_slot_event(
        &self,
        event: &str,
        draft: &native_save::NativeSlotWrite,
        options: native_save::NativeWriteOptions,
    ) -> Result<native_save::NativeWriteOutcome, LucaError> {
        let result = match self.directories.as_ref() {
            Some(directories) => {
                native_save::write_slot(&directories.save_directory, draft, options)
            }
            None => Err(LucaError::Invalid(
                "session has no declared save directory".to_string(),
            )),
        };
        if let Some(trace) = self.trace.as_ref() {
            trace.emit(
                "save_event",
                None,
                None,
                json!({
                    "event": event,
                    "slot": draft.slot,
                    "variant": draft.variant.label(),
                    "ok": result.is_ok(),
                    "written": result.as_ref().map_or(0, |outcome| outcome.written.len()),
                    "removed": result.as_ref().map_or(0, |outcome| outcome.removed.len()),
                    "backups": result.as_ref().map_or(0, |outcome| outcome.backups.len()),
                }),
            );
        }
        result
    }

    /// Write a core snapshot back to a native slot below the declared save
    /// directory. The snapshot must carry the opaque original body.
    pub fn write_native_save(
        &self,
        save: &crate::save::SaveFile,
        options: native_save::NativeWriteOptions,
    ) -> Result<native_save::NativeWriteOutcome, LucaError> {
        let draft = native_save::NativeSlotWrite::from_core_save(save)?;
        self.write_native_slot_event("write_native_save", &draft, options)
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
        let result = match self.directories.as_ref() {
            Some(directories) => system.write(&directories.save_directory, options),
            None => Err(LucaError::Invalid(
                "session has no declared save directory".to_string(),
            )),
        };
        if let Some(trace) = self.trace.as_ref() {
            trace.emit(
                "save_event",
                None,
                None,
                json!({
                    "event": "write_native_system",
                    "slot": native_save::SYSTEM_SLOT,
                    "ok": result.is_ok(),
                    "written": result.as_ref().map_or(0, |outcome| outcome.written.len()),
                    "removed": result.as_ref().map_or(0, |outcome| outcome.removed.len()),
                    "backups": result.as_ref().map_or(0, |outcome| outcome.backups.len()),
                }),
            );
        }
        result
    }

    /// Persist shared system progress (native system slot when loaded and the
    /// core sidecar) below the declared save directory only.
    pub fn persist_system_data(
        &self,
        store: &crate::save::system::SystemDataStore,
        options: native_save::NativeWriteOptions,
    ) -> Result<crate::save::system::SystemWriteOutcome, LucaError> {
        let result = match self.directories.as_ref() {
            Some(directories) => store.persist(&directories.save_directory, options),
            None => Err(LucaError::Invalid(
                "session has no declared save directory".to_string(),
            )),
        };
        if let Some(trace) = self.trace.as_ref() {
            let (ok, native_written, sidecar_written) = match &result {
                Ok(outcome) => (
                    true,
                    outcome.native.as_ref().map_or(0, |item| item.written.len()),
                    outcome.sidecar.as_ref().map_or(0, |item| item.written.len()),
                ),
                Err(_) => (false, 0, 0),
            };
            trace.emit(
                "save_event",
                None,
                None,
                json!({
                    "event": "persist_system_data",
                    "ok": ok,
                    "native_written": native_written,
                    "sidecar_written": sidecar_written,
                }),
            );
        }
        result
    }

    /// Read original slot samples from `directory` without modifying them and
    /// import the valid slots into this session. Rejected or unsupported
    /// files are counted and leave any previously imported slot untouched;
    /// the running session continues with its state unchanged.
    pub fn import_native_saves(&self, directory: &Path) -> Result<native_save::NativeDirectoryImport, LucaError> {
        let imported = native_save::import_directory(directory);
        if let Some(trace) = self.trace.as_ref() {
            let fields = match &imported {
                Ok(report) => json!({
                    "event": "import_native_saves",
                    "ok": true,
                    "accepted": report.slots.len(),
                    "rejected": report.rejected.len(),
                    "ignored": report.ignored,
                    "skipped": report.skipped,
                    "digest": report.slots_digest(),
                }),
                Err(_) => json!({
                    "event": "import_native_saves",
                    "ok": false,
                    "accepted": 0,
                    "rejected": 0,
                    "ignored": 0,
                    "skipped": 0,
                }),
            };
            trace.emit("save_event", None, None, fields);
        }
        let report = imported?;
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
            PendingWait::TextFeed => RuntimeWait::TextFeed,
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
                        EventKind::LogPause => events.log_pause += 1,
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
                                | VmAudio::SeStopAt(_)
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
            window_visible: pump.interface.window_visible && pump.interface.reading.hidden_at.is_none(),
            message_visible: pump.interface.message.is_some(),
            window_element_alphas: pump.interface.window_element_alphas(),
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
            pcm_blocks: pump.audio.block_counts().0,
            non_silent_blocks: pump.audio.block_counts().1,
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
            animated_layer_frames: pump.animated.presented,
            animated_layer_failures: pump.animated.failed,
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
            reading_skip: pump.interface.reading.skipping(),
            skip_scope_depth: pump.interface.reading.skip_scope_depth,
            auto_advances: pump.interface.reading.auto_advances,
            skip_advances: pump.interface.reading.skip_advances,
            skip_blocked: pump.interface.reading.skip_blocked,
            wait_skips: pump.interface.reading.wait_skips,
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
                | controls::GAMEPAD_EVENT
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
        if event.kind == abi::INPUT_POINTER_CANCEL && (event.pressed != 0 || event.repeat != 0) {
            return Err(request("cancel must not complete a pointer press"));
        }
        if event.kind == controls::GAMEPAD_EVENT
            && (event.button >= 20 || !(-1.0..=1.0).contains(&event.x))
        {
            return Err(request("gamepad control or value is out of range"));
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
        if let Some(trace) = self.trace.as_ref() {
            for record in &records {
                trace.emit("ui_input", None, None, input_trace_fields(record));
            }
        }
        pump.inputs.extend(records.into_iter().map(controls::Event::Legacy));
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
                pump.cancel_controls();
                pump.inputs.clear();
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
        #[cfg(not(target_os = "emscripten"))]
        if let Some(clock) = self.frame_clock.as_ref() {
            clock.tick();
        }
        let pump = self.lock_pump();
        #[cfg(not(target_os = "emscripten"))]
        let mut pump = pump;
        #[cfg(not(target_os = "emscripten"))]
        {
            let now = pump.clock.now_micros();
            pump.advance(now)?;
        }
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
                surface.cpu = lease_cpu(&published.image, &self.leases, |image| image.pixels.as_slice())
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
        let mut fields = output_audio_trace_fields(&command);
        let mut pump = self.lock_pump();
        let result = pump.audio.send(command).map_err(|_| {
            NativeFailure::new(
                abi::CORE_ERROR,
                "LUCA_AUDIO",
                "audio output is unavailable",
            )
        });
        if let Some(trace) = self.trace.as_ref() {
            if let Some(object) = fields.as_object_mut() {
                object.insert("ok".to_string(), json!(result.is_ok()));
            }
            trace.emit("audio_command", None, None, fields);
        }
        result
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
        pump.story_frame=None;
        pump.animated = Default::default();
        pump.calendar = None;
        pump.scenario_map = None;
        pump.panel_task = None;
        pump.stage = Default::default();
        pump.presentation = Default::default();
        pump.persist_progress();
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
    use super::*;

    #[test]
    fn save_thumbnail_keeps_the_presentation_under_a_menu() {
        let session=Session::with_audio_device(1,AudioDevice::Null);
        let mut pump=session.lock_pump();
        pump.config=GlobalConfig::with_frame(3,2);
        pump.vm=Some(Vm::new(State::new()));
        let mut view=Canvas::new(3,2).unwrap();
        view.pixels.fill(92);
        pump.publish(view.clone(),0).unwrap();
        let mut dialog=view.clone();
        dialog.pixels.fill(71);
        pump.open_system_menu();
        pump.publish(dialog,17_000).unwrap();
        assert_eq!(pump.capture_save_thumbnail(),view);
        assert_eq!(pump.published.as_ref().unwrap().image.pixels[0],71);
    }

    #[test]
    fn held_picture_requires_same_source_fade_and_extent() {
        let session = Session::with_audio_device(1, AudioDevice::Null);
        let mut pump = session.lock_pump();
        pump.config = GlobalConfig::with_frame(2, 1);
        let image = Arc::new(Image {
            width: 2, height: 1, anchor: [0, 0], canvas: None, pixels: vec![55; 8],
        });
        let key = |image, alpha| HeldSource {
            source: Arc::downgrade(image),
            kind: HeldPicture::Boot { background: [255; 4], alpha },
            base: (2, 1),
        };
        pump.publish(Canvas::new(2, 1).unwrap(), 0).unwrap();
        pump.published.as_mut().unwrap().held = Some(key(&image, 1.0));
        assert!(pump.reuse_picture(&key(&image, 1.0), 17_000));
        assert_eq!(pump.generation, 1);
        assert_eq!(pump.next_tick, 2);
        assert!(!pump.reuse_picture(&key(&image, 0.5), 34_000));
        let other = Arc::new(image.as_ref().clone());
        assert!(!pump.reuse_picture(&key(&other, 1.0), 34_000));
        pump.config = GlobalConfig::with_frame(4, 2);
        assert!(!pump.reuse_picture(&key(&image, 1.0), 34_000));
        pump.config = GlobalConfig::with_frame(2, 1);
        pump.publish(Canvas::new(2, 1).unwrap(), 34_000).unwrap();
        assert!(!pump.reuse_picture(&key(&image, 1.0), 51_000));
    }

    #[test]
    fn held_picture_retains_identity_and_old_lease_survives_eof() {
        let session=Session::with_audio_device(1,AudioDevice::Null);
        let picture=Arc::new(Image{
            width:2, height:1, anchor:[0,0], canvas:None, pixels:vec![79;8]
        });
        {
            let mut pump=session.lock_pump();
            pump.config=GlobalConfig::with_frame(2,1);
            pump.paused=true;
            pump.publish_image(picture.clone(),1).unwrap();
        }
        let surface=session.frame(abi::FrameIdentity::default()).unwrap();
        surface.validate_cpu(1).unwrap();
        assert_eq!(surface.state,abi::FRAME_READY);
        {
            let mut pump=session.lock_pump();
            pump.publish_image(picture,20_000).unwrap();
        }
        let held=session.frame(surface.identity).unwrap();
        assert_eq!(held.state,abi::FRAME_UNCHANGED);
        session.lock_pump().publish(Canvas::new(2,1).unwrap(),40_000).unwrap();
        session.close().unwrap();
        // The immutable lease is the only remaining owner.
        unsafe {
            assert_eq!(surface.cpu.pixels.as_slice(8).unwrap(), &[79;8]);
            surface.cpu.release.unwrap()(surface.cpu.owner);
        }
    }

    #[test]
    fn text_substitution_tracks_active_language_and_integer_fallback() {
        let mut state = State::new();
        state.set_text(101, ["日".into(), "day".into(), "天".into()]).unwrap();
        state.set_text(103, ["名".into(), "".into(), "".into()]).unwrap();
        state.set_int(7, -9);
        assert_eq!(substitute_variables("$(101) $(103) $(7)", &state, "en"), "day 名 -9");
        assert_eq!(substitute_variables("$(101)", &state, "zc"), "天");
        assert_eq!(substitute_variables("$(101) $(invalid)", &state, "ja"), "日 $(invalid)");
        assert_eq!(state.evaluate(br#"($101=="day")"#).unwrap(), Some(0));
        assert_eq!(state.evaluate("($101==\"日\")".as_bytes()).unwrap(), Some(1));
    }

    #[test]
    fn read_key_uses_validated_tag_across_new_instances() {
        let mut event = Event {
            script: 1, script_slot: 4, pos: 78, flag_tag: Some(12),
            kind: EventKind::MessageWait,
        };
        let key = ReadKey::of(&event);
        event.script = 9;
        event.pos = 102;
        assert_eq!(ReadKey::of(&event), key);
        event.script_slot = 5;
        assert_ne!(ReadKey::of(&event), key);
        event.flag_tag = None;
        assert_eq!(ReadKey::of(&event), ReadKey::Package(5, 102));
        event.script_slot = 0;
        assert_eq!(ReadKey::of(&event), ReadKey::Instance(9, 102));
    }

    struct TraceTestClock;

    impl Clock for TraceTestClock {
        fn now_micros(&self) -> u64 {
            0
        }
    }

    #[test]
    fn behavior_trace_records_normalized_session_events() {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "luca-session-trace-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let path = root.join("trace.jsonl");
        let trace = TraceSink::open(&path).expect("trace opens");
        let session = Session::build_with_trace(
            7,
            Box::new(TraceTestClock),
            AudioDevice::Null,
            Some(trace),
        );
        session.emit_checkpoint("title");
        let event = abi::InputEvent {
            kind: abi::INPUT_KEY,
            pressed: 1,
            repeat: 0,
            button: 0,
            physical_key: abi::Bytes::from_static(b"Escape"),
            logical_key: abi::Bytes::from_static(b"Escape"),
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
        session.input(&[event]).expect("input queues");
        session
            .send_audio(AudioCommand::StopAllSe)
            .expect("audio command queues");
        let _ = session.close();
        drop(session);

        let text = std::fs::read_to_string(&path).expect("trace reads");
        assert!(!text.contains("Escape"), "raw key text must not enter trace");
        assert!(
            !text.contains(&root.to_string_lossy().to_string()),
            "host paths must not enter trace"
        );
        let lines: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("valid jsonl line"))
            .collect();
        let kinds: Vec<&str> = lines
            .iter()
            .filter_map(|line| line["kind"].as_str())
            .collect();
        assert_eq!(kinds.first().copied(), Some("session_start"));
        assert!(kinds.contains(&"checkpoint"));
        assert!(kinds.contains(&"ui_input"));
        assert!(kinds.contains(&"audio_command"));
        let input = lines
            .iter()
            .find(|line| line["kind"] == "ui_input")
            .expect("ui_input event");
        assert_eq!(input["fields"]["key"], "escape");
        assert_eq!(input["fields"]["kind"], abi::INPUT_KEY);
        assert!(input["fields"]["key_hash"].as_u64().is_some());
        let checkpoint = lines
            .iter()
            .find(|line| line["kind"] == "checkpoint")
            .expect("checkpoint event");
        assert_eq!(checkpoint["checkpoint"], "title");
        let audio = lines
            .iter()
            .find(|line| line["kind"] == "audio_command")
            .expect("audio event");
        assert_eq!(audio["fields"]["command"], "stop_all_se");
        assert_eq!(audio["fields"]["ok"], true);
        let start = lines
            .iter()
            .find(|line| line["kind"] == "session_start")
            .expect("session_start event");
        assert_eq!(start["fields"]["session_epoch"], 7);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bgm_control_and_tick_durations_map_to_fade_intents() {
        let control = Bgm {
            op0: Some(0),
            id: None,
            duration: Some(60),
            flag: Some(1),
            tail: Vec::new(),
        };
        assert_eq!(
            bgm_audio_intent(&control),
            Some(AudioIntent::BgmStop {
                fade_frames: 48_000
            })
        );
        let play = Bgm {
            op0: Some(100_001),
            id: Some(100_001),
            duration: Some(7),
            flag: None,
            tail: Vec::new(),
        };
        assert_eq!(
            bgm_audio_intent(&play),
            Some(AudioIntent::Bgm {
                word: 100_001,
                fade_frames: 5_568,
                looping: false,
            })
        );
        let negative = Bgm {
            op0: Some(-123),
            id: None,
            duration: None,
            flag: None,
            tail: Vec::new(),
        };
        assert_eq!(bgm_audio_intent(&negative), None);
        assert_eq!(bgm_fade_frames(Some(0)), 0);
        assert_eq!(bgm_fade_frames(None), 0);
    }

    #[test]
    fn se_channel_fixed_16_to_23_and_auto_allocation() {
        let mut slots = [None; AUDIO_SE_OBJECT_SLOTS];
        assert_eq!(resolve_se_channel(Some(16), &slots), Some(16));
        assert_eq!(resolve_se_channel(Some(23), &slots), Some(23));
        assert_eq!(resolve_se_channel(Some(24), &slots), None);
        assert_eq!(resolve_se_channel(Some(0xff), &slots), Some(0));
        assert_eq!(resolve_se_channel(None, &slots), Some(0));
        for (channel, slot) in slots.iter_mut().take(16).enumerate() {
            *slot = Some(200_000 + channel as u32);
        }
        slots[16] = Some(200_016);
        assert_eq!(resolve_se_channel(None, &slots), Some(17));
        for (channel, slot) in slots.iter_mut().enumerate() {
            *slot = Some(200_000 + channel as u32);
        }
        assert_eq!(resolve_se_channel(None, &slots), None);
    }

    #[test]
    fn se_stop_selects_channel_or_sound_id_across_24_slots() {
        let mut slots = [None; AUDIO_SE_OBJECT_SLOTS];
        slots[7] = Some(1005);
        slots[16] = Some(1006);
        slots[20] = Some(1005);
        let by_channel = SeStop {
            channel_or_id: Some(16),
            id: None,
        };
        assert_eq!(se_stop_channels(&by_channel, &slots), Some(vec![16]));
        let by_id = SeStop {
            channel_or_id: Some(1005),
            id: Some(0),
        };
        assert_eq!(se_stop_channels(&by_id, &slots), Some(vec![7, 20]));
        let out_of_range = SeStop {
            channel_or_id: Some(24),
            id: None,
        };
        assert_eq!(se_stop_channels(&out_of_range, &slots), Some(Vec::new()));
        let wildcard = SeStop {
            channel_or_id: None,
            id: None,
        };
        assert_eq!(se_stop_channels(&wildcard, &slots), None);
    }

    #[test]
    fn volume_scope_target_one_covers_single_and_all_batch_channels() {
        use crate::vm::audio::{VolumeScope, decode_volume_scope};
        assert_eq!(decode_volume_scope(1, 15), VolumeScope::SeSingle(15));
        assert_eq!(decode_volume_scope(1, 16), VolumeScope::Invalid);
        assert_eq!(decode_volume_scope(1, 0xff), VolumeScope::SeAll);
        assert_eq!(decode_volume_scope(1, 0x80), VolumeScope::SeAll);
        let all = Volume {
            target: 1,
            channel: 0xff,
            level: 0x3c00,
            duration: Some(12),
            fade2: None,
        };
        assert_eq!(
            AudioIntent::Volume(all.clone()),
            AudioIntent::Volume(all)
        );
    }

    #[test]
    fn selector_pointer_dispatch_throttles_same_item_within_60ms() {
        let mut gate = SelectorDispatchGate::default();
        assert!(selector_pointer_dispatch(
            &mut gate,
            SELECTOR_SURFACE_SYSTEM_MENU,
            1,
            1_000_000,
        ));
        assert!(!selector_pointer_dispatch(
            &mut gate,
            SELECTOR_SURFACE_SYSTEM_MENU,
            1,
            1_059_999,
        ));
        assert!(selector_pointer_dispatch(
            &mut gate,
            SELECTOR_SURFACE_SYSTEM_MENU,
            1,
            1_060_000,
        ));
        assert!(selector_pointer_dispatch(
            &mut gate,
            SELECTOR_SURFACE_SYSTEM_MENU,
            2,
            1_060_000,
        ));
        assert!(selector_pointer_dispatch(
            &mut gate,
            SELECTOR_SURFACE_OPTIONS,
            2,
            1_060_000,
        ));
    }
}



#[cfg(target_os="emscripten")]
impl Session {
    pub(crate) fn web_advance(&self, micros: u64) -> Result<abi::FrameIdentity, NativeFailure> {
        if self.is_cancelled() { return Err(cancelled()); }
        if let Some(clock) = &self.frame_clock {
            clock.now_micros.fetch_max(micros, Ordering::Relaxed);
        }
        let mut pump = self.lock_pump();
        let now = pump.clock.now_micros();
        pump.advance(now)?;
        Ok(abi::FrameIdentity {
            session_epoch: self.session_epoch,
            output_epoch: self.output_epoch,
            generation: pump.generation,
        })
    }
}

#[cfg(target_os = "emscripten")]
use crate::scene::movie::browser::TitleMoviePlayer;
