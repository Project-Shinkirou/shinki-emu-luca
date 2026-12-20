//! Message-window control bar discovery, hit layout and drawing.
//!
//! The control surface is selected from the game's own UI assets: a composite
//! control-panel bar (base, label strip, optional state icons), a grid of
//! animated indicator icons, or individually named `hud_<action>` buttons.
//! Geometry is derived from the decoded images, the configured base
//! resolution and the visible message-window rectangle; no fixed pixel
//! positions or opacity constants are applied here.

use std::sync::Arc;

use crate::config::{ENGINE_FALLBACK_WIDTH, GlobalConfig};
use crate::cz::Image;
use crate::exe::EngineProfile;
use crate::profile::ResourceIndex;
use crate::scene::canvas::Canvas;
use crate::ui::message_win::WindowRect;
use crate::ui::{draw_image, MessageWindowLayout, SourceRect};

/// Host ticks per animated indicator frame.
pub const HUD_ANIM_TICKS: u64 = 8;
/// Alpha threshold separating neighbouring label glyphs into hit bands.
const LABEL_ALPHA_THRESHOLD: u8 = 64;
/// Alpha threshold used to detect the animated icon sheet grid.
const SHEET_ALPHA_THRESHOLD: u8 = 16;
/// Action order of the composite control-panel label bands.
const CONTROL_PANEL_ACTIONS: [HudAction; 6] = [
    HudAction::Skip,
    HudAction::Auto,
    HudAction::Save,
    HudAction::Load,
    HudAction::Menu,
    HudAction::Close,
];
/// Action order for named buttons and indicator icon rows.
const CONTROL_ACTION_ORDER: [HudAction; 10] = [
    HudAction::Skip,
    HudAction::Auto,
    HudAction::Voice,
    HudAction::Menu,
    HudAction::Backlog,
    HudAction::Save,
    HudAction::Load,
    HudAction::Close,
    HudAction::JumpForward,
    HudAction::JumpBackward,
];

/// Semantic action attached to one discovered control button.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum HudAction {
    #[default]
    Skip,
    Auto,
    Voice,
    Menu,
    Backlog,
    Save,
    Load,
    Close,
    JumpForward,
    JumpBackward,
}

impl HudAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Auto => "auto",
            Self::Voice => "voice",
            Self::Menu => "menu",
            Self::Backlog => "backlog",
            Self::Save => "save",
            Self::Load => "load",
            Self::Close => "close",
            Self::JumpForward => "jump_forward",
            Self::JumpBackward => "jump_backward",
        }
    }

    /// System interface entry opened by this button, when it opens one.
    pub fn system_entry(self) -> Option<&'static str> {
        match self {
            Self::Menu => Some("SystemMenu"),
            Self::Backlog => Some("MessageLog"),
            Self::Save | Self::Load => Some("SaveLoad"),
            _ => None,
        }
    }

    /// Recognize an action token in a resource entry name.
    pub fn from_name_tokens(lower: &str) -> Option<Self> {
        let tokens: Vec<&str> = lower
            .split(|ch: char| !ch.is_ascii_alphanumeric())
            .filter(|token| !token.is_empty())
            .collect();
        let has = |word: &str| tokens.contains(&word);
        if has("skip") {
            return Some(Self::Skip);
        }
        if has("auto") {
            return Some(Self::Auto);
        }
        if has("voice") {
            return Some(Self::Voice);
        }
        if has("backlog") || has("log") || has("history") {
            return Some(Self::Backlog);
        }
        if has("jump") {
            return Some(if has("back") || has("backward") || has("prev") {
                Self::JumpBackward
            } else {
                Self::JumpForward
            });
        }
        if has("save") {
            return Some(Self::Save);
        }
        if has("load") {
            return Some(Self::Load);
        }
        if has("close") || has("exit") {
            return Some(Self::Close);
        }
        if has("menu") || has("system") {
            return Some(Self::Menu);
        }
        None
    }
}

/// Which asset family supplied the control surface.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HudSkin {
    #[default]
    None,
    ControlPanel,
    IndicatorIcons,
    LegacyStrip,
    NamedButtons,
}

impl HudSkin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::ControlPanel => "control_panel",
            Self::IndicatorIcons => "indicator",
            Self::LegacyStrip => "legacy_strip",
            Self::NamedButtons => "named_buttons",
        }
    }
}

/// Diagnostics of one HUD discovery pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HudDiagnostics {
    pub skin: HudSkin,
    pub buttons: usize,
    pub frames: u32,
    pub missing: bool,
    pub label_bands: usize,
    pub icon_assets: usize,
    pub profile_templates: usize,
}

/// One discovered button in source-asset coordinates.
#[derive(Clone)]
pub struct HudButton {
    pub action: HudAction,
    pub source: SourceRect,
    pub frames: u32,
    pub frame_width: u32,
    pub frame_height: u32,
    image: Option<Arc<Image>>,
    design_width: Option<u32>,
}

/// One button placed on the base canvas.
#[derive(Clone, Debug, PartialEq)]
pub struct HudButtonLayout {
    pub action: HudAction,
    pub rect: WindowRect,
    pub source: SourceRect,
    pub frames: u32,
    pub frame_width: u32,
    pub frame_height: u32,
    pub scale: f32,
}

/// Active reading modes and panel state used when drawing the control bar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HudButtonState {
    pub auto: bool,
    pub skip: bool,
    pub panel: Option<HudAction>,
}

/// Resolved control geometry for one window instance.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HudLayout {
    pub skin: HudSkin,
    pub visible: bool,
    pub bar: WindowRect,
    pub scale: f32,
    pub buttons: Vec<HudButtonLayout>,
}

impl HudLayout {
    /// Whether this layout represents clickable controls. Animated reading
    /// indicators are display-only and never consume pointer input.
    pub fn interactive(&self) -> bool {
        self.visible
            && self.skin != HudSkin::IndicatorIcons
            && self.skin != HudSkin::LegacyStrip
            && !self.buttons.is_empty()
    }

    /// Button under a base-resolution point.
    pub fn hit(&self, x: f64, y: f64) -> Option<HudAction> {
        if !self.interactive() || !x.is_finite() || !y.is_finite() {
            return None;
        }
        self.buttons.iter().rev().find_map(|button| {
            let shape = crate::ui::input::HitShape::rect(
                f64::from(button.rect.x),
                f64::from(button.rect.y),
                f64::from(button.rect.width),
                f64::from(button.rect.height),
            );
            shape.contains(x, y).then_some(button.action)
        })
    }

    pub fn button(&self, action: HudAction) -> Option<&HudButtonLayout> {
        self.buttons.iter().find(|button| button.action == action)
    }
}

/// Geometry of the display-only multi-state indicator frame sheet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct IndicatorSheet {
    columns: u32,
    rows: u32,
    cell_width: u32,
    cell_height: u32,
}

/// Geometry of the legacy vertical four-row control strip.
#[derive(Clone)]
struct LegacyStrip {
    image: Arc<Image>,
    columns: u32,
    rows: u32,
    cell_width: u32,
    cell_height: u32,
}

/// Discovered reading controls and their drawable assets.
#[derive(Clone, Default)]
pub struct HudControlPlan {
    skin: HudSkin,
    atlas: Option<Arc<Image>>,
    background: Option<Arc<Image>>,
    auto_indicator: Option<Arc<Image>>,
    indicator: Option<IndicatorSheet>,
    legacy: Option<LegacyStrip>,
    buttons: Vec<HudButton>,
    design_width: Option<u32>,
    pub diagnostics: HudDiagnostics,
}

impl HudControlPlan {
    pub fn empty() -> Self {
        Self {
            diagnostics: HudDiagnostics {
                missing: true,
                ..HudDiagnostics::default()
            },
            ..Self::default()
        }
    }

    pub fn skin(&self) -> HudSkin {
        self.skin
    }

    pub fn buttons(&self) -> &[HudButton] {
        &self.buttons
    }

    pub fn has_buttons(&self) -> bool {
        !self.buttons.is_empty()
    }

    /// Whether the plan paints any surface (interactive buttons or a
    /// display-only indicator frame sheet).
    pub fn has_surface(&self) -> bool {
        !self.buttons.is_empty() || self.indicator.is_some() || self.legacy.is_some()
    }

    /// Whether this plan paints a display-only animated indicator sheet or
    /// legacy label strip rather than independent clickable buttons.
    pub fn display_only(&self) -> bool {
        (self.skin == HudSkin::IndicatorIcons && self.indicator.is_some())
            || (self.skin == HudSkin::LegacyStrip && self.legacy.is_some())
    }

    pub fn actions(&self) -> Vec<HudAction> {
        self.buttons.iter().map(|button| button.action).collect()
    }

    /// Place the control surface inside the visible message window rectangle.
    pub fn layout(
        &self,
        config: &GlobalConfig,
        window: Option<&MessageWindowLayout>,
    ) -> HudLayout {
        if !self.has_surface() || self.skin == HudSkin::None {
            return HudLayout {
                skin: self.skin,
                visible: false,
                ..HudLayout::default()
            };
        }
        let base_width = config.screen.base_width.max(1);
        let base_height = config.screen.base_height.max(1);
        let visible = window.map_or(
            WindowRect {
                x: 0,
                y: 0,
                width: base_width,
                height: base_height,
            },
            |layout| layout.visible_rect,
        );
        let right_margin = config.layout.indicator_right_margin(base_width).max(0);
        let bottom_margin = config.layout.indicator_bottom_margin(base_height).max(0);
        let right = visible.right().saturating_sub(right_margin);
        let bottom = visible.bottom().saturating_sub(bottom_margin);
        match self.skin {
            HudSkin::ControlPanel => self.layout_control_panel(base_width, right, bottom),
            HudSkin::IndicatorIcons => self.layout_indicator(base_width, right, bottom),
            HudSkin::LegacyStrip => self.layout_legacy(base_width, base_height),
            HudSkin::NamedButtons => self.layout_named(config),
            HudSkin::None => HudLayout::default(),
        }
    }

    fn layout_control_panel(&self, base_width: u32, right: i32, bottom: i32) -> HudLayout {
        let Some(atlas) = self.atlas.as_ref() else {
            return HudLayout::default();
        };
        let metric = self.background.as_ref().unwrap_or(atlas);
        if atlas.width == 0 || atlas.height == 0 || metric.width == 0 || metric.height == 0 {
            return HudLayout::default();
        }
        let scale = self
            .design_width
            .map_or(1.0, |design| base_width as f32 / design.max(1) as f32)
            .max(0.0001);
        let width = (metric.width as f32 * scale).round().max(1.0) as u32;
        let height = (metric.height as f32 * scale).round().max(1.0) as u32;
        let bar = WindowRect {
            x: right.saturating_sub(width as i32),
            y: bottom.saturating_sub(height as i32),
            width,
            height,
        };
        let buttons = self
            .buttons
            .iter()
            .map(|button| {
                let x0 = bar.x
                    + ((button.source.x as f32 / atlas.width as f32) * width as f32).round() as i32;
                let x1 = bar.x
                    + (((button.source.x + button.source.width) as f32
                        / atlas.width as f32)
                        * width as f32)
                        .round() as i32;
                let rect = WindowRect {
                    x: x0,
                    y: bar.y,
                    width: x1.saturating_sub(x0).max(1) as u32,
                    height: bar.height,
                };
                HudButtonLayout {
                    action: button.action,
                    rect,
                    source: button.source,
                    frames: button.frames.max(1),
                    frame_width: button.frame_width.max(1),
                    frame_height: button.frame_height.max(1),
                    scale,
                }
            })
            .collect();
        HudLayout {
            skin: self.skin,
            visible: true,
            bar,
            scale,
            buttons,
        }
    }

    fn layout_indicator(&self, base_width: u32, right: i32, bottom: i32) -> HudLayout {
        let Some(atlas) = self.atlas.as_ref() else {
            return HudLayout::default();
        };
        let Some(sheet) = self.indicator else {
            return HudLayout::default();
        };
        if atlas.width == 0
            || atlas.height == 0
            || sheet.columns == 0
            || sheet.rows == 0
            || sheet.cell_width == 0
            || sheet.cell_height == 0
        {
            return HudLayout::default();
        }
        let scale = self
            .design_width
            .map_or(1.0, |design| base_width as f32 / design.max(1) as f32)
            .max(0.0001);
        let cell_width = (sheet.cell_width as f32 * scale).round().max(1.0) as u32;
        let cell_height = (sheet.cell_height as f32 * scale).round().max(1.0) as u32;
        let total_height = cell_height.saturating_mul(sheet.rows);
        let bar = WindowRect {
            x: right.saturating_sub(cell_width as i32),
            y: bottom.saturating_sub(total_height as i32),
            width: cell_width,
            height: total_height.max(1),
        };
        HudLayout {
            skin: self.skin,
            visible: true,
            bar,
            scale,
            buttons: Vec::new(),
        }
    }

    fn layout_legacy(&self, base_width: u32, base_height: u32) -> HudLayout {
        let Some(strip) = self.legacy.as_ref() else {
            return HudLayout::default();
        };
        if strip.image.width == 0
            || strip.image.height == 0
            || strip.rows == 0
            || strip.columns == 0
            || strip.cell_width == 0
            || strip.cell_height == 0
        {
            return HudLayout::default();
        }
        let scale = (base_width as f32 / ENGINE_FALLBACK_WIDTH as f32).max(0.0001);
        let source_width = strip.cell_width.saturating_sub(strip.cell_height).max(1);
        let width = (source_width as f32 * scale).round().max(1.0) as u32;
        let cell_height = (strip.cell_height as f32 * scale).round().max(1.0) as u32;
        let height = cell_height.saturating_mul(strip.rows);
        let bottom_margin = ((strip.cell_height / 20) as f32 * scale).round() as i32;
        let bar = WindowRect {
            x: base_width.saturating_sub(width) as i32,
            y: base_height
                .saturating_sub(height)
                .saturating_sub(bottom_margin.max(0) as u32) as i32,
            width,
            height,
        };
        HudLayout {
            skin: self.skin,
            visible: true,
            bar,
            scale,
            buttons: Vec::new(),
        }
    }

    fn layout_named(&self, config: &GlobalConfig) -> HudLayout {
        let base_width = config.screen.base_width.max(1);
        let base_height = config.screen.base_height.max(1);
        let visible = WindowRect {
            x: 0,
            y: 0,
            width: base_width,
            height: base_height,
        };
        let right = visible
            .right()
            .saturating_sub(config.layout.indicator_right_margin(base_width).max(0));
        let bottom = visible
            .bottom()
            .saturating_sub(config.layout.indicator_bottom_margin(base_height).max(0));
        let mut placed: Vec<(HudAction, Arc<Image>, u32, u32, f32)> = Vec::new();
        for button in &self.buttons {
            let Some(image) = button.image.as_ref() else {
                continue;
            };
            if image.width == 0 || image.height == 0 {
                continue;
            }
            let scale = button
                .design_width
                .map_or(1.0, |design| base_width as f32 / design.max(1) as f32)
                .max(0.0001);
            let width = (image.width as f32 * scale).round().max(1.0) as u32;
            let height = (image.height as f32 * scale).round().max(1.0) as u32;
            placed.push((button.action, Arc::clone(image), width, height, scale));
        }
        if placed.is_empty() {
            return HudLayout::default();
        }
        placed.sort_by_key(|(action, _, _, _, _)| {
            CONTROL_ACTION_ORDER
                .iter()
                .position(|item| item == action)
                .unwrap_or(usize::MAX)
        });
        let total_width: u32 = placed.iter().map(|(_, _, width, _, _)| *width).sum();
        let max_height = placed.iter().map(|(_, _, _, height, _)| *height).max().unwrap_or(1);
        let start_x = right.saturating_sub(total_width as i32);
        let mut cursor_x = start_x;
        let mut buttons = Vec::with_capacity(placed.len());
        for (action, image, width, height, scale) in placed {
            let rect = WindowRect {
                x: cursor_x,
                y: bottom.saturating_sub(height as i32),
                width,
                height,
            };
            buttons.push(HudButtonLayout {
                action,
                rect,
                source: SourceRect {
                    x: 0,
                    y: 0,
                    width: image.width,
                    height: image.height,
                },
                frames: 1,
                frame_width: image.width,
                frame_height: image.height,
                scale,
            });
            cursor_x = cursor_x.saturating_add(width as i32);
        }
        let bar = WindowRect {
            x: start_x,
            y: bottom.saturating_sub(max_height as i32),
            width: total_width.max(1),
            height: max_height.max(1),
        };
        HudLayout {
            skin: self.skin,
            visible: true,
            bar,
            scale: buttons.first().map_or(1.0, |button| button.scale),
            buttons,
        }
    }

    /// Draw the control surface with the configured opacity.
    pub fn draw(
        &self,
        canvas: &mut Canvas,
        layout: &HudLayout,
        alpha: f32,
        now_micros: u64,
        state: HudButtonState,
    ) {
        if !layout.visible || alpha <= 0.0 {
            return;
        }
        if self.skin == HudSkin::IndicatorIcons {
            self.draw_indicator(canvas, layout, alpha, now_micros, state);
            return;
        }
        if self.skin == HudSkin::LegacyStrip {
            self.draw_legacy(canvas, layout, alpha, state);
            return;
        }
        if layout.buttons.is_empty() {
            return;
        }
        match self.skin {
            HudSkin::ControlPanel => self.draw_control_panel(canvas, layout, alpha, state.auto),
            HudSkin::IndicatorIcons | HudSkin::LegacyStrip => {}
            HudSkin::NamedButtons => self.draw_named(canvas, layout, alpha),
            HudSkin::None => {}
        }
    }

    fn draw_legacy(
        &self,
        canvas: &mut Canvas,
        layout: &HudLayout,
        alpha: f32,
        state: HudButtonState,
    ) {
        let Some(strip) = self.legacy.as_ref() else {
            return;
        };
        let image = &strip.image;
        if image.width == 0 || image.height == 0 {
            return;
        }
        let source_width = strip.cell_width.saturating_sub(strip.cell_height).max(1);
        let cell_height = ((strip.cell_height as f32 * layout.scale).round().max(1.0)) as u32;
        let active_column = |row: u32| match row {
            0 => {
                if state.panel == Some(HudAction::Menu) {
                    2
                } else {
                    1
                }
            }
            1 => {
                if state.skip {
                    2
                } else {
                    1
                }
            }
            2 => {
                if state.auto {
                    2
                } else {
                    1
                }
            }
            _ => {
                if state.panel == Some(HudAction::Voice) {
                    2
                } else {
                    1
                }
            }
        };
        for row in 0..strip.rows {
            let column = active_column(row).min(strip.columns.saturating_sub(1));
            let source_x = column.saturating_mul(strip.cell_width);
            let source_y = row.saturating_mul(strip.cell_height);
            if source_x >= image.width || source_y >= image.height {
                continue;
            }
            let dest_y = layout
                .bar
                .y
                .saturating_add(row.saturating_mul(cell_height) as i32);
            draw_image(
                canvas,
                image,
                source_x,
                source_y,
                source_width.min(image.width.saturating_sub(source_x)),
                strip.cell_height.min(image.height.saturating_sub(source_y)),
                layout.bar.x,
                dest_y,
                layout.bar.width,
                cell_height,
                alpha,
            );
        }
    }

    fn draw_control_panel(
        &self,
        canvas: &mut Canvas,
        layout: &HudLayout,
        alpha: f32,
        auto_active: bool,
    ) {
        if let Some(background) = &self.background {
            draw_image(
                canvas,
                background,
                0,
                0,
                background.width,
                background.height,
                layout.bar.x,
                layout.bar.y,
                layout.bar.width,
                layout.bar.height,
                alpha,
            );
        }
        let Some(atlas) = &self.atlas else {
            return;
        };
        if atlas.width == 0 || atlas.height == 0 {
            return;
        }
        for button in &layout.buttons {
            let source = button.source;
            if source.width == 0 || source.height == 0 {
                continue;
            }
            let scale = (layout.bar.width as f32 / atlas.width.max(1) as f32).max(0.0001);
            let dest_height = (atlas.height as f32 * scale).round().max(1.0) as u32;
            let dest_y = layout
                .bar
                .y
                .saturating_add(
                    (layout.bar.height.saturating_sub(dest_height) / 2) as i32,
                );
            draw_image(
                canvas,
                atlas,
                source.x,
                source.y,
                source.width,
                source.height,
                button.rect.x,
                dest_y,
                button.rect.width,
                dest_height,
                alpha,
            );
        }
        if auto_active
            && let Some(indicator) = &self.auto_indicator
            && let Some(auto) = layout.button(HudAction::Auto)
        {
            let size = auto.rect.height.min(auto.rect.width);
            let x = auto
                .rect
                .x
                .saturating_add(auto.rect.width.saturating_sub(size) as i32 / 2);
            draw_image(
                canvas,
                indicator,
                0,
                0,
                indicator.width,
                indicator.height,
                x,
                auto.rect.y,
                size.max(1),
                auto.rect.height.max(1),
                alpha,
            );
        }
    }

    fn draw_indicator(
        &self,
        canvas: &mut Canvas,
        layout: &HudLayout,
        alpha: f32,
        now_micros: u64,
        state: HudButtonState,
    ) {
        let Some(atlas) = &self.atlas else {
            return;
        };
        let Some(sheet) = self.indicator else {
            return;
        };
        if sheet.columns == 0 || sheet.rows == 0 || sheet.cell_width == 0 || sheet.cell_height == 0
        {
            return;
        }
        let frame_tick = now_micros / ticks_to_micros(HUD_ANIM_TICKS).max(1);
        let cell_height = (sheet.cell_height as f32 * layout.scale)
            .round()
            .max(1.0) as u32;
        for row in 0..sheet.rows {
            let active = match row {
                0 => state.skip,
                1 => state.panel == Some(HudAction::Backlog),
                2 => state.auto,
                _ => false,
            };
            let frame = if active && sheet.columns > 1 {
                u32::try_from(frame_tick % u64::from(sheet.columns)).unwrap_or(0)
            } else {
                0
            };
            let source_x = frame.saturating_mul(sheet.cell_width);
            let source_y = row.saturating_mul(sheet.cell_height);
            if source_x >= atlas.width || source_y >= atlas.height {
                continue;
            }
            let dest_y = layout
                .bar
                .y
                .saturating_add(row.saturating_mul(cell_height) as i32);
            draw_image(
                canvas,
                atlas,
                source_x,
                source_y,
                sheet.cell_width.min(atlas.width.saturating_sub(source_x)),
                sheet.cell_height.min(atlas.height.saturating_sub(source_y)),
                layout.bar.x,
                dest_y,
                layout.bar.width,
                cell_height,
                alpha,
            );
        }
    }

    fn draw_named(&self, canvas: &mut Canvas, layout: &HudLayout, alpha: f32) {
        for button in &layout.buttons {
            let Some(image) = self
                .buttons_for_action(button.action)
                .and_then(|spec| spec.image.as_ref())
            else {
                continue;
            };
            draw_image(
                canvas,
                image,
                0,
                0,
                image.width,
                image.height,
                button.rect.x,
                button.rect.y,
                button.rect.width,
                button.rect.height,
                alpha,
            );
        }
    }

    fn buttons_for_action(&self, action: HudAction) -> Option<&HudButton> {
        self.buttons.iter().find(|button| button.action == action)
    }

    /// Deterministic summary used by diagnostics and reference baselines.
    pub fn summary(
        &self,
        config: &GlobalConfig,
        window: Option<&MessageWindowLayout>,
    ) -> String {
        let layout = self.layout(config, window);
        let actions: Vec<&str> = layout
            .buttons
            .iter()
            .map(|button| button.action.as_str())
            .collect();
        let rects: Vec<String> = layout
            .buttons
            .iter()
            .map(|button| {
                format!(
                    "{}:{},{},{}x{}",
                    button.action.as_str(),
                    button.rect.x,
                    button.rect.y,
                    button.rect.width,
                    button.rect.height
                )
            })
            .collect();
        format!(
            "skin={} buttons={} frames={} scale={:.4} bar={},{},{}x{} actions=[{}] rects=[{}] label_bands={} icon_assets={} missing={}",
            self.skin.as_str(),
            self.buttons.len(),
            self.diagnostics.frames.max(
                self.buttons
                    .iter()
                    .map(|button| button.frames)
                    .max()
                    .unwrap_or(0)
            ),
            layout.scale,
            layout.bar.x,
            layout.bar.y,
            layout.bar.width,
            layout.bar.height,
            actions.join(","),
            rects.join(";"),
            self.diagnostics.label_bands,
            self.diagnostics.icon_assets,
            self.diagnostics.missing,
        )
    }
}

fn ticks_to_micros(ticks: u64) -> u64 {
    ticks.saturating_mul(1_000_000) / 60
}

fn base_lower(name: &str) -> String {
    name.rsplit('/')
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase()
}

fn base_name(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

/// Trailing `_<digits>` design-resolution tag, excluding numeric action names.
fn design_width_from_name(name: &str) -> Option<u32> {
    let lower = base_lower(name);
    let (_, suffix) = lower.rsplit_once('_')?;
    if suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let width = suffix.parse::<u32>().ok()?;
    (crate::config::MIN_BASE_WIDTH..=crate::config::MAX_DIMENSION)
        .contains(&width)
        .then_some(width)
}

fn width_score(lower: &str, base_width: u32) -> u8 {
    let active = base_width.to_string();
    let mut score = 2u8;
    let mut digits = String::new();
    for ch in lower.chars().chain(std::iter::once('_')) {
        if ch.is_ascii_digit() {
            digits.push(ch);
        } else if !digits.is_empty() {
            if digits == active {
                return 3;
            }
            if digits.len() >= 3 {
                score = score.min(1);
            }
            digits.clear();
        }
    }
    score
}

fn projection_bands(image: &Image, threshold: u8, rows: bool) -> Vec<(u32, u32)> {
    let width = image.width as usize;
    let height = image.height as usize;
    if width == 0 || height == 0 || image.pixels.len() < width * height * 4 {
        return Vec::new();
    }
    let count = if rows { height } else { width };
    let mut active = vec![false; count];
    for y in 0..height {
        for x in 0..width {
            if image.pixels[(y * width + x) * 4 + 3] > threshold {
                active[if rows { y } else { x }] = true;
            }
        }
    }
    let mut bands = Vec::new();
    let mut start: Option<usize> = None;
    for (index, value) in active.iter().enumerate() {
        if *value {
            if start.is_none() {
                start = Some(index);
            }
        } else if let Some(from) = start.take() {
            bands.push((from as u32, index as u32));
        }
    }
    if let Some(from) = start {
        bands.push((from as u32, count as u32));
    }
    bands
}

fn pick_name(candidates: &mut Vec<&str>, base_width: u32) -> Option<String> {
    candidates.sort_by_key(|name| {
        let lower = base_lower(name);
        (std::cmp::Reverse(width_score(&lower, base_width)), lower)
    });
    candidates.first().map(|name| (*name).to_string())
}

fn find_control_panel(
    index: &ResourceIndex,
    names: &[String],
    base_width: u32,
) -> Option<HudControlPlan> {
    let mut bases = Vec::new();
    let mut labels = Vec::new();
    let mut icons = Vec::new();
    let mut autos = Vec::new();
    let mut closes = Vec::new();
    for name in names {
        let lower = base_lower(name);
        if !lower.starts_with("controlpanel") {
            continue;
        }
        if lower.contains("base") {
            bases.push(name.as_str());
        } else if lower.contains("text") {
            labels.push(name.as_str());
        } else if lower.contains("icon") {
            icons.push(name.as_str());
        } else if lower.contains("auto") {
            autos.push(name.as_str());
        } else if lower.contains("close") {
            closes.push(name.as_str());
        }
    }
    let label_name = pick_name(&mut labels, base_width)?;
    let atlas = index.image(&label_name).ok()?;
    let bands = projection_bands(&atlas, LABEL_ALPHA_THRESHOLD, false);
    if bands.is_empty() {
        return None;
    }
    let mut buttons = Vec::new();
    for (index_in_set, band) in bands.iter().enumerate() {
        let Some(action) = CONTROL_PANEL_ACTIONS.get(index_in_set).copied() else {
            break;
        };
        let width = band.1.saturating_sub(band.0).max(1);
        buttons.push(HudButton {
            action,
            source: SourceRect {
                x: band.0,
                y: 0,
                width,
                height: atlas.height.max(1),
            },
            frames: 1,
            frame_width: width,
            frame_height: atlas.height.max(1),
            image: None,
            design_width: design_width_from_name(&label_name),
        });
    }
    if buttons.is_empty() {
        return None;
    }
    let base_name = pick_name(&mut bases, base_width);
    let background = base_name
        .as_deref()
        .and_then(|name| index.image(name).ok());
    let mut icon_images = Vec::new();
    icons.sort_by_key(|name| base_lower(name));
    for name in icons {
        if let Ok(image) = index.image(name) {
            icon_images.push(image);
        }
    }
    let auto_indicator = pick_name(&mut autos, base_width)
        .as_deref()
        .and_then(|name| index.image(name).ok());
    let close_icon = pick_name(&mut closes, base_width)
        .as_deref()
        .and_then(|name| index.image(name).ok());
    let diagnostics = HudDiagnostics {
        skin: HudSkin::ControlPanel,
        buttons: buttons.len(),
        frames: 1,
        missing: false,
        label_bands: bands.len(),
        icon_assets: icon_images.len()
            + usize::from(auto_indicator.is_some())
            + usize::from(close_icon.is_some()),
        profile_templates: 0,
    };
    let design_width = design_width_from_name(&label_name);
    Some(HudControlPlan {
        skin: HudSkin::ControlPanel,
        atlas: Some(atlas),
        background,
        auto_indicator,
        indicator: None,
        legacy: None,
        buttons,
        design_width,
        diagnostics,
    })
}

fn find_named_buttons(index: &ResourceIndex, names: &[String]) -> Option<HudControlPlan> {
    let mut found: Vec<(HudAction, String, Arc<Image>, Option<u32>)> = Vec::new();
    for name in names {
        let lower = base_lower(name);
        if !(lower.starts_with("hud_") || lower.starts_with("hud-")) {
            continue;
        }
        let Some(action) = HudAction::from_name_tokens(&lower) else {
            continue;
        };
        if found.iter().any(|(existing, _, _, _)| *existing == action) {
            continue;
        }
        let Ok(image) = index.image(name) else {
            continue;
        };
        if image.width == 0 || image.height == 0 {
            continue;
        }
        found.push((
            action,
            name.clone(),
            image,
            design_width_from_name(name),
        ));
    }
    if found.is_empty() {
        return None;
    }
    found.sort_by_key(|(action, name, _, _)| {
        (
            CONTROL_ACTION_ORDER
                .iter()
                .position(|item| item == action)
                .unwrap_or(usize::MAX),
            name.clone(),
        )
    });
    let buttons = found
        .iter()
        .map(|(action, _name, image, design_width)| HudButton {
            action: *action,
            source: SourceRect {
                x: 0,
                y: 0,
                width: image.width,
                height: image.height,
            },
            frames: 1,
            frame_width: image.width,
            frame_height: image.height,
            image: Some(Arc::clone(image)),
            design_width: *design_width,
        })
        .collect();
    let buttons_len = found.len();
    let diagnostics = HudDiagnostics {
        skin: HudSkin::NamedButtons,
        buttons: buttons_len,
        frames: 1,
        missing: false,
        label_bands: 0,
        icon_assets: buttons_len,
        profile_templates: 0,
    };
    Some(HudControlPlan {
        skin: HudSkin::NamedButtons,
        buttons,
        diagnostics,
        ..HudControlPlan::default()
    })
}

fn find_legacy_strip(index: &ResourceIndex, names: &[String]) -> Option<HudControlPlan> {
    let mut candidates: Vec<&str> = names
        .iter()
        .filter(|name| {
            let lower = base_lower(name);
            lower.contains("legacy") && lower.contains("_pt")
        })
        .map(String::as_str)
        .collect();
    candidates.sort_unstable();
    for name in candidates {
        let Ok(image) = index.image(name) else {
            continue;
        };
        if image.width == 0 || image.height == 0 || image.height % 4 != 0 || image.width % 4 != 0 {
            continue;
        }
        let cell_width = image.width / 4;
        let cell_height = image.height / 4;
        if cell_height == 0 || cell_width != cell_height.saturating_mul(4) {
            continue;
        }
        let diagnostics = HudDiagnostics {
            skin: HudSkin::LegacyStrip,
            buttons: 0,
            frames: 4,
            missing: false,
            label_bands: 4,
            icon_assets: 1,
            profile_templates: 0,
        };
        return Some(HudControlPlan {
            skin: HudSkin::LegacyStrip,
            legacy: Some(LegacyStrip {
                image,
                columns: 4,
                rows: 4,
                cell_width,
                cell_height,
            }),
            buttons: Vec::new(),
            diagnostics,
            ..HudControlPlan::default()
        });
    }
    None
}

fn find_indicator(
    index: &ResourceIndex,
    names: &[String],
    base_width: u32,
) -> Option<HudControlPlan> {
    let mut candidates: Vec<&str> = names
        .iter()
        .filter(|name| {
            let lower = base_lower(name);
            lower.contains("indicator_icon") || lower == "skip_icon"
        })
        .map(String::as_str)
        .collect();
    let atlas_name = pick_name(&mut candidates, base_width)?;
    let atlas = index.image(&atlas_name).ok()?;
    if atlas.width == 0 || atlas.height == 0 {
        return None;
    }
    let rows = projection_bands(&atlas, SHEET_ALPHA_THRESHOLD, true);
    let cols = projection_bands(&atlas, SHEET_ALPHA_THRESHOLD, false);
    let columns = u32::try_from(cols.len().max(1)).unwrap_or(1);
    let rows = u32::try_from(rows.len().max(1)).unwrap_or(1);
    let cell_width = atlas.width / columns;
    let cell_height = atlas.height / rows;
    if cell_width == 0 || cell_height == 0 {
        return None;
    }
    let diagnostics = HudDiagnostics {
        skin: HudSkin::IndicatorIcons,
        buttons: 0,
        frames: columns,
        missing: false,
        label_bands: cols.len(),
        icon_assets: 1,
        profile_templates: 0,
    };
    let design_width = design_width_from_name(&atlas_name);
    Some(HudControlPlan {
        skin: HudSkin::IndicatorIcons,
        atlas: Some(atlas),
        indicator: Some(IndicatorSheet {
            columns,
            rows,
            cell_width,
            cell_height,
        }),
        buttons: Vec::new(),
        design_width,
        diagnostics,
        ..HudControlPlan::default()
    })
}

/// Discover the message-window control bar from configuration-selected names.
pub fn discover_with_names(
    index: &ResourceIndex,
    names: &[String],
    config: &GlobalConfig,
    profile: Option<&EngineProfile>,
) -> HudControlPlan {
    let base_width = config.screen.base_width.max(1);
    let profile_templates = profile.map_or(0, |engine| {
        engine
            .templates()
            .iter()
            .filter(|template| {
                let lower = template.to_ascii_lowercase();
                lower.contains("controlpanel") || lower.contains("indicator_icon")
            })
            .count()
    });
    let mut plan = find_control_panel(index, names, base_width)
        .or_else(|| find_named_buttons(index, names))
        .or_else(|| find_legacy_strip(index, names))
        .or_else(|| find_indicator(index, names, base_width))
        .unwrap_or_else(HudControlPlan::empty);
    plan.diagnostics.profile_templates = profile_templates;
    plan.diagnostics.buttons = plan.buttons.len();
    if plan.skin != HudSkin::IndicatorIcons && plan.skin != HudSkin::LegacyStrip {
        plan.diagnostics.frames = plan
            .buttons
            .iter()
            .map(|button| button.frames)
            .max()
            .unwrap_or(0);
    }
    plan.diagnostics.missing = !plan.has_surface();
    plan.diagnostics.skin = plan.skin;
    plan
}

/// Source-name helper used by diagnostics/tests without exposing private maps.
pub fn base_entry_name(name: &str) -> &str {
    base_name(name)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::fixtures::{PakEntry, PakPlan, build_pak, cz0_pixels};
    use crate::ui::message_win::{discover_with_names as discover_window, MessageWindowPlan};

    fn temp_root(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "luca-hud-{}-{}-{tag}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |value| value.as_nanos())
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temp root");
        path
    }

    fn package(root: &Path, entries: &[(&str, Vec<u8>)]) {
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
        let path = root.join("parts.PAK");
        fs::write(path, bytes).expect("package");
    }

    fn indicator_sheet(width: u16, height: u16, gap: u16) -> Vec<u8> {
        let cell_w = width / 4;
        let cell_h = height / 5;
        cz0_pixels(width, height, move |x, y| {
            let cell_x = x % cell_w;
            let cell_y = y % cell_h;
            if cell_x >= gap && cell_y >= gap && cell_x + gap < cell_w && cell_y + gap < cell_h {
                let frame = (x / cell_w) as u8;
                let tone = 240u8.saturating_sub(frame.saturating_mul(40));
                [tone, tone, 250, 255]
            } else {
                [0, 0, 0, 0]
            }
        })
    }

    fn label_strip(width: u16, height: u16, bands: u16, band_width: u16) -> Vec<u8> {
        cz0_pixels(width, height, move |x, y| {
            let band = (x / band_width).min(bands.saturating_sub(1));
            let inside = x < bands.saturating_mul(band_width) && x % band_width < band_width / 2;
            if inside && band < bands && y >= 4 && y < height.saturating_sub(4) {
                [250, 250, 255, 255]
            } else {
                [0, 0, 0, 0]
            }
        })
    }

    #[test]
    fn hud_controls_follow_assets_and_config() {
        let root = temp_root("indicator");
        package(
            &root,
            &[
                ("INDICATOR_ICON_640", indicator_sheet(320, 200, 2)),
                ("MWIN0", cz0_pixels(320, 120, |_, _| [10, 20, 30, 220])),
            ],
        );
        let index = ResourceIndex::open(&root).expect("index");
        let names = index.named_entries();
        let config = GlobalConfig::with_frame(640, 360);
        let hud = discover_with_names(&index, &names, &config, None);
        assert_eq!(hud.skin(), HudSkin::IndicatorIcons);
        assert!(hud.display_only());
        assert!(hud.buttons().is_empty());
        assert!(hud.actions().is_empty(), "state frames are not buttons");
        assert_eq!(hud.diagnostics.buttons, 0);
        assert_eq!(hud.diagnostics.frames, 4);
        let window = discover_window(&index, &names, &config, None);
        let window_layout = window.layout(&config, 0, None);
        let layout = hud.layout(&config, Some(&window_layout));
        assert!(layout.visible);
        assert!(layout.buttons.is_empty());
        assert!(!layout.interactive(), "indicator icons are display-only");
        assert_eq!(layout.bar.width, 80);
        assert_eq!(layout.bar.height, 200);
        assert_eq!(
            layout.hit(
                f64::from(layout.bar.x) + 1.0,
                f64::from(layout.bar.y) + 1.0
            ),
            None
        );
        assert_eq!(layout.hit(0.0, 0.0), None);
        assert!(hud.layout(&config, Some(&window_layout)).hit(0.0, 0.0).is_none());

        let mut changed = config.clone();
        changed.layout.indicator_right_margin = 0.05;
        changed.layout.indicator_bottom_margin = 0.1;
        let moved = hud.layout(&changed, Some(&window_layout));
        assert_ne!(layout.bar, moved.bar);
        assert!(moved.bar.x < layout.bar.x);
        assert!(moved.bar.y < layout.bar.y);
        let summary = hud.summary(&config, Some(&window_layout));
        assert!(summary.contains("skin=indicator"));
        assert!(summary.contains("buttons=0 frames=4"));
        assert!(summary.contains("actions=[]"));

        let mut source = canvas::Canvas::new(640, 360).expect("canvas");
        hud.draw(
            &mut source,
            &layout,
            1.0,
            0,
            HudButtonState::default(),
        );
        let inactive = source.pixels.clone();
        hud.draw(
            &mut source,
            &layout,
            1.0,
            200_000,
            HudButtonState {
                skip: true,
                ..HudButtonState::default()
            },
        );
        assert!(source.pixels != inactive, "active indicator animates with the clock");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hud_control_panel_and_named_buttons_are_selected_by_name() {
        let root = temp_root("control-panel");
        package(
            &root,
            &[
                ("ControlPanel_base", cz0_pixels(320, 40, |_, _| [20, 30, 40, 255])),
                ("ControlPanel_TextOn", label_strip(320, 28, 6, 52)),
                ("ControlPanel_icon0", cz0_pixels(320, 40, |_, _| [10, 10, 10, 80])),
                ("ControlPanel_icon1", cz0_pixels(320, 40, |_, _| [80, 120, 220, 255])),
                ("ControlPanel_auto", cz0_pixels(32, 29, |_, _| [80, 190, 255, 255])),
                ("ControlPanel_close", cz0_pixels(32, 19, |_, _| [200, 200, 200, 255])),
                ("INDICATOR_ICON_640", indicator_sheet(320, 200, 2)),
            ],
        );
        let index = ResourceIndex::open(&root).expect("index");
        let names = index.named_entries();
        let config = GlobalConfig::with_frame(640, 360);
        let hud = discover_with_names(&index, &names, &config, None);
        assert_eq!(hud.skin(), HudSkin::ControlPanel);
        assert_eq!(
            hud.actions(),
            vec![
                HudAction::Skip,
                HudAction::Auto,
                HudAction::Save,
                HudAction::Load,
                HudAction::Menu,
                HudAction::Close
            ]
        );
        let layout = hud.layout(&config, None);
        assert_eq!(layout.bar.x, 640 - config.layout.indicator_right_margin(640) - 320);
        assert!(layout.hit(320.0, 350.0).is_some());
        let mut drawn = canvas::Canvas::new(640, 360).expect("canvas");
        hud.draw(
            &mut drawn,
            &layout,
            1.0,
            0,
            HudButtonState {
                auto: true,
                ..HudButtonState::default()
            },
        );
        assert!(drawn.has_visible_pixel());
        let _ = fs::remove_dir_all(&root);

        let root = temp_root("named");
        package(
            &root,
            &[
                ("hud_skip_640", cz0_pixels(40, 20, |_, _| [200, 0, 0, 255])),
                ("hud_auto_640", cz0_pixels(40, 20, |_, _| [0, 200, 0, 255])),
                ("hud_voice_640", cz0_pixels(40, 20, |_, _| [0, 0, 200, 255])),
                ("hud_menu_640", cz0_pixels(40, 20, |_, _| [200, 200, 0, 255])),
                ("hud_backlog_640", cz0_pixels(40, 20, |_, _| [0, 200, 200, 255])),
            ],
        );
        let index = ResourceIndex::open(&root).expect("index");
        let names = index.named_entries();
        let hud = discover_with_names(&index, &names, &config, None);
        assert_eq!(hud.skin(), HudSkin::NamedButtons);
        assert_eq!(hud.actions().len(), 5);
        assert!(hud.actions().contains(&HudAction::Voice));
        assert!(hud.actions().contains(&HudAction::Menu));
        assert!(hud.actions().contains(&HudAction::Backlog));
        let layout = hud.layout(&config, None);
        assert_eq!(layout.bar.width, 200);
        assert_eq!(layout.buttons.len(), 5);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_hud_assets_report_without_inventing_buttons() {
        let root = temp_root("missing");
        package(
            &root,
            &[("MWIN0", cz0_pixels(320, 120, |_, _| [10, 20, 30, 220]))],
        );
        let index = ResourceIndex::open(&root).expect("index");
        let names = index.named_entries();
        let config = GlobalConfig::with_frame(640, 360);
        let hud = discover_with_names(&index, &names, &config, None);
        assert_eq!(hud.skin(), HudSkin::None);
        assert!(hud.diagnostics.missing);
        assert!(hud.buttons().is_empty());
        assert!(!hud.layout(&config, None).visible);
        let window: MessageWindowPlan = discover_window(&index, &names, &config, None);
        let layout = window.layout(&config, 0, None);
        let summary = hud.summary(&config, Some(&layout));
        assert!(summary.contains("missing=true"));
        let _ = fs::remove_dir_all(&root);
    }

    use crate::scene::canvas;
}
