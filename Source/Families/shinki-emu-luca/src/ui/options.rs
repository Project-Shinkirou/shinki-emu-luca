//! Settings/options screen presentation and interaction state.
//!
//! Tabs, background, control sheet, preview and check marker are discovered
//! from the configured UI entry names (the engine's `OPTIONS_*` / `CONFIG_*`
//! conventions). Geometry derives from the configured base resolution and the
//! discovered image aspect ratios; no work-specific coordinates are embedded.
//! The state machine edits a [`GlobalConfig`] copy; the session applies each
//! change immediately and keeps the original values for cancel.

use std::sync::Arc;

use crate::config::{GlobalConfig, MAX_SCALE, MIN_SCALE};
use crate::cz::Image;
use crate::exe::EngineProfile;
use crate::profile::ResourceIndex;
use crate::scene::canvas::Canvas;
use crate::text::render::FontFace;
use crate::ui::draw_image;

/// Alpha threshold used when classifying discovered option chrome.
const ALPHA_THRESHOLD: u8 = 16;

/// One settings page (tab) of the options screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionsPageKind {
    Display,
    Text,
    Audio,
    Window,
}

impl OptionsPageKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Display => "Display",
            Self::Text => "Text",
            Self::Audio => "Audio",
            Self::Window => "Window",
        }
    }
}

/// Fixed engine settings pages.
pub const OPTIONS_PAGES: [OptionsPageKind; 4] = [
    OptionsPageKind::Display,
    OptionsPageKind::Text,
    OptionsPageKind::Audio,
    OptionsPageKind::Window,
];

/// One configurable setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionsSetting {
    Language,
    ScreenScale,
    FontFamily,
    FontSize,
    RevealMicros,
    AutoWaitMicros,
    SkipIntervalMicros,
    SkipUnread,
    MasterVolume,
    BgmVolume,
    SeVolume,
    VoiceVolume,
    VoicePolicy,
    WindowAlpha,
    CursorAlpha,
    FadeMicros,
}

/// Control rendering/interaction kind for a setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionsControlKind {
    Slider,
    Cycle,
    Toggle,
}

impl OptionsSetting {
    pub fn page(self) -> OptionsPageKind {
        match self {
            Self::Language | Self::ScreenScale | Self::FontFamily | Self::FontSize => {
                OptionsPageKind::Display
            }
            Self::RevealMicros
            | Self::AutoWaitMicros
            | Self::SkipIntervalMicros
            | Self::SkipUnread => OptionsPageKind::Text,
            Self::MasterVolume
            | Self::BgmVolume
            | Self::SeVolume
            | Self::VoiceVolume
            | Self::VoicePolicy => OptionsPageKind::Audio,
            Self::WindowAlpha | Self::CursorAlpha | Self::FadeMicros => OptionsPageKind::Window,
        }
    }

    pub fn kind(self) -> OptionsControlKind {
        match self {
            Self::Language | Self::FontFamily | Self::VoicePolicy => OptionsControlKind::Cycle,
            Self::SkipUnread => OptionsControlKind::Toggle,
            _ => OptionsControlKind::Slider,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Language => "language",
            Self::ScreenScale => "screen.scale",
            Self::FontFamily => "font_family",
            Self::FontSize => "text.font_size",
            Self::RevealMicros => "text.reveal_micros",
            Self::AutoWaitMicros => "reading.auto_wait_micros",
            Self::SkipIntervalMicros => "reading.skip_interval_micros",
            Self::SkipUnread => "reading.skip_unread",
            Self::MasterVolume => "audio.master",
            Self::BgmVolume => "audio.bgm",
            Self::SeVolume => "audio.se",
            Self::VoiceVolume => "audio.voice",
            Self::VoicePolicy => "audio.voice_policy",
            Self::WindowAlpha => "message.window_alpha",
            Self::CursorAlpha => "message.cursor_alpha",
            Self::FadeMicros => "message.fade_micros",
        }
    }

    pub fn page_settings(page: OptionsPageKind) -> &'static [OptionsSetting] {
        match page {
            OptionsPageKind::Display => &[
                Self::Language,
                Self::ScreenScale,
                Self::FontFamily,
                Self::FontSize,
            ],
            OptionsPageKind::Text => &[
                Self::RevealMicros,
                Self::AutoWaitMicros,
                Self::SkipIntervalMicros,
                Self::SkipUnread,
            ],
            OptionsPageKind::Audio => &[
                Self::MasterVolume,
                Self::BgmVolume,
                Self::SeVolume,
                Self::VoiceVolume,
                Self::VoicePolicy,
            ],
            OptionsPageKind::Window => {
                &[Self::WindowAlpha, Self::CursorAlpha, Self::FadeMicros]
            }
        }
    }

    pub fn value_text(self, config: &GlobalConfig) -> String {
        match self {
            Self::Language => config.language.clone(),
            Self::ScreenScale => format!("{:.2}", config.screen.scale),
            Self::FontFamily => config
                .font_family
                .clone()
                .unwrap_or_else(|| "default".to_string()),
            Self::FontSize => config
                .text
                .font_size
                .map(|size| size.to_string())
                .unwrap_or_else(|| "auto".to_string()),
            Self::RevealMicros => config.text.reveal_micros.to_string(),
            Self::AutoWaitMicros => config.reading.auto_wait_micros.to_string(),
            Self::SkipIntervalMicros => config.reading.skip_interval_micros.to_string(),
            Self::SkipUnread => config.reading.skip_unread.to_string(),
            Self::MasterVolume => config.audio.master.to_string(),
            Self::BgmVolume => config.audio.bgm.to_string(),
            Self::SeVolume => config.audio.se.to_string(),
            Self::VoiceVolume => config.audio.voice.to_string(),
            Self::VoicePolicy => match config.audio.voice_policy {
                crate::audio::mixer::VoiceInterrupt::Interrupt => "interrupt".to_string(),
                crate::audio::mixer::VoiceInterrupt::Ignore => "ignore".to_string(),
                crate::audio::mixer::VoiceInterrupt::Mix => "mix".to_string(),
            },
            Self::WindowAlpha => format!("{:.2}", config.message.window_alpha),
            Self::CursorAlpha => format!("{:.2}", config.message.cursor_alpha),
            Self::FadeMicros => config.message.fade_micros.to_string(),
        }
    }

    pub fn adjust(self, config: &mut GlobalConfig, direction: i8) -> bool {
        let up = direction >= 0;
        match self {
            Self::Language => {
                let options = ["default", "en", "ja", "zh"];
                let current = config.language.clone();
                let mut index = options
                    .iter()
                    .position(|value| *value == current.as_str())
                    .unwrap_or(options.len());
                if up {
                    index = (index + 1) % (options.len() + 1);
                } else {
                    index = if index == 0 {
                        options.len()
                    } else {
                        (index + options.len() - 1) % (options.len() + 1)
                    };
                }
                let next = if index < options.len() {
                    options[index].to_string()
                } else {
                    "default".to_string()
                };
                if next == config.language {
                    return false;
                }
                config.language = next;
                true
            }
            Self::ScreenScale => {
                let steps = [0.5f32, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0];
                let current = config.screen.scale.clamp(MIN_SCALE, MAX_SCALE);
                let next = if up {
                    steps
                        .iter()
                        .copied()
                        .find(|value| *value > current + 0.001)
                        .unwrap_or(MAX_SCALE)
                } else {
                    steps
                        .iter()
                        .rev()
                        .copied()
                        .find(|value| *value < current - 0.001)
                        .unwrap_or(MIN_SCALE)
                };
                if (next - config.screen.scale).abs() < 0.0001 {
                    return false;
                }
                config.screen.scale = next;
                true
            }
            Self::FontFamily => {
                let options: [Option<&str>; 4] =
                    [None, Some("GOTHIC"), Some("MINCHO"), Some("SANS")];
                let current = config.font_family.as_deref();
                let mut index = options
                    .iter()
                    .position(|value| *value == current)
                    .unwrap_or(options.len());
                if up {
                    index = (index + 1) % (options.len() + 1);
                } else {
                    index = if index == 0 {
                        options.len()
                    } else {
                        (index + options.len() - 1) % (options.len() + 1)
                    };
                }
                let next = if index < options.len() {
                    options[index]
                } else {
                    None
                };
                if next == config.font_family.as_deref() {
                    return false;
                }
                config.font_family = next.map(str::to_string);
                true
            }
            Self::FontSize => {
                let current = i32::from(config.text.font_size.unwrap_or(0));
                let next = if up {
                    (current + 2).min(72)
                } else {
                    (current - 2).max(8)
                };
                let next = if current == 0 && !up {
                    0
                } else if current == 0 {
                    8
                } else {
                    next
                };
                if next <= 0 {
                    if config.text.font_size.is_none() {
                        return false;
                    }
                    config.text.font_size = None;
                    return true;
                }
                let next = u16::try_from(next).unwrap_or(72);
                if config.text.font_size == Some(next) {
                    return false;
                }
                config.text.font_size = Some(next);
                true
            }
            Self::RevealMicros => adjust_u64(&mut config.text.reveal_micros, 0, 10_000_000, 2_000, up),
            Self::AutoWaitMicros => adjust_u64(
                &mut config.reading.auto_wait_micros,
                0,
                10_000_000,
                50_000,
                up,
            ),
            Self::SkipIntervalMicros => adjust_u64(
                &mut config.reading.skip_interval_micros,
                0,
                10_000_000,
                1_000,
                up,
            ),
            Self::SkipUnread => {
                config.reading.skip_unread = !config.reading.skip_unread;
                true
            }
            Self::MasterVolume => adjust_u8(&mut config.audio.master, 0, 100, 5, up),
            Self::BgmVolume => adjust_u8(&mut config.audio.bgm, 0, 100, 5, up),
            Self::SeVolume => adjust_u8(&mut config.audio.se, 0, 100, 5, up),
            Self::VoiceVolume => adjust_u8(&mut config.audio.voice, 0, 100, 5, up),
            Self::VoicePolicy => {
                use crate::audio::mixer::VoiceInterrupt;
                let order = [
                    VoiceInterrupt::Interrupt,
                    VoiceInterrupt::Ignore,
                    VoiceInterrupt::Mix,
                ];
                let index = order
                    .iter()
                    .position(|value| *value == config.audio.voice_policy)
                    .unwrap_or(0);
                let next = if up {
                    order[(index + 1) % order.len()]
                } else {
                    order[(index + order.len() - 1) % order.len()]
                };
                if next == config.audio.voice_policy {
                    return false;
                }
                config.audio.voice_policy = next;
                true
            }
            Self::WindowAlpha => adjust_f32(&mut config.message.window_alpha, 0.0, 1.0, 0.05, up),
            Self::CursorAlpha => adjust_f32(&mut config.message.cursor_alpha, 0.0, 1.0, 0.05, up),
            Self::FadeMicros => adjust_u64(
                &mut config.message.fade_micros,
                0,
                10_000_000,
                50_000,
                up,
            ),
        }
    }
}

fn adjust_u64(value: &mut u64, min: u64, max: u64, step: u64, up: bool) -> bool {
    let next = if up {
        value.saturating_add(step).min(max)
    } else {
        value.saturating_sub(step).max(min)
    };
    if next == *value {
        return false;
    }
    *value = next;
    true
}

fn adjust_u8(value: &mut u8, min: u8, max: u8, step: u8, up: bool) -> bool {
    let next = if up {
        value.saturating_add(step).min(max)
    } else {
        value.saturating_sub(step).max(min)
    };
    if next == *value {
        return false;
    }
    *value = next;
    true
}

fn adjust_f32(value: &mut f32, min: f32, max: f32, step: f32, up: bool) -> bool {
    let next = if up {
        (*value + step).min(max)
    } else {
        (*value - step).max(min)
    };
    let rounded = (next * 100.0).round() / 100.0;
    if (rounded - *value).abs() < 0.0001 {
        return false;
    }
    *value = rounded;
    true
}

/// Input actions accepted by the options state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionsAction {
    Up,
    Down,
    Left,
    Right,
    Confirm,
    Cancel,
    PageNext,
    PagePrev,
}

/// Result of one interaction, telling the session whether live state changed
/// or the screen closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionsOutcome {
    Unchanged,
    Changed,
    Applied,
    Cancelled,
}

/// Working/editing state of the options screen.
#[derive(Clone, Debug, PartialEq)]
pub struct OptionsState {
    pub original: GlobalConfig,
    pub defaults: GlobalConfig,
    pub working: GlobalConfig,
    pub page: usize,
    pub focus: usize,
    pub open: bool,
    pub dirty: bool,
    pub adjustments: usize,
    pub applied: usize,
    pub cancelled: usize,
    pub defaults_restored: usize,
}

impl OptionsState {
    pub fn new(original: GlobalConfig, defaults: GlobalConfig) -> Self {
        Self {
            working: original.clone(),
            original,
            defaults,
            page: 0,
            focus: 0,
            open: true,
            dirty: false,
            adjustments: 0,
            applied: 0,
            cancelled: 0,
            defaults_restored: 0,
        }
    }

    pub fn page_kind(&self) -> OptionsPageKind {
        OPTIONS_PAGES
            .get(self.page)
            .copied()
            .unwrap_or(OptionsPageKind::Display)
    }

    pub fn settings(&self) -> &'static [OptionsSetting] {
        OptionsSetting::page_settings(self.page_kind())
    }

    /// Rows are the page's settings followed by OK, Cancel and Defaults.
    pub fn focus_count(&self) -> usize {
        self.settings().len() + 3
    }

    pub fn action_label(&self, index: usize) -> &'static str {
        match index {
            0 => "OK",
            1 => "Cancel",
            _ => "Defaults",
        }
    }

    pub fn focused_setting(&self) -> Option<OptionsSetting> {
        self.settings().get(self.focus).copied()
    }

    fn adjust_focus(&mut self, direction: i8) -> OptionsOutcome {
        let Some(setting) = self.focused_setting() else {
            return OptionsOutcome::Unchanged;
        };
        if !setting.adjust(&mut self.working, direction) {
            return OptionsOutcome::Unchanged;
        }
        self.adjustments = self.adjustments.saturating_add(1);
        self.dirty = self.working != self.original;
        OptionsOutcome::Changed
    }

    fn activate_row(&mut self, row: usize) -> OptionsOutcome {
        let setting_count = self.settings().len();
        if row < setting_count {
            self.focus = row;
            let Some(setting) = self.focused_setting() else {
                return OptionsOutcome::Unchanged;
            };
            let changed = match setting.kind() {
                OptionsControlKind::Slider | OptionsControlKind::Cycle | OptionsControlKind::Toggle => {
                    setting.adjust(&mut self.working, 1)
                }
            };
            if changed {
                self.adjustments = self.adjustments.saturating_add(1);
                self.dirty = self.working != self.original;
                OptionsOutcome::Changed
            } else {
                OptionsOutcome::Unchanged
            }
        } else if row == setting_count {
            self.applied = self.applied.saturating_add(1);
            self.open = false;
            OptionsOutcome::Applied
        } else if row == setting_count + 1 {
            self.working = self.original.clone();
            self.dirty = false;
            self.cancelled = self.cancelled.saturating_add(1);
            self.open = false;
            OptionsOutcome::Cancelled
        } else {
            let before = self.working.clone();
            self.working = self.defaults.clone();
            self.dirty = self.working != self.original;
            self.defaults_restored = self.defaults_restored.saturating_add(1);
            if self.working == before {
                OptionsOutcome::Unchanged
            } else {
                OptionsOutcome::Changed
            }
        }
    }

    /// Apply one navigation/adjust action.
    pub fn handle(&mut self, action: OptionsAction) -> OptionsOutcome {
        if !self.open {
            return OptionsOutcome::Unchanged;
        }
        let rows = self.focus_count();
        match action {
            OptionsAction::Up => {
                self.focus = if self.focus == 0 {
                    rows.saturating_sub(1)
                } else {
                    self.focus - 1
                };
                OptionsOutcome::Unchanged
            }
            OptionsAction::Down => {
                self.focus = (self.focus + 1) % rows.max(1);
                OptionsOutcome::Unchanged
            }
            OptionsAction::Left => self.adjust_focus(-1),
            OptionsAction::Right => self.adjust_focus(1),
            OptionsAction::Confirm => {
                let row = self.focus;
                self.activate_row(row)
            }
            OptionsAction::Cancel => {
                self.working = self.original.clone();
                self.dirty = false;
                self.cancelled = self.cancelled.saturating_add(1);
                self.open = false;
                OptionsOutcome::Cancelled
            }
            OptionsAction::PageNext => {
                self.page = (self.page + 1) % OPTIONS_PAGES.len();
                self.focus = 0;
                OptionsOutcome::Unchanged
            }
            OptionsAction::PagePrev => {
                self.page = if self.page == 0 {
                    OPTIONS_PAGES.len() - 1
                } else {
                    self.page - 1
                };
                self.focus = 0;
                OptionsOutcome::Unchanged
            }
        }
    }

    pub fn handle_key(&mut self, key: &str) -> OptionsOutcome {
        let action = match key {
            "ArrowUp" | "KeyW" => Some(OptionsAction::Up),
            "ArrowDown" | "KeyS" => Some(OptionsAction::Down),
            "ArrowLeft" | "KeyA" => Some(OptionsAction::Left),
            "ArrowRight" | "KeyD" => Some(OptionsAction::Right),
            "Enter" | "NumpadEnter" | "Space" | "KeyZ" => Some(OptionsAction::Confirm),
            "Escape" | "Backspace" => Some(OptionsAction::Cancel),
            "Tab" | "PageDown" => Some(OptionsAction::PageNext),
            "PageUp" => Some(OptionsAction::PagePrev),
            _ => None,
        };
        match action {
            Some(action) => self.handle(action),
            None => OptionsOutcome::Unchanged,
        }
    }

    /// Pointer click in base-resolution coordinates.
    pub fn handle_pointer(&mut self, x: u32, y: u32, layout: &OptionsLayout) -> OptionsOutcome {
        if !self.open {
            return OptionsOutcome::Unchanged;
        }
        let fx = f64::from(x);
        let fy = f64::from(y);
        if let Some(tab) = layout.hit_tab(fx, fy) {
            self.page = tab;
            self.focus = 0;
            return OptionsOutcome::Unchanged;
        }
        if let Some(row) = layout.hit_row(fx, fy) {
            if row < self.settings().len() {
                if let Some(value_rect) = layout.values.get(row)
                    && value_rect.contains(fx, fy)
                {
                    self.focus = row;
                    let center = value_rect.center();
                    let direction = if i32::try_from(x).unwrap_or(i32::MAX) >= center.0 {
                        1
                    } else {
                        -1
                    };
                    return self.adjust_focus(direction);
                }
                self.focus = row;
                return OptionsOutcome::Unchanged;
            }
            return self.activate_row(row);
        }
        if let Some(action) = layout.hit_action(fx, fy) {
            let base = self.settings().len();
            return self.activate_row(base + action);
        }
        OptionsOutcome::Unchanged
    }
}

/// Diagnostics describing discovered option chrome.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OptionsDiagnostics {
    pub family: &'static str,
    pub background: bool,
    pub tab_sheets: usize,
    pub parts: bool,
    pub preview: bool,
    pub check: bool,
    pub profile_templates: usize,
    pub missing: bool,
    pub fallback: bool,
}

/// Discovered option screen assets.
#[derive(Clone)]
pub struct OptionsPlan {
    background: Option<Arc<Image>>,
    tab_sheets: Vec<Arc<Image>>,
    parts: Option<Arc<Image>>,
    preview: Option<Arc<Image>>,
    check: Option<Arc<Image>>,
    pub diagnostics: OptionsDiagnostics,
}

/// Axis-aligned rectangle in base-resolution coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OptionsRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl OptionsRect {
    pub fn contains(&self, x: f64, y: f64) -> bool {
        if !x.is_finite() || !y.is_finite() {
            return false;
        }
        let x0 = f64::from(self.x);
        let y0 = f64::from(self.y);
        x >= x0 && y >= y0 && x < x0 + f64::from(self.width) && y < y0 + f64::from(self.height)
    }

    pub fn center(&self) -> (i32, i32) {
        (
            self.x + i32::try_from(self.width / 2).unwrap_or(i32::MAX),
            self.y + i32::try_from(self.height / 2).unwrap_or(i32::MAX),
        )
    }
}

/// Geometry of the current options page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OptionsLayout {
    pub page: usize,
    pub tabs: Vec<OptionsRect>,
    pub rows: Vec<OptionsRect>,
    pub values: Vec<OptionsRect>,
    pub actions: Vec<OptionsRect>,
    pub preview: OptionsRect,
    pub band_height: u32,
}

impl OptionsLayout {
    pub fn hit_tab(&self, x: f64, y: f64) -> Option<usize> {
        self.tabs.iter().position(|rect| rect.contains(x, y))
    }

    pub fn hit_row(&self, x: f64, y: f64) -> Option<usize> {
        self.rows.iter().position(|rect| rect.contains(x, y))
    }

    pub fn hit_action(&self, x: f64, y: f64) -> Option<usize> {
        self.actions.iter().position(|rect| rect.contains(x, y))
    }
}

impl OptionsPlan {
    pub fn empty() -> Self {
        Self {
            background: None,
            tab_sheets: Vec::new(),
            parts: None,
            preview: None,
            check: None,
            diagnostics: OptionsDiagnostics {
                family: "none",
                missing: true,
                fallback: true,
                ..OptionsDiagnostics::default()
            },
        }
    }

    pub fn has_background(&self) -> bool {
        self.background.is_some()
    }

    fn image_size(image: &Option<Arc<Image>>) -> (u32, u32) {
        image
            .as_ref()
            .map_or((0, 0), |image| (image.width, image.height))
    }

    /// Lay out tabs, rows, action buttons and the preview for a page.
    pub fn layout(
        &self,
        config: &GlobalConfig,
        page: usize,
        item_count: usize,
    ) -> OptionsLayout {
        let base_width = config.screen.base_width.max(1);
        let base_height = config.screen.base_height.max(1);
        let margin = (base_width / 32).max(1);
        let band_height = self
            .tab_sheets
            .first()
            .map(|sheet| {
                let ratio = (u64::from(sheet.height) * u64::from(base_width))
                    / u64::from(sheet.width.max(1));
                u32::try_from(ratio)
                    .unwrap_or(base_height / 12)
                    .min(base_height / 6)
                    .max(1)
            })
            .unwrap_or_else(|| (base_height / 12).max(1));
        let pages = u32::try_from(OPTIONS_PAGES.len()).unwrap_or(1).max(1);
        let mut tabs = Vec::with_capacity(OPTIONS_PAGES.len());
        for index in 0..pages {
            let x = (base_width * index) / pages;
            let next = (base_width * (index + 1)) / pages;
            tabs.push(OptionsRect {
                x: i32::try_from(x).unwrap_or(i32::MAX),
                y: 0,
                width: next.saturating_sub(x),
                height: band_height,
            });
        }
        let content_top = margin.saturating_add(band_height).saturating_add(margin);
        let action_height = (base_height / 16).max(1);
        let actions_y = base_height
            .saturating_sub(margin.saturating_add(action_height));
        let count = u32::try_from(item_count.max(1)).unwrap_or(u32::MAX);
        let available = actions_y
            .saturating_sub(content_top)
            .saturating_sub(margin);
        let gap = (margin / 2).max(1);
        let row_height = (available / count.max(1))
            .saturating_sub(gap)
            .min((base_height / 14).max(1))
            .max(1);
        let row_width = base_width
            .saturating_sub(margin.saturating_mul(2))
            .max(1);
        let value_x = margin
            .saturating_mul(2)
            .saturating_add(base_width.saturating_mul(3) / 10);
        let value_width = (base_width.saturating_mul(3) / 10).max(1);
        let mut rows = Vec::with_capacity(item_count);
        let mut values = Vec::with_capacity(item_count);
        for index in 0..item_count {
            let offset = u32::try_from(index).unwrap_or(u32::MAX);
            let y = content_top
                .saturating_add(
                    row_height
                        .saturating_add(gap)
                        .saturating_mul(offset),
                );
            rows.push(OptionsRect {
                x: i32::try_from(margin).unwrap_or(i32::MAX),
                y: i32::try_from(y).unwrap_or(i32::MAX),
                width: row_width,
                height: row_height,
            });
            values.push(OptionsRect {
                x: i32::try_from(value_x.max(margin.saturating_mul(2))).unwrap_or(i32::MAX),
                y: i32::try_from(y).unwrap_or(i32::MAX),
                width: value_width.min(row_width.saturating_sub(value_x.saturating_sub(margin))),
                height: row_height,
            });
        }
        let action_width = (base_width / 8).max(1);
        let actions_gap = gap;
        let actions_total = action_width
            .saturating_mul(3)
            .saturating_add(actions_gap.saturating_mul(2));
        let actions_x = base_width
            .saturating_sub(margin.saturating_add(actions_total));
        let mut actions = Vec::with_capacity(3);
        for index in 0..3u32 {
            let x = actions_x
                .saturating_add(action_width.saturating_add(actions_gap).saturating_mul(index));
            actions.push(OptionsRect {
                x: i32::try_from(x).unwrap_or(i32::MAX),
                y: i32::try_from(actions_y).unwrap_or(i32::MAX),
                width: action_width,
                height: action_height,
            });
        }
        let preview = if let Some(image) = &self.preview {
            let width = base_width.saturating_mul(30) / 100;
            let width = width.max(1);
            let height = u32::try_from(
                (u64::from(image.height) * u64::from(width))
                    / u64::from(image.width.max(1)),
            )
            .unwrap_or(0)
            .min(available.max(1));
            OptionsRect {
                x: i32::try_from(base_width.saturating_sub(margin.saturating_add(width)))
                    .unwrap_or(i32::MAX),
                y: i32::try_from(content_top).unwrap_or(i32::MAX),
                width,
                height,
            }
        } else {
            OptionsRect {
                x: i32::try_from(base_width).unwrap_or(i32::MAX),
                y: i32::try_from(content_top).unwrap_or(i32::MAX),
                width: 0,
                height: 0,
            }
        };
        OptionsLayout {
            page,
            tabs,
            rows,
            values,
            actions,
            preview,
            band_height,
        }
    }

    /// Paint the options screen for the current state.
    pub fn draw(
        &self,
        canvas: &mut Canvas,
        layout: &OptionsLayout,
        state: &OptionsState,
        font: Option<&FontFace>,
    ) {
        if let Some(background) = &self.background {
            draw_image(
                canvas,
                background,
                0,
                0,
                background.width,
                background.height,
                0,
                0,
                canvas.width,
                canvas.height,
                1.0,
            );
        } else {
            canvas.fill_rect(0, 0, canvas.width, canvas.height, [12, 16, 24, 255]);
        }
        if let Some(first) = self.tab_sheets.first() {
            draw_image(
                canvas,
                first,
                0,
                0,
                first.width,
                first.height,
                0,
                0,
                canvas.width,
                layout.band_height,
                1.0,
            );
            if let Some(second) = self.tab_sheets.get(1) {
                let pages = u32::try_from(OPTIONS_PAGES.len()).unwrap_or(1).max(1);
                let active = u32::try_from(state.page).unwrap_or(0).min(pages - 1);
                let src_x = (second.width * active) / pages;
                let src_w = (second.width / pages).max(1);
                if let Some(rect) = layout.tabs.get(state.page) {
                    draw_image(
                        canvas,
                        second,
                        src_x,
                        0,
                        src_w,
                        second.height,
                        rect.x,
                        rect.y,
                        rect.width,
                        rect.height,
                        1.0,
                    );
                }
            } else if let Some(rect) = layout.tabs.get(state.page) {
                canvas.fill_rect(rect.x, rect.y, rect.width, rect.height, [255, 255, 255, 36]);
            }
        }
        if let Some(rect) = layout.tabs.get(state.page) {
            canvas.fill_rect(rect.x, rect.y, rect.width, rect.height, [90, 170, 255, 28]);
        }
        if let Some(preview) = &self.preview
            && layout.preview.width > 0
            && layout.preview.height > 0
        {
            draw_image(
                canvas,
                preview,
                0,
                0,
                preview.width,
                preview.height,
                layout.preview.x,
                layout.preview.y,
                layout.preview.width,
                layout.preview.height,
                1.0,
            );
        }
        if let Some(parts) = &self.parts {
            let margin = (canvas.width / 32).max(1);
            let width = (canvas.width / 6).max(1).min(parts.width * 2);
            let height = u32::try_from(
                (u64::from(parts.height) * u64::from(width)) / u64::from(parts.width.max(1)),
            )
            .unwrap_or(1)
            .max(1);
            let y = canvas.height.saturating_sub(height.saturating_add(margin));
            draw_image(
                canvas,
                parts,
                0,
                0,
                parts.width,
                parts.height,
                i32::try_from(margin).unwrap_or(i32::MAX),
                i32::try_from(y).unwrap_or(i32::MAX),
                width,
                height,
                1.0,
            );
        }
        let check_size = layout
            .rows
            .first()
            .map_or(16, |row| row.height.max(8));
        let check_width = self.check.as_ref().map_or(0, |check| {
            check_size.saturating_mul(check.width.max(1)) / check.height.max(1).max(1)
        });
        if let Some(check) = &self.check {
            for (index, row) in layout.rows.iter().enumerate() {
                let y = row.y
                    + (i32::try_from(row.height.saturating_sub(check_size)).unwrap_or(0) / 2).max(0);
                draw_image(
                    canvas,
                    check,
                    0,
                    0,
                    check.width,
                    check.height,
                    row.x + 4,
                    y,
                    check_width,
                    check_size,
                    if index == state.focus { 1.0 } else { 0.65 },
                );
            }
        }
        let base = state.settings().len();
        for (index, row) in layout.rows.iter().enumerate() {
            if index == state.focus {
                canvas.fill_rect(row.x, row.y, row.width, row.height, [255, 255, 255, 32]);
            }
            if let Some(setting) = state.settings().get(index) {
                let color = if index == state.focus {
                    [255, 240, 180]
                } else {
                    [232, 236, 244]
                };
                let label_offset = if self.check.is_some() {
                    check_width.saturating_add(12)
                } else {
                    row.height.saturating_add(8)
                };
                let x = row.x + i32::try_from(label_offset).unwrap_or(0);
                let y = row.y + i32::try_from(row.height / 4).unwrap_or(0);
                if let Some(font) = font {
                    font.draw_text(canvas, setting.label(), x, y, color, 1.0);
                    if let Some(value) = layout.values.get(index) {
                        let value_text = setting.value_text(&state.working);
                        font.draw_text(
                            canvas,
                            &value_text,
                            value.x + 4,
                            y,
                            [180, 220, 255],
                            1.0,
                        );
                    }
                }
                if setting.kind() == OptionsControlKind::Slider
                    && let Some(value) = layout.values.get(index)
                {
                    canvas.fill_rect(value.x, value.y, value.width, value.height, [20, 30, 48, 120]);
                }
            }
        }
        if let Some(font) = font {
            for (index, rect) in layout.actions.iter().enumerate() {
                if base + index == state.focus {
                    canvas.fill_rect(rect.x, rect.y, rect.width, rect.height, [255, 255, 255, 36]);
                }
                let label = state.action_label(index);
                font.draw_text(
                    canvas,
                    label,
                    rect.x + 6,
                    rect.y + i32::try_from(rect.height / 4).unwrap_or(0),
                    [232, 236, 244],
                    1.0,
                );
            }
        }
    }

    /// Deterministic summary compared against recorded baselines.
    pub fn summary(&self, config: &GlobalConfig) -> String {
        let (bg_w, bg_h) = Self::image_size(&self.background);
        let (parts_w, parts_h) = Self::image_size(&self.parts);
        let (preview_w, preview_h) = Self::image_size(&self.preview);
        let (check_w, check_h) = Self::image_size(&self.check);
        let layout = self.layout(config, 0, OptionsSetting::page_settings(OPTIONS_PAGES[0]).len());
        let geometry = format!(
            "{:?}|{:?}|{:?}|{:?}|{}",
            layout.tabs, layout.rows, layout.values, layout.actions, layout.band_height
        );
        let layout_hash = crate::save::native::fnv1a64(geometry.as_bytes());
        let total_items: usize = OPTIONS_PAGES
            .iter()
            .map(|page| OptionsSetting::page_settings(*page).len())
            .sum();
        format!(
            "family={} background={bg_w}x{bg_h} tabs={} parts={parts_w}x{parts_h} preview={preview_w}x{preview_h} check={check_w}x{check_h} profile_templates={} pages={} items={total_items} missing={} fallback={} layout_hash={layout_hash:016x}",
            self.diagnostics.family,
            self.diagnostics.tab_sheets,
            self.diagnostics.profile_templates,
            OPTIONS_PAGES.len(),
            self.diagnostics.missing,
            self.diagnostics.fallback,
        )
    }
}

/// Discover option screen chrome from the configured UI entries.
pub fn discover_with_names(
    index: &ResourceIndex,
    names: &[String],
    config: &GlobalConfig,
    profile: Option<&EngineProfile>,
) -> OptionsPlan {
    let base_width = config.screen.base_width.max(1);
    let mut names_sorted: Vec<String> = names.to_vec();
    names_sorted.sort();

    let mut options_roles = RoleSet::default();
    let mut config_roles = RoleSet::default();
    for name in &names_sorted {
        let base = base_lower(name);
        if base.contains("button") {
            continue;
        }
        if base.starts_with("check_") || base.contains("_check_") || base == "check" {
            if let Ok(image) = index.image(name) {
                options_roles.offer_check(&base, base_width, image.clone());
                config_roles.offer_check(&base, base_width, image);
            }
            continue;
        }
        let family = if base.contains("option") {
            Family::Options
        } else if base.contains("config") {
            Family::Config
        } else {
            continue;
        };
        let role = role_of(&base);
        let Some(role) = role else {
            continue;
        };
        if !matches!(role, Role::Background | Role::Tabs | Role::Parts | Role::Preview) {
            continue;
        }
        if !index.image_size(name).is_some_and(|(w, h)| w > 0 && h > 0) {
            continue;
        }
        let Ok(image) = index.image(name) else {
            continue;
        };
        let target = match family {
            Family::Options => &mut options_roles,
            Family::Config => &mut config_roles,
        };
        target.offer(role, &base, base_width, image);
    }
    let template_token_options = ["OPTIONS"];
    let template_token_config = ["CONFIG"];
    let options_templates = count_templates(profile, &template_token_options);
    let config_templates = count_templates(profile, &template_token_config);
    let options_score = options_roles.score()
        + i32::try_from(options_templates)
            .unwrap_or(i32::MAX)
            .saturating_mul(4);
    let config_score = config_roles.score()
        + i32::try_from(config_templates)
            .unwrap_or(i32::MAX)
            .saturating_mul(4);
    let (family, roles, templates) = if options_score >= config_score && options_score > 0 {
        ("options", options_roles, options_templates)
    } else if config_score > 0 {
        ("config", config_roles, config_templates)
    } else {
        ("none", RoleSet::default(), 0)
    };
    let RoleSet {
        background,
        tabs,
        parts,
        preview,
        check,
        ..
    } = roles;
    let tab_sheets: Vec<Arc<Image>> = tabs.into_iter().map(|(_, image, _)| image).collect();
    let missing = background.is_none() && tab_sheets.is_empty() && parts.is_none();
    let diagnostics = OptionsDiagnostics {
        family,
        background: background.is_some(),
        tab_sheets: tab_sheets.len(),
        parts: parts.is_some(),
        preview: preview.is_some(),
        check: check.is_some(),
        profile_templates: templates,
        missing,
        fallback: missing,
    };
    OptionsPlan {
        background,
        tab_sheets,
        parts,
        preview,
        check,
        diagnostics,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    Options,
    Config,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Background,
    Tabs,
    Parts,
    Preview,
    Check,
}

fn role_of(base: &str) -> Option<Role> {
    if base.contains("pict_preview")
        || base.contains("pv_bg")
        || base.contains("pv_win")
        || (base.contains("preview") && !base.contains("tab"))
    {
        Some(Role::Preview)
    } else if base.contains("parts") {
        Some(Role::Parts)
    } else if base.contains("tab") {
        Some(Role::Tabs)
    } else if base.contains("check") {
        Some(Role::Check)
    } else if base.contains("bg")
        && !base.contains("pv")
        && !base.contains("preview")
        && !base.contains("switch")
        && !base.contains("win")
    {
        Some(Role::Background)
    } else {
        None
    }
}

fn base_lower(name: &str) -> String {
    name.rsplit('/')
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase()
}

fn width_score(base: &str, base_width: u32) -> i32 {
    let Some(token) = base.rsplit('_').next() else {
        return 1;
    };
    match token.parse::<u32>() {
        Ok(width) if width == base_width => 3,
        Ok(_) => 0,
        Err(_) => 1,
    }
}

fn language_penalty(base: &str) -> i32 {
    match base.rsplit('_').next() {
        Some("en" | "zc" | "cn" | "ja") => -2,
        _ => 0,
    }
}

fn role_priority(base: &str, role: Role) -> i32 {
    match role {
        Role::Background => {
            if base.ends_with("bg2") || base.ends_with("_bg2") {
                -1
            } else {
                0
            }
        }
        Role::Preview => {
            if base.contains("pict_preview") || base.contains("preview") {
                4
            } else if base.contains("pv_win") {
                3
            } else {
                2
            }
        }
        Role::Tabs => i32::from(base.contains("tab")),
        _ => 0,
    }
}

fn rank(base: &str, base_width: u32, role: Role) -> i32 {
    width_score(base, base_width) + language_penalty(base) + role_priority(base, role)
}

#[derive(Default)]
struct RoleSet {
    background: Option<Arc<Image>>,
    background_rank: Option<(i32, String)>,
    tabs: Vec<(String, Arc<Image>, i32)>,
    parts: Option<Arc<Image>>,
    parts_rank: Option<(i32, String)>,
    preview: Option<Arc<Image>>,
    preview_rank: Option<(i32, String)>,
    check: Option<Arc<Image>>,
    check_rank: Option<(i32, String)>,
}

impl RoleSet {
    fn prefer(rank: i32, base: &str, current: &Option<(i32, String)>) -> bool {
        match current {
            None => true,
            Some((current_rank, current_base)) => {
                rank > *current_rank || (rank == *current_rank && base < current_base.as_str())
            }
        }
    }

    fn offer(&mut self, role: Role, base: &str, base_width: u32, image: Arc<Image>) {
        let score = rank(base, base_width, role);
        match role {
            Role::Background => {
                if Self::prefer(score, base, &self.background_rank) {
                    self.background_rank = Some((score, base.to_string()));
                    self.background = Some(image);
                }
            }
            Role::Parts => {
                if Self::prefer(score, base, &self.parts_rank) {
                    self.parts_rank = Some((score, base.to_string()));
                    self.parts = Some(image);
                }
            }
            Role::Preview => {
                if Self::prefer(score, base, &self.preview_rank) {
                    self.preview_rank = Some((score, base.to_string()));
                    self.preview = Some(image);
                }
            }
            Role::Check => {
                if Self::prefer(score, base, &self.check_rank) {
                    self.check_rank = Some((score, base.to_string()));
                    self.check = Some(image);
                }
            }
            Role::Tabs => {
                let stem = tab_stem(base);
                if let Some(existing) = self.tabs.iter_mut().find(|(name, _, _)| *name == stem) {
                    if score > existing.2 {
                        existing.1 = image;
                        existing.2 = score;
                    }
                } else {
                    self.tabs.push((stem, image, score));
                }
                self.tabs
                    .sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.2.cmp(&right.2)));
            }
        }
    }

    fn offer_check(&mut self, base: &str, base_width: u32, image: Arc<Image>) {
        let role = Role::Check;
        let score = rank(base, base_width, role);
        if Self::prefer(score, base, &self.check_rank) {
            self.check_rank = Some((score, base.to_string()));
            self.check = Some(image);
        }
    }

    fn score(&self) -> i32 {
        let mut total = 0;
        if self.background.is_some() {
            total += 3;
        }
        if !self.tabs.is_empty() {
            total += 2 + i32::try_from(self.tabs.len()).unwrap_or(0);
        }
        if self.parts.is_some() {
            total += 2;
        }
        if self.preview.is_some() {
            total += 1;
        }
        if self.check.is_some() {
            total += 1;
        }
        total
    }
}

fn tab_stem(base: &str) -> String {
    match base.rsplit_once('_') {
        Some((head, "en" | "zc" | "cn" | "ja")) => head.to_string(),
        _ => base.to_string(),
    }
}

fn count_templates(profile: Option<&EngineProfile>, tokens: &[&str]) -> usize {
    let Some(profile) = profile else {
        return 0;
    };
    let upper: Vec<String> = profile
        .templates()
        .iter()
        .map(|template| template.to_ascii_uppercase())
        .collect();
    upper
        .iter()
        .filter(|template| tokens.iter().any(|token| template.contains(token)))
        .count()
}

/// Alpha projection helper used by tests to validate band classification.
pub fn alpha_bands(image: &Image, rows: bool) -> Vec<(u32, u32)> {
    let (width, height) = (image.width as usize, image.height as usize);
    if width == 0 || height == 0 || image.pixels.len() < width * height * 4 {
        return Vec::new();
    }
    let mut counts = if rows {
        vec![0usize; height]
    } else {
        vec![0usize; width]
    };
    for y in 0..height {
        for x in 0..width {
            let alpha = image.pixels[(y * width + x) * 4 + 3];
            if alpha > ALPHA_THRESHOLD {
                if rows {
                    counts[y] += 1;
                } else {
                    counts[x] += 1;
                }
            }
        }
    }
    let mut bands = Vec::new();
    let mut start: Option<usize> = None;
    for (index, count) in counts.iter().enumerate() {
        if *count > 0 {
            if start.is_none() {
                start = Some(index);
            }
        } else if let Some(begin) = start.take() {
            bands.push((
                u32::try_from(begin).unwrap_or(u32::MAX),
                u32::try_from(index.saturating_sub(1)).unwrap_or(u32::MAX),
            ));
        }
    }
    if let Some(begin) = start {
        bands.push((
            u32::try_from(begin).unwrap_or(u32::MAX),
            u32::try_from(counts.len().saturating_sub(1)).unwrap_or(u32::MAX),
        ));
    }
    bands
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::config::DEFAULT_TEXT_REVEAL_MICROS;
    use crate::fixtures::{PakEntry, PakPlan, build_pak, cz0_pixels};
    use crate::scene::canvas::Canvas;

    fn temp_root(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "luca-options-{}-{}-{tag}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |value| value.as_nanos())
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temp root");
        path
    }

    fn solid(width: u16, height: u16, rgba: [u8; 4]) -> Vec<u8> {
        cz0_pixels(width, height, move |_, _| rgba)
    }

    fn package(root: &Path, entries: &[(&str, Vec<u8>)]) -> ResourceIndex {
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
        let image_dir = root.join("image");
        fs::create_dir_all(&image_dir).expect("image dir");
        fs::write(image_dir.join("PARTS.PAK"), bytes).expect("package");
        ResourceIndex::open(root).expect("index opens")
    }

    fn options_pack(root: &Path) -> ResourceIndex {
        package(
            root,
            &[
                ("options_bg", solid(640, 360, [1, 2, 3, 255])),
                ("options_tab", solid(640, 32, [4, 5, 6, 255])),
                ("options_tab2", solid(640, 32, [7, 8, 9, 255])),
                ("options_tab2_en", solid(640, 32, [7, 8, 9, 255])),
                ("OPTIONS_PARTS_640", solid(160, 64, [10, 11, 12, 255])),
                ("OPTIONS_PARTS_1280", solid(320, 128, [10, 11, 12, 255])),
                ("OPTIONS_PICT_PREVIEW_640", solid(320, 80, [13, 14, 15, 255])),
                ("CHECK_640", solid(16, 16, [16, 17, 18, 255])),
            ],
        )
    }

    fn config_pack(root: &Path) -> ResourceIndex {
        package(
            root,
            &[
                ("config_bg", solid(640, 360, [21, 22, 23, 255])),
                ("CONFIG_TAB1", solid(640, 40, [24, 25, 26, 255])),
                ("CONFIG_TAB2", solid(640, 40, [27, 28, 29, 255])),
                ("CONFIG_PARTS", solid(200, 80, [30, 31, 32, 255])),
                ("CONFIG_PV_WIN", solid(300, 70, [33, 34, 35, 255])),
                ("CHECK_640", solid(16, 16, [36, 37, 38, 255])),
            ],
        )
    }

    #[test]
    fn options_assets_layout_and_interaction_follow_configuration() {
        let root_a = temp_root("pack-a");
        let root_b = temp_root("pack-b");
        let index_a = options_pack(&root_a);
        let index_b = config_pack(&root_b);
        let config = GlobalConfig::with_frame(640, 360);
        let plan_a = discover_with_names(
            &index_a,
            &config.select_ui_names(&index_a),
            &config,
            None,
        );
        let plan_b = discover_with_names(
            &index_b,
            &config.select_ui_names(&index_b),
            &config,
            None,
        );
        assert_eq!(plan_a.diagnostics.family, "options");
        assert_eq!(plan_b.diagnostics.family, "config");
        assert!(plan_a.has_background() && plan_b.has_background());
        assert_eq!(plan_a.diagnostics.tab_sheets, 2);
        assert_eq!(plan_b.diagnostics.tab_sheets, 2);
        assert_eq!(plan_a.diagnostics.parts, plan_b.diagnostics.parts);
        let summary_a = plan_a.summary(&config);
        let summary_b = plan_b.summary(&config);
        assert_ne!(summary_a, summary_b, "different assets produce different summaries");
        assert_eq!(summary_a, plan_a.summary(&config), "summary is deterministic");
        assert!(summary_a.contains("background=640x360"));
        assert!(summary_b.contains("parts=200x80"));
        let layout = plan_a.layout(&config, 0, 4);
        assert_eq!(layout.tabs.len(), OPTIONS_PAGES.len());
        assert_eq!(layout.rows.len(), 4);
        assert_eq!(layout.actions.len(), 3);
        assert!(layout.preview.width > 0 && layout.preview.height > 0);

        let mut original = config.clone();
        original.audio.bgm = 70;
        let defaults = config.clone();
        let mut state = OptionsState::new(original.clone(), defaults.clone());
        assert!(state.open);
        assert_eq!(state.page_kind(), OptionsPageKind::Display);
        assert_eq!(state.focus_count(), 4 + 3);

        // Pointer: tab click switches page without changing values.
        let tab_center = layout.tabs[2].center();
        let outcome = state.handle_pointer(
            u32::try_from(tab_center.0).expect("tab x"),
            u32::try_from(tab_center.1).expect("tab y"),
            &layout,
        );
        assert_eq!(outcome, OptionsOutcome::Unchanged);
        assert_eq!(state.page_kind(), OptionsPageKind::Audio);

        // Pointer: value-bar click adjusts the focused audio volume.
        let audio_layout = plan_a.layout(&config, state.page, state.settings().len());
        let value_center = audio_layout.values[1].center();
        let outcome = state.handle_pointer(
            u32::try_from(value_center.0 + 2).expect("value x"),
            u32::try_from(value_center.1).expect("value y"),
            &audio_layout,
        );
        assert_eq!(outcome, OptionsOutcome::Changed);
        assert_eq!(state.working.audio.bgm, 75);
        assert!(state.dirty);

        // Keyboard: cycle pages, reach defaults action, restore and confirm.
        assert_eq!(state.handle_key("Tab"), OptionsOutcome::Unchanged);
        assert_eq!(state.page_kind(), OptionsPageKind::Window);
        assert_eq!(state.handle_key("PageUp"), OptionsOutcome::Unchanged);
        assert_eq!(state.page_kind(), OptionsPageKind::Audio);
        while state.focus != state.settings().len() + 2 {
            assert_eq!(state.handle_key("ArrowDown"), OptionsOutcome::Unchanged);
        }
        assert_eq!(state.handle_key("Enter"), OptionsOutcome::Changed);
        assert_eq!(state.defaults_restored, 1);
        assert_eq!(state.working.audio.bgm, defaults.audio.bgm);
        assert_eq!(state.handle_key("Enter"), OptionsOutcome::Unchanged);

        // Cancel restores the original values and closes.
        let cancel_layout = plan_a.layout(&config, state.page, state.settings().len());
        let cancel_rect = cancel_layout.actions[1];
        let cancel_center = cancel_rect.center();
        let outcome = state.handle_pointer(
            u32::try_from(cancel_center.0).expect("cancel x"),
            u32::try_from(cancel_center.1).expect("cancel y"),
            &cancel_layout,
        );
        assert_eq!(outcome, OptionsOutcome::Cancelled);
        assert!(!state.open);
        assert_eq!(state.working.audio.bgm, 70);
        assert_eq!(state.cancelled, 1);

        // Confirm applies the edited value and closes.
        let mut confirm = OptionsState::new(original.clone(), defaults.clone());
        confirm.handle_key("Tab");
        confirm.handle_key("Tab");
        confirm.handle_key("ArrowDown");
        assert_eq!(confirm.handle_key("ArrowLeft"), OptionsOutcome::Changed);
        assert_eq!(confirm.working.audio.bgm, 65);
        while confirm.focus != confirm.settings().len() {
            assert_eq!(confirm.handle_key("ArrowDown"), OptionsOutcome::Unchanged);
        }
        assert_eq!(confirm.handle_key("Enter"), OptionsOutcome::Applied);
        assert!(!confirm.open);
        assert_eq!(confirm.applied, 1);
        assert_eq!(confirm.working.audio.bgm, 65);

        // Both plans paint deterministically and differ from each other.
        let mut first_a = Canvas::new(640, 360).expect("canvas");
        let mut second_a = Canvas::new(640, 360).expect("canvas");
        let state_a = OptionsState::new(config.clone(), config.clone());
        let layout_a = plan_a.layout(&config, 0, state_a.settings().len());
        plan_a.draw(&mut first_a, &layout_a, &state_a, None);
        plan_a.draw(&mut second_a, &layout_a, &state_a, None);
        assert_eq!(first_a.pixels, second_a.pixels);
        let mut first_b = Canvas::new(640, 360).expect("canvas");
        let layout_b = plan_b.layout(&config, 0, state_a.settings().len());
        plan_b.draw(&mut first_b, &layout_b, &state_a, None);
        assert_ne!(first_a.pixels, first_b.pixels);
        let _ = fs::remove_dir_all(&root_a);
        let _ = fs::remove_dir_all(&root_b);
    }

    #[test]
    fn missing_options_assets_report_fallback_and_keep_controls_usable() {
        let root = temp_root("empty");
        fs::create_dir_all(&root).expect("root");
        let index = ResourceIndex::open(&root).expect("index opens");
        let config = GlobalConfig::with_frame(640, 360);
        let plan = discover_with_names(&index, &config.select_ui_names(&index), &config, None);
        assert!(plan.diagnostics.missing);
        assert_eq!(plan.diagnostics.family, "none");
        assert_eq!(plan.diagnostics.tab_sheets, 0);
        let summary = plan.summary(&config);
        assert!(summary.contains("missing=true fallback=true"));
        let empty = OptionsPlan::empty();
        assert!(empty.diagnostics.missing);
        let mut state = OptionsState::new(config.clone(), config.clone());
        assert_eq!(state.handle_key("Tab"), OptionsOutcome::Unchanged);
        assert_eq!(state.handle_key("ArrowRight"), OptionsOutcome::Changed);
        assert_ne!(state.working.text.reveal_micros, DEFAULT_TEXT_REVEAL_MICROS);
        let layout = plan.layout(&config, state.page, state.settings().len());
        let mut canvas = Canvas::new(640, 360).expect("canvas");
        empty.draw(&mut canvas, &layout, &state, None);
        let _ = fs::remove_dir_all(&root);
    }
}
