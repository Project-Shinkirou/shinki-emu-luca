//! Save/load interface presentation and interaction state.
//!
//! Save and load modes discover their background, slot frame, cursor, pen,
//! page arrows and page-label sheet from the configured UI entry names. Page
//! counts and grid capacity derive from the discovered images and the
//! configured base resolution; slot numbers come from the recorded native
//! naming (`data%03d`) classes plus the executable's save facts. The state
//! machine decides overwrite/delete confirmation, paging, mode switching,
//! loading, quick save/load and autosave, while the session performs the
//! declared-directory file operations.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::config::GlobalConfig;
use crate::cz::Image;
use crate::exe::EngineProfile;
use crate::profile::ResourceIndex;
use crate::save::manager::{
    DEFAULT_AUTOSAVE_SLOT, DEFAULT_QUICK_SLOT, MANUAL_SLOT_LIMIT,
};
use crate::save::native::fnv1a64;
use crate::scene::canvas::Canvas;
use crate::text::render::FontFace;
use crate::ui::{draw_image, SourceRect};

const ALPHA_THRESHOLD: u8 = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveLoadMode {
    Save,
    Load,
}

impl SaveLoadMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Save => "save",
            Self::Load => "load",
        }
    }
}

/// Axis-aligned rectangle in base-resolution coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SaveLoadRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl SaveLoadRect {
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

#[derive(Clone)]
pub struct SaveArrowSheet {
    pub image: Arc<Image>,
    pub cells: Vec<SourceRect>,
    pub columns: usize,
    pub rows: usize,
}

#[derive(Clone)]
pub struct SavePageLabels {
    pub image: Arc<Image>,
    pub cells: Vec<SourceRect>,
}

#[derive(Clone, Default)]
struct ModeAssets {
    background: Option<Arc<Image>>,
    overlay: Option<Arc<Image>>,
    blank: Option<Arc<Image>>,
    cursor: Option<Arc<Image>>,
    pen: Option<Arc<Image>>,
    arrows: Option<SaveArrowSheet>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SaveLoadDiagnostics {
    pub save_background: bool,
    pub load_background: bool,
    pub save_blank: bool,
    pub load_blank: bool,
    pub save_cursor: bool,
    pub load_cursor: bool,
    pub save_arrows: bool,
    pub load_arrows: bool,
    pub save_pen: bool,
    pub load_pen: bool,
    pub save_overlay: bool,
    pub load_overlay: bool,
    pub page_background: bool,
    pub page_labels: usize,
    pub pages: usize,
    pub manual_pages: usize,
    pub has_autosave: bool,
    pub has_quick_save: bool,
    pub quick_slot: u32,
    pub auto_slot: u32,
    pub quick_slot_from_profile: bool,
    pub profile_templates: usize,
    pub missing: bool,
    pub fallback: bool,
}

#[derive(Clone)]
pub struct SaveLoadPlan {
    save: ModeAssets,
    load: ModeAssets,
    page_labels: Option<SavePageLabels>,
    page_background: Option<Arc<Image>>,
    pub diagnostics: SaveLoadDiagnostics,
}

impl Default for SaveLoadDiagnostics {
    fn default() -> Self {
        Self {
            save_background: false,
            load_background: false,
            save_blank: false,
            load_blank: false,
            save_cursor: false,
            load_cursor: false,
            save_arrows: false,
            load_arrows: false,
            save_pen: false,
            load_pen: false,
            save_overlay: false,
            load_overlay: false,
            page_background: false,
            page_labels: 0,
            pages: 1,
            manual_pages: 1,
            has_autosave: false,
            has_quick_save: false,
            quick_slot: DEFAULT_QUICK_SLOT,
            auto_slot: DEFAULT_AUTOSAVE_SLOT,
            quick_slot_from_profile: false,
            profile_templates: 0,
            missing: true,
            fallback: true,
        }
    }
}

impl SaveLoadPlan {
    pub fn empty() -> Self {
        Self {
            save: ModeAssets::default(),
            load: ModeAssets::default(),
            page_labels: None,
            page_background: None,
            diagnostics: SaveLoadDiagnostics::default(),
        }
    }

    pub fn has_background(&self, mode: SaveLoadMode) -> bool {
        self.mode_assets(mode).background.is_some()
    }

    pub fn has_blank(&self, mode: SaveLoadMode) -> bool {
        self.mode_assets(mode).blank.is_some()
    }

    pub fn has_cursor(&self, mode: SaveLoadMode) -> bool {
        self.mode_assets(mode).cursor.is_some()
    }

    pub fn has_arrows(&self, mode: SaveLoadMode) -> bool {
        self.mode_assets(mode).arrows.is_some()
    }

    pub fn has_pen(&self, mode: SaveLoadMode) -> bool {
        self.mode_assets(mode).pen.is_some()
    }

    pub fn has_overlay(&self, mode: SaveLoadMode) -> bool {
        self.mode_assets(mode).overlay.is_some()
    }

    fn mode_assets(&self, mode: SaveLoadMode) -> &ModeAssets {
        match mode {
            SaveLoadMode::Save => &self.save,
            SaveLoadMode::Load => &self.load,
        }
    }

    pub fn quick_slot(&self) -> u32 {
        self.diagnostics.quick_slot
    }

    pub fn auto_slot(&self) -> u32 {
        self.diagnostics.auto_slot
    }

    pub fn page_slots(&self, config: &GlobalConfig, mode: SaveLoadMode, page: usize) -> Vec<u32> {
        let grid = self.grid_metrics(config, mode);
        let capacity = grid.columns.saturating_mul(grid.rows).max(1);
        let page = page.min(self.diagnostics.pages.saturating_sub(1));
        let manual_pages = self.diagnostics.manual_pages;
        if page < manual_pages {
            let mut slots = Vec::new();
            let base = 1u64 + (page as u64) * (capacity as u64);
            for index in 0..capacity {
                let slot = base + index as u64;
                if slot > u64::from(MANUAL_SLOT_LIMIT) {
                    break;
                }
                slots.push(slot as u32);
            }
            return slots;
        }
        let auto_page = self.auto_page_index();
        let quick_page = self.quick_page_index();
        if self.diagnostics.has_autosave && Some(page) == auto_page {
            return vec![self.diagnostics.auto_slot];
        }
        if self.diagnostics.has_quick_save && Some(page) == quick_page {
            return vec![self.diagnostics.quick_slot];
        }
        Vec::new()
    }

    /// Lists the slots shown on a page, including occupied auxiliary slots
    /// (for example recorded-format script slots outside the manual grid and
    /// the known auto/quick slots). Auxiliary slots are appended to the last
    /// special (auto/quick) page, or to the last page when no special page is
    /// declared. Empty pages and profiles without such slots are unchanged.
    pub fn page_slots_with_occupied(
        &self,
        config: &GlobalConfig,
        mode: SaveLoadMode,
        page: usize,
        occupied: &BTreeSet<u32>,
    ) -> Vec<u32> {
        let page = page.min(self.diagnostics.pages.saturating_sub(1));
        let mut slots = self.page_slots(config, mode, page);
        let target = self
            .quick_page_index()
            .or_else(|| self.auto_page_index())
            .unwrap_or_else(|| self.diagnostics.pages.saturating_sub(1));
        if page != target {
            return slots;
        }
        for slot in occupied {
            if *slot == 0 || *slot <= MANUAL_SLOT_LIMIT {
                continue;
            }
            if !slots.contains(slot) {
                slots.push(*slot);
            }
        }
        slots
    }

    fn auto_page_index(&self) -> Option<usize> {
        self.diagnostics
            .has_autosave
            .then_some(self.diagnostics.manual_pages)
    }

    fn quick_page_index(&self) -> Option<usize> {
        let offset = usize::from(self.diagnostics.has_autosave);
        self.diagnostics
            .has_quick_save
            .then_some(self.diagnostics.manual_pages.saturating_add(offset))
    }

    pub fn grid_metrics(&self, config: &GlobalConfig, mode: SaveLoadMode) -> SaveGridMetrics {
        let base_width = config.screen.base_width.max(1);
        let base_height = config.screen.base_height.max(1);
        let margin = (base_width / 32).max(1);
        let gap = (margin / 2).max(1);
        let blank = self
            .mode_assets(mode)
            .blank
            .as_ref()
            .or(self.save.blank.as_ref())
            .or(self.load.blank.as_ref());
        let (card_width, card_height) = blank.map_or(
            ((base_width / 6).max(1), (base_height / 8).max(1)),
            |image| (image.width.max(1), image.height.max(1)),
        );
        let selector_image = self.page_labels.as_ref().map(|sheet| &sheet.image);
        let selector_width = selector_image
            .map(|image| image.width.max(1))
            .unwrap_or((base_width / 32).max(1));
        let selector_height = selector_image
            .map(|image| image.height.max(1))
            .unwrap_or((base_height / 4).max(1))
            .min(base_height.saturating_sub(margin.saturating_mul(2)).max(1));
        let selector = SaveLoadRect {
            x: i32::try_from(base_width.saturating_sub(margin.saturating_add(selector_width)))
                .unwrap_or(i32::MAX),
            y: i32::try_from(margin).unwrap_or(i32::MAX),
            width: selector_width,
            height: selector_height,
        };
        let (arrow_width, arrow_height) = self
            .mode_assets(mode)
            .arrows
            .as_ref()
            .and_then(|sheet| sheet.cells.first())
            .map_or(
                (
                    (base_width / 64).max(1),
                    (base_width / 64).max(1),
                ),
                |cell| (cell.width.max(1), cell.height.max(1)),
            );
        let arrows_rect = SaveLoadRect {
            x: i32::try_from(base_width.saturating_sub(margin.saturating_add(arrow_width.saturating_mul(2))))
                .unwrap_or(i32::MAX),
            y: i32::try_from(base_height.saturating_sub(margin.saturating_add(arrow_height)))
                .unwrap_or(i32::MAX),
            width: arrow_width.saturating_mul(2),
            height: arrow_height,
        };
        let grid_left = margin;
        let grid_right = (selector.x.max(0) as u32)
            .saturating_sub(gap)
            .max(margin);
        let grid_top = margin;
        let grid_bottom = (arrows_rect.y.max(0) as u32)
            .saturating_sub(gap)
            .max(margin);
        let usable_width = grid_right.saturating_sub(grid_left);
        let usable_height = grid_bottom.saturating_sub(grid_top);
        let columns = ((usable_width.saturating_add(gap)) / card_width.saturating_add(gap))
            .max(1) as usize;
        let rows = ((usable_height.saturating_add(gap)) / card_height.saturating_add(gap))
            .max(1) as usize;
        SaveGridMetrics {
            margin,
            gap,
            columns,
            rows,
            card_width,
            card_height,
            grid_left,
            grid_top,
            selector,
            arrows: arrows_rect,
            arrow_width,
            arrow_height,
        }
    }

    pub fn layout(
        &self,
        config: &GlobalConfig,
        mode: SaveLoadMode,
        page: usize,
        occupied: &BTreeSet<u32>,
    ) -> SaveLoadLayout {
        let metrics = self.grid_metrics(config, mode);
        let page = page.min(self.diagnostics.pages.saturating_sub(1));
        let slots = self.page_slots_with_occupied(config, mode, page, occupied);
        let mut cells = Vec::with_capacity(slots.len());
        for (index, slot) in slots.iter().enumerate() {
            let column = u32::try_from(index % metrics.columns.max(1)).unwrap_or(0);
            let row = u32::try_from(index / metrics.columns.max(1)).unwrap_or(0);
            let x = metrics
                .grid_left
                .saturating_add(column.saturating_mul(metrics.card_width.saturating_add(metrics.gap)));
            let y = metrics
                .grid_top
                .saturating_add(row.saturating_mul(metrics.card_height.saturating_add(metrics.gap)));
            cells.push(SaveSlotCell {
                slot: *slot,
                index,
                rect: SaveLoadRect {
                    x: i32::try_from(x).unwrap_or(i32::MAX),
                    y: i32::try_from(y).unwrap_or(i32::MAX),
                    width: metrics.card_width,
                    height: metrics.card_height,
                },
                occupied: occupied.contains(slot),
            });
        }
        let page_count = self.diagnostics.pages.max(1);
        let mut page_tabs = Vec::with_capacity(page_count);
        for index in 0..page_count {
            let y = (metrics.selector.y.max(0) as u32)
                .saturating_add(
                    (metrics.selector.height.saturating_mul(index as u32))
                        / u32::try_from(page_count).unwrap_or(1).max(1),
                );
            let next_y = (metrics.selector.y.max(0) as u32)
                .saturating_add(
                    (metrics.selector.height.saturating_mul((index + 1) as u32))
                        / u32::try_from(page_count).unwrap_or(1).max(1),
                );
            page_tabs.push(SaveLoadRect {
                x: metrics.selector.x,
                y: i32::try_from(y).unwrap_or(i32::MAX),
                width: metrics.selector.width,
                height: next_y.saturating_sub(y),
            });
        }
        let prev_arrow = SaveLoadRect {
            x: metrics.arrows.x,
            y: metrics.arrows.y,
            width: metrics.arrow_width,
            height: metrics.arrow_height,
        };
        let next_arrow = SaveLoadRect {
            x: metrics
                .arrows
                .x
                .saturating_add(i32::try_from(metrics.arrow_width).unwrap_or(i32::MAX)),
            y: metrics.arrows.y,
            width: metrics.arrow_width,
            height: metrics.arrow_height,
        };
        let dialog_width = metrics
            .card_width
            .saturating_mul(2)
            .min(config.screen.base_width / 2)
            .max(1);
        let dialog_height = metrics
            .card_height
            .min(config.screen.base_height / 6)
            .max(1);
        let dialog = SaveLoadRect {
            x: i32::try_from(config.screen.base_width.saturating_sub(dialog_width) / 2)
                .unwrap_or(i32::MAX),
            y: i32::try_from(config.screen.base_height.saturating_sub(dialog_height) / 2)
                .unwrap_or(i32::MAX),
            width: dialog_width,
            height: dialog_height,
        };
        let half_width = dialog_width / 2;
        let button_height = dialog_height / 2;
        let dialog_yes = SaveLoadRect {
            x: dialog.x,
            y: dialog
                .y
                .saturating_add(i32::try_from(button_height).unwrap_or(i32::MAX)),
            width: half_width,
            height: dialog_height.saturating_sub(button_height),
        };
        let dialog_no = SaveLoadRect {
            x: dialog
                .x
                .saturating_add(i32::try_from(half_width).unwrap_or(i32::MAX)),
            y: dialog_yes.y,
            width: dialog_width.saturating_sub(half_width),
            height: dialog_yes.height,
        };
        let indicator = SaveLoadRect {
            x: i32::try_from(metrics.margin).unwrap_or(i32::MAX),
            y: i32::try_from(metrics.margin).unwrap_or(i32::MAX),
            width: (config.screen.base_width / 8).max(1),
            height: (config.screen.base_height / 20).max(1),
        };
        SaveLoadLayout {
            mode,
            page,
            pages: page_count,
            manual_pages: self.diagnostics.manual_pages,
            cells,
            page_tabs,
            prev_arrow,
            next_arrow,
            selector: metrics.selector,
            arrows: metrics.arrows,
            dialog,
            dialog_yes,
            dialog_no,
            indicator,
            columns: metrics.columns,
            rows: metrics.rows,
        }
    }

    pub fn summary(&self, config: &GlobalConfig) -> String {
        let size = |image: &Option<Arc<Image>>| {
            image
                .as_ref()
                .map_or("0x0".to_string(), |image| format!("{}x{}", image.width, image.height))
        };
        let arrows = |sheet: &Option<SaveArrowSheet>| {
            sheet.as_ref().map_or("0x0:0x0x0".to_string(), |sheet| {
                let cell = sheet
                    .cells
                    .first()
                    .map_or((0, 0), |cell| (cell.width, cell.height));
                format!("{}x{}:{}x{}x{}", sheet.columns, sheet.rows, cell.0, cell.1, sheet.cells.len())
            })
        };
        let grid = self.grid_metrics(config, SaveLoadMode::Save);
        let layout = self.layout(config, SaveLoadMode::Save, 0, &BTreeSet::new());
        let geometry = format!("{:?}|{:?}|{:?}", layout.cells, layout.page_tabs, layout.dialog);
        let layout_hash = fnv1a64(geometry.as_bytes());
        let labels = self.page_labels.as_ref().map_or(
            "0x0 cells=0".to_string(),
            |sheet| {
                format!(
                    "{}x{} cells={}",
                    sheet.image.width,
                    sheet.image.height,
                    sheet.cells.len()
                )
            },
        );
        format!(
            "save_bg={} load_bg={} save_blank={} load_blank={} save_cursor={} load_cursor={} save_arrows={} load_arrows={} save_pen={} load_pen={} save_overlay={} load_overlay={} page_bg={} labels={labels} pages={} manual_pages={} grid={}x{} capacity={} auto={} quick={} profile_templates={} missing={} fallback={} layout_hash={layout_hash:016x}",
            size(&self.save.background),
            size(&self.load.background),
            size(&self.save.blank),
            size(&self.load.blank),
            size(&self.save.cursor),
            size(&self.load.cursor),
            arrows(&self.save.arrows),
            arrows(&self.load.arrows),
            size(&self.save.pen),
            size(&self.load.pen),
            size(&self.save.overlay),
            size(&self.load.overlay),
            size(&self.page_background),
            self.diagnostics.pages,
            self.diagnostics.manual_pages,
            grid.columns,
            grid.rows,
            grid.columns.saturating_mul(grid.rows).max(1),
            self.diagnostics.auto_slot,
            self.diagnostics.quick_slot,
            self.diagnostics.profile_templates,
            self.diagnostics.missing,
            self.diagnostics.fallback,
        )
    }

    /// Fitted text placement for one slot card; all boxes stay inside the card
    /// and the description strip.
    pub fn slot_text_layout(
        &self,
        cell: &SaveSlotCell,
        view: Option<&SaveSlotView>,
        font: &FontFace,
    ) -> SaveSlotTextLayout {
        let inset = i32::try_from((cell.rect.width / 48).max(1)).unwrap_or(1);
        let pad = 4i32;
        let line_height = i32::from(font.metrics().line_height_at(font.size())).max(1);
        let cell_right = cell
            .rect
            .x
            .saturating_add(i32::try_from(cell.rect.width).unwrap_or(i32::MAX));
        let cell_bottom = cell
            .rect
            .y
            .saturating_add(i32::try_from(cell.rect.height).unwrap_or(i32::MAX));
        let text_x = cell.rect.x.saturating_add(inset).saturating_add(pad);
        let inner_right = cell_right.saturating_sub(inset).saturating_sub(pad);
        let available_width = inner_right.saturating_sub(text_x).max(1);

        let slot_label = format!("{:03}", cell.slot);
        let (label, _, label_clipped) = fit_line(font, &slot_label, available_width);
        let mut clipped = label_clipped;
        let mut strip = None;
        let mut lines = Vec::new();
        if let Some(view) = view.filter(|view| view.occupied) {
            let text = join_slot_text(view);
            if !text.trim().is_empty() {
                let strip_height = (cell.rect.height / 5).max(1);
                let strip_y = cell_bottom
                    .saturating_sub(i32::try_from(strip_height).unwrap_or(i32::MAX));
                let strip_rect = SaveLoadRect {
                    x: cell.rect.x,
                    y: strip_y,
                    width: cell.rect.width,
                    height: strip_height,
                };
                strip = Some(strip_rect);
                let top = strip_y.saturating_add(2);
                let available_height = cell_bottom.saturating_sub(top).max(0);
                let line_count = ((available_height / line_height) as usize)
                    .max(usize::from(available_height > 0));
                let mut remaining = text.trim().to_string();
                for index in 0..line_count {
                    if remaining.is_empty() {
                        break;
                    }
                    let (line, consumed, line_clipped) =
                        fit_line(font, &remaining, available_width);
                    if consumed == 0 {
                        clipped = true;
                        break;
                    }
                    let y = top.saturating_add(
                        i32::try_from(index.saturating_mul(line_height as usize))
                            .unwrap_or(i32::MAX),
                    );
                    let rect_height = line_height
                        .min(cell_bottom.saturating_sub(y))
                        .max(0) as u32;
                    let width = font
                        .text_width(&line)
                        .clamp(0, available_width) as u32;
                    let chars = line.chars().count();
                    lines.push(SaveTextLine {
                        text: line,
                        rect: SaveLoadRect {
                            x: text_x,
                            y,
                            width,
                            height: rect_height,
                        },
                        chars,
                        clipped: line_clipped,
                    });
                    if line_clipped {
                        clipped = true;
                    }
                    let total = remaining.chars().count();
                    if consumed >= total {
                        remaining.clear();
                    } else {
                        remaining = remaining.chars().skip(consumed).collect();
                    }
                    if lines.len() == line_count && !remaining.is_empty() {
                        clipped = true;
                        break;
                    }
                }
            }
        }
        let label_y = cell.rect.y.saturating_add(inset).saturating_add(pad);
        let label_limit = strip
            .as_ref()
            .map_or(cell_bottom, |strip| strip.y)
            .saturating_sub(label_y)
            .max(0);
        let label_height = line_height.min(label_limit).max(0) as u32;
        if label_height == 0 || label_clipped {
            clipped = true;
        }
        let label_width = font.text_width(&label).clamp(0, available_width) as u32;
        SaveSlotTextLayout {
            slot: cell.slot,
            slot_label: label,
            label_rect: SaveLoadRect {
                x: text_x,
                y: label_y,
                width: label_width,
                height: label_height,
            },
            strip,
            lines,
            clipped,
        }
    }

    /// Deterministic layout and text fit summary for every page of a mode.
    /// Digests only geometry and counts, never slot text content.
    pub fn layout_summary(
        &self,
        config: &GlobalConfig,
        mode: SaveLoadMode,
        occupied: &BTreeSet<u32>,
        slots: &BTreeMap<u32, SaveSlotView>,
        font: Option<&FontFace>,
    ) -> String {
        let pages = self.diagnostics.pages.max(1);
        let mut total_cells = 0usize;
        let mut total_occupied = 0usize;
        let mut total_thumbs = 0usize;
        let mut total_text_cells = 0usize;
        let mut total_text_lines = 0usize;
        let mut total_clipped = 0usize;
        let mut total_overlaps = 0usize;
        let mut digest_lines = Vec::new();
        for page in 0..pages {
            let layout = self.layout(config, mode, page, occupied);
            for (left, cell) in layout.cells.iter().enumerate() {
                for other in layout.cells.iter().skip(left + 1) {
                    if rects_overlap(&rect_of(&cell.rect), &rect_of(&other.rect)) {
                        total_overlaps += 1;
                    }
                }
            }
            for cell in &layout.cells {
                total_cells += 1;
                if cell.occupied {
                    total_occupied += 1;
                }
                let view = slots.get(&cell.slot);
                let has_thumb = view.is_some_and(|view| view.thumbnail.is_some());
                if cell.occupied && has_thumb {
                    total_thumbs += 1;
                }
                let mut line = format!(
                    "p{page}:s{:03}:occ={}:thumb={}:cell={},{},{},{}",
                    cell.slot,
                    cell.occupied,
                    has_thumb,
                    cell.rect.x,
                    cell.rect.y,
                    cell.rect.width,
                    cell.rect.height
                );
                if let Some(font) = font {
                    let text_layout = self.slot_text_layout(cell, view, font);
                    if text_layout.strip.is_some() {
                        total_text_cells += 1;
                    }
                    if text_layout.clipped {
                        total_clipped += 1;
                    }
                    let mut boxes = Vec::new();
                    if text_layout.label_rect.height > 0 && text_layout.label_rect.width > 0 {
                        boxes.push(rect_of(&text_layout.label_rect));
                    }
                    if text_layout.strip.is_some() {
                        for text_line in &text_layout.lines {
                            total_text_lines += 1;
                            if text_line.rect.height > 0 && text_line.rect.width > 0 {
                                boxes.push(rect_of(&text_line.rect));
                            }
                            line.push_str(&format!(
                                "|l:{},{},{},{}:c{}:k{}",
                                text_line.rect.x,
                                text_line.rect.y,
                                text_line.rect.width,
                                text_line.rect.height,
                                text_line.chars,
                                u8::from(text_line.clipped)
                            ));
                        }
                    }
                    for (left, right) in boxes.iter().enumerate() {
                        for other in boxes.iter().skip(left + 1) {
                            if rects_overlap(right, other) {
                                total_overlaps += 1;
                            }
                        }
                    }
                    line.push_str(&format!(
                        "|label={},{},{},{}:k{}",
                        text_layout.label_rect.x,
                        text_layout.label_rect.y,
                        text_layout.label_rect.width,
                        text_layout.label_rect.height,
                        u8::from(text_layout.clipped)
                    ));
                }
                digest_lines.push(line);
            }
        }
        let digest = fnv1a64(digest_lines.join("\n").as_bytes());
        format!(
            "save_load_layout_summary mode={} pages={} cells={} occupied={} thumbs={} text_cells={} text_lines={} clipped={} overlaps={} font_size={} digest={:016x}",
            mode.label(),
            pages,
            total_cells,
            total_occupied,
            total_thumbs,
            total_text_cells,
            total_text_lines,
            total_clipped,
            total_overlaps,
            font.map_or(0, FontFace::size),
            digest
        )
    }

    pub fn draw(
        &self,
        canvas: &mut Canvas,
        layout: &SaveLoadLayout,
        state: &SaveLoadState,
        slots: &std::collections::BTreeMap<u32, SaveSlotView>,
        font: Option<&FontFace>,
        autosave: Option<(&AutosaveIndicator, u64)>,
    ) {
        let assets = self.mode_assets(layout.mode);
        let fallback_assets = self.mode_assets(match layout.mode {
            SaveLoadMode::Save => SaveLoadMode::Load,
            SaveLoadMode::Load => SaveLoadMode::Save,
        });
        if let Some(background) = assets.background.as_ref().or(fallback_assets.background.as_ref()) {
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
        if let Some(overlay) = &assets.overlay {
            draw_image(
                canvas,
                overlay,
                0,
                0,
                overlay.width,
                overlay.height,
                0,
                0,
                canvas.width,
                canvas.height,
                1.0,
            );
        }
        if let Some(sheet) = &self.page_labels {
            if let Some(page_bg) = &self.page_background
                && let Some(rect) = layout.page_tabs.get(state.page)
            {
                draw_image(
                    canvas,
                    page_bg,
                    0,
                    0,
                    page_bg.width,
                    page_bg.height,
                    rect.x,
                    rect.y,
                    rect.width,
                    rect.height,
                    1.0,
                );
            }
            for (index, rect) in layout.page_tabs.iter().enumerate() {
                let Some(cell) = sheet.cells.get(index) else {
                    continue;
                };
                draw_image(
                    canvas,
                    &sheet.image,
                    cell.x,
                    cell.y,
                    cell.width,
                    cell.height,
                    rect.x,
                    rect.y,
                    rect.width,
                    rect.height,
                    if index == state.page { 1.0 } else { 0.55 },
                );
            }
        }
        if let Some(arrows) = &assets.arrows {
            if let Some(cell) = arrows.cells.first() {
                draw_image(
                    canvas,
                    &arrows.image,
                    cell.x,
                    cell.y,
                    cell.width,
                    cell.height,
                    layout.prev_arrow.x,
                    layout.prev_arrow.y,
                    layout.prev_arrow.width,
                    layout.prev_arrow.height,
                    if state.page > 0 { 1.0 } else { 0.5 },
                );
            }
            if let Some(cell) = arrows.cells.get(1).or(arrows.cells.first()) {
                draw_image(
                    canvas,
                    &arrows.image,
                    cell.x,
                    cell.y,
                    cell.width,
                    cell.height,
                    layout.next_arrow.x,
                    layout.next_arrow.y,
                    layout.next_arrow.width,
                    layout.next_arrow.height,
                    if state.page + 1 < layout.pages { 1.0 } else { 0.5 },
                );
            }
        }
        for (index, cell) in layout.cells.iter().enumerate() {
            let view = slots.get(&cell.slot);
            let inset = (cell.rect.width / 48).max(1);
            if let Some(thumbnail) = view.and_then(|view| view.thumbnail.as_ref()) {
                let inner_w = cell.rect.width.saturating_sub(inset.saturating_mul(2)).max(1);
                let inner_h = cell.rect.height.saturating_sub(inset.saturating_mul(2)).max(1);
                draw_canvas_scaled(
                    canvas,
                    thumbnail,
                    cell.rect.x + i32::try_from(inset).unwrap_or(0),
                    cell.rect.y + i32::try_from(inset).unwrap_or(0),
                    inner_w,
                    inner_h,
                );
            }
            if let Some(blank) = &assets.blank {
                draw_image(
                    canvas,
                    blank,
                    0,
                    0,
                    blank.width,
                    blank.height,
                    cell.rect.x,
                    cell.rect.y,
                    cell.rect.width,
                    cell.rect.height,
                    1.0,
                );
            } else {
                canvas.fill_rect(
                    cell.rect.x,
                    cell.rect.y,
                    cell.rect.width,
                    cell.rect.height,
                    [24, 32, 48, 180],
                );
            }
            if index == state.focus {
                if let Some(cursor) = &assets.cursor {
                    draw_image(
                        canvas,
                        cursor,
                        0,
                        0,
                        cursor.width,
                        cursor.height,
                        cell.rect.x,
                        cell.rect.y,
                        cell.rect.width,
                        cell.rect.height,
                        1.0,
                    );
                } else {
                    canvas.fill_rect(
                        cell.rect.x,
                        cell.rect.y,
                        cell.rect.width,
                        cell.rect.height,
                        [255, 255, 255, 36],
                    );
                }
            }
            if let Some(font) = font {
                let text_layout = self.slot_text_layout(cell, view, font);
                if text_layout.label_rect.width > 0 && text_layout.label_rect.height > 0 {
                    let rect = &text_layout.label_rect;
                    font.draw_text_clipped(
                        canvas,
                        &text_layout.slot_label,
                        rect.x,
                        rect.y,
                        [
                            rect.x,
                            rect.y,
                            rect.x
                                .saturating_add(i32::try_from(rect.width).unwrap_or(i32::MAX)),
                            rect.y
                                .saturating_add(i32::try_from(rect.height).unwrap_or(i32::MAX)),
                        ],
                        [248, 248, 252],
                        1.0,
                    );
                }
                if let Some(strip) = text_layout.strip {
                    canvas.fill_rect(
                        strip.x,
                        strip.y,
                        strip.width,
                        strip.height,
                        [8, 12, 20, 150],
                    );
                    for line in &text_layout.lines {
                        if line.rect.width == 0 || line.rect.height == 0 {
                            continue;
                        }
                        let rect = &line.rect;
                        font.draw_text_clipped(
                            canvas,
                            &line.text,
                            rect.x,
                            rect.y,
                            [
                                rect.x,
                                rect.y,
                                rect.x
                                    .saturating_add(i32::try_from(rect.width).unwrap_or(i32::MAX)),
                                rect.y.saturating_add(
                                    i32::try_from(rect.height).unwrap_or(i32::MAX),
                                ),
                            ],
                            [248, 248, 252],
                            1.0,
                        );
                    }
                }
            }
        }
        if let Some(confirm) = state.confirm() {
            canvas.fill_rect(
                layout.dialog.x,
                layout.dialog.y,
                layout.dialog.width,
                layout.dialog.height,
                [16, 22, 34, 220],
            );
            if let Some(font) = font {
                let label = match confirm {
                    SaveConfirmKind::Overwrite(_) => "overwrite?",
                    SaveConfirmKind::Delete(_) => "delete?",
                    SaveConfirmKind::QuickSave(_) => "quick save?",
                    SaveConfirmKind::ClearAll => "clear saved data?",
                };
                font.draw_text(
                    canvas,
                    label,
                    layout.dialog.x + 8,
                    layout.dialog.y + 6,
                    [248, 248, 252],
                    1.0,
                );
                font.draw_text(
                    canvas,
                    "OK",
                    layout.dialog_yes.x + 8,
                    layout.dialog_yes.y + 4,
                    [248, 248, 252],
                    1.0,
                );
                font.draw_text(
                    canvas,
                    "Cancel",
                    layout.dialog_no.x + 8,
                    layout.dialog_no.y + 4,
                    [248, 248, 252],
                    1.0,
                );
            }
        }
        if let Some((indicator, now_micros)) = autosave
            && indicator.is_active(now_micros)
        {
            if let Some(page_bg) = &self.page_background {
                draw_image(
                    canvas,
                    page_bg,
                    0,
                    0,
                    page_bg.width,
                    page_bg.height,
                    layout.indicator.x,
                    layout.indicator.y,
                    layout.indicator.width,
                    layout.indicator.height,
                    1.0,
                );
            } else {
                canvas.fill_rect(
                    layout.indicator.x,
                    layout.indicator.y,
                    layout.indicator.width,
                    layout.indicator.height,
                    [16, 22, 34, 200],
                );
            }
            if let Some(font) = font {
                font.draw_text(
                    canvas,
                    "AUTO SAVE",
                    layout.indicator.x + 6,
                    layout.indicator.y + 4,
                    [248, 248, 252],
                    1.0,
                );
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SaveGridMetrics {
    pub margin: u32,
    pub gap: u32,
    pub columns: usize,
    pub rows: usize,
    pub card_width: u32,
    pub card_height: u32,
    pub grid_left: u32,
    pub grid_top: u32,
    pub selector: SaveLoadRect,
    pub arrows: SaveLoadRect,
    pub arrow_width: u32,
    pub arrow_height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SaveSlotCell {
    pub slot: u32,
    pub index: usize,
    pub rect: SaveLoadRect,
    pub occupied: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveLoadLayout {
    pub mode: SaveLoadMode,
    pub page: usize,
    pub pages: usize,
    pub manual_pages: usize,
    pub cells: Vec<SaveSlotCell>,
    pub page_tabs: Vec<SaveLoadRect>,
    pub prev_arrow: SaveLoadRect,
    pub next_arrow: SaveLoadRect,
    pub selector: SaveLoadRect,
    pub arrows: SaveLoadRect,
    pub dialog: SaveLoadRect,
    pub dialog_yes: SaveLoadRect,
    pub dialog_no: SaveLoadRect,
    pub indicator: SaveLoadRect,
    pub columns: usize,
    pub rows: usize,
}

impl SaveLoadLayout {
    pub fn hit_cell(&self, x: f64, y: f64) -> Option<usize> {
        self.cells
            .iter()
            .position(|cell| cell.rect.contains(x, y))
    }

    pub fn hit_tab(&self, x: f64, y: f64) -> Option<usize> {
        self.page_tabs
            .iter()
            .position(|rect| rect.contains(x, y))
    }
}

#[derive(Clone, Default)]
pub struct SaveSlotView {
    pub slot: u32,
    pub occupied: bool,
    pub thumbnail: Option<Arc<Canvas>>,
    pub texts: Vec<String>,
    pub fallback: bool,
}

/// Build the SaveLoad slot view map from a loaded save-data manager.
pub fn views_from_manager(manager: &crate::save::manager::SaveDataManager) -> BTreeMap<u32, SaveSlotView> {
    let mut slots: BTreeMap<u32, SaveSlotView> = BTreeMap::new();
    for slot in manager.native_slots().values() {
        slots.insert(
            slot.slot,
            SaveSlotView {
                slot: slot.slot,
                occupied: true,
                thumbnail: slot
                    .thumbnail
                    .as_ref()
                    .map(|thumbnail| Arc::new(thumbnail.canvas.clone())),
                texts: slot
                    .info
                    .as_ref()
                    .map(|info| info.texts.to_vec())
                    .unwrap_or_default(),
                fallback: false,
            },
        );
    }
    for slot in manager.fallback_slots() {
        slots.insert(
            *slot.0,
            SaveSlotView {
                slot: *slot.0,
                occupied: true,
                thumbnail: Some(Arc::new(slot.1.thumbnail.clone())),
                texts: Vec::new(),
                fallback: true,
            },
        );
    }
    slots
}

/// One fitted line inside a slot card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveTextLine {
    pub text: String,
    pub rect: SaveLoadRect,
    pub chars: usize,
    pub clipped: bool,
}

/// Fitted text placement for one slot card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveSlotTextLayout {
    pub slot: u32,
    pub slot_label: String,
    pub label_rect: SaveLoadRect,
    pub strip: Option<SaveLoadRect>,
    pub lines: Vec<SaveTextLine>,
    pub clipped: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveConfirmKind {
    Overwrite(u32),
    Delete(u32),
    QuickSave(u32),
    ClearAll,
}

impl SaveConfirmKind {
    pub fn slot(self) -> Option<u32> {
        match self {
            Self::Overwrite(slot) | Self::Delete(slot) | Self::QuickSave(slot) => Some(slot),
            Self::ClearAll => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveLoadAction {
    Left,
    Right,
    Up,
    Down,
    Confirm,
    Cancel,
    Delete,
    NextPage,
    PrevPage,
    ToggleMode,
    QuickSave,
    QuickLoad,
    Autosave,
    ClearAll,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveLoadOutcome {
    Unchanged,
    PageChanged,
    ModeChanged,
    ConfirmOpened(SaveConfirmKind),
    ConfirmCancelled,
    Closed,
    Saved {
        slot: u32,
        overwrite: bool,
        autosave: bool,
    },
    Loaded {
        slot: u32,
    },
    Deleted {
        slot: u32,
    },
    Missing {
        slot: u32,
    },
    Cleared,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveLoadState {
    pub mode: SaveLoadMode,
    pub page: usize,
    pub focus: usize,
    pub open: bool,
    confirm: Option<SaveConfirmKind>,
    pub confirmations: usize,
    pub page_changes: usize,
    pub mode_changes: usize,
    pub overwrites: usize,
    pub deletions: usize,
    pub loads: usize,
    pub saves: usize,
}

impl SaveLoadState {
    pub fn new(mode: SaveLoadMode) -> Self {
        Self {
            mode,
            page: 0,
            focus: 0,
            open: true,
            confirm: None,
            confirmations: 0,
            page_changes: 0,
            mode_changes: 0,
            overwrites: 0,
            deletions: 0,
            loads: 0,
            saves: 0,
        }
    }

    pub fn confirm(&self) -> Option<SaveConfirmKind> {
        self.confirm
    }

    pub fn current_slot(&self, layout: &SaveLoadLayout) -> Option<u32> {
        layout.cells.get(self.focus).map(|cell| cell.slot)
    }

    pub fn handle_action(
        &mut self,
        action: SaveLoadAction,
        layout: &SaveLoadLayout,
        occupied: &BTreeSet<u32>,
        plan: &SaveLoadPlan,
    ) -> SaveLoadOutcome {
        if !self.open {
            return SaveLoadOutcome::Unchanged;
        }
        if let Some(pending) = self.confirm {
            return match action {
                SaveLoadAction::Confirm => {
                    self.confirm = None;
                    self.confirmations = self.confirmations.saturating_add(1);
                    match pending {
                        SaveConfirmKind::Overwrite(slot) => {
                            self.overwrites = self.overwrites.saturating_add(1);
                            SaveLoadOutcome::Saved {
                                slot,
                                overwrite: true,
                                autosave: false,
                            }
                        }
                        SaveConfirmKind::Delete(slot) => {
                            self.deletions = self.deletions.saturating_add(1);
                            SaveLoadOutcome::Deleted { slot }
                        }
                        SaveConfirmKind::QuickSave(slot) => {
                            self.saves = self.saves.saturating_add(1);
                            SaveLoadOutcome::Saved {
                                slot,
                                overwrite: occupied.contains(&slot),
                                autosave: false,
                            }
                        }
                        SaveConfirmKind::ClearAll => SaveLoadOutcome::Cleared,
                    }
                }
                SaveLoadAction::Cancel => {
                    self.confirm = None;
                    SaveLoadOutcome::ConfirmCancelled
                }
                _ => SaveLoadOutcome::Unchanged,
            };
        }
        match action {
            SaveLoadAction::Cancel => {
                self.open = false;
                SaveLoadOutcome::Closed
            }
            SaveLoadAction::Left | SaveLoadAction::Right | SaveLoadAction::Up | SaveLoadAction::Down => {
                let count = layout.cells.len();
                if count == 0 {
                    return SaveLoadOutcome::Unchanged;
                }
                let columns = layout.columns.max(1);
                let focus = self.focus.min(count - 1);
                let next = match action {
                    SaveLoadAction::Left => {
                        if focus.is_multiple_of(columns) {
                            focus
                        } else {
                            focus - 1
                        }
                    }
                    SaveLoadAction::Right => {
                        if focus % columns + 1 >= columns || focus + 1 >= count {
                            focus
                        } else {
                            focus + 1
                        }
                    }
                    SaveLoadAction::Up => focus.saturating_sub(columns),
                    SaveLoadAction::Down => {
                        if focus + columns < count {
                            focus + columns
                        } else {
                            focus
                        }
                    }
                    _ => focus,
                };
                self.focus = next;
                SaveLoadOutcome::Unchanged
            }
            SaveLoadAction::NextPage => {
                let pages = layout.pages.max(1);
                let next = (self.page + 1) % pages;
                if next != self.page {
                    self.page = next;
                    self.focus = 0;
                    self.page_changes = self.page_changes.saturating_add(1);
                    SaveLoadOutcome::PageChanged
                } else {
                    SaveLoadOutcome::Unchanged
                }
            }
            SaveLoadAction::PrevPage => {
                let pages = layout.pages.max(1);
                let next = if self.page == 0 { pages - 1 } else { self.page - 1 };
                if next != self.page {
                    self.page = next;
                    self.focus = 0;
                    self.page_changes = self.page_changes.saturating_add(1);
                    SaveLoadOutcome::PageChanged
                } else {
                    SaveLoadOutcome::Unchanged
                }
            }
            SaveLoadAction::ToggleMode => {
                self.mode = match self.mode {
                    SaveLoadMode::Save => SaveLoadMode::Load,
                    SaveLoadMode::Load => SaveLoadMode::Save,
                };
                self.page = 0;
                self.focus = 0;
                self.mode_changes = self.mode_changes.saturating_add(1);
                SaveLoadOutcome::ModeChanged
            }
            SaveLoadAction::Delete => {
                if let Some(slot) = self.current_slot(layout)
                    && occupied.contains(&slot)
                {
                    self.confirm = Some(SaveConfirmKind::Delete(slot));
                    return SaveLoadOutcome::ConfirmOpened(SaveConfirmKind::Delete(slot));
                }
                SaveLoadOutcome::Unchanged
            }
            SaveLoadAction::Confirm => {
                let Some(slot) = self.current_slot(layout) else {
                    return SaveLoadOutcome::Unchanged;
                };
                match self.mode {
                    SaveLoadMode::Save => {
                        if occupied.contains(&slot) {
                            self.confirm = Some(SaveConfirmKind::Overwrite(slot));
                            SaveLoadOutcome::ConfirmOpened(SaveConfirmKind::Overwrite(slot))
                        } else {
                            self.saves = self.saves.saturating_add(1);
                            SaveLoadOutcome::Saved {
                                slot,
                                overwrite: false,
                                autosave: false,
                            }
                        }
                    }
                    SaveLoadMode::Load => {
                        if occupied.contains(&slot) {
                            self.loads = self.loads.saturating_add(1);
                            SaveLoadOutcome::Loaded { slot }
                        } else {
                            SaveLoadOutcome::Missing { slot }
                        }
                    }
                }
            }
            SaveLoadAction::QuickSave => {
                let slot = plan.diagnostics.quick_slot;
                if occupied.contains(&slot) {
                    self.confirm = Some(SaveConfirmKind::QuickSave(slot));
                    SaveLoadOutcome::ConfirmOpened(SaveConfirmKind::QuickSave(slot))
                } else {
                    self.saves = self.saves.saturating_add(1);
                    SaveLoadOutcome::Saved {
                        slot,
                        overwrite: false,
                        autosave: false,
                    }
                }
            }
            SaveLoadAction::QuickLoad => {
                let slot = plan.diagnostics.quick_slot;
                if occupied.contains(&slot) {
                    self.loads = self.loads.saturating_add(1);
                    SaveLoadOutcome::Loaded { slot }
                } else {
                    SaveLoadOutcome::Missing { slot }
                }
            }
            SaveLoadAction::Autosave => {
                let slot = plan.diagnostics.auto_slot;
                SaveLoadOutcome::Saved {
                    slot,
                    overwrite: occupied.contains(&slot),
                    autosave: true,
                }
            }
            SaveLoadAction::ClearAll => {
                self.confirm = Some(SaveConfirmKind::ClearAll);
                SaveLoadOutcome::ConfirmOpened(SaveConfirmKind::ClearAll)
            }
        }
    }

    pub fn handle_key(
        &mut self,
        key: &str,
        layout: &SaveLoadLayout,
        occupied: &BTreeSet<u32>,
        plan: &SaveLoadPlan,
    ) -> SaveLoadOutcome {
        let action = if self.confirm.is_some() {
            match key {
                "Enter" | "NumpadEnter" | "Space" => Some(SaveLoadAction::Confirm),
                "Escape" | "Backspace" => Some(SaveLoadAction::Cancel),
                _ => None,
            }
        } else {
            match key {
                "ArrowLeft" | "KeyA" => Some(SaveLoadAction::Left),
                "ArrowRight" | "KeyD" => Some(SaveLoadAction::Right),
                "ArrowUp" | "KeyW" => Some(SaveLoadAction::Up),
                "ArrowDown" | "KeyS" => Some(SaveLoadAction::Down),
                "Enter" | "NumpadEnter" | "Space" => Some(SaveLoadAction::Confirm),
                "Escape" | "Backspace" => Some(SaveLoadAction::Cancel),
                "Delete" | "KeyX" => Some(SaveLoadAction::Delete),
                "PageDown" => Some(SaveLoadAction::NextPage),
                "PageUp" => Some(SaveLoadAction::PrevPage),
                "Tab" => Some(SaveLoadAction::ToggleMode),
                "F5" => Some(SaveLoadAction::QuickSave),
                "F9" => Some(SaveLoadAction::QuickLoad),
                "F8" => Some(SaveLoadAction::Autosave),
                "F6" => Some(SaveLoadAction::ClearAll),
                _ => None,
            }
        };
        match action {
            Some(action) => self.handle_action(action, layout, occupied, plan),
            None => SaveLoadOutcome::Unchanged,
        }
    }

    pub fn handle_pointer(
        &mut self,
        x: u32,
        y: u32,
        layout: &SaveLoadLayout,
        occupied: &BTreeSet<u32>,
        plan: &SaveLoadPlan,
    ) -> SaveLoadOutcome {
        if !self.open {
            return SaveLoadOutcome::Unchanged;
        }
        let x = f64::from(x);
        let y = f64::from(y);
        if self.confirm.is_some() {
            if layout.dialog_yes.contains(x, y) {
                return self.handle_action(SaveLoadAction::Confirm, layout, occupied, plan);
            }
            if layout.dialog_no.contains(x, y) {
                return self.handle_action(SaveLoadAction::Cancel, layout, occupied, plan);
            }
            return SaveLoadOutcome::Unchanged;
        }
        if layout.prev_arrow.contains(x, y) {
            return self.handle_action(SaveLoadAction::PrevPage, layout, occupied, plan);
        }
        if layout.next_arrow.contains(x, y) {
            return self.handle_action(SaveLoadAction::NextPage, layout, occupied, plan);
        }
        if let Some(tab) = layout.hit_tab(x, y)
            && tab != self.page
        {
            self.page = tab;
            self.focus = 0;
            self.page_changes = self.page_changes.saturating_add(1);
            return SaveLoadOutcome::PageChanged;
        }
        if let Some(index) = layout.hit_cell(x, y) {
            self.focus = index;
            return self.handle_action(SaveLoadAction::Confirm, layout, occupied, plan);
        }
        SaveLoadOutcome::Unchanged
    }
}

/// Autosave indicator state; visible between a trigger and its configured
/// duration driven by the injected host clock.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutosaveIndicator {
    pub active: bool,
    pub slot: Option<u32>,
    pub started_us: u64,
    pub duration_us: u64,
    pub total: usize,
}

impl AutosaveIndicator {
    pub fn trigger(&mut self, now_micros: u64, duration_us: u64, slot: u32) {
        self.active = duration_us > 0;
        self.slot = Some(slot);
        self.started_us = now_micros;
        self.duration_us = duration_us;
        self.total = self.total.saturating_add(1);
    }

    pub fn advance(&mut self, now_micros: u64) {
        if self.active && now_micros.saturating_sub(self.started_us) >= self.duration_us {
            self.active = false;
        }
    }

    pub fn is_active(&self, now_micros: u64) -> bool {
        self.active && now_micros.saturating_sub(self.started_us) < self.duration_us
    }
}

/// Discover save/load screen assets from the configured UI entries.
pub fn discover_with_names(
    index: &ResourceIndex,
    names: &[String],
    config: &GlobalConfig,
    profile: Option<&EngineProfile>,
) -> SaveLoadPlan {
    let base_width = config.screen.base_width.max(1);
    let mut names_sorted: Vec<String> = names.to_vec();
    names_sorted.sort();
    let mut save = RoleSet::default();
    let mut load = RoleSet::default();
    let mut labels: Option<(i32, String, Arc<Image>)> = None;
    let mut page_bg: Option<(i32, String, Arc<Image>)> = None;
    for name in &names_sorted {
        let base = base_lower(name);
        if base.contains("saveload") && base.contains("scrollbar") {
            if let Ok(image) = index.image(name) {
                let score = rank(&base, base_width);
                if prefer(score, &base, labels.as_ref().map(|(score, name, _)| (*score, name.as_str()))) {
                    labels = Some((score, base, image));
                }
            }
            continue;
        }
        if base.contains("saveload") && (base.contains("pagebg") || base.contains("page_bg")) {
            if let Ok(image) = index.image(name) {
                let score = rank(&base, base_width);
                if prefer(score, &base, page_bg.as_ref().map(|(score, name, _)| (*score, name.as_str()))) {
                    page_bg = Some((score, base, image));
                }
            }
            continue;
        }
        let save_mode = base.contains("save") && !base.contains("load");
        let load_mode = base.contains("load") && !base.contains("save");
        if !save_mode && !load_mode {
            continue;
        }
        if base.contains("scrollbar") {
            continue;
        }
        let role = if base.contains("bg_text") || base.contains("_text_") || base.ends_with("_text") {
            Some(Role::Overlay)
        } else if base.contains("bg") {
            Some(Role::Background)
        } else if base.contains("blank") {
            Some(Role::Blank)
        } else if base.contains("cursor") {
            Some(Role::Cursor)
        } else if base.contains("pen") {
            Some(Role::Pen)
        } else if base.contains("_pt") || base.ends_with("pt") {
            Some(Role::Arrows)
        } else {
            None
        };
        let Some(role) = role else {
            continue;
        };
        if !index.image_size(name).is_some_and(|(w, h)| w > 0 && h > 0) {
            continue;
        }
        let Ok(image) = index.image(name) else {
            continue;
        };
        let target = if save_mode { &mut save } else { &mut load };
        target.offer(role, &base, base_width, image);
    }
    let page_labels = labels.map(|(_, _, image)| {
        let count = row_band_count(&image).max(1);
        let cell_height = image.height / u32::try_from(count).unwrap_or(1).max(1);
        let cells = (0..count)
            .map(|index| SourceRect {
                x: 0,
                y: u32::try_from(index).unwrap_or(0).saturating_mul(cell_height),
                width: image.width,
                height: cell_height.max(1),
            })
            .collect();
        SavePageLabels { image, cells }
    });
    let page_background = page_bg.map(|(_, _, image)| image);
    let save_facts = profile.map(|profile| profile.save_facts().clone()).unwrap_or_default();
    let profile_templates = profile.map_or(0, count_templates);
    let has_quick_save = save_facts.has_quick_save;
    let has_autosave = save_facts.has_autosave_indicator;
    let quick_from_profile = save_facts
        .literal_slots
        .iter()
        .copied()
        .find(|slot| *slot >= crate::save::native::AUXILIARY_SLOT_BASE);
    let quick_slot = quick_from_profile.unwrap_or(DEFAULT_QUICK_SLOT);
    let auto_slot = if has_autosave {
        save_facts
            .literal_slots
            .iter()
            .copied()
            .find(|slot| {
                *slot >= crate::save::native::AUXILIARY_SLOT_BASE && *slot != quick_slot
            })
            .unwrap_or(DEFAULT_AUTOSAVE_SLOT)
    } else {
        DEFAULT_AUTOSAVE_SLOT
    };
    let raw_labels = page_labels
        .as_ref()
        .map_or(0, |labels| labels.cells.len());
    let special = usize::from(has_autosave) + usize::from(has_quick_save);
    let manual_pages = raw_labels.saturating_sub(special).max(1);
    let pages = manual_pages + special;
    let missing = save.background.is_none()
        && save.blank.is_none()
        && load.background.is_none()
        && load.blank.is_none();
    let diagnostics = SaveLoadDiagnostics {
        save_background: save.background.is_some(),
        load_background: load.background.is_some(),
        save_blank: save.blank.is_some(),
        load_blank: load.blank.is_some(),
        save_cursor: save.cursor.is_some(),
        load_cursor: load.cursor.is_some(),
        save_arrows: save.arrows.is_some(),
        load_arrows: load.arrows.is_some(),
        save_pen: save.pen.is_some(),
        load_pen: load.pen.is_some(),
        save_overlay: save.overlay.is_some(),
        load_overlay: load.overlay.is_some(),
        page_background: page_background.is_some(),
        page_labels: raw_labels,
        pages,
        manual_pages,
        has_autosave,
        has_quick_save,
        quick_slot,
        auto_slot,
        quick_slot_from_profile: quick_from_profile.is_some(),
        profile_templates,
        missing,
        fallback: missing,
    };
    SaveLoadPlan {
        save: save.finish(),
        load: load.finish(),
        page_labels,
        page_background,
        diagnostics,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Background,
    Overlay,
    Blank,
    Cursor,
    Pen,
    Arrows,
}

#[derive(Default)]
struct RoleSet {
    background: Option<(i32, String, Arc<Image>)>,
    overlay: Option<(i32, String, Arc<Image>)>,
    blank: Option<(i32, String, Arc<Image>)>,
    cursor: Option<(i32, String, Arc<Image>)>,
    pen: Option<(i32, String, Arc<Image>)>,
    arrows: Option<(i32, String, Arc<Image>)>,
}

impl RoleSet {
    fn offer(&mut self, role: Role, base: &str, base_width: u32, image: Arc<Image>) {
        let score = rank(base, base_width);
        let slot = match role {
            Role::Background => &mut self.background,
            Role::Overlay => &mut self.overlay,
            Role::Blank => &mut self.blank,
            Role::Cursor => &mut self.cursor,
            Role::Pen => &mut self.pen,
            Role::Arrows => &mut self.arrows,
        };
        if prefer(score, base, slot.as_ref().map(|(score, name, _)| (*score, name.as_str()))) {
            *slot = Some((score, base.to_string(), image));
        }
    }

    fn finish(self) -> ModeAssets {
        let arrows = self.arrows.map(|(_, _, image)| arrows_from_image(image));
        ModeAssets {
            background: self.background.map(|(_, _, image)| image),
            overlay: self.overlay.map(|(_, _, image)| image),
            blank: self.blank.map(|(_, _, image)| image),
            cursor: self.cursor.map(|(_, _, image)| image),
            pen: self.pen.map(|(_, _, image)| image),
            arrows,
        }
    }
}

fn arrows_from_image(image: Arc<Image>) -> SaveArrowSheet {
    let columns = alpha_bands(&image, false).len().max(1);
    let rows = alpha_bands(&image, true).len().max(1);
    let cell_width = (image.width / u32::try_from(columns).unwrap_or(1).max(1)).max(1);
    let cell_height = (image.height / u32::try_from(rows).unwrap_or(1).max(1)).max(1);
    let mut cells = Vec::with_capacity(columns.saturating_mul(rows));
    for row in 0..rows {
        for column in 0..columns {
            cells.push(SourceRect {
                x: u32::try_from(column).unwrap_or(0).saturating_mul(cell_width),
                y: u32::try_from(row).unwrap_or(0).saturating_mul(cell_height),
                width: cell_width,
                height: cell_height,
            });
        }
    }
    SaveArrowSheet {
        image,
        cells,
        columns,
        rows,
    }
}

fn join_slot_text(view: &SaveSlotView) -> String {
    let mut joined = String::new();
    for part in view.texts.iter().skip(1).take(2) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if !joined.is_empty() {
            joined.push(' ');
        }
        joined.push_str(part);
    }
    joined
}

fn fit_line(font: &FontFace, text: &str, max_width: i32) -> (String, usize, bool) {
    let max_width = max_width.max(1);
    let total = text.chars().count();
    let mut out = String::new();
    let mut width = 0i32;
    let mut consumed = 0usize;
    let mut clipped = false;
    for ch in text.chars() {
        let advance = font.glyph_advance(ch);
        if !out.is_empty() && width.saturating_add(advance) > max_width {
            clipped = true;
            break;
        }
        if out.is_empty() && advance > max_width {
            out.push(ch);
            consumed += 1;
            clipped = true;
            break;
        }
        out.push(ch);
        consumed += 1;
        width = width.saturating_add(advance);
    }
    if consumed < total {
        clipped = true;
    }
    (out, consumed, clipped)
}

fn rect_of(rect: &SaveLoadRect) -> [i32; 4] {
    [
        rect.x,
        rect.y,
        rect.x
            .saturating_add(i32::try_from(rect.width).unwrap_or(i32::MAX)),
        rect.y
            .saturating_add(i32::try_from(rect.height).unwrap_or(i32::MAX)),
    ]
}

fn rects_overlap(left: &[i32; 4], right: &[i32; 4]) -> bool {
    left[0] < right[2] && right[0] < left[2] && left[1] < right[3] && right[1] < left[3]
}

fn draw_canvas_scaled(
    canvas: &mut Canvas,
    source: &Canvas,
    dest_x: i32,
    dest_y: i32,
    dest_width: u32,
    dest_height: u32,
) {
    let (width, height) = (source.width as usize, source.height as usize);
    if width == 0 || height == 0 || source.pixels.len() < width * height * 4 {
        return;
    }
    if dest_width == 0 || dest_height == 0 {
        return;
    }
    for row in 0..dest_height {
        let sy = ((u64::from(row) * height as u64) / u64::from(dest_height)) as usize;
        let ty = dest_y + i32::try_from(row).unwrap_or(i32::MAX);
        if sy >= height || ty < 0 || ty >= canvas.height as i32 {
            continue;
        }
        for column in 0..dest_width {
            let sx = ((u64::from(column) * width as u64) / u64::from(dest_width)) as usize;
            let tx = dest_x + i32::try_from(column).unwrap_or(i32::MAX);
            if sx >= width || tx < 0 || tx >= canvas.width as i32 {
                continue;
            }
            let at = (sy * width + sx) * 4;
            canvas.blend_pixel(
                tx,
                ty,
                [
                    source.pixels[at],
                    source.pixels[at + 1],
                    source.pixels[at + 2],
                    source.pixels[at + 3],
                ],
            );
        }
    }
}

fn base_lower(name: &str) -> String {
    name.rsplit('/')
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase()
}

fn rank(base: &str, base_width: u32) -> i32 {
    let width = match base.rsplit('_').next() {
        Some(token) => match token.parse::<u32>() {
            Ok(width) if width == base_width => 3,
            Ok(_) => 0,
            Err(_) => 1,
        },
        None => 1,
    };
    let language = match base.rsplit('_').next() {
        Some("en" | "zc" | "cn" | "ja") => -2,
        _ => 0,
    };
    width + language
}

fn prefer(score: i32, base: &str, current: Option<(i32, &str)>) -> bool {
    match current {
        None => true,
        Some((current_score, current_base)) => {
            score > current_score || (score == current_score && base < current_base)
        }
    }
}

fn count_templates(profile: &EngineProfile) -> usize {
    profile
        .templates()
        .iter()
        .filter(|template| {
            let upper = template.to_ascii_uppercase();
            upper.contains("SAVELOAD")
                || (upper.contains("SAVE")
                    && (upper.contains("BG")
                        || upper.contains("BLANK")
                        || upper.contains("CURSOR")
                        || upper.contains("PEN")
                        || upper.contains("_PT")))
                || (upper.contains("LOAD")
                    && (upper.contains("BG")
                        || upper.contains("BLANK")
                        || upper.contains("CURSOR")
                        || upper.contains("PEN")
                        || upper.contains("_PT")))
        })
        .count()
}

fn row_band_count(image: &Arc<Image>) -> usize {
    alpha_bands(image, true).len()
}

fn alpha_bands(image: &Image, rows: bool) -> Vec<(u32, u32)> {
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
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;
    use crate::exe::EngineProfile;
    use crate::fixtures::{PakEntry, PakPlan, build_pak, cz0_pixels};
    use crate::profile::ResourceIndex;

    fn temp_root(tag: &str) -> PathBuf {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "luca-save-load-{}-{}-{tag}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temp root");
        path
    }

    fn solid(width: u16, height: u16, rgba: [u8; 4]) -> Vec<u8> {
        cz0_pixels(width, height, move |_, _| rgba)
    }

    fn label_sheet(width: u16, bands: u16, cell: u16, gap: u16) -> Vec<u8> {
        let height = bands.saturating_mul(cell.saturating_add(gap));
        cz0_pixels(width, height, move |_, y| {
            let band = y / cell.saturating_add(gap);
            let row = y % cell.saturating_add(gap);
            if band < bands && row < cell {
                [255, 255, 255, 255]
            } else {
                [0, 0, 0, 0]
            }
        })
    }

    fn arrow_sheet(width: u16, height: u16) -> Vec<u8> {
        let quarter = width / 4;
        cz0_pixels(width, height, move |x, _| {
            if (x >= quarter / 2 && x < quarter) || (x >= width - quarter && x < width - quarter / 2) {
                [255, 255, 255, 255]
            } else {
                [0, 0, 0, 0]
            }
        })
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

    fn save_pack(root: &Path, bands: u16, save_card: (u16, u16), load_card: (u16, u16)) -> ResourceIndex {
        package(
            root,
            &[
                ("save_bg", solid(640, 360, [1, 2, 3, 255])),
                ("load_bg", solid(640, 360, [4, 5, 6, 255])),
                ("SAVE_BLANK_640", solid(save_card.0, save_card.1, [10, 11, 12, 255])),
                ("SAVE_CURSOR_640", solid(save_card.0 + 4, save_card.1 + 4, [13, 14, 15, 255])),
                ("LOAD_BLANK_640", solid(load_card.0, load_card.1, [20, 21, 22, 255])),
                ("LOAD_CURSOR_640", solid(load_card.0 + 4, load_card.1 + 4, [23, 24, 25, 255])),
                ("save_pt_640", arrow_sheet(64, 32)),
                ("load_pt_640", arrow_sheet(64, 32)),
                ("save_pen_640", solid(96, 24, [30, 31, 32, 255])),
                ("load_pen_640", solid(96, 24, [33, 34, 35, 255])),
                ("SAVELOAD_SCROLLBAR_NUM_640", label_sheet(32, bands, 16, 8)),
                ("SaveLoadPageBG", solid(16, 16, [40, 41, 42, 255])),
            ],
        )
    }

    #[test]
    fn save_load_assets_layout_paging_and_state_follow_assets_and_profile() {
        let root_a = temp_root("pack-a");
        let root_b = temp_root("pack-b");
        let index_a = save_pack(&root_a, 5, (96, 54), (80, 50));
        let index_b = save_pack(&root_b, 2, (64, 40), (64, 40));
        let config = GlobalConfig::with_frame(640, 360);
        let profile_a = EngineProfile::fixture_save_profile(true, true, &[201]);
        let profile_b = EngineProfile::fixture_save_profile(false, false, &[]);
        let plan_a = discover_with_names(
            &index_a,
            &config.select_ui_names(&index_a),
            &config,
            Some(&profile_a),
        );
        let plan_b = discover_with_names(
            &index_b,
            &config.select_ui_names(&index_b),
            &config,
            Some(&profile_b),
        );
        assert!(!plan_a.diagnostics.missing);
        assert!(plan_a.diagnostics.save_background && plan_a.diagnostics.load_background);
        assert!(plan_a.diagnostics.save_blank && plan_a.diagnostics.load_blank);
        assert!(plan_a.diagnostics.save_cursor && plan_a.diagnostics.load_cursor);
        assert!(plan_a.diagnostics.save_arrows && plan_a.diagnostics.load_arrows);
        assert!(plan_a.diagnostics.save_pen && plan_a.diagnostics.load_pen);
        assert!(plan_a.diagnostics.page_background);
        assert_eq!(plan_a.diagnostics.page_labels, 5);
        assert_eq!(plan_a.diagnostics.manual_pages, 3);
        assert_eq!(plan_a.diagnostics.pages, 5);
        assert!(plan_a.diagnostics.has_autosave && plan_a.diagnostics.has_quick_save);
        assert_eq!(plan_a.diagnostics.auto_slot, 200);
        assert_eq!(plan_a.diagnostics.quick_slot, 201);
        assert!(plan_a.diagnostics.quick_slot_from_profile);
        assert_eq!(plan_b.diagnostics.page_labels, 2);
        assert_eq!(plan_b.diagnostics.manual_pages, 2);
        assert_eq!(plan_b.diagnostics.pages, 2);
        assert_eq!(plan_b.diagnostics.quick_slot, DEFAULT_QUICK_SLOT);
        assert!(!plan_b.diagnostics.quick_slot_from_profile);

        let summary_a = plan_a.summary(&config);
        let summary_b = plan_b.summary(&config);
        assert_eq!(summary_a, plan_a.summary(&config));
        assert_ne!(summary_a, summary_b);
        assert!(summary_a.contains("save_blank=96x54 load_blank=80x50"));
        assert!(summary_b.contains("save_blank=64x40 load_blank=64x40"));
        assert!(summary_a.contains("pages=5 manual_pages=3"));
        assert!(summary_b.contains("pages=2 manual_pages=2"));

        let occupied: BTreeSet<u32> = [2u32].into_iter().collect();
        let layout_save = plan_a.layout(&config, SaveLoadMode::Save, 0, &occupied);
        let layout_load = plan_a.layout(&config, SaveLoadMode::Load, 0, &occupied);
        assert_ne!(layout_save.cells[0].rect, layout_load.cells[0].rect);
        assert_eq!(layout_save.page_tabs.len(), 5);
        let capacity = layout_save.columns * layout_save.rows;
        assert!(capacity >= 1);
        assert_eq!(layout_save.cells.len(), capacity.min(MANUAL_SLOT_LIMIT as usize));
        assert_eq!(layout_save.cells[0].slot, 1);
        assert_eq!(layout_save.cells[1].slot, 2);
        assert!(layout_save.cells[1].occupied);
        assert!(!layout_save.cells[0].occupied);
        let layout_page1 = plan_a.layout(&config, SaveLoadMode::Save, 1, &occupied);
        assert_eq!(layout_page1.cells[0].slot, 1 + capacity as u32);
        let auto_layout = plan_a.layout(&config, SaveLoadMode::Save, 3, &occupied);
        assert_eq!(auto_layout.cells.len(), 1);
        assert_eq!(auto_layout.cells[0].slot, 200);
        let quick_layout = plan_a.layout(&config, SaveLoadMode::Save, 4, &occupied);
        assert_eq!(quick_layout.cells.len(), 1);
        assert_eq!(quick_layout.cells[0].slot, 201);
        assert!(!plan_b.layout(&config, SaveLoadMode::Save, 0, &occupied).cells.is_empty());

        // State machine: save, overwrite confirmation, delete confirmation, load,
        // paging, mode toggle, quick save/load, autosave and clear.
        let mut state = SaveLoadState::new(SaveLoadMode::Save);
        let empty = BTreeSet::new();
        let outcome = state.handle_key("Enter", &layout_save, &empty, &plan_a);
        assert_eq!(
            outcome,
            SaveLoadOutcome::Saved {
                slot: 1,
                overwrite: false,
                autosave: false
            }
        );
        assert_eq!(
            state.handle_key("ArrowRight", &layout_save, &occupied, &plan_a),
            SaveLoadOutcome::Unchanged
        );
        assert_eq!(state.focus, 1);
        let outcome = state.handle_key("Enter", &layout_save, &occupied, &plan_a);
        assert_eq!(
            outcome,
            SaveLoadOutcome::ConfirmOpened(SaveConfirmKind::Overwrite(2))
        );
        assert_eq!(state.confirm(), Some(SaveConfirmKind::Overwrite(2)));
        // Cancel inside a confirmation keeps the screen open.
        assert_eq!(
            state.handle_key("Escape", &layout_save, &occupied, &plan_a),
            SaveLoadOutcome::ConfirmCancelled
        );
        assert!(state.open);
        state.handle_key("Enter", &layout_save, &occupied, &plan_a);
        assert_eq!(
            state.handle_key("Enter", &layout_save, &occupied, &plan_a),
            SaveLoadOutcome::Saved {
                slot: 2,
                overwrite: true,
                autosave: false
            }
        );
        assert_eq!(state.overwrites, 1);
        assert_eq!(
            state.handle_key("Delete", &layout_save, &occupied, &plan_a),
            SaveLoadOutcome::ConfirmOpened(SaveConfirmKind::Delete(2))
        );
        assert_eq!(
            state.handle_key("Enter", &layout_save, &occupied, &plan_a),
            SaveLoadOutcome::Deleted { slot: 2 }
        );
        assert_eq!(state.deletions, 1);
        assert_eq!(
            state.handle_key("Tab", &layout_save, &occupied, &plan_a),
            SaveLoadOutcome::ModeChanged
        );
        assert_eq!(state.mode, SaveLoadMode::Load);
        let load_layout = plan_a.layout(&config, SaveLoadMode::Load, 0, &occupied);
        assert_eq!(
            state.handle_key("Enter", &load_layout, &empty, &plan_a),
            SaveLoadOutcome::Missing { slot: 1 }
        );
        let present: BTreeSet<u32> = [1u32].into_iter().collect();
        assert_eq!(
            state.handle_key("Enter", &load_layout, &present, &plan_a),
            SaveLoadOutcome::Loaded { slot: 1 }
        );
        assert_eq!(
            state.handle_key("F5", &load_layout, &present, &plan_a),
            SaveLoadOutcome::Saved {
                slot: 201,
                overwrite: false,
                autosave: false
            }
        );
        let with_quick: BTreeSet<u32> = [1u32, 201].into_iter().collect();
        assert_eq!(
            state.handle_key("F5", &load_layout, &with_quick, &plan_a),
            SaveLoadOutcome::ConfirmOpened(SaveConfirmKind::QuickSave(201))
        );
        assert_eq!(
            state.handle_key("Enter", &load_layout, &with_quick, &plan_a),
            SaveLoadOutcome::Saved {
                slot: 201,
                overwrite: true,
                autosave: false
            }
        );
        assert_eq!(
            state.handle_key("F9", &load_layout, &with_quick, &plan_a),
            SaveLoadOutcome::Loaded { slot: 201 }
        );
        assert_eq!(
            state.handle_key("F9", &load_layout, &present, &plan_a),
            SaveLoadOutcome::Missing { slot: 201 }
        );
        assert_eq!(
            state.handle_key("F8", &load_layout, &present, &plan_a),
            SaveLoadOutcome::Saved {
                slot: 200,
                overwrite: false,
                autosave: true
            }
        );
        assert_eq!(
            state.handle_key("ArrowRight", &load_layout, &present, &plan_a),
            SaveLoadOutcome::Unchanged
        );

        // Paging wraps and pointer input hits cells, tabs and arrows.
        let mut pager = SaveLoadState::new(SaveLoadMode::Save);
        assert_eq!(
            pager.handle_key("PageUp", &layout_save, &empty, &plan_a),
            SaveLoadOutcome::PageChanged
        );
        assert_eq!(pager.page, 4);
        assert_eq!(
            pager.handle_key("PageDown", &layout_save, &empty, &plan_a),
            SaveLoadOutcome::PageChanged
        );
        assert_eq!(pager.page, 0);
        let cell_center = layout_save.cells[2].rect.center();
        let clicked_slot = layout_save.cells[2].slot;
        assert_eq!(
            pager.handle_pointer(
                cell_center.0 as u32,
                cell_center.1 as u32,
                &layout_save,
                &empty,
                &plan_a
            ),
            SaveLoadOutcome::Saved {
                slot: clicked_slot,
                overwrite: false,
                autosave: false,
            }
        );
        assert_eq!(pager.focus, 2);
        let tab_center = layout_save.page_tabs[2].center();
        assert_eq!(
            pager.handle_pointer(
                tab_center.0 as u32,
                tab_center.1 as u32,
                &layout_save,
                &empty,
                &plan_a
            ),
            SaveLoadOutcome::PageChanged
        );
        assert_eq!(pager.page, 2);
        let arrow_center = layout_save.prev_arrow.center();
        pager.page = 0;
        assert_eq!(
            pager.handle_pointer(
                arrow_center.0 as u32,
                arrow_center.1 as u32,
                &layout_save,
                &empty,
                &plan_a
            ),
            SaveLoadOutcome::PageChanged
        );
        assert_eq!(pager.page, 4);
        let mut clearer = SaveLoadState::new(SaveLoadMode::Save);
        assert_eq!(
            clearer.handle_key("F6", &layout_save, &occupied, &plan_a),
            SaveLoadOutcome::ConfirmOpened(SaveConfirmKind::ClearAll)
        );
        assert_eq!(
            clearer.handle_key("Enter", &layout_save, &occupied, &plan_a),
            SaveLoadOutcome::Cleared
        );
        let close_center = layout_save.dialog_no.center();
        let mut closing = SaveLoadState::new(SaveLoadMode::Load);
        assert_eq!(
            closing.handle_key("Escape", &layout_load, &empty, &plan_a),
            SaveLoadOutcome::Closed
        );
        assert!(!closing.open);
        let mut pointer_confirm = SaveLoadState::new(SaveLoadMode::Save);
        pointer_confirm.focus = 1;
        assert_eq!(
            pointer_confirm.handle_key("Enter", &layout_save, &occupied, &plan_a),
            SaveLoadOutcome::ConfirmOpened(SaveConfirmKind::Overwrite(2))
        );
        assert_eq!(
            pointer_confirm.handle_pointer(
                close_center.0 as u32,
                close_center.1 as u32,
                &layout_save,
                &occupied,
                &plan_a
            ),
            SaveLoadOutcome::ConfirmCancelled
        );

        // Drawing is deterministic, differs by mode and shows the autosave
        // indicator only while active.
        let thumbnail = Arc::new(Canvas::new(8, 8).expect("thumbnail"));
        let mut views = BTreeMap::new();
        views.insert(
            2,
            SaveSlotView {
                slot: 2,
                occupied: true,
                thumbnail: Some(Arc::clone(&thumbnail)),
                texts: vec!["title".to_string(), "chapter".to_string(), "preview".to_string()],
                fallback: false,
            },
        );
        let state = SaveLoadState::new(SaveLoadMode::Save);
        let mut first = Canvas::new(640, 360).expect("canvas");
        let mut second = Canvas::new(640, 360).expect("canvas");
        plan_a.draw(&mut first, &layout_save, &state, &views, None, None);
        plan_a.draw(&mut second, &layout_save, &state, &views, None, None);
        assert_eq!(first.pixels, second.pixels);
        let mut load_canvas = Canvas::new(640, 360).expect("canvas");
        let load_state = SaveLoadState::new(SaveLoadMode::Load);
        plan_a.draw(&mut load_canvas, &layout_load, &load_state, &views, None, None);
        assert_ne!(first.pixels, load_canvas.pixels, "mode resources differ");
        let mut indicator = AutosaveIndicator::default();
        assert!(!indicator.is_active(0));
        indicator.trigger(0, 10_000, 200);
        assert!(indicator.is_active(5_000));
        let mut active_canvas = Canvas::new(640, 360).expect("canvas");
        plan_a.draw(
            &mut active_canvas,
            &layout_save,
            &state,
            &views,
            None,
            Some((&indicator, 5_000)),
        );
        assert_ne!(first.pixels, active_canvas.pixels);
        indicator.advance(10_000);
        assert!(!indicator.is_active(10_000));
        let mut expired_canvas = Canvas::new(640, 360).expect("canvas");
        plan_a.draw(
            &mut expired_canvas,
            &layout_save,
            &state,
            &views,
            None,
            Some((&indicator, 10_000)),
        );
        assert_eq!(first.pixels, expired_canvas.pixels);
        let _ = fs::remove_dir_all(&root_a);
        let _ = fs::remove_dir_all(&root_b);
    }

    #[test]
    fn missing_save_load_assets_report_fallback_and_controls_still_work() {
        let root = temp_root("empty");
        fs::create_dir_all(&root).expect("root");
        let index = ResourceIndex::open(&root).expect("index opens");
        let config = GlobalConfig::with_frame(640, 360);
        let plan = discover_with_names(&index, &config.select_ui_names(&index), &config, None);
        assert!(plan.diagnostics.missing);
        assert!(plan.diagnostics.fallback);
        let summary = plan.summary(&config);
        assert!(summary.contains("missing=true fallback=true"));
        assert!(summary.contains("pages=1 manual_pages=1"));
        let empty = BTreeSet::new();
        let layout = plan.layout(&config, SaveLoadMode::Save, 0, &empty);
        assert_eq!(layout.cells[0].slot, 1);
        let mut state = SaveLoadState::new(SaveLoadMode::Save);
        assert_eq!(
            state.handle_key("Enter", &layout, &empty, &plan),
            SaveLoadOutcome::Saved {
                slot: 1,
                overwrite: false,
                autosave: false
            }
        );
        state.handle_action(SaveLoadAction::ToggleMode, &layout, &empty, &plan);
        assert_eq!(state.mode, SaveLoadMode::Load);
        let load_layout = plan.layout(&config, SaveLoadMode::Load, 0, &empty);
        assert_eq!(
            state.handle_key("Enter", &load_layout, &empty, &plan),
            SaveLoadOutcome::Missing { slot: 1 }
        );
        let mut canvas = Canvas::new(640, 360).expect("canvas");
        plan.draw(
            &mut canvas,
            &layout,
            &SaveLoadState::new(SaveLoadMode::Save),
            &BTreeMap::new(),
            None,
            None,
        );
        let _ = fs::remove_dir_all(&root);
    }
}
