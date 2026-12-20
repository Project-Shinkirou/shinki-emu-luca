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
use crate::oracle::trace::{self, TraceKind, TraceOutcome};
use crate::param::{SystemFileKind, SystemScan};
use crate::profile::{ResourceIndex, VariantCatalog, VariantRequest};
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
/// Default ratio of the body face to the base frame height.
pub const DEFAULT_FONT_FRACTION: f32 = 0.039;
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

/// Split a trailing language variant token from an entry name.
///
/// Both separated (`name_en`) and directly appended (`nameen`) variants are
/// recognized when the stripped base is itself a known entry name.
fn split_entry_language<'a>(
    name: &'a str,
    known: &BTreeSet<String>,
) -> (&'a str, Option<String>) {
    if let Some((base, suffix)) = name.rsplit_once('_') {
        let lower = suffix.to_ascii_lowercase();
        if !base.is_empty() && LANGUAGE_VARIANT_TOKENS.contains(&lower.as_str()) {
            return (base, Some(canonical_variant_tag(&lower)));
        }
    }
    let lower = name.to_ascii_lowercase();
    for code in LANGUAGE_VARIANT_TOKENS {
        if lower.ends_with(code) && name.len() > code.len() {
            let prefix = &name[..name.len() - code.len()];
            if prefix.ends_with(|ch: char| ch.is_ascii_alphabetic()) && known.contains(prefix) {
                return (prefix, Some(canonical_variant_tag(code)));
            }
        }
    }
    (name, None)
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
    pub voice_policy: VoiceInterrupt,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            master: DEFAULT_VOLUME,
            bgm: DEFAULT_VOLUME,
            se: DEFAULT_VOLUME,
            voice: DEFAULT_VOLUME,
            voice_policy: VoiceInterrupt::Interrupt,
        }
    }
}

/// Reading-mode timing and skip coverage settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadingConfig {
    /// Wait after the line reveal completes before auto mode advances.
    pub auto_wait_micros: u64,
    /// Minimum interval between lines while skip mode advances.
    pub skip_interval_micros: u64,
    /// Whether skip mode also advances unread lines outside a skip scope.
    pub skip_unread: bool,
}

impl Default for ReadingConfig {
    fn default() -> Self {
        Self {
            auto_wait_micros: DEFAULT_AUTO_WAIT_MICROS,
            skip_interval_micros: DEFAULT_SKIP_INTERVAL_MICROS,
            skip_unread: false,
        }
    }
}

/// Message-window colour, opacity and transition settings.
#[derive(Clone, Copy, Debug, PartialEq)]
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
    pub indicator_right_margin: f32,
    pub indicator_bottom_margin: f32,
    pub title_logo_top: f32,
    pub title_menu_band_top: f32,
    pub title_bar_alpha: f32,
    pub title_animation_ticks: u32,
    pub title_transition_ticks: u32,
}

impl Default for UiLayout {
    fn default() -> Self {
        Self {
            message_band_top: 0.739,
            message_text_left: 0.208,
            message_text_top: 0.0667,
            message_right_panel: 0.11,
            message_speaker_left: 0.096,
            message_speaker_top: 0.02,
            message_tab_padding: 0.02,
            indicator_right_margin: 0.012,
            indicator_bottom_margin: 0.016,
            title_logo_top: 1.0 / 72.0,
            title_menu_band_top: 0.304,
            title_bar_alpha: 0.45,
            title_animation_ticks: 60,
            title_transition_ticks: 60,
        }
    }
}

impl UiLayout {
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
    pub font_family: Option<String>,
    pub save_root: String,
    pub screen: ScreenConfig,
    pub text: TextConfig,
    pub audio: AudioConfig,
    pub reading: ReadingConfig,
    pub layout: UiLayout,
    pub message: MessageConfig,
    pub task: crate::task::TaskCompatConfig,
    pub catalog: VariantCatalog,
    pub extra: BTreeMap<String, String>,
    pub diagnostics: ConfigDiagnostics,
}

impl GlobalConfig {
    /// Engine fallback configuration at the given host dimensions.
    pub fn with_frame(width: u32, height: u32) -> Self {
        let width = width.max(1);
        let height = height.max(1);
        Self {
            language: "default".to_string(),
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
            layout: UiLayout::default(),
            message: MessageConfig::default(),
            task: crate::task::TaskCompatConfig::default(),
            catalog: VariantCatalog::new(),
            extra: BTreeMap::new(),
            diagnostics: ConfigDiagnostics::default(),
        }
    }

    /// Defaults derived from the engine profile and the running game's
    /// resources.
    pub fn engine_defaults(profile: Option<&EngineProfile>, index: &ResourceIndex) -> Self {
        let mut diagnostics = ConfigDiagnostics::default();
        let (base_width, base_height) = match detect_base_resolution(index) {
            Some(width) => {
                diagnostics.resolution_from_assets = true;
                trace::record(
                    "discovery",
                    TraceKind::Discovery,
                    "base_resolution",
                    TraceOutcome::BareHit,
                    None,
                );
                (width, base_height_for(width))
            }
            None => {
                trace::record_fallback("discovery", TraceKind::Discovery, "base_resolution");
                (ENGINE_FALLBACK_WIDTH, ENGINE_FALLBACK_HEIGHT)
            }
        };
        let language = profile
            .and_then(|engine| engine.default_language())
            .unwrap_or_else(|| "default".to_string());
        if language != "default" {
            diagnostics.language_from_profile = true;
        }
        Self {
            language,
            font_family: None,
            save_root: String::new(),
            screen: ScreenConfig {
                base_width,
                base_height,
                scale: 1.0,
                frame_width: None,
                frame_height: None,
            },
            text: TextConfig::default(),
            audio: AudioConfig::default(),
            reading: ReadingConfig::default(),
            layout: UiLayout::default(),
            message: MessageConfig::default(),
            task: crate::task::TaskCompatConfig::default(),
            catalog: VariantCatalog::new(),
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
        language_tag(&self.language)
    }

    /// Languages available in the running game's resources, default first.
    pub fn available_languages(&self, index: &ResourceIndex) -> Vec<LanguageOption> {
        let names = index.named_entries();
        let known: BTreeSet<String> = names.iter().cloned().collect();
        let mut tags: BTreeSet<String> = BTreeSet::new();
        for name in &names {
            if let (_, Some(tag)) = split_entry_language(name, &known) {
                tags.insert(tag);
            }
        }
        tags.insert("ja".to_string());
        let current = self.language_tag();
        tags.insert(current.clone());
        let mut ordered: Vec<String> = Vec::new();
        for preferred in ["ja", "en", "zc"] {
            if tags.remove(preferred) {
                ordered.push(preferred.to_string());
            }
        }
        ordered.extend(tags);
        ordered
            .into_iter()
            .map(|tag| LanguageOption {
                language: tag.clone(),
                label: language_label(&tag),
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
            let (base, suffix_tag) = split_entry_language(&name, &known);
            let logical = self.catalog.logical_name(base);
            groups.entry(logical).or_default().push((name, suffix_tag));
        }
        let mut selected = Vec::new();
        for (_logical, mut entries) in groups {
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            let mut best: Option<((u8, u8), String)> = None;
            for (name, suffix_tag) in entries {
                let traits = self.catalog.traits_of(&name);
                let candidate_tag = suffix_tag
                    .or_else(|| traits.language.as_deref().map(canonical_variant_tag));
                let language_score = match candidate_tag {
                    Some(tag) if tag == active_tag => 2u8,
                    Some(_) => 0u8,
                    None => {
                        if active_tag == "ja" {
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
        let outcome = if selected.is_empty() {
            TraceOutcome::Missing
        } else {
            TraceOutcome::BareHit
        };
        trace::record("discovery", TraceKind::Discovery, "ui_names", outcome, None);
        selected
    }

    /// Resolve the body face from this configuration's text settings.
    pub fn body_font(&self, resources: &ResourceIndex) -> Option<FontFace> {
        let language = self.language_tag();
        let language_hint = (language == "zc").then(|| "zc".to_string());
        let font = FontFace::load_body_for_language(
            resources,
            &self.text,
            self.screen.base_height,
            self.font_family.as_deref().or(language_hint.as_deref()),
            Some(language.as_str()),
        );
        if font.is_none() {
            trace::record_missing("font", TraceKind::Font, "body_font");
        }
        font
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
            "audio.voice_policy" => {
                self.audio.voice_policy = match value.to_ascii_lowercase().as_str() {
                    "interrupt" => VoiceInterrupt::Interrupt,
                    "ignore" => VoiceInterrupt::Ignore,
                    "mix" => VoiceInterrupt::Mix,
                    _ => return Err("audio.voice_policy is not interrupt, ignore or mix".to_string()),
                };
            }
            "reading.auto_wait_micros" => {
                self.reading.auto_wait_micros = parse_delay(value, key)?;
            }
            "reading.skip_interval_micros" => {
                self.reading.skip_interval_micros = parse_delay(value, key)?;
            }
            "reading.skip_unread" => {
                self.reading.skip_unread = parse_bool(value, key)?;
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
            "layout.title_menu_band_top" => {
                self.layout.title_menu_band_top = parse_fraction(value, key)?;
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
            "layout.title_menu_band_top",
            format!("{}", self.layout.title_menu_band_top),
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

    /// Apply an already scanned system-file set. Text files override fields;
    /// opaque and container files are preserved and counted.
    pub fn apply_system_scan(&mut self, scan: &SystemScan) -> Vec<ConfigIssue> {
        let mut issues = Vec::new();
        for file in &scan.files {
            self.diagnostics.system_files += 1;
            let lower_name = file.name.to_ascii_lowercase();
            if matches!(lower_name.as_str(), "config.dat" | "config2.dat")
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
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use super::*;
    use crate::fixtures::{CzKind, PakEntry, PakPlan, build_pak, cz0_pixels};
    use crate::scene::canvas::{self, Canvas};
    use crate::scene::layer::{Layer, LayerId, Scene};

    fn temp_root(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "luca-config-{}-{}-{tag}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |value| value.as_nanos())
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temp root");
        path
    }

    fn package(root: &Path, relative: &str, entries: &[(&str, Vec<u8>)]) {
        let bytes = build_pak(&PakPlan {
            flags: 0x0103_0603,
            block_size: 256,
            id_start: 1,
            subdir: None,
            entries: entries
                .iter()
                .map(|(name, data)| PakEntry::new(*name, data.clone()))
                .collect(),
        });
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent");
        }
        fs::write(path, bytes).expect("package");
    }

    fn solid(width: u16, height: u16, rgba: [u8; 4]) -> Vec<u8> {
        cz0_pixels(width, height, move |_, _| rgba)
    }

    /// Width and height written into a CZ0 header, leaving a 1x1 payload.
    fn header_sized(kind: CzKind, width: u16, height: u16) -> Vec<u8> {
        let mut bytes = crate::fixtures::cz_header(kind, width, height);
        bytes[12..14].copy_from_slice(&32u16.to_le_bytes());
        bytes.extend_from_slice(&[1, 2, 3, 255]);
        bytes
    }

    #[test]
    fn global_config_roundtrips_and_preserves_unknown_fields() {
        let mut config = GlobalConfig::with_frame(1280, 720);
        let issues = config.read_text(
            "# comment\n\
             language=en\n\
             font_family=GOTHIC2\n\
             screen.base_width=1920\n\
             screen.base_height=1080\n\
             screen.scale=0.5\n\
             screen.width=960\n\
             screen.height=540\n\
             text.reveal_micros=16000\n\
             text.font_fraction=0.04\n\
             text.font_size=36\n\
             audio.master=80\n\
             audio.bgm=70\n\
             audio.se=90\n\
             audio.voice=60\n\
             layout.message_band_top=0.7\n\
             layout.message_text_left=0.2\n\
             layout.message_text_top=0.05\n\
             layout.message_right_panel=0.1\n\
             layout.indicator_right_margin=0.02\n\
             layout.indicator_bottom_margin=0.03\n\
             unknown.field=kept\n\
             audio.bgm=101\n\
             screen.scale=0\n",
        );
        assert_eq!(issues.len(), 2, "the two invalid fields are reported");
        assert_eq!(config.language, "en");
        assert_eq!(config.font_family.as_deref(), Some("GOTHIC2"));
        assert_eq!(config.screen.base_width, 1920);
        assert_eq!(config.screen.base_height, 1080);
        assert_eq!(config.screen.frame_size(), (960, 540));
        assert_eq!(config.text.reveal_micros, 16000);
        assert_eq!(config.text.font_size, Some(36));
        assert_eq!(config.audio.bgm, 70, "invalid volume keeps the earlier value");
        assert_eq!(config.layout.message_band_top, 0.7);
        assert_eq!(config.extra.get("unknown.field").map(String::as_str), Some("kept"));
        assert_eq!(config.diagnostics.unknown_fields, 1);
        assert_eq!(config.diagnostics.invalid_fields, 2);

        let written = config.write_text();
        let mut reread = GlobalConfig::with_frame(640, 360);
        let issues = reread.read_text(&written);
        assert!(issues.is_empty(), "written form must parse cleanly: {issues:?}");
        assert_eq!(reread.language, config.language);
        assert_eq!(reread.font_family, config.font_family);
        assert_eq!(reread.screen, config.screen);
        assert_eq!(reread.audio, config.audio);
        assert_eq!(reread.text.reveal_micros, config.text.reveal_micros);
        assert_eq!(reread.text.font_size, config.text.font_size);
        for (left, right) in [
            (reread.layout.message_band_top, config.layout.message_band_top),
            (reread.layout.message_text_left, config.layout.message_text_left),
            (reread.layout.message_text_top, config.layout.message_text_top),
            (reread.layout.message_right_panel, config.layout.message_right_panel),
            (
                reread.layout.indicator_right_margin,
                config.layout.indicator_right_margin,
            ),
            (
                reread.layout.indicator_bottom_margin,
                config.layout.indicator_bottom_margin,
            ),
        ] {
            assert!((left - right).abs() < 1e-6, "fraction round-trip");
        }
        assert_eq!(reread.extra, config.extra);
    }

    #[test]
    fn system_config_files_override_text_and_preserve_opaque_bytes() {
        let root = temp_root("system");
        fs::write(
            root.join("system.cnf"),
            b"language=ja\nscreen.scale=0.5\naudio.bgm=55\nunknown.flag=yes\n",
        )
        .expect("system text");
        fs::create_dir_all(root.join("win32")).expect("win32");
        fs::write(root.join("win32").join("config.dat"), b"SAVEDATA\x00\x01\x02")
            .expect("container");

        let mut config = GlobalConfig::with_frame(1920, 1080);
        let issues = config.load_system_files(&root).expect("scan succeeds");
        assert!(issues.is_empty(), "all text fields are valid: {issues:?}");
        assert_eq!(config.language, "ja");
        assert_eq!(config.screen.frame_size(), (960, 540));
        assert_eq!(config.audio.bgm, 55);
        assert_eq!(config.extra.get("unknown.flag").map(String::as_str), Some("yes"));
        assert_eq!(config.diagnostics.system_files, 2);
        assert_eq!(config.diagnostics.text_files, 1);
        assert_eq!(config.diagnostics.preserved_files, 1);
        assert_eq!(config.diagnostics.preserved_bytes, 11);

        let missing = root.join("missing");
        assert!(config.load_system_files(&missing).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn display_resolution_language_and_font_follow_engine_configuration() {
        let root = temp_root("variants");
        let catalog = VariantCatalog::new()
            .with_language("en", "en")
            .with_language("ja", "ja")
            .with_resolution("720p", (1280, 720))
            .with_resolution("1080p", (1920, 1080));
        let cases = [
            ("en", "720p", [10, 20, 30, 255]),
            ("en", "1080p", [40, 50, 60, 255]),
            ("ja", "720p", [70, 80, 90, 255]),
            ("ja", "1080p", [100, 110, 120, 255]),
        ];
        for (language, resolution, color) in cases {
            package(
                &root,
                &format!("skin/{language}/{resolution}.PAK"),
                &[
                    ("title_bg", solid(640, 360, color)),
                    ("title_logo", solid(80, 32, [240, 240, 240, 255])),
                ],
            );
        }
        let index = ResourceIndex::open_with_variants(
            &root,
            None,
            &catalog,
            VariantRequest {
                language: Some("en".to_string()),
                resolution: Some((1280, 720)),
            },
        )
        .expect("index opens");
        assert_eq!(index.package_entries().len(), 8);

        let mut seen_colors = Vec::new();
        let mut seen_scales = Vec::new();
        for (language, resolution, color) in cases {
            let (width, height) = match resolution {
                "720p" => (1280, 720),
                _ => (1920, 1080),
            };
            let config = GlobalConfig::with_frame(width, height)
                .with_language(language)
                .with_catalog(catalog.clone());
            let selected = config
                .open_resources(&root, None, &catalog)
                .expect("variant index opens");
            let mut ui = crate::ui::UiPack::load_with_config(&selected, &config, None);
            let _ = ui.take_body_font();
            let title = ui.title.as_ref().expect("title screen");
            let background = title.background.as_ref().expect("background variant");
            assert_eq!(
                &background.image.pixels[..4],
                &color,
                "language={language} resolution={resolution} selects its own UI asset"
            );
            assert!(
                !ui.diagnostics.missing_title_background,
                "selected variant satisfies discovery"
            );
            let expected_scale = width as f32 / 640.0;
            assert_eq!(background.scale, expected_scale);
            seen_colors.push(color);
            seen_scales.push(background.scale);
        }
        seen_colors.sort();
        seen_colors.dedup();
        seen_scales.sort_by(f32::total_cmp);
        seen_scales.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
        assert_eq!(seen_colors.len(), 4, "all four combinations differ");
        assert_eq!(seen_scales.len(), 2, "layout scale follows configured base resolution");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn layout_scaling_derives_from_engine_configuration() {
        let base = GlobalConfig::with_frame(1920, 1080);
        assert_eq!(base.screen.mapping().scale_x(), 1.0);
        assert_eq!(base.layout.message_band_top(1080), 798);

        let mut scaled = GlobalConfig::with_frame(1920, 1080).with_scale(0.5);
        assert_eq!(scaled.screen.frame_size(), (960, 540));
        let mapping = scaled.screen.mapping();
        assert_eq!((mapping.scale_x(), mapping.scale_y()), (0.5, 0.5));
        assert_eq!(mapping.map_point(400.0, 300.0), (200.0, 150.0));

        let mut changed = GlobalConfig::with_frame(1920, 1080);
        let issues = changed.read_text(
            "layout.message_band_top=0.5\nlayout.message_text_left=0.25\n\
             screen.base_width=1280\nscreen.base_height=720\n\
             screen.scale=0.5\n",
        );
        assert!(issues.is_empty());
        assert_eq!(changed.layout.message_band_top(720), 360);
        assert_eq!(changed.layout.message_text_left(1280), 320);
        assert_eq!(changed.screen.frame_size(), (640, 360));
        assert_ne!(
            changed.screen.mapping().scale_x(),
            base.screen.mapping().scale_x()
        );
        let override_issues = scaled.read_text("screen.width=640\nscreen.height=360\n");
        assert!(override_issues.is_empty());
        assert_eq!(scaled.screen.frame_size(), (640, 360));
        assert_eq!(scaled.screen.mapping().scale_x(), 640.0 / 1920.0);
    }

    #[test]
    fn display_scaling_maps_image_anchors_consistently() {
        // One 4x4 image whose anchor sits two base pixels up-left.
        let image = image_with_anchor();
        let textures = std::collections::HashMap::from([(1u16, Arc::new(image))]);
        let mut scene = Scene::new();
        let id = LayerId::from_bytes(0, 1);
        let mut layer = Layer::new(id);
        layer.image = Some(1);
        layer.position = [4.0, 4.0];
        scene.insert(layer);

        let (design, stats) = canvas::render(&scene, 8, 8, &textures).expect("design frame");
        assert_eq!(stats.drawn, 1);
        assert_eq!(design.pixel(2, 2), Some([0, 0, 255, 255]));
        assert_eq!(design.pixel(5, 5), Some([0, 0, 255, 255]));

        for (frame_width, frame_height) in [(4u32, 4u32), (16u32, 16u32)] {
            let mapping = DisplayMapping::new(8, 8, frame_width, frame_height);
            let top_left = mapping.image_top_left([-2, -2], [4.0, 4.0]);
            assert_eq!(
                top_left,
                mapping.map_point(2.0, 2.0),
                "image top-left follows the mapped anchor"
            );
            let scaled = canvas::scale_canvas(&design, frame_width, frame_height)
                .expect("scaled frame");
            let (x, y) = (top_left.0 as u32, top_left.1 as u32);
            assert_eq!(scaled.pixel(x, y), Some([0, 0, 255, 255]));
            if x > 0 && y > 0 {
                assert_eq!(
                    scaled.pixel(x - 1, y - 1),
                    Some([0, 0, 0, 0]),
                    "pixel before the mapped anchor stays transparent"
                );
            }
            let _ = Canvas::new(frame_width, frame_height).expect("frame allocation");
        }
    }

    #[test]
    fn engine_defaults_detect_resolution_from_tagged_assets() {
        let root = temp_root("detect");
        package(
            &root,
            "image/PARTS.PAK",
            &[
                ("panel_1280", header_sized(CzKind::Cz0, 1280, 720)),
                ("panel_1920", header_sized(CzKind::Cz0, 1920, 1080)),
                ("label", solid(40, 20, [1, 2, 3, 255])),
            ],
        );
        let index = ResourceIndex::open(&root).expect("index opens");
        let config = GlobalConfig::engine_defaults(None, &index);
        assert!(config.diagnostics.resolution_from_assets);
        assert_eq!((config.screen.base_width, config.screen.base_height), (1920, 1080));
        assert_eq!(config.language, "default");
        assert!(!config.diagnostics.language_from_profile);
        assert_eq!(config.audio, AudioConfig::default());
        assert_eq!(config.text.reveal_micros, DEFAULT_TEXT_REVEAL_MICROS);

        let empty = temp_root("detect-empty");
        fs::create_dir_all(&empty).expect("empty root");
        let empty_index = ResourceIndex::open(&empty).expect("empty index opens");
        let fallback = GlobalConfig::engine_defaults(None, &empty_index);
        assert!(!fallback.diagnostics.resolution_from_assets);
        assert_eq!(
            (fallback.screen.base_width, fallback.screen.base_height),
            (ENGINE_FALLBACK_WIDTH, ENGINE_FALLBACK_HEIGHT)
        );
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&empty);
    }

    #[test]
    fn message_style_fields_parse_validate_and_roundtrip() {
        let mut config = GlobalConfig::with_frame(640, 360);
        let issues = config.read_text(
            "layout.message_speaker_left=0.125\n\
             layout.message_speaker_top=0.05\n\
             layout.message_tab_padding=0.04\n\
             message.window_alpha=0.5\n\
             message.cursor_alpha=0.25\n\
             message.window_tint=102030\n\
             message.text_color=ffeedd\n\
             message.speaker_color=\n\
             message.fade_micros=50000\n\
             message.window_tint=xyz\n\
             message.window_alpha=2\n",
        );
        assert_eq!(issues.len(), 2);
        assert_eq!(config.layout.message_speaker_left, 0.125);
        assert_eq!(config.layout.message_speaker_top, 0.05);
        assert_eq!(config.layout.message_tab_padding, 0.04);
        assert_eq!(config.message.window_alpha, 0.5);
        assert_eq!(config.message.cursor_alpha, 0.25);
        assert_eq!(config.message.window_tint, Some([0x10, 0x20, 0x30]));
        assert_eq!(config.message.text_color, Some([0xff, 0xee, 0xdd]));
        assert_eq!(config.message.speaker_color, None);
        assert_eq!(config.message.fade_micros, 50_000);
        let mut reread = GlobalConfig::with_frame(640, 360);
        assert!(reread.read_text(&config.write_text()).is_empty());
        assert_eq!(reread.message, config.message);
        assert_eq!(reread.layout, config.layout);
    }

    #[test]
    fn reading_mode_and_voice_policy_fields_parse_validate_and_roundtrip() {
        let mut config = GlobalConfig::with_frame(640, 360);
        assert_eq!(config.reading, ReadingConfig::default());
        assert_eq!(config.audio.voice_policy, VoiceInterrupt::Interrupt);
        let issues = config.read_text(
            "reading.auto_wait_micros=120000\n\
             reading.skip_interval_micros=25000\n\
             reading.skip_unread=true\n\
             audio.voice_policy=mix\n\
             reading.auto_wait_micros=10000001\n\
             reading.skip_unread=maybe\n\
             audio.voice_policy=loud\n",
        );
        assert_eq!(issues.len(), 3, "invalid reading/voice fields are reported");
        assert_eq!(config.reading.auto_wait_micros, 120_000);
        assert_eq!(config.reading.skip_interval_micros, 25_000);
        assert!(config.reading.skip_unread);
        assert_eq!(config.audio.voice_policy, VoiceInterrupt::Mix);
        assert_eq!(config.diagnostics.invalid_fields, 3);

        let mut reread = GlobalConfig::with_frame(640, 360);
        let written = config.write_text();
        assert!(reread.read_text(&written).is_empty());
        assert_eq!(reread.reading, config.reading);
        assert_eq!(reread.audio, config.audio);

        let mut defaults = GlobalConfig::with_frame(640, 360);
        assert!(defaults
            .read_text("reading.auto_wait_micros=0\nreading.skip_interval_micros=0\n")
            .is_empty());
        assert_eq!(defaults.reading.auto_wait_micros, 0);
        assert_eq!(defaults.reading.skip_interval_micros, 0);
        assert!(!defaults.reading.skip_unread);
        assert_eq!(defaults.audio.voice_policy, VoiceInterrupt::Interrupt);
    }

    #[test]
    fn task_compat_fields_parse_validate_and_roundtrip() {
        use crate::task::{TaskCompatEntry, TaskCompatConfig};

        let mut config = GlobalConfig::with_frame(640, 360);
        assert_eq!(config.task, TaskCompatConfig::default());
        let issues = config.read_text(
            "task.4.result=-12\n\
             task.4.ticks=3\n\
             task.9.ticks=9999\n\
             task.10.result=notanumber\n\
             task.bad.result=1\n\
             task.4.unknown=1\n",
        );
        assert_eq!(issues.len(), 4);
        assert_eq!(
            config.task.entries.get(&4),
            Some(&TaskCompatEntry {
                result: -12,
                ticks: 3
            })
        );
        assert!(!config.task.entries.contains_key(&9));
        assert!(!config.task.entries.contains_key(&10));
        let written = config.write_text();
        assert!(written.contains("task.4.result=-12\ntask.4.ticks=3\n"));
        let mut reread = GlobalConfig::with_frame(640, 360);
        assert!(reread.read_text(&written).is_empty());
        assert_eq!(reread.task, config.task);
    }

    #[test]
    fn language_variants_select_localized_entries_and_available_languages() {
        let root = temp_root("language-variants");
        package(
            &root,
            "image/skin.PAK",
            &[
                ("systemmenu", solid(128, 96, [10, 10, 10, 255])),
                ("systemmenuen", solid(160, 120, [20, 20, 20, 255])),
                ("system_icon_1920", solid(90, 40, [30, 30, 30, 255])),
                ("system_icon_1920_en", solid(90, 40, [40, 40, 40, 255])),
                ("system_icon_1920_zc", solid(90, 40, [50, 50, 50, 255])),
            ],
        );
        let index = ResourceIndex::open(&root).expect("index opens");
        let base = GlobalConfig::engine_defaults(None, &index);
        assert_eq!(base.language, "default");
        assert_eq!(base.language_tag(), "ja");
        let names = base.select_ui_names(&index);
        assert!(names.iter().any(|name| name == "systemmenu"));
        assert!(names.iter().any(|name| name == "system_icon_1920"));
        assert!(!names.iter().any(|name| name.ends_with("_en")));
        assert!(!names.iter().any(|name| name.ends_with("_zc")));

        let en = base.clone().with_language("1033");
        let names = en.select_ui_names(&index);
        assert!(names.iter().any(|name| name == "systemmenuen"));
        assert!(names.iter().any(|name| name == "system_icon_1920_en"));
        assert!(!names.iter().any(|name| name == "systemmenu"));
        assert!(!names.iter().any(|name| name == "system_icon_1920_zc"));

        let zc = base.clone().with_language("zc");
        let names = zc.select_ui_names(&index);
        assert!(names.iter().any(|name| name == "system_icon_1920_zc"));
        assert!(names.iter().any(|name| name == "systemmenu"));
        assert!(!names.iter().any(|name| name.ends_with("_en")));

        let tags: Vec<String> = zc
            .available_languages(&index)
            .into_iter()
            .map(|option| option.tag)
            .collect();
        assert_eq!(tags, vec!["ja", "en", "zc"]);
        assert_eq!(language_tag("1041"), "ja");
        assert_eq!(language_tag("1033"), "en");
        assert_eq!(language_tag("2052"), "zc");
        assert_eq!(language_label("en"), "English");
        let _ = std::fs::remove_dir_all(&root);
    }

    fn image_with_anchor() -> crate::cz::Image {
        crate::cz::Image {
            width: 4,
            height: 4,
            pixels: [0, 0, 255, 255].repeat(16),
            anchor: [-2, -2],
            canvas: None,
        }
    }

    #[test]
    fn title_layout_configuration_roundtrips_and_validates() {
        let mut config = GlobalConfig::with_frame(1920, 1080);
        let issues = config.read_text(
            "layout.title_logo_top=0.05\n\
             layout.title_menu_band_top=0.25\n\
             layout.title_bar_alpha=0.6\n\
             layout.title_animation_ticks=12\n\
             layout.title_transition_ticks=24\n",
        );
        assert!(issues.is_empty());
        assert!((config.layout.title_logo_top - 0.05).abs() < 1e-6);
        assert!((config.layout.title_menu_band_top - 0.25).abs() < 1e-6);
        assert!((config.layout.title_bar_alpha - 0.6).abs() < 1e-6);
        assert_eq!(config.layout.title_animation_ticks, 12);
        assert_eq!(config.layout.title_transition_ticks, 24);

        let written = config.write_text();
        let mut reread = GlobalConfig::with_frame(640, 360);
        let issues = reread.read_text(&written);
        assert!(issues.is_empty(), "written form must parse cleanly: {issues:?}");
        assert_eq!(reread.layout.title_animation_ticks, 12);
        assert_eq!(reread.layout.title_transition_ticks, 24);
        assert!((reread.layout.title_menu_band_top - 0.25).abs() < 1e-6);

        let mut invalid = GlobalConfig::with_frame(640, 360);
        let issues = invalid.read_text(
            "layout.title_bar_alpha=2\n\
             layout.title_animation_ticks=0\n\
             layout.title_transition_ticks=9999\n",
        );
        assert_eq!(issues.len(), 3);
        assert_eq!(invalid.layout.title_animation_ticks, 60);
        assert_eq!(invalid.layout.title_transition_ticks, 60);
        assert!((invalid.layout.title_bar_alpha - 0.45).abs() < 1e-6);
    }

    #[test]
    fn save_root_config_roundtrips_and_counts_invalid_paths() {
        let root = temp_root("save-root-config");
        let configured = root.join("saves").join("native");
        let configured_text = configured.to_string_lossy().into_owned();
        let mut config = GlobalConfig::with_frame(640, 360);
        let issues = config.read_text(&format!("save_root={configured_text}\nunknown.key=kept\n"));
        assert_eq!(issues.len(), 0, "{issues:?}");
        assert_eq!(config.save_root, configured_text);
        assert_eq!(config.diagnostics.invalid_save_root, 0);
        assert_eq!(
            config.extra.get("unknown.key").map(String::as_str),
            Some("kept")
        );
        let written = config.write_text();
        assert!(
            written
                .lines()
                .any(|line| line == format!("save_root={configured_text}")),
            "configured save_root is persisted"
        );
        let mut reread = GlobalConfig::with_frame(640, 360);
        let issues = reread.read_text(&written);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(reread.save_root, configured_text);
        assert_eq!(reread.extra, config.extra);

        let mut invalid = GlobalConfig::with_frame(640, 360);
        let issues = invalid.read_text(
            "save_root=../escape\n\
             save_root=saves/../../escape\n\
             save_root=\n",
        );
        assert_eq!(invalid.save_root, "");
        assert_eq!(invalid.diagnostics.invalid_save_root, 2);
        assert_eq!(invalid.diagnostics.invalid_fields, 2);
        assert_eq!(issues.len(), 2);
        let mut weird = GlobalConfig::with_frame(640, 360);
        let issues = weird.read_text("save_root=bad\0path\n");
        assert_eq!(issues.len(), 1);
        assert_eq!(weird.diagnostics.invalid_save_root, 1);
        assert_eq!(weird.save_root, "");
        let _ = fs::remove_dir_all(&root);
    }
}
