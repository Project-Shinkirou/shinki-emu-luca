//! Engine-level global configuration: language, display, text, volume and
//! layout defaults, their read/write form, and the mapping from the base
//! resolution to the host frame.
//!
//! The reference works ship no configuration files, so defaults are derived
//! from the executable profile and the game resources: the base resolution
//! from resolution-tagged UI images and the language from the executable's
//! resource language. Text files found by [`crate::param::scan_system_files`]
//! override those defaults with `key=value` lines; unknown keys and opaque
//! files are preserved verbatim instead of being guessed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub mod native;

use crate::audio::mixer::VoiceInterrupt;
use crate::error::LucaError;
use crate::exe::EngineProfile;
use crate::param::{SystemFileKind, SystemScan};
use crate::profile::{ResourceIndex, VariantCatalog, VariantRequest};
use crate::profile_model::{RuntimeModel, UiLayoutModel};
use crate::text::render::FontFace;

/// Engine fallback base width when no resolution-tagged asset is available.
pub const ENGINE_FALLBACK_WIDTH: u32 = 1920;
/// Engine fallback base height when no resolution-tagged asset is available.
pub const ENGINE_FALLBACK_HEIGHT: u32 = 1080;
/// The engine's base resolution aspect (`width:height`).
pub const BASE_ASPECT: (u32, u32) = (16, 9);
/// Smallest resolution token accepted as a base width.
pub const MIN_BASE_WIDTH: u32 = 320;
/// Largest accepted frame or base dimension.
pub const MAX_DIMENSION: u32 = 16_384;
/// Largest accepted display scale.
pub const MAX_SCALE: f32 = 8.0;
/// Smallest accepted display scale.
pub const MIN_SCALE: f32 = 0.125;
/// Recorded message-character reveal interval.
pub const DEFAULT_TEXT_REVEAL_MICROS: u64 = 32_000;
/// Recorded default body font size in pixels.
///
/// A message-window text routines load size key `40`
/// (`0x1402565A0`/`0x140258E60`); the registry lookup then applies the exact
/// or floor/first rule. This replaces the former unbacked `0.039` heuristic.
pub const DEFAULT_BODY_FONT_SIZE: u16 = 40;
/// Default ratio of the body face to the 1080-pixel base frame height.
pub const DEFAULT_FONT_FRACTION: f32 = DEFAULT_BODY_FONT_SIZE as f32 / 1080.0;
/// Default engine window fade used when an operand gives no duration.
pub const DEFAULT_WINDOW_FADE_MICROS: u64 = 200_000;
/// Default full-scale volume percentage.
pub const DEFAULT_VOLUME: u8 = 100;
/// Default hold after a fully revealed line in auto reading mode.
pub const DEFAULT_AUTO_WAIT_MICROS: u64 = 500_000;
/// Default interval between lines in skip reading mode.
pub const DEFAULT_SKIP_INTERVAL_MICROS: u64 = 16_667;
/// Largest accepted reading-mode delay in microseconds.
pub const MAX_READING_DELAY_MICROS: u64 = 10_000_000;
/// Entry/path suffix tokens that mark a localized resource variant. The
/// engine's user-facing language codes map to these tokens.
const LANGUAGE_VARIANT_TOKENS: [&str; 8] = ["en", "zc", "cn", "ja", "jp", "zh", "sc", "tc"];

/// Canonical engine language token for a configured language value.
///
/// Locale identifiers from executable resources, ISO-style tags and the
/// engine's own resource suffix tokens all map to one of the canonical
/// tokens (`ja`, `en`, `zc`) or the lowercased input when unknown.
pub fn language_tag(language: &str) -> String {
    let lower = language.trim().to_ascii_lowercase();
    match lower.as_str() {
        "1041" | "ja" | "jp" | "jpn" | "japanese" | "default" => "ja".to_string(),
        "1033" | "en" | "eng" | "english" => "en".to_string(),
        "2052" | "zh" | "zh-cn" | "zh_cn" | "cn" | "zc" | "sc"
        | "chinese" | "schinese" | "simplified" => "zc".to_string(),
        other => other.to_string(),
    }
}

/// Human-readable label for a canonical language token.
pub fn language_label(tag: &str) -> String {
    match tag {
        "ja" => "Japanese".to_string(),
        "en" => "English".to_string(),
        "zc" => "Simplified Chinese".to_string(),
        "" => "Default".to_string(),
        other => other.to_ascii_uppercase(),
    }
}

/// One selectable language derived from the running game's resources.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanguageOption {
    /// Canonical token used for resource variants (`ja`, `en`, `zc`, ...).
    pub tag: String,
    /// Value stored in [`GlobalConfig::language`] when selected.
    pub language: String,
    /// Display label for the language list.
    pub label: String,
}

fn canonical_variant_tag(tag: &str) -> String {
    match tag {
        "jp" | "jpn" => "ja".to_string(),
        "cn" | "zh" | "sc" | "chinese" | "schinese" => "zc".to_string(),
        other => other.to_string(),
    }
}

/// Display size and scale configuration.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScreenConfig {
    /// Canonical design width assets are authored at.
    pub base_width: u32,
    /// Canonical design height assets are authored at.
    pub base_height: u32,
    /// Display scale relative to the base resolution.
    pub scale: f32,
    /// Explicit host frame width, or `None` to derive it from `scale`.
    pub frame_width: Option<u32>,
    /// Explicit host frame height, or `None` to derive it from `scale`.
    pub frame_height: Option<u32>,
}

impl ScreenConfig {
    /// Host frame size after applying the display scale or explicit override.
    pub fn frame_size(&self) -> (u32, u32) {
        let scale_w = (self.base_width as f32 * self.scale).round().max(1.0) as u32;
        let scale_h = (self.base_height as f32 * self.scale).round().max(1.0) as u32;
        (
            self.frame_width.unwrap_or(scale_w).max(1),
            self.frame_height.unwrap_or(scale_h).max(1),
        )
    }

    /// Coordinate mapping from the base resolution to the host frame.
    pub fn mapping(&self) -> DisplayMapping {
        let (frame_width, frame_height) = self.frame_size();
        DisplayMapping::new(
            self.base_width,
            self.base_height,
            frame_width,
            frame_height,
        )
    }

    /// Content viewport of the base aspect inside the host frame, as
    /// `(x, y, width, height)` in host-frame coordinates. Frames that keep the
    /// base aspect fill the whole frame; other aspect ratios are letterboxed.
    pub fn content_rect(&self) -> (f64, f64, f64, f64) {
        let (frame_width, frame_height) = self.frame_size();
        let base_width = f64::from(self.base_width.max(1));
        let base_height = f64::from(self.base_height.max(1));
        let frame_width_f = f64::from(frame_width.max(1));
        let frame_height_f = f64::from(frame_height.max(1));
        let same_aspect = u64::from(self.base_width.max(1))
            .saturating_mul(u64::from(frame_height.max(1)))
            == u64::from(self.base_height.max(1))
                .saturating_mul(u64::from(frame_width.max(1)));
        if same_aspect {
            return (0.0, 0.0, frame_width_f, frame_height_f);
        }
        let scale = (frame_width_f / base_width).min(frame_height_f / base_height);
        let content_width = base_width * scale;
        let content_height = base_height * scale;
        (
            (frame_width_f - content_width) / 2.0,
            (frame_height_f - content_height) / 2.0,
            content_width,
            content_height,
        )
    }

    /// Convert a host-frame point to base-resolution coordinates. Points
    /// outside the host-frame content viewport are rejected so callers can
    /// ignore input that fell on a letterbox bar or outside the window.
    pub fn pointer_to_base(&self, x: f64, y: f64) -> Option<(f64, f64)> {
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        let (offset_x, offset_y, width, height) = self.content_rect();
        if width <= 0.0 || height <= 0.0 {
            return None;
        }
        if x < offset_x || y < offset_y || x > offset_x + width || y > offset_y + height {
            return None;
        }
        let base_width = f64::from(self.base_width.max(1));
        let base_height = f64::from(self.base_height.max(1));
        let base_x = (x - offset_x) * base_width / width;
        let base_y = (y - offset_y) * base_height / height;
        if !base_x.is_finite()
            || !base_y.is_finite()
            || base_x < 0.0
            || base_y < 0.0
            || base_x > base_width
            || base_y > base_height
        {
            return None;
        }
        Some((base_x, base_y))
    }
}

/// Coordinate mapping between the base design resolution and a host frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DisplayMapping {
    pub base_width: u32,
    pub base_height: u32,
    pub frame_width: u32,
    pub frame_height: u32,
}

impl DisplayMapping {
    pub fn new(base_width: u32, base_height: u32, frame_width: u32, frame_height: u32) -> Self {
        Self {
            base_width: base_width.max(1),
            base_height: base_height.max(1),
            frame_width: frame_width.max(1),
            frame_height: frame_height.max(1),
        }
    }

    pub fn scale_x(&self) -> f32 {
        self.frame_width as f32 / self.base_width as f32
    }

    pub fn scale_y(&self) -> f32 {
        self.frame_height as f32 / self.base_height as f32
    }

    /// Map a base-resolution point onto the host frame.
    pub fn map_point(&self, x: f32, y: f32) -> (f32, f32) {
        (x * self.scale_x(), y * self.scale_y())
    }

    /// Top-left corner of an image placed by its anchor point, in host
    /// coordinates. A layer position names the image's anchor point, and the
    /// image's own anchor offset is expressed in base-resolution pixels.
    pub fn image_top_left(&self, anchor: [i32; 2], position: [f32; 2]) -> (f32, f32) {
        self.map_point(
            position[0] + anchor[0] as f32,
            position[1] + anchor[1] as f32,
        )
    }

    /// Scale a base-resolution length horizontally.
    pub fn map_length_x(&self, length: i32) -> f32 {
        length as f32 * self.scale_x()
    }

    /// Scale a base-resolution length vertically.
    pub fn map_length_y(&self, length: i32) -> f32 {
        length as f32 * self.scale_y()
    }
}

/// Text presentation configuration.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextConfig {
    /// Microseconds per revealed message character.
    pub reveal_micros: u64,
    /// Body font target fraction of the base frame height when no explicit
    /// font size is configured.
    pub font_fraction: f32,
    /// Explicit body font em size, overriding the fraction when set.
    pub font_size: Option<u16>,
}

impl Default for TextConfig {
    fn default() -> Self {
        Self {
            reveal_micros: DEFAULT_TEXT_REVEAL_MICROS,
            font_fraction: DEFAULT_FONT_FRACTION,
            font_size: None,
        }
    }
}

/// Volume defaults in whole percentages (`0..=100`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioConfig {
    pub master: u8,
    pub bgm: u8,
    pub se: u8,
    pub voice: u8,
    /// System sound volume (`System Sounds` row).
    pub system: u8,
    pub voice_policy: VoiceInterrupt,
    /// Independent from how simultaneous voice commands are mixed.
    pub stop_on_page: bool,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            master: DEFAULT_VOLUME,
            bgm: DEFAULT_VOLUME,
            se: DEFAULT_VOLUME,
            voice: DEFAULT_VOLUME,
            system: DEFAULT_VOLUME,
            voice_policy: VoiceInterrupt::Interrupt,
            stop_on_page: false,
        }
    }
}

/// Reading-mode timing and skip coverage settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadingConfig {
    /// Wait after the line reveal completes before auto mode advances.
    pub auto_wait_micros: u64,
    pub per_character_micros:u64,
    /// Minimum interval between lines while skip mode advances.
    pub skip_interval_micros: u64,
    /// Whether skip mode also advances unread lines outside a skip scope.
    pub skip_unread: bool,
}

impl ReadingConfig{
    pub(crate) fn auto_delay(&self,characters:usize)->u64{
        self.auto_wait_micros.saturating_add(self.per_character_micros.saturating_mul(characters as u64))
    }
}

impl Default for ReadingConfig {
    fn default() -> Self {
        Self {
            auto_wait_micros: DEFAULT_AUTO_WAIT_MICROS,
            per_character_micros:0,
            skip_interval_micros: DEFAULT_SKIP_INTERVAL_MICROS,
            skip_unread: false,
        }
    }
}

/// Decoded options-screen values backed by the A/B initializers.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(default)]
pub struct OptionsConfig {
    pub window_mode: String,
    pub font_style: String,
    pub window_color: String,
    pub previously_read_mode: String,
    pub read_text_color: String,
    pub text_speed: u16,
    pub shortcut_menu: String,
    pub skip_mode: String,
    pub fast_forward_speed: u8,
    pub choices_position: String,
    pub initial_cursor_position: String,
    pub controller_rumble: String,
    pub touch_skip: String,
    pub touch_rewind: String,
    pub jump_forward: String,
    pub jump_backward: String,
    pub keyboard_skip: String,
    pub keyboard_rewind: String,
    pub quick_save: String,
    pub quick_load: String,
    pub keyboard_log: String,
    pub mouse_hide_window: String,
    pub mouse_system_menu: String,
    pub mouse_wheel_button: String,
    pub mouse_wheel_up: String,
    pub mouse_wheel_down: String,
    pub mouse_return_button: String,
    pub mouse_gestures: String,
    pub mouse_snap_pointer: String,
}

impl Default for OptionsConfig {
    fn default() -> Self {
        Self {
            window_mode: "fullscreen".to_string(),
            font_style: "gothic".to_string(),
            window_color: "aqua".to_string(),
            previously_read_mode: "off".to_string(),
            read_text_color: "yellow".to_string(),
            text_speed: 0,
            shortcut_menu: "all".to_string(),
            skip_mode: "skip".to_string(),
            fast_forward_speed: 4,
            choices_position: "bottom".to_string(),
            initial_cursor_position: "yes".to_string(),
            controller_rumble: "disable".to_string(),
            touch_skip: "disable".to_string(),
            touch_rewind: "disable".to_string(),
            jump_forward: "disable".to_string(),
            jump_backward: "disable".to_string(),
            keyboard_skip: "disable".to_string(),
            keyboard_rewind: "disable".to_string(),
            quick_save: "disable".to_string(),
            quick_load: "disable".to_string(),
            keyboard_log: "disable".to_string(),
            mouse_hide_window: "disable".to_string(),
            mouse_system_menu: "right_click".to_string(),
            mouse_wheel_button: "disable".to_string(),
            mouse_wheel_up: "disable".to_string(),
            mouse_wheel_down: "disable".to_string(),
            mouse_return_button: "disable".to_string(),
            mouse_gestures: "enable".to_string(),
            mouse_snap_pointer: "disable".to_string(),
        }
    }
}

/// Profile-driven animated message indicator geometry and cadence.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MessageIndicatorConfig {
    pub word: u16,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub frame_width: u32,
    pub frame_height: u32,
    pub frames: u32,
    pub frame_interval_ms: u32,
}

/// One profile-driven pixel-stamped text shadow pass.
#[derive(Clone, Debug, PartialEq)]
pub struct TextShadowPass {
    pub color: [u8; 3],
    pub alpha: u8,
    pub offset: [i8; 2],
}

/// Profile-driven ordered pixel-stamped text shadow passes.
#[derive(Clone, Debug, PartialEq)]
pub struct TextShadowConfig {
    pub passes: Vec<TextShadowPass>,
}

/// Message-window colour, opacity and transition settings.
#[derive(Clone, Debug, PartialEq)]
pub struct MessageConfig {
    /// Opacity multiplier applied to the window frame.
    pub window_alpha: f32,
    /// Optional RGB tint multiplied into the frame.
    pub window_tint: Option<[u8; 3]>,
    /// Optional RGB text colour; when absent the window contrast decides.
    pub text_color: Option<[u8; 3]>,
    /// Optional RGB speaker colour; falls back to the text colour.
    pub speaker_color: Option<[u8; 3]>,
    /// Opacity multiplier applied to the advance cursor.
    pub cursor_alpha: f32,
    /// Microseconds used by `FADE_WINDOW` when no explicit duration is given.
    pub fade_micros: u64,
    /// Optional profile-driven message indicator sprite and placement.
    pub indicator: Option<MessageIndicatorConfig>,
    /// Optional profile-driven pixel-offset shadow for message text.
    pub text_shadow: Option<TextShadowConfig>,
}

impl Default for MessageConfig {
    fn default() -> Self {
        Self {
            window_alpha: 1.0,
            window_tint: None,
            text_color: None,
            speaker_color: None,
            cursor_alpha: 1.0,
            fade_micros: DEFAULT_WINDOW_FADE_MICROS,
            indicator: None,
            text_shadow: None,
        }
    }
}

/// Layout geometry expressed in fractions of the base frame, so the same
/// configuration applies to every host frame through [`DisplayMapping`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UiLayout {
    pub message_band_top: f32,
    pub message_text_left: f32,
    pub message_text_top: f32,
    pub message_right_panel: f32,
    pub message_speaker_left: f32,
    pub message_speaker_top: f32,
    pub message_tab_padding: f32,
    /// Optional target rectangle as fractions `[x, y, width, height]` of the
    /// base frame. When absent the frame keeps its aspect and sits bottom
    /// aligned.
    pub message_frame: Option<[f32; 4]>,
    pub indicator_right_margin: f32,
    pub indicator_bottom_margin: f32,
    pub title_logo_top: f32,
    pub title_logo_x_offset: f32,
    pub title_menu_band_top: f32,
    pub title_menu_anchor_x: f32,
    pub title_menu_normal_x: f32,
    pub title_menu_first_top: f32,
    pub title_menu_row_step: f32,
    pub title_bar_alpha: f32,
    pub title_animation_ticks: u32,
    pub title_transition_ticks: u32,
    /// Whether the title screen carries an animated snow layer.
    pub title_snow: bool,
    /// Zero-based initial title-menu selection, when the game preselects one.
    pub title_initial_selection: Option<usize>,
}

impl Default for UiLayout {
    /// Neutral layout: all geometry is supplied by the executable-keyed
    /// behavior profile (`ui_layout_model`). Without a profile a UI subsystem
    /// has no assumed coordinates, selection or decoration of any work.
    fn default() -> Self {
        Self {
            message_band_top: 0.0,
            message_text_left: 0.0,
            message_text_top: 0.0,
            message_right_panel: 0.0,
            message_speaker_left: 0.0,
            message_speaker_top: 0.0,
            message_tab_padding: 0.0,
            message_frame: None,
            indicator_right_margin: 0.0,
            indicator_bottom_margin: 0.0,
            title_logo_top: 0.0,
            title_logo_x_offset: 0.0,
            title_menu_band_top: 0.0,
            title_menu_anchor_x: 0.0,
            title_menu_normal_x: 0.0,
            title_menu_first_top: 0.0,
            title_menu_row_step: 0.0,
            title_bar_alpha: 0.0,
            title_animation_ticks: 1,
            title_transition_ticks: 1,
            title_snow: false,
            title_initial_selection: None,
        }
    }
}

impl UiLayout {
    /// Apply geometry and title behavior from a behavior profile.
    pub fn apply_model(&mut self, model: &UiLayoutModel) {
        if let Some(value) = model.message_band_top {
            self.message_band_top = value;
        }
        if let Some(value) = model.message_text_left {
            self.message_text_left = value;
        }
        if let Some(value) = model.message_text_top {
            self.message_text_top = value;
        }
        if let Some(value) = model.message_right_panel {
            self.message_right_panel = value;
        }
        if let Some(value) = model.message_speaker_left {
            self.message_speaker_left = value;
        }
        if let Some(value) = model.message_speaker_top {
            self.message_speaker_top = value;
        }
        if let Some(value) = model.message_tab_padding {
            self.message_tab_padding = value;
        }
        if let Some(value) = model.message_frame {
            self.message_frame = Some(value);
        }
        if let Some(value) = model.indicator_right_margin {
            self.indicator_right_margin = value;
        }
        if let Some(value) = model.indicator_bottom_margin {
            self.indicator_bottom_margin = value;
        }
        if let Some(value) = model.title_logo_top {
            self.title_logo_top = value;
        }
        if let Some(value) = model.title_logo_x_offset {
            self.title_logo_x_offset = value;
        }
        if let Some(value) = model.title_menu_band_top {
            self.title_menu_band_top = value;
        }
        if let Some(value) = model.title_menu_anchor_x {
            self.title_menu_anchor_x = value;
        }
        if let Some(value) = model.title_menu_normal_x {
            self.title_menu_normal_x = value;
        }
        if let Some(value) = model.title_menu_first_top {
            self.title_menu_first_top = value;
        }
        if let Some(value) = model.title_menu_row_step {
            self.title_menu_row_step = value;
        }
        if let Some(value) = model.title_bar_alpha {
            self.title_bar_alpha = value;
        }
        if let Some(value) = model.title_animation_ticks {
            self.title_animation_ticks = value;
        }
        if let Some(value) = model.title_transition_ticks {
            self.title_transition_ticks = value;
        }
        if let Some(value) = model.title_snow {
            self.title_snow = value;
        }
        self.title_initial_selection = model.title_initial_selection;
    }
    pub fn message_band_top(&self, height: u32) -> i32 {
        (height as f32 * self.message_band_top).round() as i32
    }

    pub fn message_text_left(&self, width: u32) -> i32 {
        (width as f32 * self.message_text_left).round() as i32
    }

    pub fn message_text_top(&self, height: u32) -> i32 {
        self.message_band_top(height)
            .saturating_add((height as f32 * self.message_text_top).round() as i32)
    }

    pub fn message_right_panel(&self, width: u32) -> i32 {
        (width as f32 * self.message_right_panel).round() as i32
    }

    pub fn message_speaker_left(&self, width: u32) -> i32 {
        (width as f32 * self.message_speaker_left).round() as i32
    }

    pub fn message_speaker_top(&self, height: u32) -> i32 {
        (height as f32 * self.message_speaker_top).round() as i32
    }

    pub fn message_tab_padding(&self, width: u32) -> i32 {
        (width as f32 * self.message_tab_padding).round() as i32
    }

    pub fn indicator_right_margin(&self, width: u32) -> i32 {
        (width as f32 * self.indicator_right_margin).round() as i32
    }

    pub fn indicator_bottom_margin(&self, height: u32) -> i32 {
        (height as f32 * self.indicator_bottom_margin).round() as i32
    }
}

/// Diagnostics attached to a parsed configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigDiagnostics {
    pub system_files: usize,
    pub text_files: usize,
    pub preserved_files: usize,
    pub preserved_bytes: usize,
    pub invalid_fields: usize,
    pub invalid_save_root: usize,
    pub unknown_fields: usize,
    pub native_config_files: usize,
    pub native_config_blocks: usize,
    pub native_config_trailing_bytes: usize,
    pub resolution_from_assets: bool,
    pub language_from_profile: bool,
}

/// One field that could not be applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigIssue {
    pub key: String,
    pub message: String,
}

/// Complete global configuration.
#[derive(Clone, Debug, PartialEq)]
pub struct GlobalConfig {
    pub language: String,
    /// Host startup overrides survive a preferences reset and stay out of
    /// the game's native configuration files.
    pub font_fallback: bool,
    pub skip_movies: bool,
    pub font_family: Option<String>,
    pub save_root: String,
    pub screen: ScreenConfig,
    pub text: TextConfig,
    pub audio: AudioConfig,
    pub reading: ReadingConfig,
    pub options: OptionsConfig,
    pub layout: UiLayout,
    pub message: MessageConfig,
    pub task: crate::task::TaskCompatConfig,
    pub catalog: VariantCatalog,
    pub runtime_model: Option<RuntimeModel>,
    pub extra: BTreeMap<String, String>,
    pub diagnostics: ConfigDiagnostics,
}

/// Host UI language tag used when configuration carries no explicit language.
fn os_language_tag(model: Option<&RuntimeModel>) -> Option<String> {
    #[cfg(windows)]
    {
        unsafe extern "system" {
            fn GetUserDefaultUILanguage() -> u16;
        }
        let lcid = unsafe { GetUserDefaultUILanguage() } & 0x03ff;
        if let Some(model) = model {
            return model.os_language(lcid).map(str::to_owned);
        }
        match lcid {
            0x04 => Some("zc".to_string()),
            0x09 => Some("en".to_string()),
            0x11 => Some("ja".to_string()),
            _ => None,
        }
    }
    #[cfg(not(windows))]
    {
        let _ = model;
        None
    }
}


impl GlobalConfig {
    /// Engine fallback configuration at the given host dimensions.
    pub fn with_frame(width: u32, height: u32) -> Self {
        let width = width.max(1);
        let height = height.max(1);
        Self {
            language: "default".to_string(),
            font_fallback:true,
            skip_movies:false,
            font_family: None,
            save_root: String::new(),
            screen: ScreenConfig {
                base_width: width,
                base_height: height,
                scale: 1.0,
                frame_width: None,
                frame_height: None,
            },
            text: TextConfig::default(),
            audio: AudioConfig::default(),
            reading: ReadingConfig::default(),
            options: OptionsConfig::default(),
            layout: UiLayout::default(),
            message: MessageConfig::default(),
            task: crate::task::TaskCompatConfig::default(),
            catalog: VariantCatalog::new(),
            runtime_model: None,
            extra: BTreeMap::new(),
            diagnostics: ConfigDiagnostics::default(),
        }
    }

    /// Defaults derived from the engine profile and the running game's
    /// resources.
    pub fn engine_defaults(profile: Option<&EngineProfile>, index: &ResourceIndex) -> Self {
        let mut diagnostics = ConfigDiagnostics::default();
        let behavior = profile.and_then(EngineProfile::behavior);
        let runtime_model = behavior
            .as_ref()
            .and_then(|behavior| behavior.runtime_model.clone());
        let (base_width, base_height) = match detect_base_resolution(index) {
            Some(width) => {
                diagnostics.resolution_from_assets = true;
                (width, base_height_for(width))
            }
            None => (ENGINE_FALLBACK_WIDTH, ENGINE_FALLBACK_HEIGHT),
        };
        let profile_language = profile
            .and_then(|engine| engine.default_language())
            .unwrap_or_else(|| "default".to_string());
        let profile_language = runtime_model
            .as_ref()
            .and_then(|model| model.canonical_language(&profile_language))
            .map(str::to_owned)
            .unwrap_or(profile_language);
        let language = if let Some(tag) = os_language_tag(runtime_model.as_ref()) {
            tag
        } else if profile_language != "default" {
            diagnostics.language_from_profile = true;
            profile_language
        } else {
            "default".to_string()
        };
        let mut message = MessageConfig::default();
        let mut text = TextConfig::default();
        let mut layout = UiLayout::default();
        if let Some(model) = behavior
            .as_ref()
            .and_then(|behavior| behavior.ui_layout_model.as_ref())
        {
            layout.apply_model(model);
        }
        if let Some(model) = behavior
            .as_ref()
            .and_then(|behavior| behavior.message_window_model.as_ref())
        {
            if let Some(tint) = model.tint {
                message.window_tint = Some(tint);
            }
            if let Some(alpha) = model.alpha {
                message.window_alpha = f32::from(alpha) / 255.0;
            }
            if let Some(placement) = &model.placement {
                layout.message_frame = Some([
                    placement.x / placement.reference_width as f32,
                    placement.y / placement.reference_height as f32,
                    placement.width / placement.reference_width as f32,
                    placement.height / placement.reference_height as f32,
                ]);
            }
            if let Some(value) = model.text_left {
                layout.message_text_left = value;
            }
            if let Some(value) = model.text_top {
                layout.message_text_top = value;
            }
            if let Some(value) = model.speaker_left {
                layout.message_speaker_left = value;
            }
            if let Some(value) = model.speaker_top {
                layout.message_speaker_top = value;
            }
            if let Some(color) = model.text_color {
                message.text_color = Some(color);
            }
            if let Some(color) = model.speaker_color {
                message.speaker_color = Some(color);
            }
            if let Some(size) = model.font_size {
                text.font_size = Some(size);
            }
            if let Some(shadow) = &model.text_shadow {
                message.text_shadow = Some(TextShadowConfig {
                    passes: shadow
                        .passes
                        .iter()
                        .map(|pass| TextShadowPass {
                            color: pass.color.unwrap_or([0, 0, 0]),
                            alpha: pass.alpha.unwrap_or(0),
                            offset: pass.offset,
                        })
                        .collect(),
                });
            }
            if let Some(indicator) = &model.indicator {
                message.indicator = Some(MessageIndicatorConfig {
                    word: indicator.word,
                    x: indicator.x / indicator.reference_width as f32,
                    y: indicator.y / indicator.reference_height as f32,
                    width: indicator.frame_width as f32 / indicator.reference_width as f32,
                    height: indicator.frame_height as f32 / indicator.reference_height as f32,
                    frame_width: indicator.frame_width,
                    frame_height: indicator.frame_height,
                    frames: indicator.frames,
                    frame_interval_ms: indicator.frame_interval_ms,
                });
            }
        }
        Self {
            language,
            font_fallback:true,
            skip_movies:false,
            font_family: None,
            save_root: String::new(),
            screen: ScreenConfig {
                base_width,
                base_height,
                scale: 1.0,
                frame_width: None,
                frame_height: None,
            },
            text,
            audio: AudioConfig::default(),
            reading: ReadingConfig::default(),
            options: runtime_model.as_ref().and_then(|r|r.options.clone()).unwrap_or_default(),
            layout,
            message,
            task: crate::task::TaskCompatConfig::default(),
            catalog: VariantCatalog::new(),
            runtime_model,
            extra: BTreeMap::new(),
            diagnostics,
        }
    }

    /// Engine fallback configuration (used before resources are known).
    pub fn fallback() -> Self {
        Self::with_frame(ENGINE_FALLBACK_WIDTH, ENGINE_FALLBACK_HEIGHT)
    }

    pub fn with_language(mut self, language: impl Into<String>) -> Self {
        self.language = language.into();
        self
    }

    pub fn with_catalog(mut self, catalog: VariantCatalog) -> Self {
        self.catalog = catalog;
        self
    }

    pub fn with_font_family(mut self, family: impl Into<String>) -> Self {
        self.font_family = Some(family.into());
        self
    }

    pub fn with_scale(mut self, scale: f32) -> Self {
        self.screen.scale = scale;
        self
    }

    pub fn with_base_resolution(mut self, width: u32, height: u32) -> Self {
        self.screen.base_width = width.max(1);
        self.screen.base_height = height.max(1);
        self
    }

    /// Resource variant request implied by this configuration.
    pub fn variant_request(&self) -> VariantRequest {
        VariantRequest {
            language: Some(self.language.clone()),
            resolution: Some((self.screen.base_width, self.screen.base_height)),
        }
    }

    /// Open a resource index using this configuration's variant request.
    pub fn open_resources(
        &self,
        root: impl AsRef<Path>,
        exe: Option<&crate::exe::ExeImage>,
        catalog: &VariantCatalog,
    ) -> Result<ResourceIndex, LucaError> {
        ResourceIndex::open_with_variants(root, exe, catalog, self.variant_request())
    }

    /// Canonical tag of the configured language.
    pub fn language_tag(&self) -> String {
        self.canonical_language(&self.language)
    }

    fn canonical_language(&self, value: &str) -> String {
        self.runtime_model
            .as_ref()
            .and_then(|model| model.canonical_language(value))
            .map(str::to_owned)
            .unwrap_or_else(|| language_tag(value))
    }

    pub fn language_label(&self, tag: &str) -> String {
        self.runtime_model
            .as_ref()
            .and_then(|model| model.label(tag))
            .map(str::to_owned)
            .unwrap_or_else(|| language_label(tag))
    }

    fn variant_tag(&self, token: &str) -> Option<String> {
        if let Some(model) = self.runtime_model.as_ref()
            && let Some(tag) = model.variant_language(token)
        {
            return Some(tag.to_owned());
        }
        if LANGUAGE_VARIANT_TOKENS.contains(&token) {
            Some(canonical_variant_tag(token))
        } else {
            None
        }
    }

    fn split_entry_language<'a>(
        &self,
        name: &'a str,
        known: &BTreeSet<String>,
    ) -> (&'a str, Option<String>) {
        let model_tokens: Vec<&str> = self
            .runtime_model
            .as_ref()
            .map(|model| model.variant_tokens().collect())
            .unwrap_or_default();
        let has_token = |token: &str| {
            if self.runtime_model.is_some() {
                model_tokens.iter().any(|candidate| candidate.eq_ignore_ascii_case(token))
            } else {
                LANGUAGE_VARIANT_TOKENS.contains(&token)
            }
        };
        if let Some((base, suffix)) = name.rsplit_once('_') {
            let lower = suffix.to_ascii_lowercase();
            if !base.is_empty() && has_token(&lower) {
                return (base, self.variant_tag(&lower));
            }
        }
        let lower = name.to_ascii_lowercase();
        for code in if self.runtime_model.is_some() {
            model_tokens.clone()
        } else {
            LANGUAGE_VARIANT_TOKENS.to_vec()
        } {
            let code_lower = code.to_ascii_lowercase();
            if lower.ends_with(&code_lower) && name.len() > code.len() {
                let prefix = &name[..name.len() - code.len()];
                if prefix.ends_with(|ch: char| ch.is_ascii_alphabetic()) && known.contains(prefix) {
                    return (prefix, self.variant_tag(&code_lower));
                }
            }
        }
        (name, None)
    }

    /// Languages available in the running game's resources, default first.
    pub fn available_languages(&self, index: &ResourceIndex) -> Vec<LanguageOption> {
        let names = index.named_entries();
        let known: BTreeSet<String> = names.iter().cloned().collect();
        let mut tags: BTreeSet<String> = BTreeSet::new();
        for name in &names {
            if let (_, Some(tag)) = self.split_entry_language(name, &known) {
                tags.insert(tag);
            }
        }
        let default_tag = self
            .runtime_model
            .as_ref()
            .and_then(|model| model.default_language().map(str::to_owned))
            .unwrap_or_else(|| "ja".to_string());
        tags.insert(default_tag);
        let current = self.language_tag();
        tags.insert(current.clone());
        let preferred: Vec<String> = self
            .runtime_model
            .as_ref()
            .map(|model| model.preferred_order.clone())
            .filter(|order| !order.is_empty())
            .unwrap_or_else(|| vec!["ja".to_string(), "en".to_string(), "zc".to_string()]);
        let mut ordered: Vec<String> = Vec::new();
        for preferred in preferred {
            if tags.remove(&preferred) {
                ordered.push(preferred);
            }
        }
        ordered.extend(tags);
        ordered
            .into_iter()
            .map(|tag| LanguageOption {
                language: tag.clone(),
                label: self.language_label(&tag),
                tag,
            })
            .collect()
    }

    /// Select the UI entry names that match the configured language and base
    /// resolution, keeping untagged entries when no matching variant exists.
    pub fn select_ui_names(&self, index: &ResourceIndex) -> Vec<String> {
        let active_resolution = Some((self.screen.base_width, self.screen.base_height));
        let active_tag = self.language_tag();
        let names = index.named_entries();
        let known: BTreeSet<String> = names.iter().cloned().collect();
        let mut groups: BTreeMap<String, Vec<(String, Option<String>)>> = BTreeMap::new();
        for name in names {
            let (base, suffix_tag) = self.split_entry_language(&name, &known);
            let logical = self.catalog.logical_name(base);
            groups.entry(logical).or_default().push((name, suffix_tag));
        }
        let mut selected = Vec::new();
        for (_logical, mut entries) in groups {
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            let mut best: Option<((u8, u8), String)> = None;
            for (name, suffix_tag) in entries {
                let traits = self.catalog.traits_of(&name);
                let candidate_tag = suffix_tag.or_else(|| {
                    traits
                        .language
                        .as_deref()
                        .map(|tag| self.canonical_language(tag))
                });
                let language_score = match candidate_tag {
                    Some(tag) if tag == active_tag => 2u8,
                    Some(_) => 0u8,
                    None => {
                        let default_tag = self
                            .runtime_model
                            .as_ref()
                            .and_then(|model| model.default_language())
                            .unwrap_or("ja");
                        if active_tag == default_tag {
                            2u8
                        } else {
                            1u8
                        }
                    }
                };
                let resolution_score = match traits.resolution {
                    Some(resolution) if Some(resolution) == active_resolution => 2u8,
                    Some(_) => 0,
                    None => 1,
                };
                if language_score == 0 || resolution_score == 0 {
                    continue;
                }
                let score = (language_score, resolution_score);
                if best.as_ref().is_none_or(|(current, _)| score > *current) {
                    best = Some((score, name.clone()));
                }
            }
            if let Some((_, name)) = best {
                selected.push(name);
            }
        }
        selected.sort();
        selected
    }

    /// Resolve the body face from this configuration's text settings.
    pub fn body_font(&self, resources: &ResourceIndex) -> Option<FontFace> {
        let language = self.language_tag();
        let language_hint = self
            .runtime_model
            .as_ref()
            .and_then(|model| model.font_hint(&language))
            .map(str::to_owned)
            .or_else(|| (language == "zc").then(|| "zc".to_string()));
        let family=self.font_family.as_deref().or_else(||self.runtime_model.as_ref()?
            .font_styles.get(&self.options.font_style).map(String::as_str));
        FontFace::load_body_with_options(
            resources,
            &self.text,
            self.screen.base_height,
            family,
            language_hint.as_deref(),
            self.font_fallback,
        )
    }

    // Keep the original intervals as calibration. The response between
    // settings is provisional. Highest speed can reveal a complete span.
    pub(crate) fn text_delay(&self)->u64{
        self.text.reveal_micros.saturating_mul(u64::from(17u16.saturating_sub(self.options.text_speed)))/17
    }

    pub(crate) fn fast_delay(&self,forced:bool)->u64{
        if forced{return 0}
        self.reading.skip_interval_micros.saturating_mul(u64::from(8u8.saturating_sub(self.options.fast_forward_speed)))/4
    }

    fn preference_key(field:&str)->bool {
        matches!(field,"language"|"font_family")
            || ["options.","audio.","text.","reading.","message."].iter().any(|prefix|field.starts_with(prefix))
    }

    /// Preserve only UI preferences in the progress store. A prior launch
    /// cannot select a directory, an audio device, or a host output extent.
    pub(crate) fn preferences(&self)->String{
        self.write_text().lines().filter(|line|line.split_once('=').is_some_and(|(key,_)|
            Self::preference_key(key) && !self.extra.contains_key(key))).collect::<Vec<_>>().join("\n")
    }

    pub(crate) fn apply_preferences(&mut self,fields:&str)->bool{
        if fields.is_empty() || fields.len()>65536 || !fields.lines().all(|line|line.split_once('=')
            .is_some_and(|(key,_)|Self::preference_key(key))) {return false}
        let mut candidate=self.clone();
        if !candidate.read_text(fields).is_empty() || candidate.extra!=self.extra {return false}
        *self=candidate;
        true
    }

    /// Parse `key=value` configuration text over the current values.
    pub fn read_text(&mut self, text: &str) -> Vec<ConfigIssue> {
        let mut issues = Vec::new();
        for (line_index, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                self.diagnostics.invalid_fields += 1;
                issues.push(ConfigIssue {
                    key: format!("line:{}", line_index + 1),
                    message: "line is not a key=value pair".to_string(),
                });
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim();
            if key.is_empty() {
                self.diagnostics.invalid_fields += 1;
                issues.push(ConfigIssue {
                    key: format!("line:{}", line_index + 1),
                    message: "empty key".to_string(),
                });
                continue;
            }
            if let Err(message) = self.apply_field(&key, value) {
                self.diagnostics.invalid_fields += 1;
                if key == "save_root" {
                    self.diagnostics.invalid_save_root += 1;
                }
                issues.push(ConfigIssue { key, message });
            }
        }
        issues
    }

    fn apply_field(&mut self, key: &str, value: &str) -> Result<(), String> {
        match key {
            "language" => {
                if value.is_empty() {
                    return Err("language must not be empty".to_string());
                }
                self.language = value.to_string();
            }
            "font_family" => {
                self.font_family = if value.is_empty() {
                    None
                } else {
                    Some(value.to_string())
                };
            }
            "save_root" => {
                crate::save::validate_save_root(value)?;
                self.save_root = value.to_string();
            }
            "screen.base_width" => {
                self.screen.base_width = parse_dimension(value)?;
            }
            "screen.base_height" => {
                self.screen.base_height = parse_dimension(value)?;
            }
            "screen.scale" => {
                let parsed: f32 = value
                    .parse()
                    .map_err(|_| "screen.scale is not a number".to_string())?;
                if !parsed.is_finite() || !(MIN_SCALE..=MAX_SCALE).contains(&parsed) {
                    return Err("screen.scale is outside its range".to_string());
                }
                self.screen.scale = parsed;
            }
            "screen.width" => {
                self.screen.frame_width = Some(parse_dimension(value)?);
            }
            "screen.height" => {
                self.screen.frame_height = Some(parse_dimension(value)?);
            }
            "text.reveal_micros" => {
                let parsed: u64 = value
                    .parse()
                    .map_err(|_| "text.reveal_micros is not an integer".to_string())?;
                if parsed > 10_000_000 {
                    return Err("text.reveal_micros is outside its range".to_string());
                }
                self.text.reveal_micros = parsed;
            }
            "text.font_fraction" => {
                let parsed: f32 = value
                    .parse()
                    .map_err(|_| "text.font_fraction is not a number".to_string())?;
                if !parsed.is_finite() || !(0.001..=0.5).contains(&parsed) {
                    return Err("text.font_fraction is outside its range".to_string());
                }
                self.text.font_fraction = parsed;
            }
            "text.font_size" => {
                let parsed: u16 = value
                    .parse()
                    .map_err(|_| "text.font_size is not an integer".to_string())?;
                if parsed == 0 || parsed > 512 {
                    return Err("text.font_size is outside its range".to_string());
                }
                self.text.font_size = Some(parsed);
            }
            "audio.master" => self.audio.master = parse_volume(value)?,
            "audio.bgm" => self.audio.bgm = parse_volume(value)?,
            "audio.se" => self.audio.se = parse_volume(value)?,
            "audio.voice" => self.audio.voice = parse_volume(value)?,
            "audio.system" => self.audio.system = parse_volume(value)?,
            "audio.stop_on_page" => self.audio.stop_on_page = parse_bool(value,key)?,
            "audio.voice_policy" => {
                self.audio.voice_policy = match value.to_ascii_lowercase().as_str() {
                    "interrupt" => VoiceInterrupt::Interrupt,
                    "ignore" => VoiceInterrupt::Ignore,
                    "mix" => VoiceInterrupt::Mix,
                    _ => return Err("audio.voice_policy is not interrupt, ignore or mix".to_string()),
                };
            }
            "reading.per_character_micros" => self.reading.per_character_micros=parse_delay(value,key)?,
            "reading.auto_wait_micros" => {
                self.reading.auto_wait_micros = parse_delay(value, key)?;
            }
            "reading.skip_interval_micros" => {
                self.reading.skip_interval_micros = parse_delay(value, key)?;
            }
            "reading.skip_unread" => {
                self.reading.skip_unread = parse_bool(value, key)?;
            }
            "options.window_mode" => set_option_string(&mut self.options.window_mode, value, key)?,
            "options.font_style" => set_option_string(&mut self.options.font_style, value, key)?,
            "options.window_color" => set_option_string(&mut self.options.window_color, value, key)?,
            "options.previously_read_mode" => {
                set_option_string(&mut self.options.previously_read_mode, value, key)?;
            }
            "options.read_text_color" => {
                set_option_string(&mut self.options.read_text_color, value, key)?;
            }
            "options.text_speed" => {
                self.options.text_speed = parse_bounded_u16(value, key, 17)?;
            }
            "options.shortcut_menu" => {
                set_option_string(&mut self.options.shortcut_menu, value, key)?;
            }
            "options.skip_mode" => set_option_string(&mut self.options.skip_mode, value, key)?,
            "options.fast_forward_speed" => {
                self.options.fast_forward_speed = parse_bounded_u8(value, key, 8)?;
            }
            "options.choices_position" => {
                set_option_string(&mut self.options.choices_position, value, key)?;
            }
            "options.initial_cursor_position" => {
                set_option_string(&mut self.options.initial_cursor_position, value, key)?;
            }
            "options.controller_rumble" => {
                set_option_string(&mut self.options.controller_rumble, value, key)?;
            }
            "options.touch_skip" => set_option_string(&mut self.options.touch_skip, value, key)?,
            "options.touch_rewind" => {
                set_option_string(&mut self.options.touch_rewind, value, key)?;
            }
            "options.jump_forward" => {
                set_option_string(&mut self.options.jump_forward, value, key)?;
            }
            "options.jump_backward" => {
                set_option_string(&mut self.options.jump_backward, value, key)?;
            }
            "options.keyboard_skip" => {
                set_option_string(&mut self.options.keyboard_skip, value, key)?;
            }
            "options.keyboard_rewind" => {
                set_option_string(&mut self.options.keyboard_rewind, value, key)?;
            }
            "options.quick_save" => set_option_string(&mut self.options.quick_save, value, key)?,
            "options.quick_load" => set_option_string(&mut self.options.quick_load, value, key)?,
            "options.keyboard_log" => {
                set_option_string(&mut self.options.keyboard_log, value, key)?;
            }
            "options.mouse_hide_window" => {
                set_option_string(&mut self.options.mouse_hide_window, value, key)?;
            }
            "options.mouse_system_menu" => {
                set_option_string(&mut self.options.mouse_system_menu, value, key)?;
            }
            "options.mouse_wheel_button" => {
                set_option_string(&mut self.options.mouse_wheel_button, value, key)?;
            }
            "options.mouse_wheel_up" => {
                set_option_string(&mut self.options.mouse_wheel_up, value, key)?;
            }
            "options.mouse_wheel_down" => {
                set_option_string(&mut self.options.mouse_wheel_down, value, key)?;
            }
            "options.mouse_return_button" => {
                set_option_string(&mut self.options.mouse_return_button, value, key)?;
            }
            "options.mouse_gestures" => {
                set_option_string(&mut self.options.mouse_gestures, value, key)?;
            }
            "options.mouse_snap_pointer" => {
                set_option_string(&mut self.options.mouse_snap_pointer, value, key)?;
            }
            "layout.message_band_top" => {
                self.layout.message_band_top = parse_fraction(value, key)?;
            }
            "layout.message_text_left" => {
                self.layout.message_text_left = parse_fraction(value, key)?;
            }
            "layout.message_text_top" => {
                self.layout.message_text_top = parse_fraction(value, key)?;
            }
            "layout.message_right_panel" => {
                self.layout.message_right_panel = parse_fraction(value, key)?;
            }
            "layout.message_speaker_left" => {
                self.layout.message_speaker_left = parse_fraction(value, key)?;
            }
            "layout.message_speaker_top" => {
                self.layout.message_speaker_top = parse_fraction(value, key)?;
            }
            "layout.message_tab_padding" => {
                self.layout.message_tab_padding = parse_fraction(value, key)?;
            }
            "message.window_alpha" => {
                self.message.window_alpha = parse_fraction(value, key)?;
            }
            "message.cursor_alpha" => {
                self.message.cursor_alpha = parse_fraction(value, key)?;
            }
            "message.window_tint" => {
                self.message.window_tint = parse_color(value, key)?;
            }
            "message.text_color" => {
                self.message.text_color = parse_color(value, key)?;
            }
            "message.speaker_color" => {
                self.message.speaker_color = parse_color(value, key)?;
            }
            "message.fade_micros" => {
                let parsed: u64 = value
                    .parse()
                    .map_err(|_| "message.fade_micros is not an integer".to_string())?;
                if parsed > 10_000_000 {
                    return Err("message.fade_micros is outside its range".to_string());
                }
                self.message.fade_micros = parsed;
            }
            "layout.indicator_right_margin" => {
                self.layout.indicator_right_margin = parse_fraction(value, key)?;
            }
            "layout.indicator_bottom_margin" => {
                self.layout.indicator_bottom_margin = parse_fraction(value, key)?;
            }
            "layout.title_logo_top" => {
                self.layout.title_logo_top = parse_fraction(value, key)?;
            }
            "layout.title_logo_x_offset" => {
                self.layout.title_logo_x_offset = parse_offset_fraction(value, key)?;
            }
            "layout.title_menu_band_top" => {
                self.layout.title_menu_band_top = parse_fraction(value, key)?;
            }
            "layout.title_menu_anchor_x" => {
                self.layout.title_menu_anchor_x = parse_fraction(value, key)?;
            }
            "layout.title_menu_normal_x" => {
                self.layout.title_menu_normal_x = parse_fraction(value, key)?;
            }
            "layout.title_menu_first_top" => {
                self.layout.title_menu_first_top = parse_fraction(value, key)?;
            }
            "layout.title_menu_row_step" => {
                self.layout.title_menu_row_step = parse_fraction(value, key)?;
            }
            "layout.title_bar_alpha" => {
                self.layout.title_bar_alpha = parse_fraction(value, key)?;
            }
            "layout.title_animation_ticks" => {
                self.layout.title_animation_ticks = parse_ticks(value, key)?;
            }
            "layout.title_transition_ticks" => {
                self.layout.title_transition_ticks = parse_ticks(value, key)?;
            }
            _ if key.starts_with("task.") => {
                self.apply_task_field(key, value)?;
            }
            _ => {
                self.diagnostics.unknown_fields += 1;
                self.extra.insert(key.to_string(), value.to_string());
            }
        }
        Ok(())
    }

    fn apply_task_field(&mut self, key: &str, value: &str) -> Result<(), String> {
        let mut parts = key.split('.');
        let _prefix = parts.next();
        let id = parts
            .next()
            .ok_or_else(|| "task key needs an id and a suffix".to_string())?
            .parse::<u16>()
            .map_err(|_| "task key id is not a 16-bit number".to_string())?;
        let field = parts
            .next()
            .ok_or_else(|| "task key needs a suffix".to_string())?;
        if parts.next().is_some() {
            return Err("task key has too many segments".to_string());
        }
        let entry = self.task.entries.get(&id).copied().unwrap_or_default();
        let updated = match field {
            "result" => crate::task::TaskCompatEntry {
                result: value
                    .parse::<i32>()
                    .map_err(|_| "task result is not an integer".to_string())?,
                ticks: entry.ticks,
            },
            "ticks" => {
                let parsed: u32 = value
                    .parse()
                    .map_err(|_| "task ticks is not an integer".to_string())?;
                if parsed > crate::task::MAX_TASK_TICKS {
                    return Err("task ticks is outside its range".to_string());
                }
                crate::task::TaskCompatEntry {
                    result: entry.result,
                    ticks: parsed,
                }
            }
            _ => return Err("task key suffix is not result or ticks".to_string()),
        };
        self.task.entries.insert(id, updated);
        Ok(())
    }

    /// Serialize the configuration as stable `key=value` text. Unknown keys
    /// read earlier are written back unchanged.
    pub fn write_text(&self) -> String {
        let mut out = String::new();
        let mut push = |key: &str, value: String| {
            out.push_str(key);
            out.push('=');
            out.push_str(&value);
            out.push('\n');
        };
        push("language", self.language.clone());
        push("font_family", self.font_family.clone().unwrap_or_default());
        if !self.save_root.is_empty() {
            push("save_root", self.save_root.clone());
        }
        push("screen.base_width", self.screen.base_width.to_string());
        push("screen.base_height", self.screen.base_height.to_string());
        push("screen.scale", format!("{}", self.screen.scale));
        if let Some(width) = self.screen.frame_width {
            push("screen.width", width.to_string());
        }
        if let Some(height) = self.screen.frame_height {
            push("screen.height", height.to_string());
        }
        push("text.reveal_micros", self.text.reveal_micros.to_string());
        push("text.font_fraction", format!("{}", self.text.font_fraction));
        if let Some(size) = self.text.font_size {
            push("text.font_size", size.to_string());
        }
        push("audio.master", self.audio.master.to_string());
        push("audio.bgm", self.audio.bgm.to_string());
        push("audio.se", self.audio.se.to_string());
        push("audio.voice", self.audio.voice.to_string());
        push("audio.stop_on_page",self.audio.stop_on_page.to_string());
        push("reading.per_character_micros",self.reading.per_character_micros.to_string());
        push("audio.system", self.audio.system.to_string());
        push("options.window_mode", self.options.window_mode.clone());
        push("options.font_style", self.options.font_style.clone());
        push("options.window_color", self.options.window_color.clone());
        push(
            "options.previously_read_mode",
            self.options.previously_read_mode.clone(),
        );
        push("options.read_text_color", self.options.read_text_color.clone());
        push("options.text_speed", self.options.text_speed.to_string());
        push("options.shortcut_menu", self.options.shortcut_menu.clone());
        push("options.skip_mode", self.options.skip_mode.clone());
        push(
            "options.fast_forward_speed",
            self.options.fast_forward_speed.to_string(),
        );
        push("options.choices_position", self.options.choices_position.clone());
        push(
            "options.initial_cursor_position",
            self.options.initial_cursor_position.clone(),
        );
        push("options.controller_rumble", self.options.controller_rumble.clone());
        push("options.touch_skip", self.options.touch_skip.clone());
        push("options.touch_rewind", self.options.touch_rewind.clone());
        push("options.jump_forward", self.options.jump_forward.clone());
        push("options.jump_backward", self.options.jump_backward.clone());
        push("options.keyboard_skip", self.options.keyboard_skip.clone());
        push("options.keyboard_rewind", self.options.keyboard_rewind.clone());
        push("options.quick_save", self.options.quick_save.clone());
        push("options.quick_load", self.options.quick_load.clone());
        push("options.keyboard_log", self.options.keyboard_log.clone());
        push("options.mouse_hide_window", self.options.mouse_hide_window.clone());
        push("options.mouse_system_menu", self.options.mouse_system_menu.clone());
        push("options.mouse_wheel_button", self.options.mouse_wheel_button.clone());
        push("options.mouse_wheel_up", self.options.mouse_wheel_up.clone());
        push("options.mouse_wheel_down", self.options.mouse_wheel_down.clone());
        push(
            "options.mouse_return_button",
            self.options.mouse_return_button.clone(),
        );
        push("options.mouse_gestures", self.options.mouse_gestures.clone());
        push(
            "options.mouse_snap_pointer",
            self.options.mouse_snap_pointer.clone(),
        );
        push(
            "audio.voice_policy",
            match self.audio.voice_policy {
                VoiceInterrupt::Interrupt => "interrupt",
                VoiceInterrupt::Ignore => "ignore",
                VoiceInterrupt::Mix => "mix",
            }
            .to_string(),
        );
        push(
            "reading.auto_wait_micros",
            self.reading.auto_wait_micros.to_string(),
        );
        push(
            "reading.skip_interval_micros",
            self.reading.skip_interval_micros.to_string(),
        );
        push("reading.skip_unread", self.reading.skip_unread.to_string());
        push(
            "layout.message_band_top",
            format!("{}", self.layout.message_band_top),
        );
        push(
            "layout.message_text_left",
            format!("{}", self.layout.message_text_left),
        );
        push(
            "layout.message_text_top",
            format!("{}", self.layout.message_text_top),
        );
        push(
            "layout.message_right_panel",
            format!("{}", self.layout.message_right_panel),
        );
        push(
            "layout.message_speaker_left",
            format!("{}", self.layout.message_speaker_left),
        );
        push(
            "layout.message_speaker_top",
            format!("{}", self.layout.message_speaker_top),
        );
        push(
            "layout.message_tab_padding",
            format!("{}", self.layout.message_tab_padding),
        );
        push("message.window_alpha", format!("{}", self.message.window_alpha));
        push("message.cursor_alpha", format!("{}", self.message.cursor_alpha));
        if let Some(tint) = self.message.window_tint {
            push("message.window_tint", format_color(tint));
        }
        if let Some(color) = self.message.text_color {
            push("message.text_color", format_color(color));
        }
        if let Some(color) = self.message.speaker_color {
            push("message.speaker_color", format_color(color));
        }
        push("message.fade_micros", self.message.fade_micros.to_string());
        push(
            "layout.indicator_right_margin",
            format!("{}", self.layout.indicator_right_margin),
        );
        push(
            "layout.indicator_bottom_margin",
            format!("{}", self.layout.indicator_bottom_margin),
        );
        push("layout.title_logo_top", format!("{}", self.layout.title_logo_top));
        push(
            "layout.title_logo_x_offset",
            format!("{}", self.layout.title_logo_x_offset),
        );
        push(
            "layout.title_menu_band_top",
            format!("{}", self.layout.title_menu_band_top),
        );
        push(
            "layout.title_menu_anchor_x",
            format!("{}", self.layout.title_menu_anchor_x),
        );
        push(
            "layout.title_menu_normal_x",
            format!("{}", self.layout.title_menu_normal_x),
        );
        push(
            "layout.title_menu_first_top",
            format!("{}", self.layout.title_menu_first_top),
        );
        push(
            "layout.title_menu_row_step",
            format!("{}", self.layout.title_menu_row_step),
        );
        push(
            "layout.title_bar_alpha",
            format!("{}", self.layout.title_bar_alpha),
        );
        push(
            "layout.title_animation_ticks",
            self.layout.title_animation_ticks.to_string(),
        );
        push(
            "layout.title_transition_ticks",
            self.layout.title_transition_ticks.to_string(),
        );
        for (id, entry) in &self.task.entries {
            push(&format!("task.{id}.result"), entry.result.to_string());
            push(&format!("task.{id}.ticks"), entry.ticks.to_string());
        }
        for (key, value) in &self.extra {
            push(key, value.clone());
        }
        out
    }

    /// Apply the parsed global/system configuration files below `root`.
    pub fn load_system_files(&mut self, root: &Path) -> Result<Vec<ConfigIssue>, LucaError> {
        let scan = crate::param::scan_system_files(root)?;
        Ok(self.apply_system_scan(&scan))
    }

    /// Apply the engine's native configuration fields that have verified
    /// layouts (variant A `config2.dat` and variant B `config.dat` screen
    /// mode). The native document bytes are never rewritten here; unknown
    /// payload fields stay opaque.
    fn is_native_config_file(&self, name: &str) -> bool {
        if let Some(model) = self.runtime_model.as_ref()
            && !model.config_file_names().is_empty()
        {
            return model
                .config_file_names()
                .iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(name));
        }
        name.eq_ignore_ascii_case("config.dat") || name.eq_ignore_ascii_case("config2.dat")
    }

    pub fn apply_native_engine_fields(
        &mut self,
        scan: &SystemScan,
        variant: crate::save::native::NativeVariant,
    ) -> Vec<ConfigIssue> {
        let mut issues = Vec::new();
        for file in &scan.files {
            if !self.is_native_config_file(&file.name) {
                continue;
            }
            let Ok(document) = native::parse(&file.bytes) else {
                continue;
            };
            match document.read_native_screen_mode(variant) {
                Ok(Some(fullscreen)) => {
                    self.options.window_mode = if fullscreen {
                        "fullscreen".to_string()
                    } else {
                        "window".to_string()
                    };
                }
                Ok(None) => {}
                Err(error) => {
                    self.diagnostics.invalid_fields += 1;
                    issues.push(ConfigIssue {
                        key: format!("{}.screen_mode", file.name.to_ascii_lowercase()),
                        message: error.to_string(),
                    });
                }
            }
        }
        issues
    }

    /// Apply an already scanned system-file set. Text files override fields;
    /// opaque and container files are preserved and counted.
    pub fn apply_system_scan(&mut self, scan: &SystemScan) -> Vec<ConfigIssue> {
        let mut issues = Vec::new();
        for file in &scan.files {
            self.diagnostics.system_files += 1;
            if self.is_native_config_file(&file.name)
                && let Ok(document) = native::parse(&file.bytes)
            {
                self.diagnostics.preserved_files += 1;
                self.diagnostics.preserved_bytes += file.bytes.len();
                self.diagnostics.native_config_files += 1;
                self.diagnostics.native_config_blocks += document.blocks.len();
                self.diagnostics.native_config_trailing_bytes += document.trailing.len();
                match document.read_core_settings(self) {
                    Ok(block_issues) => issues.extend(block_issues),
                    Err(error) => {
                        self.diagnostics.invalid_fields += 1;
                        issues.push(ConfigIssue {
                            key: "luca".to_string(),
                            message: error.to_string(),
                        });
                    }
                }
                continue;
            }
            match file.kind {
                SystemFileKind::Text => {
                    self.diagnostics.text_files += 1;
                    let text = std::str::from_utf8(&file.bytes).unwrap_or_default();
                    issues.extend(self.read_text(text));
                }
                SystemFileKind::SavedataContainer | SystemFileKind::Opaque => {
                    self.diagnostics.preserved_files += 1;
                    self.diagnostics.preserved_bytes += file.bytes.len();
                }
            }
        }
        issues
    }
}

fn parse_dimension(value: &str) -> Result<u32, String> {
    let parsed: u32 = value
        .parse()
        .map_err(|_| "dimension is not an integer".to_string())?;
    if parsed == 0 || parsed > MAX_DIMENSION {
        return Err("dimension is outside its range".to_string());
    }
    Ok(parsed)
}

fn set_option_string(slot: &mut String, value: &str, key: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{key} must not be empty"));
    }
    *slot = value.to_string();
    Ok(())
}

fn parse_bounded_u8(value: &str, key: &str, max: u8) -> Result<u8, String> {
    let parsed: u8 = value
        .parse()
        .map_err(|_| format!("{key} is not an integer"))?;
    if parsed > max {
        return Err(format!("{key} is outside its range"));
    }
    Ok(parsed)
}

fn parse_bounded_u16(value: &str, key: &str, max: u16) -> Result<u16, String> {
    let parsed: u16 = value
        .parse()
        .map_err(|_| format!("{key} is not an integer"))?;
    if parsed > max {
        return Err(format!("{key} is outside its range"));
    }
    Ok(parsed)
}

fn parse_volume(value: &str) -> Result<u8, String> {
    let parsed: u8 = value
        .parse()
        .map_err(|_| "volume is not an integer".to_string())?;
    if parsed > 100 {
        return Err("volume is outside 0..=100".to_string());
    }
    Ok(parsed)
}

fn parse_delay(value: &str, key: &str) -> Result<u64, String> {
    let parsed: u64 = value
        .parse()
        .map_err(|_| format!("{key} is not an integer"))?;
    if parsed > MAX_READING_DELAY_MICROS {
        return Err(format!("{key} is outside its range"));
    }
    Ok(parsed)
}

fn parse_bool(value: &str, key: &str) -> Result<bool, String> {
    match value.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(format!("{key} is not a boolean")),
    }
}

fn parse_fraction(value: &str, key: &str) -> Result<f32, String> {
    let parsed: f32 = value
        .parse()
        .map_err(|_| format!("{key} is not a number"))?;
    if !parsed.is_finite() || !(0.0..=1.0).contains(&parsed) {
        return Err(format!("{key} is outside 0..=1"));
    }
    Ok(parsed)
}

fn parse_offset_fraction(value: &str, key: &str) -> Result<f32, String> {
    let parsed: f32 = value
        .parse()
        .map_err(|_| format!("{key} is not a number"))?;
    if !parsed.is_finite() || !(-1.0..=1.0).contains(&parsed) {
        return Err(format!("{key} is outside -1..=1"));
    }
    Ok(parsed)
}

fn parse_ticks(value: &str, key: &str) -> Result<u32, String> {
    let parsed: u32 = value
        .parse()
        .map_err(|_| format!("{key} is not an integer"))?;
    if parsed == 0 || parsed > 3600 {
        return Err(format!("{key} is outside 1..=3600"));
    }
    Ok(parsed)
}

fn parse_color(value: &str, key: &str) -> Result<Option<[u8; 3]>, String> {
    if value.is_empty() {
        return Ok(None);
    }
    if value.len() != 6 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("{key} is not rrggbb"));
    }
    let channel = |at: usize| -> Result<u8, String> {
        u8::from_str_radix(&value[at..at + 2], 16)
            .map_err(|_| format!("{key} is not rrggbb"))
    };
    Ok(Some([channel(0)?, channel(2)?, channel(4)?]))
}

fn format_color(color: [u8; 3]) -> String {
    format!("{:02x}{:02x}{:02x}", color[0], color[1], color[2])
}

fn base_height_for(width: u32) -> u32 {
    integer_aspect_height(width).unwrap_or(1)
}

fn integer_aspect_height(width: u32) -> Option<u32> {
    let (aspect_w, aspect_h) = BASE_ASPECT;
    let scaled = u64::from(width).checked_mul(u64::from(aspect_h))?;
    let height = scaled / u64::from(aspect_w);
    (scaled % u64::from(aspect_w) == 0 && height > 0 && height <= u64::from(MAX_DIMENSION))
        .then_some(height as u32)
}

/// Detect the authored base resolution from resolution-tagged UI entries.
///
/// Resolution variants tag the design coordinate space rather than the
/// container pixel size, so the largest numeric `_<width>` token in a range
/// that can name a display width wins.
fn detect_base_resolution(index: &ResourceIndex) -> Option<u32> {
    let mut candidates: BTreeSet<u32> = BTreeSet::new();
    for (_package, entry) in index.package_entries() {
        let base = entry.rsplit('/').next().unwrap_or(&entry);
        if let Some((_, digits)) = base.rsplit_once('_')
            && !digits.is_empty()
            && digits.bytes().all(|byte| byte.is_ascii_digit())
            && let Ok(width) = digits.parse::<u32>()
            && (MIN_BASE_WIDTH..=MAX_DIMENSION).contains(&width)
            && integer_aspect_height(width).is_some()
        {
            candidates.insert(width);
        }
    }
    candidates.iter().next_back().copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::param::{SystemFile, SystemFileKind};
    use crate::save::native::NativeVariant;

    #[test]
    fn accepted_options_cannot_reconfigure_the_host() {
        let mut config=GlobalConfig::fallback().with_language("en");
        config.save_root="not-exported".to_string();
        config.skip_movies=true;
        config.font_fallback=false;
        config.audio.voice=41;
        config.options.font_style="gothic2".into();
        config.reading.per_character_micros=42;
        let preferences=config.preferences();
        assert!(!preferences.contains("not-exported"));
        let mut next=GlobalConfig::fallback();
        assert!(next.apply_preferences(&preferences));
        assert_eq!(next.audio.voice,41);
        assert_eq!(next.options.font_style,"gothic2");
        assert_eq!(next.reading.per_character_micros,42);
        assert_eq!(next.language,"en");
        assert!(next.font_fallback && !next.skip_movies && next.save_root.is_empty());
        let previous=next.clone();
        assert!(!next.apply_preferences("language=ja\nsave_root=unknown"));
        assert!(!next.apply_preferences("language=ja\naudio.voice=200"));
        assert_eq!(next,previous);
    }

    fn config2_scan(mode: u8) -> SystemScan {
        let payload = [0u8, mode, 0, 0, 0, 0];
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        bytes.extend_from_slice(b"config2\0");
        bytes.extend_from_slice(&payload);
        SystemScan {
            files: vec![SystemFile {
                name: "config2.dat".to_string(),
                relative: "config2.dat".to_string(),
                kind: SystemFileKind::Opaque,
                bytes,
                unrecorded_fields: 0,
            }],
            skipped: Vec::new(),
        }
    }

    fn variant_b_config_scan(mode: u8) -> SystemScan {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&3u32.to_le_bytes());
        bytes.extend_from_slice(b"config\0");
        bytes.extend_from_slice(&[0x09, 0x01, 0x00]);
        bytes.extend_from_slice(&7u32.to_le_bytes());
        bytes.push(0);
        bytes.extend_from_slice(&[mode, 0x01, 0x00, 0x00, 0x00, 0x01, 0x01]);
        bytes.extend_from_slice(&[0x00, 0x00, 0x00]);
        SystemScan {
            files: vec![SystemFile {
                name: "config.dat".to_string(),
                relative: "config.dat".to_string(),
                kind: SystemFileKind::Opaque,
                bytes,
                unrecorded_fields: 0,
            }],
            skipped: Vec::new(),
        }
    }

    #[test]
    fn native_engine_fields_apply_variant_b_config_screen_mode() {
        let mut variant_b = GlobalConfig::with_frame(1920, 1080);
        variant_b.options.window_mode = "fullscreen".to_string();
        assert!(variant_b
            .apply_native_engine_fields(&variant_b_config_scan(0), NativeVariant::Md5)
            .is_empty());
        assert_eq!(variant_b.options.window_mode, "window");

        let mut variant_a = GlobalConfig::with_frame(1920, 1080);
        variant_a.options.window_mode = "window".to_string();
        assert!(variant_a
            .apply_native_engine_fields(&variant_b_config_scan(0), NativeVariant::Xxh64)
            .is_empty());
        assert_eq!(variant_a.options.window_mode, "window");
    }

    #[test]
    fn native_engine_fields_apply_variant_a_screen_mode_only() {
        let scan = config2_scan(0);
        let mut variant_a = GlobalConfig::with_frame(1920, 1080);
        variant_a.options.window_mode = "fullscreen".to_string();
        assert!(variant_a
            .apply_native_engine_fields(&scan, NativeVariant::Xxh64)
            .is_empty());
        assert_eq!(variant_a.options.window_mode, "window");

        let mut variant_b = GlobalConfig::with_frame(1920, 1080);
        variant_b.options.window_mode = "window".to_string();
        assert!(variant_b
            .apply_native_engine_fields(&scan, NativeVariant::Md5)
            .is_empty());
        assert_eq!(variant_b.options.window_mode, "window");
    }
}



