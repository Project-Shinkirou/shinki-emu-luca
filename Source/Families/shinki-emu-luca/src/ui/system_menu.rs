//! System menu, language list and confirmation state.
//!
//! The system menu chrome is discovered from configured entry names and the
//! executable's menu task classes: square icon sheets with normal/selected
//! cell rows, tall label lists with separate selected and description sheets,
//! or the full-screen background and overlay layers that back a list. Menu
//! actions are engine-generic routes; confirmations guard returning to the
//! title, clearing save data, switching language and exiting.

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::config::{GlobalConfig, LanguageOption, language_label, language_tag};
use crate::cz::Image;
use crate::exe::EngineProfile;
use crate::profile::ResourceIndex;

use crate::scene::canvas::Canvas;
use crate::text::render::FontFace;
use crate::ui::draw_image;
use crate::ui::input::{HitItem, HitShape};

const ALPHA_THRESHOLD: u8 = 16;
const MENU_DIM: [u8; 4] = [0, 48, 94, 185];
const CONFIRM_DIM: [u8; 4] = [0, 0, 0, 160];
const PANEL_FILL: [u8; 4] = [18, 28, 46, 235];
const PANEL_BORDER: [u8; 4] = [120, 170, 220, 255];
const FOCUS_FILL: [u8; 4] = [40, 90, 150, 230];
const TEXT_COLOR: [u8; 3] = [238, 242, 248];
const MUTED_COLOR: [u8; 3] = [170, 184, 200];
/// Relative margins and row pitch of the engine's 5+4 icon-grid menu.
const GRID_MARGIN_RATIO: f32 = 215.0 / 292.0;
const GRID_X_MARGIN_RATIO: f32 = 231.0 / 292.0;
const GRID_ROW_STEP_RATIO: f32 = 282.0 / 292.0;
/// Default selector flag word: item exists (low byte 0) and accepts input
/// (high byte non-zero), matching the engine's `cItemSelect` item flags.
const SELECTOR_ENABLED: u16 = 0x0100;

/// A rectangle in base-resolution or source-image coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SystemRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl SystemRect {
    pub fn contains(&self, x: f64, y: f64) -> bool {
        if !x.is_finite() || !y.is_finite() {
            return false;
        }
        let x0 = f64::from(self.x);
        let y0 = f64::from(self.y);
        x >= x0 && x < x0 + f64::from(self.width) && y >= y0 && y < y0 + f64::from(self.height)
    }

    pub fn center(&self) -> (i32, i32) {
        (
            self.x + i32::try_from(self.width / 2).unwrap_or(i32::MAX),
            self.y + i32::try_from(self.height / 2).unwrap_or(i32::MAX),
        )
    }

    pub fn bottom(&self) -> i32 {
        self.y.saturating_add(i32::try_from(self.height).unwrap_or(i32::MAX))
    }
}

/// Engine action routed by one system menu entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SystemMenuAction {
    Save,
    Load,
    Options,
    BackToTitle,
    Close,
    QuickSave,
    QuickLoad,
    Manual,
    Records,
    VoiceCollection,
    LanguageList,
    ClearSave,
    Exit,
    Unmapped,
}

impl SystemMenuAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Save => "save",
            Self::Load => "load",
            Self::Options => "options",
            Self::BackToTitle => "back_to_title",
            Self::Close => "close",
            Self::QuickSave => "quick_save",
            Self::QuickLoad => "quick_load",
            Self::Manual => "manual",
            Self::Records => "records",
            Self::VoiceCollection => "voice_collection",
            Self::LanguageList => "language_list",
            Self::ClearSave => "clear_save",
            Self::Exit => "exit",
            Self::Unmapped => "unmapped",
        }
    }

    pub fn needs_confirm(self) -> bool {
        matches!(self, Self::BackToTitle | Self::ClearSave | Self::Exit)
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::Save => "Save",
            Self::Load => "Load",
            Self::Options => "Options",
            Self::BackToTitle => "Title",
            Self::Close => "Return",
            Self::QuickSave => "Quick Save",
            Self::QuickLoad => "Quick Load",
            Self::Manual => "Manual",
            Self::Records => "Records",
            Self::VoiceCollection => "Voice Collection",
            Self::LanguageList => "Language",
            Self::ClearSave => "Clear Data",
            Self::Exit => "Exit",
            Self::Unmapped => "Item",
        }
    }
}

/// Confirmation dialog requested by a system menu or language action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SystemMenuConfirmKind {
    BackToTitle,
    ClearSave,
    Exit,
    LanguageSwitch(String),
}

impl SystemMenuConfirmKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::BackToTitle => "back_to_title",
            Self::ClearSave => "clear_save",
            Self::Exit => "exit",
            Self::LanguageSwitch(_) => "language_switch",
        }
    }

    pub fn prompt(&self) -> String {
        match self {
            Self::BackToTitle => "Return to the title screen?".to_string(),
            Self::ClearSave => "Clear all saved data and system data?".to_string(),
            Self::Exit => "Exit the game?".to_string(),
            Self::LanguageSwitch(language) => {
                format!("Switch language to {}?", language_label(&language_tag(language)))
            }
        }
    }
}

/// Layout family selected for the menu chrome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemMenuLayoutKind {
    Grid,
    IconRow,
    VerticalList,
    Fallback,
}

impl SystemMenuLayoutKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Grid => "grid",
            Self::IconRow => "icon_row",
            Self::VerticalList => "list",
            Self::Fallback => "fallback",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemMenuDiagnostics {
    pub layout: &'static str,
    pub background: bool,
    pub overlays: usize,
    pub menu_sheet: bool,
    pub selected_sheet: bool,
    pub text_sheet: bool,
    pub columns: usize,
    pub groups: usize,
    pub items: usize,
    pub manual_images: usize,
    pub profile_classes: usize,
    pub profile_images: usize,
    pub profile_templates: usize,
    pub task_system_menu: bool,
    pub task_back_to_title: bool,
    pub task_language_list: bool,
    pub task_language_indicator: bool,
    pub task_clear_save: bool,
    pub task_manual: bool,
    pub class_system_menu: bool,
    pub class_back_to_title: bool,
    pub class_language_list: bool,
    pub class_language_indicator: bool,
    pub class_clear_save: bool,
    pub class_manual: bool,
    pub missing: bool,
    pub fallback: bool,
}

impl Default for SystemMenuDiagnostics {
    fn default() -> Self {
        Self {
            layout: "fallback",
            background: false,
            overlays: 0,
            menu_sheet: false,
            selected_sheet: false,
            text_sheet: false,
            columns: 0,
            groups: 0,
            items: 0,
            manual_images: 0,
            profile_classes: 0,
            profile_images: 0,
            profile_templates: 0,
            task_system_menu: false,
            task_back_to_title: false,
            task_language_list: false,
            task_language_indicator: false,
            task_clear_save: false,
            task_manual: false,
            class_system_menu: false,
            class_back_to_title: false,
            class_language_list: false,
            class_language_indicator: false,
            class_clear_save: false,
            class_manual: false,
            missing: true,
            fallback: true,
        }
    }
}

/// One localized or literal menu item positioned on the base canvas.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemMenuItem {
    pub action: SystemMenuAction,
    pub label: String,
    pub group: usize,
    pub column: usize,
    pub row_index: usize,
    /// Destination rectangle on the base canvas.
    pub rect: SystemRect,
    /// Source cell in the normal sheet (or list sheet).
    pub normal_source: SystemRect,
    /// Source cell in the selected sheet; falls back to `normal_source`.
    pub selected_source: SystemRect,
    /// Selector flag word (`cItemSelect` item flags): the low byte must be
    /// zero for the item to exist and the high byte non-zero for it to accept
    /// pointer/keyboard activation.
    pub selector_flags: u16,
}

impl SystemMenuItem {
    pub fn center(&self) -> (i32, i32) {
        self.rect.center()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RowBand {
    y: u32,
    height: u32,
}

/// Discovered system-menu assets and derived layout for the base canvas.
#[derive(Clone)]
pub struct SystemMenuPlan {
    pub background: Option<Arc<Image>>,
    pub overlays: Vec<Arc<Image>>,
    pub sheet: Option<Arc<Image>>,
    pub selected_sheet: Option<Arc<Image>>,
    pub text_sheet: Option<Arc<Image>>,
    pub manual_names: Vec<String>,
    pub(crate) book: super::manual::Book,
    pub language_options: Vec<LanguageOption>,
    pub kind: SystemMenuLayoutKind,
    pub columns: usize,
    pub groups: usize,
    pub items: Vec<SystemMenuItem>,
    pub diagnostics: SystemMenuDiagnostics,
    list_rows: Vec<RowBand>,
    text_rows: Vec<RowBand>,
    sheet_name: Option<String>,
    sheet_origin: SystemRect,
}

impl std::fmt::Debug for SystemMenuPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemMenuPlan")
            .field("kind", &self.kind)
            .field("items", &self.items.len())
            .field("diagnostics", &self.diagnostics)
            .finish()
    }
}

impl SystemMenuPlan {
    pub fn empty() -> Self {
        Self {
            background: None,
            overlays: Vec::new(),
            sheet: None,
            selected_sheet: None,
            text_sheet: None,
            manual_names: Vec::new(),
            book: Default::default(),
            language_options: Vec::new(),
            kind: SystemMenuLayoutKind::Fallback,
            columns: 0,
            groups: 0,
            items: Vec::new(),
            diagnostics: SystemMenuDiagnostics::default(),
            list_rows: Vec::new(),
            text_rows: Vec::new(),
            sheet_name: None,
            sheet_origin: SystemRect::default(),
        }
    }

    pub fn has_chrome(&self) -> bool {
        self.sheet.is_some()
    }

    pub fn item_count(&self) -> usize {
        self.items.len()
    }

    /// Source name selected for the menu sheet, when one was discovered.
    pub fn sheet_name(&self) -> Option<&str> {
        self.sheet_name.as_deref()
    }

    /// Build the layout for the configured base resolution.
    pub fn layout(&self, config: &GlobalConfig) -> SystemMenuLayout {
        let (base_width, base_height) = (config.screen.base_width.max(1), config.screen.base_height.max(1));
        let mut items = Vec::with_capacity(self.items.len());
        for item in &self.items {
            let rect = match self.kind {
                SystemMenuLayoutKind::VerticalList => {
                    let (x, y, scale) = self.list_origin(config);
                    let band = self.list_rows.get(item.row_index).copied().unwrap_or(RowBand {
                        y: item.normal_source.y.max(0) as u32,
                        height: item.normal_source.height,
                    });
                    SystemRect {
                        x,
                        y: y + (band.y as f32 * scale).round() as i32,
                        width: ((self.sheet.as_ref().map_or(base_width, |img| img.width)) as f32 * scale).round().max(1.0) as u32,
                        height: (band.height as f32 * scale).round().max(1.0) as u32,
                    }
                }
                SystemMenuLayoutKind::Grid | SystemMenuLayoutKind::IconRow => {
                    if self.kind == SystemMenuLayoutKind::Grid
                        && self.columns == 5
                        && self.groups == 2
                        && self.items.len() == 9
                    {
                        let cell = self.grid_cell_size().max(1) as i32;
                        let margin = (cell as f32 * GRID_MARGIN_RATIO).round() as i32;
                        let margin_x = (cell as f32 * GRID_X_MARGIN_RATIO).round() as i32;
                        let row_step = (cell as f32 * GRID_ROW_STEP_RATIO).round() as i32;
                        let second_row = (base_width as i32 - 4 * cell) / 2;
                        let x = if item.group == 0 {
                            margin_x + item.column as i32 * cell
                        } else {
                            second_row + item.column as i32 * cell
                        };
                        let y = margin + item.group as i32 * row_step;
                        SystemRect {
                            x,
                            y,
                            width: cell.max(1) as u32,
                            height: cell.max(1) as u32,
                        }
                    } else {
                        let origin = self.sheet_origin;
                        let source = item.normal_source;
                        SystemRect {
                            x: origin.x + (source.x as f32 * self.sheet_scale(config)).round() as i32,
                            y: origin.y + (source.y as f32 * self.sheet_scale(config)).round() as i32,
                            width: (source.width as f32 * self.sheet_scale(config)).round().max(1.0) as u32,
                            height: (source.height as f32 * self.sheet_scale(config)).round().max(1.0) as u32,
                        }
                    }
                }
                SystemMenuLayoutKind::Fallback => {
                    let origin = fallback_origin(base_width, base_height);
                    let count = self.items.len().max(1);
                    let row_height = (origin.height / count as u32).max(1);
                    SystemRect {
                        x: origin.x,
                        y: origin.y + (item.row_index as u32 * row_height) as i32,
                        width: origin.width,
                        height: row_height,
                    }
                }
            };
            items.push(SystemMenuItem {
                rect,
                ..item.clone()
            });
        }
        SystemMenuLayout {
            items,
            base_width,
            base_height,
        }
    }

    fn grid_cell_size(&self) -> u32 {
        let Some(sheet) = self.sheet.as_ref() else {
            return 1;
        };
        let columns = self.columns.max(1) as u32;
        let rows = (self.groups.saturating_mul(2)).max(1) as u32;
        (sheet.width / columns)
            .min(sheet.height / rows)
            .max(1)
    }

    fn sheet_scale(&self, config: &GlobalConfig) -> f32 {
        let (base_width, base_height) = (config.screen.base_width.max(1) as f32, config.screen.base_height.max(1) as f32);
        let Some(sheet) = self.sheet.as_ref() else {
            return 1.0;
        };
        (base_width / sheet.width.max(1) as f32)
            .min(base_height / sheet.height.max(1) as f32)
            .max(0.0001)
    }

    fn list_origin(&self, config: &GlobalConfig) -> (i32, i32, f32) {
        let (base_width, base_height) = (config.screen.base_width.max(1), config.screen.base_height.max(1));
        let Some(sheet) = self.sheet.as_ref() else {
            return (0, 0, 1.0);
        };
        let scale = (base_height as f32 / sheet.height.max(1) as f32)
            .min(base_width as f32 / sheet.width.max(1) as f32)
            .clamp(0.0001, 1.0);
        let x = (base_width / 32) as i32;
        let height = (sheet.height as f32 * scale).round() as i32;
        let y = (base_height as i32 - height) / 2;
        (x, y, scale)
    }

    /// Draw the menu chrome and focused item into `canvas`.
    pub fn draw(
        &self,
        canvas: &mut Canvas,
        config: &GlobalConfig,
        state: &SystemMenuState,
        font: Option<&FontFace>,
    ) {
        match self.kind {
            SystemMenuLayoutKind::VerticalList => self.draw_list(canvas, config, state, font),
            SystemMenuLayoutKind::Grid | SystemMenuLayoutKind::IconRow => {
                self.draw_sheet(canvas, config, state, font)
            }
            SystemMenuLayoutKind::Fallback => self.draw_fallback(canvas, config, state, font),
        }
    }

    fn draw_list(
        &self,
        canvas: &mut Canvas,
        config: &GlobalConfig,
        state: &SystemMenuState,
        _font: Option<&FontFace>,
    ) {
        if let Some(background) = self.background.as_ref() {
            draw_region(canvas, background, whole_image(background), whole_canvas(canvas));
        } else {
            canvas.fill_rect(0, 0, canvas.width, canvas.height, MENU_DIM);
        }
        for overlay in &self.overlays {
            draw_region(canvas, overlay, whole_image(overlay), whole_canvas(canvas));
        }
        let layout = self.layout(config);
        let (x, y, scale) = self.list_origin(config);
        let Some(sheet) = self.sheet.as_ref() else {
            return;
        };
        for (index, item) in layout.items.iter().enumerate() {
            let focused = index == state.focus;
            let use_selected = focused && self.selected_sheet.is_some();
            let image = if use_selected {
                self.selected_sheet.as_ref().unwrap_or(sheet)
            } else {
                sheet
            };
            let source = if use_selected {
                item.selected_source
            } else {
                item.normal_source
            };
            let dest = if use_selected {
                SystemRect {
                    x,
                    y: y + (source.y as f32 * scale).round() as i32,
                    width: (image.width as f32 * scale).round().max(1.0) as u32,
                    height: (source.height as f32 * scale).round().max(1.0) as u32,
                }
            } else {
                item.rect
            };
            draw_region(canvas, image, source, dest);
        }
        if let Some(text_sheet) = self.text_sheet.as_ref()
            && let Some(item) = layout.items.get(state.focus)
            && let Some(band) = self.text_rows.get(item.row_index).copied()
        {
            let desc_x = x
                + (sheet.width as f32 * scale).round() as i32
                + (config.screen.base_width.max(1) / 32) as i32;
            let source = SystemRect {
                x: 0,
                y: band.y as i32,
                width: text_sheet.width,
                height: band.height,
            };
            let dest = SystemRect {
                x: desc_x,
                y: y + (band.y as f32 * scale).round() as i32,
                width: (text_sheet.width as f32 * scale).round().max(1.0) as u32,
                height: (band.height as f32 * scale).round().max(1.0) as u32,
            };
            draw_region(canvas, text_sheet, source, dest);
        }
    }

    fn draw_sheet(
        &self,
        canvas: &mut Canvas,
        config: &GlobalConfig,
        state: &SystemMenuState,
        _font: Option<&FontFace>,
    ) {
        canvas.fill_rect(0, 0, canvas.width, canvas.height, MENU_DIM);
        let Some(sheet) = self.sheet.as_ref() else {
            return;
        };
        let layout = self.layout(config);
        for (index, item) in layout.items.iter().enumerate() {
            let focused = index == state.focus;
            let source = if focused {
                item.selected_source
            } else {
                item.normal_source
            };
            draw_region(canvas, sheet, source, item.rect);
        }
    }

    fn draw_fallback(
        &self,
        canvas: &mut Canvas,
        config: &GlobalConfig,
        state: &SystemMenuState,
        font: Option<&FontFace>,
    ) {
        canvas.fill_rect(0, 0, canvas.width, canvas.height, MENU_DIM);
        let layout = self.layout(config);
        let (base_width, base_height) = (config.screen.base_width.max(1) as f32, config.screen.base_height.max(1) as f32);
        let panel = SystemRect {
            x: (base_width / 4.0) as i32,
            y: (base_height / 6.0) as i32,
            width: (base_width / 2.0).max(1.0) as u32,
            height: (base_height * 2.0 / 3.0).max(1.0) as u32,
        };
        draw_panel(canvas, panel);
        for (index, item) in layout.items.iter().enumerate() {
            if index == state.focus {
                canvas.fill_rect(item.rect.x, item.rect.y, item.rect.width, item.rect.height, FOCUS_FILL);
            }
            if let Some(font) = font {
                let (cx, cy) = item.center();
                let width = measure_font(font, &item.label);
                font.draw_text(
                    canvas,
                    &item.label,
                    cx - width / 2,
                    cy - i32::from(font.size() / 2),
                    TEXT_COLOR,
                    1.0,
                );
            }
        }
    }

    /// Draw the confirmation dialog over the active menu.
    pub fn draw_confirm(
        canvas: &mut Canvas,
        config: &GlobalConfig,
        prompt: &str,
        yes_focused: bool,
        font: Option<&FontFace>,
    ) {
        Self::draw_labeled_confirm(canvas,config,prompt,yes_focused,font,["Yes","No"]);
    }

    pub(crate) fn draw_labeled_confirm(
        canvas: &mut Canvas, config:&GlobalConfig, prompt:&str, yes_focused:bool,
        font:Option<&FontFace>, labels:[&str;2],
    ) {
        canvas.fill_rect(0, 0, canvas.width, canvas.height, CONFIRM_DIM);
        let layout = confirm_layout(config);
        draw_panel(canvas, layout.panel);
        if let Some(font) = font {
            let width = measure_font(font, prompt);
            let (cx, _cy) = layout.panel.center();
            font.draw_text(
                canvas,
                prompt,
                cx - width / 2,
                layout.panel.y + (config.screen.base_height.max(1) / 12) as i32,
                TEXT_COLOR,
                1.0,
            );
            for (label, rect, focused) in [
                (labels[0], layout.yes, yes_focused),
                (labels[1], layout.no, !yes_focused),
            ] {
                let color = if focused { TEXT_COLOR } else { MUTED_COLOR };
                let w = measure_font(font, label);
                let (bx, by) = rect.center();
                font.draw_text(canvas, label, bx - w / 2, by - i32::from(font.size() / 2), color, 1.0);
            }

        }
        if yes_focused {
            canvas.fill_rect(layout.yes.x, layout.yes.bottom() - 2, layout.yes.width, 2, PANEL_BORDER);
        } else {
            canvas.fill_rect(layout.no.x, layout.no.bottom() - 2, layout.no.width, 2, PANEL_BORDER);
        }
    }

    /// Summary of discovered chrome, layout and diagnostics.
    pub fn summary(&self, config: &GlobalConfig) -> String {
        let size = |image: &Option<Arc<Image>>| {
            image
                .as_ref()
                .map_or((0, 0), |value| (value.width, value.height))
        };
        let (bg_w, bg_h) = size(&self.background);
        let (menu_w, menu_h) = size(&self.sheet);
        let (sel_w, sel_h) = size(&self.selected_sheet);
        let (text_w, text_h) = size(&self.text_sheet);
        let layout = self.layout(config);
        let mut hash = FNV_OFFSET;
        for item in &layout.items {
            let line = format!(
                "{}:{}:{}:{}:{}:{}:{}:{}:{}:{}",
                item.action.label(),
                item.rect.x,
                item.rect.y,
                item.rect.width,
                item.rect.height,
                item.normal_source.x,
                item.normal_source.y,
                item.normal_source.width,
                item.normal_source.height,
                item.selected_source.y,
            );
            hash = fnv1a64_step(hash, line.as_bytes());
            hash = fnv1a64_step(hash, b"|");
        }
        format!(
            "kind={} bg={}x{} overlays={} menu={}x{} selected={}x{} text={}x{} columns={} groups={} items={} manual={} profile_classes={} profile_images={} templates={} tasks={},{},{},{},{},{} classes={},{},{},{},{},{} missing={} fallback={} layout_hash={:016x}",
            self.diagnostics.layout,
            bg_w,
            bg_h,
            self.overlays.len(),
            menu_w,
            menu_h,
            sel_w,
            sel_h,
            text_w,
            text_h,
            self.columns,
            self.groups,
            self.items.len(),
            self.manual_names.len(),
            self.diagnostics.profile_classes,
            self.diagnostics.profile_images,
            self.diagnostics.profile_templates,
            self.diagnostics.task_system_menu,
            self.diagnostics.task_back_to_title,
            self.diagnostics.task_language_list,
            self.diagnostics.task_language_indicator,
            self.diagnostics.task_clear_save,
            self.diagnostics.task_manual,
            self.diagnostics.class_system_menu,
            self.diagnostics.class_back_to_title,
            self.diagnostics.class_language_list,
            self.diagnostics.class_language_indicator,
            self.diagnostics.class_clear_save,
            self.diagnostics.class_manual,
            self.diagnostics.missing,
            self.diagnostics.fallback,
            hash,
        )
    }

    /// Stable language selection summary for baselines.
    pub fn language_summary(&self, config: &GlobalConfig) -> String {
        let current = config.language_tag();
        let tags: Vec<String> = self
            .language_options
            .iter()
            .map(|option| option.tag.clone())
            .collect();
        format!(
            "current={} languages={} tags={} indicator={} task_language_list={} task_language_indicator={}",
            current,
            tags.len(),
            if tags.is_empty() { "none".to_string() } else { tags.join(",") },
            self.diagnostics.task_language_indicator || self.diagnostics.class_language_indicator,
            self.diagnostics.task_language_list,
            self.diagnostics.task_language_indicator,
        )
    }

    /// Draw a small corner indicator for the active language.
    pub fn draw_language_indicator(
        canvas: &mut Canvas,
        config: &GlobalConfig,
        font: Option<&FontFace>,
    ) {
        let label = config.language_tag().to_ascii_uppercase();
        let (base_width, _base_height) = (config.screen.base_width.max(1), config.screen.base_height.max(1));
        let width = (base_width / 16).max(32);
        let height = (base_width / 48).max(16);
        let rect = SystemRect {
            x: (base_width as i32 - width as i32 - (base_width / 64) as i32).max(0),
            y: base_width as i32 / 64,
            width,
            height,
        };
        canvas.fill_rect(rect.x, rect.y, rect.width, rect.height, PANEL_FILL);
        if let Some(font) = font {
            let w = measure_font(font, &label);
            font.draw_text(
                canvas,
                &label,
                rect.x + (rect.width as i32 - w) / 2,
                rect.y + (rect.height as i32 - i32::from(font.size())) / 2,
                TEXT_COLOR,
                1.0,
            );
        }
    }
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

fn fnv1a64_step(hash: u64, bytes: &[u8]) -> u64 {
    let mut value = hash;
    for byte in bytes {
        value ^= u64::from(*byte);
        value = value.wrapping_mul(0x0000_0100_0000_01b3);
    }
    value
}

/// Menu layout after base-resolution placement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemMenuLayout {
    pub items: Vec<SystemMenuItem>,
    pub base_width: u32,
    pub base_height: u32,
}

impl SystemMenuLayout {
    pub fn hit(&self, x: f64, y: f64) -> Option<usize> {
        self.items
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, item)| {
                HitItem::new(HitShape::rect(
                    f64::from(item.rect.x),
                    f64::from(item.rect.y),
                    f64::from(item.rect.width),
                    f64::from(item.rect.height),
                ))
                .with_selector_flags(item.selector_flags)
                .contains(x, y)
                .then_some(index)
            })
    }
}

/// Confirmation dialog geometry in base-resolution coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfirmLayout {
    pub panel: SystemRect,
    pub yes: SystemRect,
    pub no: SystemRect,
}

pub fn confirm_layout(config: &GlobalConfig) -> ConfirmLayout {
    let base_width = config.screen.base_width.max(1);
    let base_height = config.screen.base_height.max(1);
    let width = (base_width / 3).max(160).min(base_width);
    let height = (base_height / 4).max(96).min(base_height);
    let x = (base_width as i32 - width as i32) / 2;
    let y = (base_height as i32 - height as i32) / 2;
    let button_w = (width / 4).max(48).min(width / 2);
    let button_h = (height / 5).max(28).min(height / 2);
    let button_y = y + height as i32 - button_h as i32 - (height / 12) as i32;
    let gap = ((width / 24).max(12)) as i32;
    ConfirmLayout {
        panel: SystemRect {
            x,
            y,
            width,
            height,
        },
        yes: SystemRect {
            x: x + width as i32 / 2 - button_w as i32 - gap / 2,
            y: button_y,
            width: button_w,
            height: button_h,
        },
        no: SystemRect {
            x: x + width as i32 / 2 + gap / 2,
            y: button_y,
            width: button_w,
            height: button_h,
        },
    }
}

/// One confirmation result from the menu state machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SystemMenuOutcome {
    Unchanged,
    Focused(usize),
    ConfirmOpened(SystemMenuConfirmKind),
    ConfirmCancelled,
    Confirmed(SystemMenuConfirmKind),
    Action(SystemMenuAction),
    Closed,
}

impl SystemMenuOutcome {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Unchanged => "unchanged",
            Self::Focused(_) => "focused",
            Self::ConfirmOpened(kind) => kind.label(),
            Self::ConfirmCancelled => "confirm_cancelled",
            Self::Confirmed(kind) => match kind {
                SystemMenuConfirmKind::BackToTitle => "confirmed_back_to_title",
                SystemMenuConfirmKind::ClearSave => "confirmed_clear_save",
                SystemMenuConfirmKind::Exit => "confirmed_exit",
                SystemMenuConfirmKind::LanguageSwitch(_) => "confirmed_language",
            },
            Self::Action(action) => action.label(),
            Self::Closed => "closed",
        }
    }
}

/// Keyboard/pointer state of the system menu overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemMenuState {
    pub open: bool,
    pub focus: usize,
    pub confirm: Option<SystemMenuConfirmKind>,
    pub confirm_yes: bool,
    pub moves: usize,
    pub routes: usize,
    pub confirms_opened: usize,
    pub confirms_cancelled: usize,
    pub closes: usize,
}

impl Default for SystemMenuState {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemMenuState {
    pub fn new() -> Self {
        Self {
            open: true,
            focus: 0,
            confirm: None,
            confirm_yes: true,
            moves: 0,
            routes: 0,
            confirms_opened: 0,
            confirms_cancelled: 0,
            closes: 0,
        }
    }

    pub fn confirm(&self) -> Option<&SystemMenuConfirmKind> {
        self.confirm.as_ref()
    }

    /// Open a confirmation directly (used by menu shortcuts).
    pub fn open_confirm(&mut self, kind: SystemMenuConfirmKind) -> SystemMenuOutcome {
        if !self.open {
            return SystemMenuOutcome::Unchanged;
        }
        self.confirms_opened = self.confirms_opened.saturating_add(1);
        self.confirm_yes = true;
        self.confirm = Some(kind.clone());
        SystemMenuOutcome::ConfirmOpened(kind)
    }

    fn resolve_confirm(&mut self, yes: bool) -> SystemMenuOutcome {
        let Some(kind) = self.confirm.take() else {
            return SystemMenuOutcome::Unchanged;
        };
        if yes {
            self.routes = self.routes.saturating_add(1);
            SystemMenuOutcome::Confirmed(kind)
        } else {
            self.confirms_cancelled = self.confirms_cancelled.saturating_add(1);
            SystemMenuOutcome::ConfirmCancelled
        }
    }

    fn handle_confirm_key(&mut self, key: &str) -> Option<SystemMenuOutcome> {
        match key {
            "ArrowLeft" | "KeyA" | "ArrowUp" | "KeyW" => {
                self.confirm_yes = true;
                Some(SystemMenuOutcome::Unchanged)
            }
            "ArrowRight" | "KeyD" | "ArrowDown" | "KeyS" => {
                self.confirm_yes = false;
                Some(SystemMenuOutcome::Unchanged)
            }
            "Enter" | "NumpadEnter" | "Space" | "KeyZ" => {
                Some(self.resolve_confirm(self.confirm_yes))
            }
            "Escape" | "Backspace" | "KeyX" => Some(self.resolve_confirm(false)),
            _ => Some(SystemMenuOutcome::Unchanged),
        }
    }

    pub fn handle_key(&mut self, key: &str, plan: &SystemMenuPlan) -> SystemMenuOutcome {
        if !self.open {
            return SystemMenuOutcome::Unchanged;
        }
        if self.confirm.is_some() {
            return self.handle_confirm_key(key).unwrap_or(SystemMenuOutcome::Unchanged);
        }
        let count = plan.items.len();
        match key {
            "ArrowUp" | "KeyW" => {
                if count > 0 {
                    self.focus = if self.focus == 0 { count - 1 } else { self.focus - 1 };
                    self.moves = self.moves.saturating_add(1);
                }
                SystemMenuOutcome::Focused(self.focus)
            }
            "ArrowDown" | "KeyS" => {
                if count > 0 {
                    self.focus = (self.focus + 1) % count;
                    self.moves = self.moves.saturating_add(1);
                }
                SystemMenuOutcome::Focused(self.focus)
            }
            "Enter" | "NumpadEnter" | "Space" | "KeyZ" => {
                let Some(item) = plan.items.get(self.focus) else {
                    return SystemMenuOutcome::Unchanged;
                };
                if !selector_flags_accept(item.selector_flags) {
                    return SystemMenuOutcome::Unchanged;
                }
                self.activate(item.action)
            }
            "Escape" | "Backspace" | "KeyX" => {
                self.open = false;
                self.closes = self.closes.saturating_add(1);
                SystemMenuOutcome::Closed
            }
            "KeyL" => {
                self.routes = self.routes.saturating_add(1);
                SystemMenuOutcome::Action(SystemMenuAction::LanguageList)
            }
            "Delete" | "KeyC" => self.open_confirm(SystemMenuConfirmKind::ClearSave),
            _ => SystemMenuOutcome::Unchanged,
        }
    }

    fn activate(&mut self, action: SystemMenuAction) -> SystemMenuOutcome {
        match action {
            SystemMenuAction::BackToTitle => self.open_confirm(SystemMenuConfirmKind::BackToTitle),
            SystemMenuAction::ClearSave => self.open_confirm(SystemMenuConfirmKind::ClearSave),
            SystemMenuAction::Exit => self.open_confirm(SystemMenuConfirmKind::Exit),
            other => {
                self.routes = self.routes.saturating_add(1);
                SystemMenuOutcome::Action(other)
            }
        }
    }

    pub fn handle_pointer(
        &mut self,
        x: u32,
        y: u32,
        plan: &SystemMenuPlan,
        config: &GlobalConfig,
    ) -> SystemMenuOutcome {
        if !self.open {
            return SystemMenuOutcome::Unchanged;
        }
        let fx = f64::from(x);
        let fy = f64::from(y);
        if self.confirm.is_some() {
            let layout = confirm_layout(config);
            if layout.yes.contains(fx, fy) {
                self.confirm_yes = true;
                return self.resolve_confirm(true);
            }
            if layout.no.contains(fx, fy) {
                self.confirm_yes = false;
                return self.resolve_confirm(false);
            }
            return SystemMenuOutcome::Unchanged;
        }
        let layout = plan.layout(config);
        if let Some(index) = layout.hit(fx, fy) {
            self.focus = index;
            self.moves = self.moves.saturating_add(1);
            return self.activate(layout.items[index].action);
        }
        SystemMenuOutcome::Unchanged
    }
}

/// Language list layout in base-resolution coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanguageListLayout {
    pub panel: SystemRect,
    pub rows: Vec<SystemRect>,
}

pub fn language_list_layout(config: &GlobalConfig, rows: usize) -> LanguageListLayout {
    let base_width = config.screen.base_width.max(1);
    let base_height = config.screen.base_height.max(1);
    let count = rows.max(1) as u32;
    let row_height = (base_height / 12).max(28);
    let panel_width = (base_width / 2).max(240).min(base_width);
    let panel_height = (row_height * (count + 2)).min(base_height);
    let x = (base_width as i32 - panel_width as i32) / 2;
    let y = (base_height as i32 - panel_height as i32) / 2;
    let mut rects = Vec::with_capacity(rows);
    for index in 0..rows {
        rects.push(SystemRect {
            x: x + 8,
            y: y + (row_height as i32) * (index as i32 + 1),
            width: panel_width.saturating_sub(16),
            height: row_height.saturating_sub(4).max(1),
        });
    }
    LanguageListLayout {
        panel: SystemRect {
            x,
            y,
            width: panel_width,
            height: panel_height,
        },
        rows: rects,
    }
}

/// Outcome of one language list input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LanguageListOutcome {
    Unchanged,
    Focused(usize),
    ConfirmOpened(String),
    ConfirmCancelled,
    Confirmed(String),
    Closed,
}

impl LanguageListOutcome {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Unchanged => "unchanged",
            Self::Focused(_) => "focused",
            Self::ConfirmOpened(_) => "confirm_opened",
            Self::ConfirmCancelled => "confirm_cancelled",
            Self::Confirmed(_) => "confirmed",
            Self::Closed => "closed",
        }
    }
}

/// State machine of the language selection overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanguageListState {
    pub open: bool,
    pub focus: usize,
    pub confirm: Option<String>,
    pub confirm_yes: bool,
    pub moves: usize,
    pub confirms: usize,
    pub closes: usize,
    pub selected: Option<String>,
}

impl Default for LanguageListState {
    fn default() -> Self {
        Self::new()
    }
}

impl LanguageListState {
    pub fn new() -> Self {
        Self {
            open: true,
            focus: 0,
            confirm: None,
            confirm_yes: true,
            moves: 0,
            confirms: 0,
            closes: 0,
            selected: None,
        }
    }

    fn resolve_confirm(&mut self, yes: bool) -> LanguageListOutcome {
        let Some(code) = self.confirm.take() else {
            return LanguageListOutcome::Unchanged;
        };
        if yes {
            self.selected = Some(code.clone());
            LanguageListOutcome::Confirmed(code)
        } else {
            LanguageListOutcome::ConfirmCancelled
        }
    }

    pub fn handle_key(&mut self, key: &str, options: &[LanguageOption]) -> LanguageListOutcome {
        if !self.open {
            return LanguageListOutcome::Unchanged;
        }
        if self.confirm.is_some() {
            return match key {
                "ArrowLeft" | "KeyA" | "ArrowUp" | "KeyW" => {
                    self.confirm_yes = true;
                    LanguageListOutcome::Unchanged
                }
                "ArrowRight" | "KeyD" | "ArrowDown" | "KeyS" => {
                    self.confirm_yes = false;
                    LanguageListOutcome::Unchanged
                }
                "Enter" | "NumpadEnter" | "Space" | "KeyZ" => {
                    self.resolve_confirm(self.confirm_yes)
                }
                "Escape" | "Backspace" | "KeyX" => self.resolve_confirm(false),
                _ => LanguageListOutcome::Unchanged,
            };
        }
        let count = options.len().max(1);
        match key {
            "ArrowUp" | "KeyW" => {
                self.focus = if self.focus == 0 { count - 1 } else { self.focus - 1 };
                self.moves = self.moves.saturating_add(1);
                LanguageListOutcome::Focused(self.focus)
            }
            "ArrowDown" | "KeyS" => {
                self.focus = (self.focus + 1) % count;
                self.moves = self.moves.saturating_add(1);
                LanguageListOutcome::Focused(self.focus)
            }
            "Enter" | "NumpadEnter" | "Space" | "KeyZ" => {
                let Some(option) = options.get(self.focus) else {
                    return LanguageListOutcome::Unchanged;
                };
                self.confirm_yes = true;
                self.confirm = Some(option.language.clone());
                self.confirms = self.confirms.saturating_add(1);
                LanguageListOutcome::ConfirmOpened(option.language.clone())
            }
            "Escape" | "Backspace" | "KeyX" => {
                self.open = false;
                self.closes = self.closes.saturating_add(1);
                LanguageListOutcome::Closed
            }
            _ => LanguageListOutcome::Unchanged,
        }
    }

    pub fn handle_pointer(
        &mut self,
        x: u32,
        y: u32,
        config: &GlobalConfig,
        options: &[LanguageOption],
    ) -> LanguageListOutcome {
        if !self.open {
            return LanguageListOutcome::Unchanged;
        }
        let fx = f64::from(x);
        let fy = f64::from(y);
        if self.confirm.is_some() {
            let layout = confirm_layout(config);
            if layout.yes.contains(fx, fy) {
                self.confirm_yes = true;
                return self.resolve_confirm(true);
            }
            if layout.no.contains(fx, fy) {
                self.confirm_yes = false;
                return self.resolve_confirm(false);
            }
            return LanguageListOutcome::Unchanged;
        }
        let layout = language_list_layout(config, options.len());
        if let Some(index) = layout.rows.iter().position(|rect| rect.contains(fx, fy))
            && let Some(option) = options.get(index)
        {
            self.focus = index;
            self.moves = self.moves.saturating_add(1);
            self.confirm_yes = true;
            self.confirm = Some(option.language.clone());
            self.confirms = self.confirms.saturating_add(1);
            return LanguageListOutcome::ConfirmOpened(option.language.clone());
        }
        LanguageListOutcome::Unchanged
    }

    /// Draw the language selection panel and its confirmation.
    pub fn draw(
        &self,
        canvas: &mut Canvas,
        config: &GlobalConfig,
        options: &[LanguageOption],
        font: Option<&FontFace>,
    ) {
        canvas.fill_rect(0, 0, canvas.width, canvas.height, CONFIRM_DIM);
        let layout = language_list_layout(config, options.len());
        draw_panel(canvas, layout.panel);
        let row_height = layout.panel.height / (options.len().max(1) as u32 + 2);
        if let Some(font) = font {
            let title = "Language";
            let w = measure_font(font, title);
            font.draw_text(
                canvas,
                title,
                layout.panel.x + (layout.panel.width as i32 - w) / 2,
                layout.panel.y + (row_height / 4) as i32,
                TEXT_COLOR,
                1.0,
            );
        }
        for (index, option) in options.iter().enumerate() {
            let Some(rect) = layout.rows.get(index) else {
                continue;
            };
            if index == self.focus {
                canvas.fill_rect(rect.x, rect.y, rect.width, rect.height, FOCUS_FILL);
            }
            if let Some(font) = font {
                let label = if option.tag == config.language_tag() {
                    format!("{} *", option.label)
                } else {
                    option.label.clone()
                };
                font.draw_text(
                    canvas,
                    &label,
                    rect.x + 16,
                    rect.y + (rect.height as i32 - i32::from(font.size())) / 2,
                    TEXT_COLOR,
                    1.0,
                );
            }
        }
        if let Some(code) = self.confirm.as_ref() {
            let prompt = SystemMenuConfirmKind::LanguageSwitch(code.clone()).prompt();
            SystemMenuPlan::draw_confirm(canvas, config, &prompt, self.confirm_yes, font);
        }
    }
}

fn measure_font(font: &FontFace, text: &str) -> i32 {
    let metrics = font.metrics();
    let width: u32 = text
        .chars()
        .map(|ch| {
            u32::from(
                metrics
                    .width(ch as u32)
                    .unwrap_or_else(|| metrics.size()),
            )
        })
        .sum();
    i32::try_from(width).unwrap_or(i32::MAX)
}
fn whole_image(image: &Image) -> SystemRect {
    SystemRect {
        x: 0,
        y: 0,
        width: image.width,
        height: image.height,
    }
}

fn whole_canvas(canvas: &Canvas) -> SystemRect {
    SystemRect {
        x: 0,
        y: 0,
        width: canvas.width,
        height: canvas.height,
    }
}

fn draw_region(canvas: &mut Canvas, image: &Image, source: SystemRect, dest: SystemRect) {
    if source.width == 0 || source.height == 0 || dest.width == 0 || dest.height == 0 {
        return;
    }
    draw_image(
        canvas,
        image,
        source.x.max(0) as u32,
        source.y.max(0) as u32,
        source.width,
        source.height,
        dest.x,
        dest.y,
        dest.width,
        dest.height,
        1.0,
    );
}

fn draw_panel(canvas: &mut Canvas, rect: SystemRect) {
    canvas.fill_rect(rect.x, rect.y, rect.width, rect.height, PANEL_FILL);
    canvas.fill_rect(rect.x, rect.y, rect.width, 2, PANEL_BORDER);
    canvas.fill_rect(rect.x, rect.y + rect.height as i32 - 2, rect.width, 2, PANEL_BORDER);
    canvas.fill_rect(rect.x, rect.y, 2, rect.height, PANEL_BORDER);
    canvas.fill_rect(
        rect.x + rect.width as i32 - 2,
        rect.y,
        2,
        rect.height,
        PANEL_BORDER,
    );
}

fn fallback_origin(base_width: u32, base_height: u32) -> SystemRect {
    let width = (base_width / 2).max(160).min(base_width);
    let height = (base_height * 2 / 3).max(160).min(base_height);
    SystemRect {
        x: (base_width as i32 - width as i32) / 2,
        y: (base_height as i32 - height as i32) / 2,
        width,
        height,
    }
}

fn alpha_rows(image: &Image) -> Vec<RowBand> {
    let mut bands = Vec::new();
    let mut start: Option<u32> = None;
    for y in 0..image.height {
        let active = (0..image.width).any(|x| alpha_at(image, x, y) > ALPHA_THRESHOLD);
        match (active, start) {
            (true, None) => start = Some(y),
            (false, Some(from)) => {
                bands.push(RowBand {
                    y: from,
                    height: y - from,
                });
                start = None;
            }
            _ => {}
        }
    }
    if let Some(from) = start {
        bands.push(RowBand {
            y: from,
            height: image.height - from,
        });
    }
    bands
}

fn alpha_columns(image: &Image) -> Vec<(u32, u32)> {
    let mut bands = Vec::new();
    let mut start: Option<u32> = None;
    for x in 0..image.width {
        let active = (0..image.height).any(|y| alpha_at(image, x, y) > ALPHA_THRESHOLD);
        match (active, start) {
            (true, None) => start = Some(x),
            (false, Some(from)) => {
                bands.push((from, x - from));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(from) = start {
        bands.push((from, image.width - from));
    }
    bands
}

fn alpha_at(image: &Image, x: u32, y: u32) -> u8 {
    let at = (y as usize)
        .saturating_mul(image.width as usize)
        .saturating_add(x as usize)
        .saturating_mul(4)
        .saturating_add(3);
    image.pixels.get(at).copied().unwrap_or(0)
}

fn cell_has_content(image: &Image, rect: SystemRect) -> bool {
    let x0 = rect.x.max(0) as u32;
    let y0 = rect.y.max(0) as u32;
    let x1 = (rect.x + rect.width as i32).max(0) as u32;
    let y1 = (rect.y + rect.height as i32).max(0) as u32;
    for y in y0..y1.min(image.height) {
        for x in x0..x1.min(image.width) {
            if alpha_at(image, x, y) > ALPHA_THRESHOLD {
                return true;
            }
        }
    }
    false
}

fn cell_rect(columns: usize, rows: usize, column: usize, row: usize, width: u32, height: u32) -> SystemRect {
    let x0 = (column as u64 * u64::from(width) / columns.max(1) as u64) as u32;
    let x1 = ((column + 1) as u64 * u64::from(width) / columns.max(1) as u64) as u32;
    let y0 = (row as u64 * u64::from(height) / rows.max(1) as u64) as u32;
    let y1 = ((row + 1) as u64 * u64::from(height) / rows.max(1) as u64) as u32;
    SystemRect {
        x: x0 as i32,
        y: y0 as i32,
        width: x1.saturating_sub(x0).max(1),
        height: y1.saturating_sub(y0).max(1),
    }
}

fn grid_actions(total: usize, groups: usize, group_counts: &[usize]) -> Vec<SystemMenuAction> {
    if groups == 2 && group_counts.len() >= 2 && group_counts[0] == 5 && group_counts[1] == 4 {
        return vec![
            SystemMenuAction::Save,
            SystemMenuAction::Load,
            SystemMenuAction::VoiceCollection,
            SystemMenuAction::Options,
            SystemMenuAction::BackToTitle,
            SystemMenuAction::QuickSave,
            SystemMenuAction::QuickLoad,
            SystemMenuAction::Manual,
            SystemMenuAction::Exit,
        ];
    }
    let standard = [
        SystemMenuAction::Save,
        SystemMenuAction::Load,
        SystemMenuAction::Options,
        SystemMenuAction::BackToTitle,
        SystemMenuAction::Close,
        SystemMenuAction::QuickSave,
        SystemMenuAction::QuickLoad,
        SystemMenuAction::Manual,
        SystemMenuAction::VoiceCollection,
        SystemMenuAction::LanguageList,
        SystemMenuAction::ClearSave,
        SystemMenuAction::Exit,
    ];
    (0..total)
        .map(|index| standard.get(index).copied().unwrap_or(SystemMenuAction::Unmapped))
        .collect()
}

fn icon_row_actions(total: usize) -> Vec<SystemMenuAction> {
    let standard = [
        SystemMenuAction::Save,
        SystemMenuAction::Load,
        SystemMenuAction::Options,
        SystemMenuAction::BackToTitle,
        SystemMenuAction::Close,
        SystemMenuAction::QuickSave,
        SystemMenuAction::QuickLoad,
        SystemMenuAction::Manual,
        SystemMenuAction::VoiceCollection,
        SystemMenuAction::LanguageList,
        SystemMenuAction::ClearSave,
        SystemMenuAction::Exit,
    ];
    (0..total)
        .map(|index| standard.get(index).copied().unwrap_or(SystemMenuAction::Unmapped))
        .collect()
}

fn vertical_actions(total: usize) -> Vec<SystemMenuAction> {
    let standard = [
        SystemMenuAction::Save,
        SystemMenuAction::Load,
        SystemMenuAction::Options,
        SystemMenuAction::BackToTitle,
        SystemMenuAction::Manual,
        SystemMenuAction::Exit,
        SystemMenuAction::Close,
        SystemMenuAction::QuickSave,
        SystemMenuAction::QuickLoad,
        SystemMenuAction::VoiceCollection,
        SystemMenuAction::LanguageList,
        SystemMenuAction::ClearSave,
    ];
    (0..total)
        .map(|index| standard.get(index).copied().unwrap_or(SystemMenuAction::Unmapped))
        .collect()
}

fn base_lower(name: &str) -> String {
    name.rsplit('/').next().unwrap_or(name).to_ascii_lowercase()
}

fn image_rank(name: &str, referenced: &BTreeSet<u16>, index: &ResourceIndex) -> (u8, i32, String) {
    let word = index.image_word_of(name);
    let used = word.is_some_and(|id| referenced.contains(&id));
    let lower = base_lower(name);
    let lang_bonus = if lower.ends_with("_en")
        || lower.ends_with("_zc")
        || lower.ends_with("_cn")
        || lower.ends_with("_ja")
    {
        0
    } else {
        1
    };
    (u8::from(used), lang_bonus, name.to_string())
}

fn pick_best(
    names: &[String],
    referenced: &BTreeSet<u16>,
    index: &ResourceIndex,
) -> Option<String> {
    names
        .iter()
        .max_by(|left, right| image_rank(left, referenced, index).cmp(&image_rank(right, referenced, index)))
        .cloned()
}

/// Discover system menu chrome, language options and manual images.
pub fn discover_with_names(
    index: &ResourceIndex,
    names: &[String],
    config: &GlobalConfig,
    profile: Option<&EngineProfile>,
) -> SystemMenuPlan {
    let mut sorted: Vec<String> = names.to_vec();
    sorted.sort();
    let mut diagnostics = SystemMenuDiagnostics::default();
    if let Some(profile) = profile {
        let facts = profile.menu_facts();
        diagnostics.profile_classes = facts.task_classes.len();
        diagnostics.profile_images = facts
            .task_classes
            .iter()
            .map(|class| class.image_refs.len())
            .sum();
        diagnostics.profile_templates = profile
            .templates()
            .iter()
            .filter(|template| {
                let lower = template.to_ascii_lowercase();
                lower.contains("system") || lower.contains("language") || lower.contains("manual")
            })
            .count();
        let has_task = |name: &str| profile.tasks().iter().any(|task| task == name);
        let has_class = |name: &str| {
            profile
                .classes()
                .iter()
                .any(|class| class.split('@').next() == Some(name))
        };
        diagnostics.task_system_menu = has_task("SystemMenu");
        diagnostics.task_back_to_title = has_task("BackToTitle");
        diagnostics.task_language_list = has_task("LanguageList");
        diagnostics.task_language_indicator = has_task("LanguageIndicator");
        diagnostics.task_clear_save = has_task("ClearSave");
        diagnostics.task_manual = has_task("Manual") || has_task("ManualHelp");
        diagnostics.class_system_menu = has_class("cSystemMenu");
        diagnostics.class_back_to_title = has_class("cBackToTitle");
        diagnostics.class_language_list = has_class("cLanguageList");
        diagnostics.class_language_indicator = has_class("cLanguageIndicator");
        diagnostics.class_clear_save = has_class("cClearSave");
        diagnostics.class_manual = has_class("cManual") || has_class("cHelp");
    }
    let mut referenced: BTreeSet<u16> = BTreeSet::new();
    if let Some(profile) = profile {
        for class in &profile.menu_facts().task_classes {
            for reference in &class.image_refs {
                referenced.insert(reference.id);
            }
        }
    }
    let mut backgrounds: Vec<String> = Vec::new();
    let mut overlays: Vec<String> = Vec::new();
    let mut list_candidates: Vec<String> = Vec::new();
    let mut selected_candidates: Vec<String> = Vec::new();
    let mut text_candidates: Vec<String> = Vec::new();
    let mut sheet_candidates: Vec<String> = Vec::new();
    let mut icon_candidates: Vec<String> = Vec::new();
    let book=super::manual::Book::discover(&sorted,config,|name| {
        index.image_size(name).is_some_and(|(w,h)|w>0 && h>0)
    });
    let manual_names=book.names();
    for name in &sorted {
        let base = base_lower(name);
        let system_menu = base.contains("system") && base.contains("menu");
        let system_bg = base.contains("system") && base.contains("bg");
        if system_bg && !base.contains("pv") && !base.contains("text") {
            if base == "system_bg"
                || base.ends_with("bg0")
                || !base.chars().any(|ch| ch.is_ascii_digit())
            {
                backgrounds.push(name.clone());
            } else {
                overlays.push(name.clone());
            }
            continue;
        }
        if system_menu {
            if base.ends_with("_on") || base.ends_with("on") && base.contains("_on") {
                selected_candidates.push(name.clone());
            } else if base.contains("text") {
                text_candidates.push(name.clone());
            } else if base.contains("icon") {
                icon_candidates.push(name.clone());
            } else if base.contains("menu") && index.image_size(name).is_some_and(|(w, h)| h > w) {
                list_candidates.push(name.clone());
            } else {
                sheet_candidates.push(name.clone());
            }
            continue;
        }
        if base.contains("systemmenu") {
            sheet_candidates.push(name.clone());
            continue;
        }
        if base.contains("system") && base.contains("icon") {
            icon_candidates.push(name.clone());
        }
    }
    if selected_candidates.is_empty() {
        for name in &sorted {
            let base = base_lower(name);
            if base.contains("system")
                && base.contains("menu")
                && (base.ends_with("_on") || base.contains("_on"))
            {
                selected_candidates.push(name.clone());
            }
        }
    }
    if text_candidates.is_empty() {
        for name in &sorted {
            let base = base_lower(name);
            if base.contains("system") && base.contains("text") {
                text_candidates.push(name.clone());
            }
        }
    }
    let background = pick_best(&backgrounds, &referenced, index)
        .and_then(|name| index.image(&name).ok());
    let mut overlay_images = Vec::new();
    let mut overlay_candidates = overlays.clone();
    overlay_candidates.sort();
    for name in overlay_candidates {
        if let Ok(image) = index.image(&name) {
            overlay_images.push(image);
        }
    }
    let language_options = config.available_languages(index);
    diagnostics.background = background.is_some();
    diagnostics.overlays = overlay_images.len();
    diagnostics.manual_images = manual_names.len();

    let list_name = pick_best(&list_candidates, &referenced, index);
    let selected_name = pick_best(&selected_candidates, &referenced, index);
    let text_name = pick_best(&text_candidates, &referenced, index);
    if let Some(list_name) = list_name
        && let Ok(list_image) = index.image(&list_name)
        && list_image.height > list_image.width
    {
        let list_rows = alpha_rows(&list_image);
        let selected_image = selected_name.as_ref().and_then(|name| index.image(name).ok());
        let text_image = text_name.as_ref().and_then(|name| index.image(name).ok());
        let selected_rows = selected_image.as_ref().map(|image| alpha_rows(image)).unwrap_or_default();
        let text_rows = text_image.as_ref().map(|image| alpha_rows(image)).unwrap_or_default();
        let count = list_rows.len().max(1);
        let actions = vertical_actions(count);
        let mut items = Vec::with_capacity(count);
        let scale = (config.screen.base_height.max(1) as f32 / list_image.height.max(1) as f32)
            .min(config.screen.base_width.max(1) as f32 / list_image.width.max(1) as f32)
            .clamp(0.0001, 1.0);
        let x = (config.screen.base_width.max(1) / 32) as i32;
        let y = (config.screen.base_height.max(1) as i32
            - (list_image.height as f32 * scale).round() as i32)
            / 2;
        for (index_row, band) in list_rows.iter().enumerate() {
            let source = SystemRect {
                x: 0,
                y: band.y as i32,
                width: list_image.width,
                height: band.height,
            };
            let selected_source = selected_rows
                .get(index_row)
                .map(|row| SystemRect {
                    x: 0,
                    y: row.y as i32,
                    width: selected_image.as_ref().map_or(list_image.width, |image| image.width),
                    height: row.height,
                })
                .unwrap_or(source);
            let action = actions
                .get(index_row)
                .copied()
                .unwrap_or(SystemMenuAction::Unmapped);
            items.push(SystemMenuItem {
                action,
                label: action.display_label().to_string(),
                group: 0,
                column: 0,
                row_index: index_row,
                rect: SystemRect {
                    x,
                    y: y + (band.y as f32 * scale).round() as i32,
                    width: (list_image.width as f32 * scale).round().max(1.0) as u32,
                    height: (band.height as f32 * scale).round().max(1.0) as u32,
                },
                normal_source: source,
                selected_source,
                selector_flags: SELECTOR_ENABLED,
            });
        }
        diagnostics.layout = SystemMenuLayoutKind::VerticalList.label();
        diagnostics.menu_sheet = true;
        diagnostics.selected_sheet = selected_image.is_some();
        diagnostics.text_sheet = text_image.is_some();
        diagnostics.columns = 1;
        diagnostics.groups = 1;
        diagnostics.items = items.len();
        diagnostics.missing = false;
        diagnostics.fallback = false;
        return SystemMenuPlan {
            background,
            overlays: overlay_images,
            sheet: Some(list_image),
            selected_sheet: selected_image,
            text_sheet: text_image,
            manual_names,
            book,
            language_options,
            kind: SystemMenuLayoutKind::VerticalList,
            columns: 1,
            groups: 1,
            items,
            diagnostics,
            list_rows,
            text_rows,
            sheet_name: Some(list_name),
            sheet_origin: SystemRect::default(),
        };
    }

    let icon_sheet = pick_best(&icon_candidates, &referenced, index)
        .and_then(|name| index.image(&name).ok().map(|image| (name, image)));
    let grid_sheet = pick_best(&sheet_candidates, &referenced, index)
        .and_then(|name| index.image(&name).ok().map(|image| (name, image)));
    let chosen = if let Some((name, image)) = grid_sheet {
        Some((SystemMenuLayoutKind::Grid, name, image))
    } else {
        icon_sheet.map(|(name, image)| (SystemMenuLayoutKind::IconRow, name, image))
    };
    if let Some((kind, name, image)) = chosen {
        let (columns, rows, groups) = match kind {
            SystemMenuLayoutKind::IconRow => {
                let cell = (image.height / 2).max(1);
                let cols = ((image.width as f32 / cell as f32).round() as usize).clamp(1, 32);
                (cols, 2usize, 1usize)
            }
            _ => {
                let cols = {
                    let bands = alpha_columns(&image);
                    if (2..=16).contains(&bands.len()) {
                        bands.len()
                    } else if image.width >= image.height {
                        ((image.width as f32 / (image.height as f32 / 4.0)).round() as usize).clamp(1, 32)
                    } else {
                        1
                    }
                };
                let cell_width = image.width as f32 / cols.max(1) as f32;
                let row_count = ((image.height as f32 / cell_width).round() as usize).clamp(2, 8);
                let rows = if row_count.is_multiple_of(2) { row_count } else { row_count + 1 };
                let groups = (rows / 2).max(1);
                (cols, rows, groups)
            }
        };
        let mut group_counts = Vec::new();
        let mut cells = Vec::new();
        for group in 0..groups {
            let normal_row = if kind == SystemMenuLayoutKind::IconRow { 0 } else { group * 2 };
            let selected_row = if kind == SystemMenuLayoutKind::IconRow { 1 } else { group * 2 + 1 };
            let mut count = 0usize;
            for column in 0..columns {
                let normal = cell_rect(columns, rows, column, normal_row, image.width, image.height);
                if !cell_has_content(&image, normal) {
                    continue;
                }
                let selected = cell_rect(columns, rows, column, selected_row, image.width, image.height);
                cells.push((group, column, count, normal, selected));
                count += 1;
            }
            group_counts.push(count);
        }
        let total: usize = group_counts.iter().sum();
        let mut actions = if kind == SystemMenuLayoutKind::IconRow {
            icon_row_actions(total)
        } else {
            grid_actions(total, groups, &group_counts)
        };
        if let Some(records)=profile.and_then(EngineProfile::behavior).and_then(|p|p.records.as_ref())
            && let Some(spot)=actions.get_mut(records.menu_index)
            && *spot==SystemMenuAction::VoiceCollection {
            *spot=SystemMenuAction::Records;
        }
        let scale = (config.screen.base_width.max(1) as f32 / image.width.max(1) as f32)
            .min(config.screen.base_height.max(1) as f32 / image.height.max(1) as f32)
            .max(0.0001);
        let width = (image.width as f32 * scale).round() as i32;
        let height = (image.height as f32 * scale).round() as i32;
        let origin = SystemRect {
            x: (config.screen.base_width as i32 - width) / 2,
            y: (config.screen.base_height as i32 - height) / 2,
            width: width.max(1) as u32,
            height: height.max(1) as u32,
        };
        let mut items = Vec::with_capacity(cells.len());
        for (offset, (group, column, within, normal, selected)) in cells.into_iter().enumerate() {
            let action = actions
                .get(offset)
                .copied()
                .unwrap_or(SystemMenuAction::Unmapped);
            items.push(SystemMenuItem {
                action,
                label: action.display_label().to_string(),
                group,
                column: within,
                row_index: group,
                rect: SystemRect {
                    x: origin.x + (normal.x as f32 * scale).round() as i32,
                    y: origin.y + (normal.y as f32 * scale).round() as i32,
                    width: (normal.width as f32 * scale).round().max(1.0) as u32,
                    height: (normal.height as f32 * scale).round().max(1.0) as u32,
                },
                normal_source: normal,
                selected_source: selected,
                selector_flags: SELECTOR_ENABLED,
            });
            let _ = column;
        }
        diagnostics.layout = kind.label();
        diagnostics.menu_sheet = true;
        diagnostics.columns = columns;
        diagnostics.groups = groups;
        diagnostics.items = items.len();
        diagnostics.missing = false;
        diagnostics.fallback = false;
        return SystemMenuPlan {
            background,
            overlays: overlay_images,
            sheet: Some(image),
            selected_sheet: None,
            text_sheet: None,
            manual_names,
            book,
            language_options,
            kind,
            columns,
            groups,
            items,
            diagnostics,
            list_rows: Vec::new(),
            text_rows: Vec::new(),
            sheet_name: Some(name),
            sheet_origin: origin,
        };
    }

    let (base_width, base_height) = (config.screen.base_width.max(1), config.screen.base_height.max(1));
    let origin = fallback_origin(base_width, base_height);
    let actions = vertical_actions(7);
    let row_height = (origin.height / actions.len().max(1) as u32).max(1);
    let items = actions
        .iter()
        .enumerate()
        .map(|(index, action)| SystemMenuItem {
            action: *action,
            label: action.display_label().to_string(),
            group: 0,
            column: 0,
            row_index: index,
            rect: SystemRect {
                x: origin.x,
                y: origin.y + (index as u32 * row_height) as i32,
                width: origin.width,
                height: row_height,
            },
            normal_source: SystemRect::default(),
            selected_source: SystemRect::default(),
            selector_flags: SELECTOR_ENABLED,
        })
        .collect::<Vec<_>>();
    diagnostics.items = items.len();
    diagnostics.columns = 1;
    diagnostics.groups = 1;
    diagnostics.missing = true;
    diagnostics.fallback = true;
    SystemMenuPlan {
        background,
        overlays: overlay_images,
        sheet: None,
        selected_sheet: None,
        text_sheet: None,
        manual_names,
        book,
        language_options,
        kind: SystemMenuLayoutKind::Fallback,
        columns: 1,
        groups: 1,
        items,
        diagnostics,
        list_rows: Vec::new(),
        text_rows: Vec::new(),
        sheet_name: None,
        sheet_origin: SystemRect::default(),
    }
}




fn selector_flags_accept(flags: u16) -> bool {
    flags & 0xff == 0 && flags >> 8 != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(action: SystemMenuAction, row_index: usize, flags: u16) -> SystemMenuItem {
        SystemMenuItem {
            action,
            label: action.display_label().to_string(),
            group: 0,
            column: 0,
            row_index,
            rect: SystemRect::default(),
            normal_source: SystemRect::default(),
            selected_source: SystemRect::default(),
            selector_flags: flags,
        }
    }

    #[test]
    fn system_menu_hit_requires_selector_flags_and_skips_unavailable_items() {
        let mut first = item(SystemMenuAction::Options, 0, SELECTOR_ENABLED);
        first.rect = SystemRect {
            x: 10,
            y: 20,
            width: 100,
            height: 40,
        };
        let mut disabled = item(SystemMenuAction::Save, 1, 0x0101);
        disabled.rect = first.rect;
        let mut inactive = item(SystemMenuAction::Load, 1, 0x0000);
        inactive.rect = first.rect;
        let mut nearby = item(SystemMenuAction::Manual, 1, SELECTOR_ENABLED);
        nearby.rect = SystemRect {
            x: 110,
            y: 20,
            width: 100,
            height: 40,
        };

        let layout = SystemMenuLayout {
            items: vec![first.clone(), disabled, inactive, nearby],
            base_width: 1920,
            base_height: 1080,
        };
        assert_eq!(layout.hit(10.0, 20.0), Some(0));
        assert_eq!(layout.hit(109.999, 59.999), Some(0));
        assert_eq!(layout.hit(110.0, 20.0), Some(3));
        assert_eq!(layout.hit(9.999, 20.0), None);
        assert_eq!(layout.hit(f64::NAN, 20.0), None);

        let mut plan = SystemMenuPlan::empty();
        plan.kind = SystemMenuLayoutKind::Fallback;
        plan.items = vec![first];
        let config = GlobalConfig::fallback();
        let placed = plan.layout(&config);
        let center = placed.items[0].center();
        let mut state = SystemMenuState::new();
        let outcome = state.handle_pointer(
            center.0 as u32,
            center.1 as u32,
            &plan,
            &config,
        );
        assert_eq!(
            outcome,
            SystemMenuOutcome::Action(SystemMenuAction::Options)
        );
        assert_eq!(state.focus, 0);

        plan.items[0].selector_flags = 0x0101;
        let mut state = SystemMenuState::new();
        assert_eq!(
            state.handle_pointer(center.0 as u32, center.1 as u32, &plan, &config),
            SystemMenuOutcome::Unchanged
        );
        assert_eq!(state.focus, 0);
    }

    #[test]
    fn system_menu_keyboard_ignores_disabled_item_and_keeps_unmapped_open() {
        let mut plan = SystemMenuPlan::empty();
        plan.items.push(item(SystemMenuAction::Options, 0, 0x0101));
        plan.items.push(item(SystemMenuAction::Unmapped, 1, SELECTOR_ENABLED));
        let mut state = SystemMenuState::new();
        assert_eq!(
            state.handle_key("Enter", &plan),
            SystemMenuOutcome::Unchanged
        );
        assert!(state.open);
        state.focus = 1;
        assert_eq!(
            state.handle_key("Enter", &plan),
            SystemMenuOutcome::Action(SystemMenuAction::Unmapped)
        );
        assert!(state.open);
    }
}
