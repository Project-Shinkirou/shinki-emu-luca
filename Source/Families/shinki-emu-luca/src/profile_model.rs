//! Executable-keyed behavior profile models.
//!
//! Work-specific resource ids, layout transforms and date/glyph mappings are
//! data owned by the oracle profile, not by this crate. The core only knows the
//! generic schemas below. Profiles are bound to the hash of the selected PE.
//! [`MODEL_PROFILE_ENV`] can override the matching built-in profile.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use serde::Deserialize;

use crate::error::LucaError;

mod map;
pub mod presentation;
pub mod records;
pub mod title_pages;
pub use map::MapModel;
pub use crate::extensions::Extension;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct InterludeModel {
    pub task: String,
    pub table_rva: u32,
    pub groups: Vec<u8>,
    pub language_stride: u16,
    pub end_word: u16,
    #[serde(skip)]
    pub(crate) words: Vec<u16>,
}

impl InterludeModel {
    fn bind(&mut self, image:&crate::exe::ExeImage) -> Option<()> {
        let mut words=Vec::new();
        for i in 0..=self.groups.len() {
            let rva=self.table_rva.checked_add(u32::try_from(i*4).ok()?)?;
            let pos=image.rva_to_offset(rva)?;
            let raw=image.bytes().get(pos..pos.checked_add(4)?)?;
            let value=u16::try_from(u32::from_le_bytes(raw.try_into().ok()?)).ok()?;
            words.push(value);
        }
        words.push(self.end_word);
        if words[1..].windows(2).any(|row| row[1]<=row[0] ||
            !(row[1]-row[0]).is_multiple_of(self.language_stride)) {return None;}
        self.words=words;
        Some(())
    }
}

/// A quantity picker backed by script variables. The script owns the
/// decision about whether the returned purchase is accepted.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct ShopModel {
    pub task: String,
    pub reference: [u16; 2],
    pub background: u16,
    pub arrows: [u16; 2],
    pub controls: [u16; 2],
    pub cursor: u16,
    pub filter: u16,
    pub digits: [u16; 2],
    pub prompt: u16,
    pub answers: [u16; 2],
    pub prices: Vec<u16>,
    pub limit: u16,
    pub quantity_base: u16,
    pub total_variable: u16,
    pub row_top: u16,
    pub row_height: u16,
    pub quantity_x: u16,
    pub cursor_x: u16,
    pub total_center: [u16; 2],
    pub control_centers: [[u16; 2]; 2],
    pub answer_centers: [[u16; 2]; 2],
}

/// Authored calendar sprite ranges, keyed by the native task's name.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct CalendarModel {
    pub reference: [u16; 2],
    pub mask: u16,
    pub particles: u16,
    pub duration_ticks: u32,
    #[serde(default)]
    pub digits: Option<u16>,
    #[serde(default)]
    pub digit_size: [u16; 2],
    #[serde(default)]
    pub digit_step: u16,
    pub groups: Vec<CalendarGroup>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct CalendarGroup {
    pub month: u8,
    pub days: [u8; 2],
    pub first: u16,
    pub count: u16,
    #[serde(default)]
    pub ordinal: Option<String>,
    #[serde(default)]
    pub first_day_sprite: Option<u16>,
    #[serde(default)]
    pub digit_center: Option<[u16;2]>,
}

/// Environment variable naming an executable-keyed behavior profile JSON.
pub const MODEL_PROFILE_ENV: &str = "SHINKI_LUCA_MODEL_PROFILE";

/// Schema tag carried by executable-keyed behavior profiles.
pub const PROFILE_SCHEMA: &str = "luca.oracle.profile.v1";

/// Asset names and actions in the order of the menu atlas. Variants with no
/// such model keep using their own executable references.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct TitleAssets {
    pub layers: Vec<String>,
    pub routes: Vec<String>,
    #[serde(default)]
    pub pages:Option<title_pages::Pages>,
    #[serde(default)]
    pub bgm: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
pub struct DateCardPlacement {
    pub scale: f32,
    pub dest_x: f32,
    pub dest_y: f32,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct DateCardMask {
    pub word: u16,
    pub color: [u8; 3],
    #[serde(default = "unit_scale")]
    pub scale: f32,
    #[serde(default)]
    pub dest_x: f32,
    #[serde(default)]
    pub dest_y: f32,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct DateCardGlyph {
    pub sheet: u16,
    pub src: [u32; 4],
    pub dest: [i32; 2],
    pub scale: f32,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct DateCardEntry {
    pub background_word: u16,
    #[serde(default)]
    pub glyphs: Vec<DateCardGlyph>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct DateCardModel {
    pub lifetime_ticks: u32,
    pub reference_width: u32,
    pub reference_height: u32,
    pub background: DateCardPlacement,
    pub mask: DateCardMask,
    #[serde(default)]
    pub particles: Option<String>,
    #[serde(default)]
    pub dates: BTreeMap<String, DateCardEntry>,
}

fn unit_scale() -> f32 {
    1.0
}

fn positive_finite(value: f32, field: &str) -> Result<(), LucaError> {
    if value.is_finite() && value > 0.0 {
        Ok(())
    } else {
        Err(LucaError::Invalid(format!(
            "behavior profile {field} must be positive and finite, got {value}"
        )))
    }
}

fn finite(value: f32, field: &str) -> Result<(), LucaError> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(LucaError::Invalid(format!(
            "behavior profile {field} must be finite, got {value}"
        )))
    }
}

impl DateCardModel {
    pub fn validate(&self) -> Result<(), LucaError> {
        if self.lifetime_ticks == 0 {
            return Err(LucaError::Invalid(
                "date card lifetime_ticks must be non-zero".to_owned(),
            ));
        }
        if self.reference_width == 0 || self.reference_height == 0 {
            return Err(LucaError::Invalid(
                "date card reference dimensions must be non-zero".to_owned(),
            ));
        }
        positive_finite(self.background.scale, "date card background.scale")?;
        finite(self.background.dest_x, "date card background.dest_x")?;
        finite(self.background.dest_y, "date card background.dest_y")?;
        positive_finite(self.mask.scale, "date card mask.scale")?;
        finite(self.mask.dest_x, "date card mask.dest_x")?;
        finite(self.mask.dest_y, "date card mask.dest_y")?;
        for (date, entry) in &self.dates {
            if date.is_empty() {
                return Err(LucaError::Invalid(
                    "date card entry has an empty date key".to_owned(),
                ));
            }
            for (index, glyph) in entry.glyphs.iter().enumerate() {
                if glyph.src[2] == 0 || glyph.src[3] == 0 {
                    return Err(LucaError::Invalid(format!(
                        "date card {date} glyph {index} has an empty source rect"
                    )));
                }
                positive_finite(glyph.scale, "date card glyph.scale")?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct PrologueOptionModel {
    pub word: u16,
    pub rect: [i32; 4],
    pub result: i32,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct PrologueDialogModel {
    pub reference_width: u32,
    pub reference_height: u32,
    pub background_word: u16,
    pub options: Vec<PrologueOptionModel>,
    #[serde(default)]
    pub style: PromptStyle,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct PromptStyle {
    /// When set, the background is a strip instead of a full canvas.
    #[serde(default)]
    pub background_rect: Option<[i32; 4]>,
    /// Horizontal cell boundaries measured in each localized button atlas.
    #[serde(default)]
    pub boundaries: BTreeMap<String, Vec<u32>>,
    /// Anchor a localized strip at its own width. Separate button textures
    /// continue to use the declared destination rectangles.
    #[serde(default)]
    pub strip_center: Option<i32>,
    #[serde(default)]
    pub focus_row: u8,
    #[serde(default)]
    pub initial: Option<usize>,
    #[serde(default)]
    pub output: Option<u16>,
}

impl PrologueDialogModel {
    pub fn validate(&self) -> Result<(), LucaError> {
        if self.reference_width == 0 || self.reference_height == 0 {
            return Err(LucaError::Invalid(
                "prologue dialog reference dimensions must be non-zero".to_owned(),
            ));
        }
        if self.options.is_empty() {
            return Err(LucaError::Invalid(
                "prologue dialog must declare at least one option".to_owned(),
            ));
        }
        if let Some(center) = self.style.strip_center
            && (center < 0 || center as u32 > self.reference_width
                || self.style.boundaries.is_empty()
                || self.style.boundaries.values().any(|v| {
                    let Some(&width) = v.last() else { return true };
                    v.first() != Some(&0)
                        || width > i32::MAX as u32
                        || width / 2 > center as u32
                        || width.div_ceil(2) > self.reference_width - center as u32
                }))
        {
            return Err(LucaError::Invalid("invalid localized strip placement".into()));
        }
        if self.style.focus_row > 1
            || self.style.initial.is_some_and(|i| i >= self.options.len())
            || self.style.background_rect.is_some_and(|r| r[2] <= 0 || r[3] <= 0)
            || self.style.boundaries.values().any(|row| {
                row.len() != self.options.len()+1 || row.windows(2).any(|pair| pair[0] >= pair[1])
            })
        {
            return Err(LucaError::Invalid("invalid localized dialog layout".into()));
        }
        for (index, option) in self.options.iter().enumerate() {
            if option.rect[2] <= 0 || option.rect[3] <= 0 {
                return Err(LucaError::Invalid(format!(
                    "prologue dialog option {index} has an empty rect"
                )));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct RuntimeLanguageModel {
    pub tag: String,
    pub label: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub variant_tokens: Vec<String>,
    #[serde(default)]
    pub os_lcids: Vec<u16>,
    #[serde(default)]
    pub font_hint: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct RuntimeResourceModel {
    #[serde(default)]
    pub default_subdir: Option<String>,
    #[serde(default)]
    pub locale_patch_subdir: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct RuntimeModel {
    #[serde(default)]
    pub font_styles:BTreeMap<String,String>,
    #[serde(default)]
    pub options:Option<crate::config::OptionsConfig>,
    #[serde(default)]
    pub languages: Vec<RuntimeLanguageModel>,
    #[serde(default)]
    pub preferred_order: Vec<String>,
    #[serde(default)]
    pub default_language: Option<String>,
    #[serde(default)]
    pub resource: Option<RuntimeResourceModel>,
    #[serde(default)]
    pub config_files: Vec<String>,
}

impl RuntimeModel {
    pub fn validate(&self) -> Result<(), LucaError> {
        if self.languages.is_empty() {
            return Err(LucaError::Invalid(
                "runtime model must declare at least one language".to_owned(),
            ));
        }
        let mut tags = std::collections::BTreeSet::new();
        for language in &self.languages {
            if language.tag.trim().is_empty() || language.label.trim().is_empty() {
                return Err(LucaError::Invalid(
                    "runtime language tag and label must not be empty".to_owned(),
                ));
            }
            if !tags.insert(language.tag.to_ascii_lowercase()) {
                return Err(LucaError::Invalid(format!(
                    "runtime model has duplicate language tag {}",
                    language.tag
                )));
            }
        }
        let tag_of = |value: &str| {
            self.languages
                .iter()
                .find(|language| language.tag.eq_ignore_ascii_case(value))
                .map(|language| language.tag.clone())
        };
        for tag in &self.preferred_order {
            if tag_of(tag).is_none() {
                return Err(LucaError::Invalid(format!(
                    "runtime preferred_order references unknown language {tag}"
                )));
            }
        }
        if let Some(default) = &self.default_language
            && tag_of(default).is_none()
        {
            return Err(LucaError::Invalid(format!(
                "runtime default_language references unknown language {default}"
            )));
        }
        if let Some(resource) = &self.resource {
            for (field, value) in [
                ("resource.default_subdir", &resource.default_subdir),
                ("resource.locale_patch_subdir", &resource.locale_patch_subdir),
            ] {
                if let Some(value) = value
                    && (value.is_empty() || value.contains(['/', '\\']))
                {
                    return Err(LucaError::Invalid(format!(
                        "runtime {field} must be a single non-empty path component"
                    )));
                }
            }
        }
        for name in &self.config_files {
            if name.is_empty() || name.contains(['/', '\\']) {
                return Err(LucaError::Invalid(
                    "runtime config_files entries must be single non-empty file names".to_owned(),
                ));
            }
        }
        Ok(())
    }

    pub fn default_resource_subdir(&self) -> Option<&str> {
        self.resource
            .as_ref()
            .and_then(|resource| resource.default_subdir.as_deref())
    }

    pub fn locale_patch_subdir(&self) -> Option<&str> {
        self.resource
            .as_ref()
            .and_then(|resource| resource.locale_patch_subdir.as_deref())
    }

    pub fn config_file_names(&self) -> &[String] {
        &self.config_files
    }

    /// Canonical language tag for a configured language, locale code or alias.
    pub fn canonical_language(&self, value: &str) -> Option<&str> {
        let trimmed = value.trim();
        self.languages.iter().find_map(|language| {
            let matches = language.tag.eq_ignore_ascii_case(trimmed)
                || language
                    .aliases
                    .iter()
                    .any(|alias| alias.eq_ignore_ascii_case(trimmed));
            matches.then_some(language.tag.as_str())
        })
    }

    /// Canonical language tag for a resource-variant suffix token.
    pub fn variant_language(&self, token: &str) -> Option<&str> {
        self.languages.iter().find_map(|language| {
            let matches = language
                .variant_tokens
                .iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(token));
            matches.then_some(language.tag.as_str())
        })
    }

    pub fn variant_tokens(&self) -> impl Iterator<Item = &str> {
        self.languages
            .iter()
            .flat_map(|language| language.variant_tokens.iter().map(String::as_str))
    }

    pub fn label(&self, tag: &str) -> Option<&str> {
        self.canonical_language(tag).and_then(|canonical| {
            self.languages
                .iter()
                .find(|language| language.tag == canonical)
                .map(|language| language.label.as_str())
        })
    }

    pub fn font_hint(&self, tag: &str) -> Option<&str> {
        self.canonical_language(tag).and_then(|canonical| {
            self.languages
                .iter()
                .find(|language| language.tag == canonical)
                .and_then(|language| language.font_hint.as_deref())
        })
    }

    pub fn os_language(&self, lcid: u16) -> Option<&str> {
        self.languages.iter().find_map(|language| {
            language
                .os_lcids
                .contains(&lcid)
                .then_some(language.tag.as_str())
        })
    }

    pub fn default_language(&self) -> Option<&str> {
        self.default_language
            .as_deref()
            .and_then(|tag| self.canonical_language(tag))
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct StartupModel {
    #[serde(default)]
    pub entry_rva:Option<u32>,
    #[serde(skip)]
    pub(crate) entry:Option<String>,
    #[serde(default)]
    pub live_voice:Option<u16>,
    /// Each pair is (first variable id, count word in _varnum).
    #[serde(default)]
    pub shared_banks: Vec<[u16; 2]>,
    /// Destination, followed by the individual route flags.
    #[serde(default)]
    pub completion_counter: Vec<u16>,
    #[serde(default)]
    pub live_skip: Option<u16>,
    #[serde(default)]
    pub return_on_end: bool,
    #[serde(default)]
    pub prologue_result_var: Option<u16>,
}

/// Logical screen rectangle onto which the message-window frame is mapped.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct MessageWindowPlacement {
    pub reference_width: u32,
    pub reference_height: u32,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// Animated indicator sprite and fixed position for a message window.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct MessageIndicatorModel {
    pub word: u16,
    pub reference_width: u32,
    pub reference_height: u32,
    pub x: f32,
    pub y: f32,
    pub frame_width: u32,
    pub frame_height: u32,
    pub frames: u32,
    pub frame_interval_ms: u32,
}

impl MessageIndicatorModel {
    fn validate(&self) -> Result<(), LucaError> {
        if self.reference_width == 0 || self.reference_height == 0 {
            return Err(LucaError::Invalid(
                "message indicator reference dimensions must be non-zero".to_owned(),
            ));
        }
        finite(self.x, "message indicator x")?;
        finite(self.y, "message indicator y")?;
        if self.frame_width == 0 || self.frame_height == 0 || self.frames == 0 {
            return Err(LucaError::Invalid(
                "message indicator frame width, height and count must be non-zero".to_owned(),
            ));
        }
        if self.frame_interval_ms == 0 {
            return Err(LucaError::Invalid(
                "message indicator frame interval must be non-zero".to_owned(),
            ));
        }
        Ok(())
    }
}

/// One pixel-stamped text shadow pass.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct TextShadowPassModel {
    #[serde(default)]
    pub color: Option<[u8; 3]>,
    #[serde(default)]
    pub alpha: Option<u8>,
    pub offset: [i8; 2],
}

/// Ordered pixel-stamped text shadow passes used by the message window.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct TextShadowModel {
    pub passes: Vec<TextShadowPassModel>,
}

impl TextShadowModel {
    fn validate(&self) -> Result<(), LucaError> {
        if self.passes.is_empty() {
            return Err(LucaError::Invalid(
                "message text shadow must declare at least one pass".to_owned(),
            ));
        }
        if self.passes.len() > 32 {
            return Err(LucaError::Invalid(
                "message text shadow declares too many passes".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Colour, opacity, placement and text style of the message window.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct MessageWindowModel {
    #[serde(default)]
    pub tint: Option<[u8; 3]>,
    #[serde(default)]
    pub alpha: Option<u8>,
    #[serde(default)]
    pub placement: Option<MessageWindowPlacement>,
    #[serde(default)]
    pub text_left: Option<f32>,
    #[serde(default)]
    pub text_top: Option<f32>,
    #[serde(default)]
    pub speaker_left: Option<f32>,
    #[serde(default)]
    pub speaker_top: Option<f32>,
    #[serde(default)]
    pub text_color: Option<[u8; 3]>,
    #[serde(default)]
    pub speaker_color: Option<[u8; 3]>,
    #[serde(default)]
    pub font_size: Option<u16>,
    #[serde(default)]
    pub indicator: Option<MessageIndicatorModel>,
    #[serde(default)]
    pub text_shadow: Option<TextShadowModel>,
}

impl MessageWindowModel {
    fn validate(&self) -> Result<(), LucaError> {
        if let Some(placement) = &self.placement {
            if placement.reference_width == 0 || placement.reference_height == 0 {
                return Err(LucaError::Invalid(
                    "message window placement reference dimensions must be non-zero".to_owned(),
                ));
            }
            positive_finite(placement.width, "message window placement.width")?;
            positive_finite(placement.height, "message window placement.height")?;
            finite(placement.x, "message window placement.x")?;
            finite(placement.y, "message window placement.y")?;
        }
        for (field, value) in [
            ("text_left", self.text_left),
            ("text_top", self.text_top),
            ("speaker_left", self.speaker_left),
            ("speaker_top", self.speaker_top),
        ] {
            if let Some(value) = value {
                finite(value, &format!("message window {field}"))?;
            }
        }
        if self.font_size == Some(0) {
            return Err(LucaError::Invalid(
                "message window font_size must be non-zero".to_owned(),
            ));
        }
        if let Some(indicator) = &self.indicator {
            indicator.validate()?;
        }
        if let Some(shadow) = &self.text_shadow {
            shadow.validate()?;
        }
        Ok(())
    }
}

/// Optional UI geometry and title-behavior overrides supplied by the
/// executable-keyed behavior profile. Every field is optional; the core
/// itself carries no reference-work coordinates or title selection/snow
/// defaults.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct UiLayoutModel {
    #[serde(default)]
    pub message_band_top: Option<f32>,
    #[serde(default)]
    pub message_text_left: Option<f32>,
    #[serde(default)]
    pub message_text_top: Option<f32>,
    #[serde(default)]
    pub message_right_panel: Option<f32>,
    #[serde(default)]
    pub message_speaker_left: Option<f32>,
    #[serde(default)]
    pub message_speaker_top: Option<f32>,
    #[serde(default)]
    pub message_tab_padding: Option<f32>,
    #[serde(default)]
    pub message_frame: Option<[f32; 4]>,
    #[serde(default)]
    pub indicator_right_margin: Option<f32>,
    #[serde(default)]
    pub indicator_bottom_margin: Option<f32>,
    #[serde(default)]
    pub title_logo_top: Option<f32>,
    #[serde(default)]
    pub title_logo_x_offset: Option<f32>,
    #[serde(default)]
    pub title_menu_band_top: Option<f32>,
    #[serde(default)]
    pub title_menu_anchor_x: Option<f32>,
    #[serde(default)]
    pub title_menu_normal_x: Option<f32>,
    #[serde(default)]
    pub title_menu_first_top: Option<f32>,
    #[serde(default)]
    pub title_menu_row_step: Option<f32>,
    #[serde(default)]
    pub title_bar_alpha: Option<f32>,
    #[serde(default)]
    pub title_animation_ticks: Option<u32>,
    #[serde(default)]
    pub title_transition_ticks: Option<u32>,
    /// Whether the title screen carries the animated snow layer.
    #[serde(default)]
    pub title_snow: Option<bool>,
    /// Zero-based initial title-menu selection; absent means no preselection.
    #[serde(default)]
    pub title_initial_selection: Option<usize>,
}

impl UiLayoutModel {
    fn validate(&self) -> Result<(), LucaError> {
        for (field, value) in [
            ("message_band_top", self.message_band_top),
            ("message_text_left", self.message_text_left),
            ("message_text_top", self.message_text_top),
            ("message_right_panel", self.message_right_panel),
            ("message_speaker_left", self.message_speaker_left),
            ("message_speaker_top", self.message_speaker_top),
            ("message_tab_padding", self.message_tab_padding),
            ("indicator_right_margin", self.indicator_right_margin),
            ("indicator_bottom_margin", self.indicator_bottom_margin),
            ("title_logo_top", self.title_logo_top),
            ("title_logo_x_offset", self.title_logo_x_offset),
            ("title_menu_band_top", self.title_menu_band_top),
            ("title_menu_anchor_x", self.title_menu_anchor_x),
            ("title_menu_normal_x", self.title_menu_normal_x),
            ("title_menu_first_top", self.title_menu_first_top),
            ("title_menu_row_step", self.title_menu_row_step),
            ("title_bar_alpha", self.title_bar_alpha),
        ] {
            if let Some(value) = value {
                finite(value, &format!("ui layout {field}"))?;
            }
        }
        if let Some(frame) = self.message_frame {
            for (index, value) in frame.into_iter().enumerate() {
                finite(value, &format!("ui layout message_frame[{index}]"))?;
            }
        }
        Ok(())
    }
}

/// Optional script-runtime parameters extracted from the executable's own
/// engine table. Absent fields mean the core applies no variant-specific
/// wait-scan exceptions.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct ScriptModel {
    #[serde(default)]
    pub imagedload_skip: Option<u8>,
    #[serde(default)]
    pub wait_scan_low: Option<[u8; 2]>,
    #[serde(default)]
    pub wait_scan_extra_transparent: Vec<u8>,
    /// Whether the executable uses the extended operand layout for the
    /// recorded instruction set.
    #[serde(default)]
    pub extended_operands: Option<bool>,
}

impl ScriptModel {
    fn validate(&self) -> Result<(), LucaError> {
        if let Some([low, high]) = self.wait_scan_low
            && low > high
        {
            return Err(LucaError::Invalid(
                "script model wait_scan_low must be low <= high".to_owned(),
            ));
        }
        Ok(())
    }
}

/// A reviewed sibling build shares the resource and instruction model but
/// can reorder constant data. No version-range or title-string fallback.
#[derive(Clone,Debug,Deserialize,PartialEq)]
pub struct BuildLayout {
    #[serde(default)]
    pub task_tracks:BTreeMap<String,BTreeMap<String,u32>>,
    #[serde(default)]
    pub entry_rva:Option<u32>,
    #[serde(default)]
    pub island:Option<crate::extensions::IslandLayout>,
    #[serde(default)]
    pub records:Option<records::Layout>,
    pub variant:String,
    pub exe_sha256:String,
    pub prompt_delta:i32,
    pub icons:u32,
    pub interlude:u32,
    pub curves:u32,
    pub curve_indices:Vec<usize>,
}

#[derive(Clone,Debug,Deserialize,PartialEq,Eq)]
pub struct ChoiceStyle {
    #[serde(default)]
    pub hide_dialogue:bool,
    #[serde(default)]
    pub keep_shortcuts:bool,
    pub states:[usize;3],
    pub pitch:u16,
    pub bottom_margin:u16,
    pub text_margin:u16,
    pub read_colors:BTreeMap<String,[u8;3]>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct BehaviorProfile {
    /// Set only by validated, bundled sibling declarations.
    #[serde(skip)]
    pub(crate) compatibility_root:Option<String>,
    #[serde(default)]
    pub related_builds:Vec<BuildLayout>,
    #[serde(default)]
    pub schema: Option<String>,
    #[serde(default)]
    pub variant: Option<String>,
    #[serde(default)]
    pub exe_sha256: Option<String>,
    #[serde(default)]
    pub date_card_model: Option<DateCardModel>,
    #[serde(default)]
    pub prologue_dialog_model: Option<PrologueDialogModel>,
    #[serde(default)]
    pub prompts: BTreeMap<String, PrologueDialogModel>,
    #[serde(default)]
    pub shop: Option<ShopModel>,
    #[serde(default)]
    pub interlude: Option<InterludeModel>,
    #[serde(default)]
    pub startup_model: Option<StartupModel>,
    #[serde(default)]
    pub runtime_model: Option<RuntimeModel>,
    #[serde(default)]
    pub message_window_model: Option<MessageWindowModel>,
    #[serde(default)]
    pub ui_layout_model: Option<UiLayoutModel>,
    #[serde(default)]
    pub script_model: Option<ScriptModel>,
    #[serde(default)]
    pub title_assets: Option<TitleAssets>,
    /// Input roles, top to bottom, for a confirmed multi-state control strip.
    #[serde(default)]
    pub hud_rows: Vec<String>,
    #[serde(default)]
    pub scenario_map: Option<MapModel>,
    #[serde(default)]
    pub calendars: BTreeMap<String, CalendarModel>,
    #[serde(default)]
    pub extension: Option<Extension>,
    #[serde(default)]
    pub island:Option<crate::extensions::IslandModel>,
    #[serde(default)]
    pub presentations: BTreeMap<String, presentation::Presentation>,
    #[serde(default)]
    pub(crate) task_tracks:BTreeMap<String,crate::scene::motion::curves::Tracks>,
    #[serde(default)]
    pub display_tasks: BTreeMap<String,presentation::Display>,
    #[serde(default)]
    pub scissor_first: Option<u16>,
    #[serde(default)]
    pub mask_source_group: Option<u8>,
    #[serde(default)]
    pub motion_presets: BTreeMap<u16,crate::scene::motion::Preset>,
    #[serde(default)]
    pub motion_table: Option<crate::scene::motion::curves::Library>,
    #[serde(default)]
    pub frame_packages:BTreeMap<String,u16>,
    /// Ordinary backdrop words used when a reserved surface has no live frame.
    /// A declaration is one hop only and never hides a packaged texture.
    #[serde(default)]
    pub surface_backdrops: BTreeMap<u16, u16>,
    #[serde(default)]
    pub records:Option<records::Records>,
    #[serde(default)]
    pub choice_style:Option<ChoiceStyle>,
    /// UTF-8 prompt addresses by semantic name and script language slot.
    #[serde(default)]
    pub prompt_rvas: BTreeMap<String,[u32;3]>,
    #[serde(skip)]
    prompt_text: BTreeMap<String,[String;3]>,
    /// Remaining top-level sections (`audio_model`, `save_model`, `scene_model`,
    /// `vm_model`, `text_model`, `ui_model`, `title_model`, functions, hooks).
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl BehaviorProfile {
    fn relocated(&self,layout:&BuildLayout)->Option<Self> {
        let mut p=self.clone();
        p.related_builds.clear();
        for (name,curves) in &mut p.task_tracks {
            let moved=layout.task_tracks.get(name)?;
            if curves.len()!=moved.len(){return None}
            for (channel,track) in curves { track.rva = *moved.get(channel)?; }
        }
        p.variant=Some(layout.variant.clone());
        if let Some(start)=p.startup_model.as_mut() && start.entry_rva.is_some() {
            start.entry_rva=Some(layout.entry_rva?);
        }
        p.exe_sha256=Some(layout.exe_sha256.clone());
        p.scenario_map.as_mut()?.icon_table_rva=layout.icons;
        p.interlude.as_mut()?.table_rva=layout.interlude;
        if let Some(records)=&mut p.records {
            records.layout=layout.records.clone()?;
        }
        if let Some(island)=&mut p.island {
            island.layout=layout.island.clone()?;
        }
        for rva in p.prompt_rvas.values_mut().flatten(){
            *rva=rva.checked_add_signed(layout.prompt_delta)?;
        }
        p.motion_table.as_mut()?.relocate(layout.curves,&layout.curve_indices)?;
        p.validate().ok()?;
        Some(p)
    }

    fn bundled() -> &'static [Arc<Self>] {
        static PROFILES: OnceLock<Vec<Arc<BehaviorProfile>>> = OnceLock::new();
        PROFILES.get_or_init(|| {
            let entries: Vec<Self> = serde_json::from_slice(include_bytes!(
                "../../../../Assets/Profiles.json"
            )).expect("bundled LUCA behavior profiles must parse");
            let mut profiles=Vec::new();
            for mut profile in entries {
                profile.validate().expect("invalid bundled LUCA profile");
                let siblings=std::mem::take(&mut profile.related_builds);
                if !siblings.is_empty() { profile.compatibility_root.clone_from(&profile.exe_sha256); }
                for layout in siblings {
                    let relocated=profile.relocated(&layout).expect("invalid LUCA build relocation");
                    profiles.push(Arc::new(relocated));
                }
                profiles.push(Arc::new(profile));
            }
            profiles
        })
    }

    fn by_digest(digest: &str) -> Option<Arc<Self>> {
        Self::bundled().iter().find(|p| {
            p.exe_sha256.as_deref().is_some_and(|sha| sha.eq_ignore_ascii_case(digest))
        }).cloned()
    }

    pub(crate) fn related_to(&self, other:&str)->bool {
        self.compatibility_root.is_some()
            && self.exe_sha256.as_deref().is_some_and(|s|!s.eq_ignore_ascii_case(other))
            && Self::by_digest(other).is_some_and(|peer|peer.compatibility_root==self.compatibility_root)
    }

    pub(crate) fn for_image(image: &crate::exe::ExeImage) -> Option<Arc<Self>> {
        let mut model = Self::for_bytes(image.bytes())?;
        if let Some(map) = &mut Arc::make_mut(&mut model).scenario_map {
            map.bind(image)?;
        }
        if let Some(interlude) = &mut Arc::make_mut(&mut model).interlude {
            interlude.bind(image)?;
        }
        if let Some(table) = &mut Arc::make_mut(&mut model).motion_table {
            table.bind(image)?;
        }
        if let Some(records)=&mut Arc::make_mut(&mut model).records {
            records.bind(image)?;
        }
        if let Some(island)=&mut Arc::make_mut(&mut model).island {
            island.bind(image)?;
        }
        let bound=Arc::make_mut(&mut model);
        for track in bound.task_tracks.values_mut().flat_map(|rows|rows.values_mut()){
            track.bind(image)?;
        }
        if let Some(map)=bound.scenario_map.as_mut() {
            map.focus=bound.task_tracks.get(&map.task).and_then(|row|row.get("focus")).cloned();
        }
        if let Some(start)=&mut bound.startup_model && let Some(rva)=start.entry_rva {
            let data=image.section_bytes(".rdata",rva,256)?;
            let length=data.iter().position(|v|*v==0)?;
            let name=std::str::from_utf8(&data[..length]).ok()?;
            if name.is_empty() || name.chars().any(char::is_control) || name.starts_with('#'){return None}
            start.entry=Some(name.to_owned());
        }
        for (key,addrs) in &bound.prompt_rvas {
            let mut labels=std::array::from_fn(|_|String::new());
            for (&rva,out) in addrs.iter().zip(&mut labels) {
                let pos=image.rva_to_offset(rva)?;
                let bytes=image.bytes().get(pos..)?;
                let len=bytes.iter().take(4096).position(|&b|b==0)?;
                *out=std::str::from_utf8(&bytes[..len]).ok()?.to_owned();
            }
            bound.prompt_text.insert(key.clone(),labels);
        }
        Some(model)
    }

    pub(crate) fn prompt_label(&self,key:&str,tag:&str)->Option<&str>{
        let slot=match tag {"ja"=>0,"en"=>1,"zc"=>2,_=>return None};
        let s=self.prompt_text.get(key)?[slot].as_str();
        (!s.is_empty()).then_some(s)
    }

    fn for_bytes(bytes: &[u8]) -> Option<Arc<Self>> {
        use sha2::{Digest, Sha256};
        use std::fmt::Write;
        let mut digest = String::with_capacity(64);
        for byte in Sha256::digest(bytes) {
            write!(digest, "{byte:02x}").expect("writing a digest to String");
        }
        match Self::from_env() {
            Ok(Some(profile)) if profile.validate_for_executable(&digest).is_ok() => {
                return Some(Arc::new(profile));
            }
            Ok(Some(_)) => eprintln!("shinki-emu-luca: ignoring profile for a different executable"),
            Err(error) => eprintln!("shinki-emu-luca: invalid behavior profile: {error}"),
            Ok(None) => {}
        }
        Self::by_digest(&digest)
    }

    /// Parse and validate a behavior profile JSON document.
    pub fn parse_profile(bytes: &[u8]) -> Result<Self, LucaError> {
        let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
        let profile: Self = serde_json::from_slice(bytes)
            .map_err(|error| LucaError::Invalid(format!("behavior profile JSON: {error}")))?;
        profile.validate()?;
        Ok(profile)
    }

    pub fn load_profile(path: &Path) -> Result<Self, LucaError> {
        Self::parse_profile(&std::fs::read(path)?)
    }

    /// Load the profile named by [`MODEL_PROFILE_ENV`], when the variable is
    /// set. An unset or empty variable yields `None`.
    pub fn from_env() -> Result<Option<Self>, LucaError> {
        match std::env::var(MODEL_PROFILE_ENV) {
            Ok(path) if !path.is_empty() => Self::load_profile(Path::new(&path)).map(Some),
            _ => Ok(None),
        }
    }

    /// Return a top-level model section without interpreting its contents.
    pub fn model(&self, name: &str) -> Option<&serde_json::Value> {
        self.extra.get(name)
    }

    /// Validate profile metadata and every model consumed by the core.
    pub fn validate(&self) -> Result<(), LucaError> {
        if self.title_assets.as_ref().and_then(|model|model.pages.as_ref())
            .is_some_and(|pages|!pages.valid(self.startup_model.as_ref())) {
            return Err(LucaError::Invalid("invalid title progression model".into()));
        }
        match self.schema.as_deref() {
            Some(PROFILE_SCHEMA) => {}
            Some(other) => {
                return Err(LucaError::Invalid(format!(
                    "behavior profile schema must be {PROFILE_SCHEMA}, got {other}"
                )));
            }
            None => {
                return Err(LucaError::Invalid(
                    "behavior profile is missing schema".to_owned(),
                ));
            }
        }
        let sha = self.exe_sha256.as_deref().ok_or_else(|| {
            LucaError::Invalid("behavior profile is missing exe_sha256".to_owned())
        })?;
        if sha.len() != 64 || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(LucaError::Invalid(format!(
                "behavior profile exe_sha256 must be 64 hex digits, got {sha}"
            )));
        }
        if self.variant.as_deref().is_none_or(str::is_empty) {
            return Err(LucaError::Invalid(
                "behavior profile is missing variant".to_owned(),
            ));
        }
        if let Some(model) = &self.date_card_model {
            model.validate()?;
        }
        if let Some(map) = &self.scenario_map {
            map.validate()?;
        }
        if let Some(interlude) = &self.interlude
            && (interlude.task.is_empty() || interlude.groups.is_empty()
                || interlude.groups.len()>64 || interlude.language_stride==0
                || interlude.groups.iter().any(|&g| g==0 || usize::from(g)>interlude.groups.len()))
        {
            return Err(LucaError::Invalid("invalid interlude resource groups".into()));
        }
        for calendar in self.calendars.values() {
            if calendar.duration_ticks == 0 || calendar.reference.contains(&0)
                || calendar.digits.is_some() && (calendar.digit_size.contains(&0) || calendar.digit_step == 0)
                || calendar.groups.is_empty() || calendar.groups.iter().any(|g| {
                    g.days[0] == 0 || g.days[0] > g.days[1] || g.days[1] > 31
                        || !(1..=12).contains(&g.month) || !(1..=32).contains(&g.count)
                        || g.first.checked_add(g.count - 1).is_none()
                        || g.first_day_sprite.is_none()
                            && (calendar.digits.is_none() || g.digit_center.is_none())
                })
            {
                return Err(LucaError::Invalid("invalid date sprite range".into()));
            }
        }
        if let Some(model) = &self.prologue_dialog_model {
            model.validate()?;
        }
        for model in self.prompts.values() {
            model.validate()?;
        }
        for model in self.presentations.values() {
            model.validate()?;
        }
        if self.task_tracks.iter().any(|(task,channels)|task.is_empty() || channels.is_empty() ||
            channels.len()>64 || channels.iter().any(|(name,track)|name.is_empty()|| !track.valid())){
            return Err(LucaError::Invalid("invalid presentation keyframes".into()));
        }
        if self.display_tasks.iter().any(|(key,d)|key.is_empty() || !d.valid() || self.presentations.contains_key(key)){
            return Err(LucaError::Invalid("invalid or ambiguous display task".into()));
        }
        if self.motion_table.as_ref().is_some_and(|t|!t.valid()) {
            return Err(LucaError::Invalid("invalid keyframe table or component".into()));
        }
        if self.frame_packages.iter().any(|(name,hz)|name.is_empty() || !(1..=120).contains(hz)) {
            return Err(LucaError::Invalid("invalid numbered frame package or rate".into()));
        }
        if self.surface_backdrops.iter().any(|(&surface, &id)| {
            surface == 0 || id == 0 || self.surface_backdrops.contains_key(&id)
        }) {
            return Err(LucaError::Invalid("invalid or nested surface backdrop".into()));
        }
        if self.records.as_ref().is_some_and(|v|!v.valid()) {
            return Err(LucaError::Invalid("invalid record list layout".into()));
        }
        if self.island.as_ref().is_some_and(|v|self.extension!=Some(Extension::Island)||!v.valid()) {
            return Err(LucaError::Invalid("invalid island screen model".into()));
        }
        if self.motion_presets.values().any(|v| !v.valid()) {
            return Err(LucaError::Invalid("empty or zero-duration motion preset".into()));
        }
        if let Some(shop) = &self.shop
            && (shop.task.is_empty() || shop.reference.contains(&0) || shop.limit==0
                || shop.prices.is_empty() || shop.prices.len()>128 || shop.prices.contains(&0)
                || shop.row_height==0
                || shop.quantity_base.checked_add((shop.prices.len()-1) as u16).is_none())
        {
            return Err(LucaError::Invalid("invalid shop task configuration".into()));
        }
        if let Some(model) = &self.runtime_model {
            model.validate()?;
        }
        if let Some(model) = &self.message_window_model {
            model.validate()?;
        }
        if let Some(model) = &self.ui_layout_model {
            model.validate()?;
        }
        if let Some(model) = &self.script_model {
            model.validate()?;
        }
        if let Some(title) = &self.title_assets
            && (title.layers.is_empty() || title.routes.is_empty()
                || title.layers.iter().chain(&title.routes).any(|name| name.trim().is_empty()))
        {
            return Err(LucaError::Invalid("title requires named assets and routes".into()));
        }
        Ok(())
    }

    /// Validate that this profile belongs to the executable being run.
    pub fn validate_for_executable(&self, exe_sha256: &str) -> Result<(), LucaError> {
        self.validate()?;
        let actual = self.exe_sha256.as_deref().unwrap_or_default();
        if !actual.eq_ignore_ascii_case(exe_sha256) {
            return Err(LucaError::Invalid(format!(
                "behavior profile is for executable {actual}, not {exe_sha256}"
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_models_only_match_their_own_executable() {
        let profiles = BehaviorProfile::bundled();
        assert!(!profiles.is_empty());
        for profile in profiles {
            let digest = profile.exe_sha256.as_deref().unwrap();
            let matched = BehaviorProfile::by_digest(&digest.to_ascii_uppercase()).unwrap();
            assert!(Arc::ptr_eq(profile, &matched), "duplicate profile identity");
        }
        assert!(BehaviorProfile::by_digest(&"0".repeat(64)).is_none());
    }

    fn minimal_profile() -> serde_json::Value {
        serde_json::json!({
            "schema": PROFILE_SCHEMA,
            "variant": "X",
            "exe_sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "audio_model": {"schema": "luca.audio.v1"},
            "startup_model": {"prologue_result_var": 7},
            "date_card_model": {
                "lifetime_ticks": 10,
                "reference_width": 1920,
                "reference_height": 1080,
                "background": {"scale": 1.0, "dest_x": 0.0, "dest_y": 0.0},
                "mask": {"word": 1, "color": [255, 255, 255]},
                "dates": {"0101": {"background_word": 2, "glyphs": [
                    {"sheet": 3, "src": [0, 0, 1, 1], "dest": [0, 0], "scale": 1.0}
                ]}}
            }
        })
    }

    #[test]
    fn parses_and_exposes_generic_models() {
        let bytes = serde_json::to_vec(&minimal_profile()).unwrap();
        let profile = BehaviorProfile::parse_profile(&bytes).unwrap();
        assert!(profile.date_card_model.is_some());
        assert!(profile.model("audio_model").is_some());
        assert!(profile.model("missing_model").is_none());
        assert!(profile.validate_for_executable(
            "0123456789ABCDEF0123456789abcdef0123456789abcdef0123456789ABCDEF"
        ).is_ok());
    }

    #[test]
    fn surface_backdrops_are_single_hop_only() {
        let mut value = minimal_profile();
        value["surface_backdrops"] = serde_json::json!({"99": 1, "98": 2});
        let profile = BehaviorProfile::parse_profile(&serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(profile.surface_backdrops[&99], 1);
        for bad in [
            serde_json::json!({"0": 2}),
            serde_json::json!({"99": 0}),
            serde_json::json!({"99": 99}),
            serde_json::json!({"99": 98, "98": 1}),
        ] {
            value["surface_backdrops"] = bad;
            assert!(BehaviorProfile::parse_profile(&serde_json::to_vec(&value).unwrap()).is_err());
        }
    }

    #[test]
    fn validates_runtime_language_mapping() {
        let mut value = minimal_profile();
        value["runtime_model"] = serde_json::json!({
            "languages": [
                {"tag": "ja", "label": "Japanese", "aliases": ["jp"], "variant_tokens": ["ja"], "os_lcids": [17]},
                {"tag": "en", "label": "English", "aliases": ["eng"], "variant_tokens": ["en"], "os_lcids": [9]}
            ],
            "preferred_order": ["ja", "en"],
            "default_language": "ja"
        });
        let profile = BehaviorProfile::parse_profile(&serde_json::to_vec(&value).unwrap()).unwrap();
        let model = profile.runtime_model.unwrap();
        assert_eq!(model.canonical_language("eng"), Some("en"));
        assert_eq!(model.variant_language("ja"), Some("ja"));
        assert_eq!(model.os_language(9), Some("en"));
        assert_eq!(model.default_language(), Some("ja"));

        value["runtime_model"]["preferred_order"] = serde_json::json!(["ja", "missing"]);
        assert!(BehaviorProfile::parse_profile(&serde_json::to_vec(&value).unwrap()).is_err());
        value["runtime_model"]["preferred_order"] = serde_json::json!(["ja"]);
        value["runtime_model"]["languages"][1]["tag"] = serde_json::json!("ja");
        assert!(BehaviorProfile::parse_profile(&serde_json::to_vec(&value).unwrap()).is_err());
    }

    #[test]
    fn validates_runtime_resource_and_config_layout() {
        let mut value = minimal_profile();
        value["runtime_model"] = serde_json::json!({
            "languages": [{"tag": "ja", "label": "Japanese"}],
            "resource": {"default_subdir": "files", "locale_patch_subdir": "patch"},
            "config_files": ["config.dat"]
        });
        let profile = BehaviorProfile::parse_profile(&serde_json::to_vec(&value).unwrap()).unwrap();
        let model = profile.runtime_model.unwrap();
        assert_eq!(model.default_resource_subdir(), Some("files"));
        assert_eq!(model.locale_patch_subdir(), Some("patch"));
        assert_eq!(model.config_file_names(), ["config.dat"]);

        value["runtime_model"]["resource"]["default_subdir"] = serde_json::json!("a/b");
        assert!(BehaviorProfile::parse_profile(&serde_json::to_vec(&value).unwrap()).is_err());
        value["runtime_model"]["resource"]["default_subdir"] = serde_json::json!("files");
        value["runtime_model"]["config_files"] = serde_json::json!([""]);
        assert!(BehaviorProfile::parse_profile(&serde_json::to_vec(&value).unwrap()).is_err());
    }

    #[test]
    fn rejects_invalid_metadata_and_geometry() {
        let mut wrong_schema = minimal_profile();
        wrong_schema["schema"] = serde_json::json!("luca.oracle.profile.v0");
        assert!(BehaviorProfile::parse_profile(&serde_json::to_vec(&wrong_schema).unwrap()).is_err());

        let mut wrong_sha = minimal_profile();
        wrong_sha["exe_sha256"] = serde_json::json!("not-a-sha");
        assert!(BehaviorProfile::parse_profile(&serde_json::to_vec(&wrong_sha).unwrap()).is_err());

        let mut bad_scale = minimal_profile();
        bad_scale["date_card_model"]["background"]["scale"] = serde_json::json!(0.0);
        assert!(BehaviorProfile::parse_profile(&serde_json::to_vec(&bad_scale).unwrap()).is_err());

        let mut empty_option = minimal_profile();
        empty_option["prologue_dialog_model"] = serde_json::json!({
            "reference_width": 1920, "reference_height": 1080, "background_word": 1,
            "options": [{"word": 2, "rect": [0, 0, 0, 10], "result": 1}]
        });
        assert!(BehaviorProfile::parse_profile(&serde_json::to_vec(&empty_option).unwrap()).is_err());
    }
}
