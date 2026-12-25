//! Executable-keyed behavior profile models.
//!
//! Work-specific resource ids, layout transforms and date/glyph mappings are
//! data owned by the oracle profile, not by this crate. The core only knows the
//! generic schemas below and loads them from the profile named by
//! [`MODEL_PROFILE_ENV`].

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use crate::error::LucaError;

/// Environment variable naming an executable-keyed behavior profile JSON.
pub const MODEL_PROFILE_ENV: &str = "SHINKI_LUCA_MODEL_PROFILE";

/// Schema tag carried by executable-keyed behavior profiles.
pub const PROFILE_SCHEMA: &str = "luca.oracle.profile.v1";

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
    pub save_present_flag_var: Option<u16>,
    #[serde(default)]
    pub save_present_flag_value: i32,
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

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct BehaviorProfile {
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
    pub startup_model: Option<StartupModel>,
    #[serde(default)]
    pub runtime_model: Option<RuntimeModel>,
    #[serde(default)]
    pub message_window_model: Option<MessageWindowModel>,
    #[serde(default)]
    pub ui_layout_model: Option<UiLayoutModel>,
    #[serde(default)]
    pub script_model: Option<ScriptModel>,
    /// Remaining top-level sections (`audio_model`, `save_model`, `scene_model`,
    /// `vm_model`, `text_model`, `ui_model`, `title_model`, functions, hooks).
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl BehaviorProfile {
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
        if let Some(model) = &self.prologue_dialog_model {
            model.validate()?;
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
