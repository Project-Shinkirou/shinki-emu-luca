//! Choice-menu presentation driven by the engine's `SELECT`/`SELWIN` assets.
//!
//! `task::SelectWin` in the reference engine carries a vertically stacked item
//! sprite sheet: each alpha band is one button state and every choice is drawn
//! with the band matching its focus state. Discovery uses the engine's entry
//! naming, measures each state from the decoded pixels and derives item size,
//! spacing and palette from those measurements instead of repository
//! constants. A missing sheet is diagnosed and falls back to text-only layout.

use std::sync::Arc;

use crate::config::GlobalConfig;
use crate::cz::Image;
use crate::exe::EngineProfile;
use crate::profile::ResourceIndex;
use crate::scene::canvas::Canvas;
use crate::text::render::FontFace;
use crate::text::select::{Rect, SelectMenu};
use crate::ui::{SourceRect, draw_image};

const STATE_ALPHA_THRESHOLD: u8 = 16;
const LIGHT_TEXT_LUMINANCE: f32 = 0.55;

/// Visual state requested for one choice row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SelectState {
    #[default]
    Normal,
    Focused,
    Pressed,
}

impl SelectState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Focused => "focused",
            Self::Pressed => "pressed",
        }
    }
}

/// One sprite band measured from the sheet.
#[derive(Clone, Debug, PartialEq)]
struct StateSprite {
    source: SourceRect,
    luminance: f32,
}

/// Discovered choice-menu sheet and its derived geometry.
#[derive(Clone, Debug)]
struct SelectSheet {
    image: Arc<Image>,
    normal: usize,
    focused: usize,
    pressed: usize,
    states: Vec<StateSprite>,
    item_width: u32,
    item_height: u32,
    gap: u32,
    scale: f32,
}

/// Diagnostics of choice-menu asset discovery.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SelectDiagnostics {
    pub sheets: usize,
    pub states: usize,
    pub item_width: u32,
    pub item_height: u32,
    pub gap: u32,
    pub missing: bool,
    pub fallback: bool,
    pub profile_templates: usize,
}

/// Per-choice placement derived from the active sheet and configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectItemLayout {
    pub rect: Rect,
    pub state: SelectState,
    pub text_x: i32,
    pub text_y: i32,
    pub text_color: [u8; 3],
}

/// Layout of an active choice menu in base-frame coordinates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectLayout {
    pub items: Vec<SelectItemLayout>,
}

impl SelectLayout {
    /// Index of the item under a base-frame point.
    pub fn hit(&self, x: f64, y: f64) -> Option<usize> {
        if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
            return None;
        }
        if x > f64::from(u32::MAX) || y > f64::from(u32::MAX) {
            return None;
        }
        let x = x.round() as u32;
        let y = y.round() as u32;
        self.items
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, item)| item.rect.contains(x, y).then_some(index))
    }
}

/// Choice-menu presentation plan discovered from resources.
#[derive(Clone, Debug)]
pub struct SelectPlan {
    sheet: Option<SelectSheet>,
    style:Option<crate::profile_model::ChoiceStyle>,
    pub diagnostics: SelectDiagnostics,
}

impl SelectPlan {
    pub fn empty() -> Self {
        Self {
            sheet: None,
            style:None,
            diagnostics: SelectDiagnostics {
                missing: true,
                fallback: true,
                ..SelectDiagnostics::default()
            },
        }
    }

    pub fn has_sheet(&self) -> bool {
        self.sheet.is_some()
    }
    pub(crate) fn hide_dialogue(&self)->bool{
        self.style.as_ref().is_some_and(|s|s.hide_dialogue)
    }
    pub(crate) fn keep_shortcuts(&self)->bool{
        self.style.as_ref().is_some_and(|s|s.keep_shortcuts)
    }

    pub(crate) fn read_color(&self,config:&GlobalConfig,choice:bool)->Option<[u8;3]>{
        let mode=config.options.previously_read_mode.as_str();
        if mode!="on" && !(choice && mode=="choices"){return None;}
        self.style.as_ref()?.read_colors.get(&config.options.read_text_color).copied()
    }

    /// Width available to choice text, in base pixels.
    pub fn wrap_width(&self, config: &GlobalConfig) -> u16 {
        if let Some(sheet) = &self.sheet {
            let item_width = scaled(sheet.item_width, sheet.scale);
            let pad = self.style.as_ref().map_or((item_width/4).max(1),
                |style|scaled(u32::from(style.text_margin),sheet.scale));
            return u16::try_from(item_width.saturating_sub(pad.saturating_mul(2)).max(1))
                .unwrap_or(u16::MAX);
        }
        let half = config.screen.base_width.max(1) / 2;
        u16::try_from(half.max(1)).unwrap_or(u16::MAX)
    }

    /// Lay out the choices for the active menu and write hit rectangles back
    /// into its items so pointer actions use the same geometry.
    pub fn layout(&self, config: &GlobalConfig, menu: &SelectMenu) -> SelectLayout {
        let base_width = config.screen.base_width.max(1);
        let base_height = config.screen.base_height.max(1);
        let mut items = Vec::with_capacity(menu.items.len());
        if let Some(sheet) = &self.sheet {
            let item_width = scaled(sheet.item_width, sheet.scale).max(1);
            let item_height = scaled(sheet.item_height, sheet.scale).max(1);
            let gap = scaled(sheet.gap, sheet.scale);
            let count = menu.items.len() as u32;
            let total = item_height
                .saturating_mul(count)
                .saturating_add(gap.saturating_mul(count.saturating_sub(1)));
            let x = base_width.saturating_sub(item_width) / 2;
            let y0 = if let Some(style)=self.style.as_ref()
                && config.options.choices_position=="bottom" {
                base_height.saturating_sub(total)
                    .saturating_sub(scaled(u32::from(style.bottom_margin),sheet.scale))
            }else{base_height.saturating_sub(total)/2};
            let pad_x = (item_width / 4).max(1);
            for (index, item) in menu.items.iter().enumerate() {
                let state = if menu.chosen == Some(index) {
                    SelectState::Pressed
                } else if index == menu.focus {
                    SelectState::Focused
                } else {
                    SelectState::Normal
                };
                let sprite = sheet.sprite_for(state);
                let rect = Rect {
                    x,
                    y: y0.saturating_add(
                        (item_height.saturating_add(gap))
                            .saturating_mul(index as u32),
                    ),
                    width: item_width,
                    height: item_height,
                };
                let layout_height = item.layout.height().max(u32::from(item.layout.line_height));
                let text_y = i32::try_from(rect.y).unwrap_or(i32::MAX)
                    + (i32::try_from(item_height).unwrap_or(i32::MAX)
                        - i32::try_from(layout_height).unwrap_or(i32::MAX))
                        / 2;
                let text_color = color_for_luminance(sprite.luminance);
                let margin=if self.style.is_some(){
                    let text_width=item.layout.lines.iter().map(|l|u32::from(l.width)).max().unwrap_or(0);
                    item_width.saturating_sub(text_width)/2
                }else{pad_x};
                items.push(SelectItemLayout {
                    rect,
                    state,
                    text_x: i32::try_from(rect.x.saturating_add(margin)).unwrap_or(i32::MAX),
                    text_y,
                    text_color,
                });
            }
            return SelectLayout { items };
        }
        let item_width = (base_width / 2).max(1);
        let y0 = base_height / 2;
        let mut y = y0;
        for (index, item) in menu.items.iter().enumerate() {
            let layout_height = item.layout.height().max(u32::from(item.layout.line_height));
            let state = if menu.chosen == Some(index) {
                SelectState::Pressed
            } else if index == menu.focus {
                SelectState::Focused
            } else {
                SelectState::Normal
            };
            let rect = Rect {
                x: base_width.saturating_sub(item_width) / 2,
                y,
                width: item_width,
                height: layout_height.max(1),
            };
            items.push(SelectItemLayout {
                rect,
                state,
                text_x: i32::try_from(rect.x).unwrap_or(i32::MAX),
                text_y: i32::try_from(rect.y).unwrap_or(i32::MAX),
                text_color: [248, 248, 252],
            });
            y = y.saturating_add(layout_height.max(1));
        }
        SelectLayout { items }
    }

    /// Copy laid-out rects into the menu's items for pointer hit testing.
    pub fn apply_rects(&self, layout: &SelectLayout, menu: &mut SelectMenu) {
        for (item, placed) in menu.items.iter_mut().zip(&layout.items) {
            item.rect = placed.rect;
        }
    }

    /// Draw the sheet sprites and choice text for the active layout.
    pub fn draw(
        &self,
        canvas: &mut Canvas,
        menu: &SelectMenu,
        layout: &SelectLayout,
        font: Option<&FontFace>,
    ) {
        if let Some(sheet) = &self.sheet {
            for placed in &layout.items {
                let sprite = sheet.sprite_for(placed.state);
                draw_image(
                    canvas,
                    &sheet.image,
                    sprite.source.x,
                    sprite.source.y,
                    sprite.source.width,
                    sprite.source.height,
                    i32::try_from(placed.rect.x).unwrap_or(i32::MAX),
                    i32::try_from(placed.rect.y).unwrap_or(i32::MAX),
                    placed.rect.width,
                    placed.rect.height,
                    1.0,
                );
            }
        }
        if let Some(font) = font {
            for (item, placed) in menu.items.iter().zip(&layout.items) {
                font.draw_layout_with_color(
                    canvas,
                    &item.layout,
                    placed.text_x,
                    placed.text_y,
                    item.layout.characters,
                    1.0,
                    placed.text_color,
                );
            }
        }
    }

    /// Stable one-line summary of the discovered sheet and its geometry.
    pub fn summary(&self, config: &GlobalConfig) -> String {
        let base_width = config.screen.base_width.max(1);
        let base_height = config.screen.base_height.max(1);
        if let Some(sheet) = &self.sheet {
            let item_width = scaled(sheet.item_width, sheet.scale).max(1);
            let item_height = scaled(sheet.item_height, sheet.scale).max(1);
            let gap = scaled(sheet.gap, sheet.scale);
            let total = item_height
                .saturating_mul(2)
                .saturating_add(gap);
            let x = base_width.saturating_sub(item_width) / 2;
            let y = base_height.saturating_sub(total) / 2;
            let normal = &sheet.states[sheet.normal];
            let focused = &sheet.states[sheet.focused];
            let pressed = &sheet.states[sheet.pressed];
            return format!(
                "style=sheet states={} item={}x{} gap={} scale={:.4} text_width={} pair={},{},{}x{},{}x{} normal_band={},{},{}x{} focus_band={},{},{}x{} pressed_band={},{},{}x{}",
                sheet.states.len(),
                item_width,
                item_height,
                gap,
                sheet.scale,
                self.wrap_width(config),
                x,
                y,
                item_width,
                item_height,
                item_width,
                item_height,
                normal.source.x,
                normal.source.y,
                normal.source.width,
                normal.source.height,
                focused.source.x,
                focused.source.y,
                focused.source.width,
                focused.source.height,
                pressed.source.x,
                pressed.source.y,
                pressed.source.width,
                pressed.source.height,
            );
        }
        format!(
            "style=fallback states=0 item={}x0 gap=0 scale=1.0000 text_width={} pair={},{},{}x0,{}x0",
            self.wrap_width(config),
            self.wrap_width(config),
            base_width.saturating_sub(self.wrap_width(config) as u32) / 2,
            base_height / 2,
            self.wrap_width(config),
            self.wrap_width(config),
        )
    }
}

impl SelectSheet {
    fn sprite_for(&self, state: SelectState) -> &StateSprite {
        let index = match state {
            SelectState::Normal => self.normal,
            SelectState::Focused => self.focused,
            SelectState::Pressed => self.pressed,
        };
        &self.states[index]
    }
}

fn scaled(value: u32, scale: f32) -> u32 {
    if !scale.is_finite() || scale <= 0.0 {
        return value;
    }
    (value as f32 * scale).round().max(1.0) as u32
}

fn color_for_luminance(luminance: f32) -> [u8; 3] {
    if luminance > LIGHT_TEXT_LUMINANCE {
        [20, 22, 28]
    } else {
        [248, 248, 252]
    }
}

fn base_lower(name: &str) -> String {
    name.rsplit('/')
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase()
}

fn select_candidate_score(lower: &str, base_width: u32) -> Option<(u8, Option<u32>)> {
    let mut parts = lower.split('_');
    let head = parts.next()?;
    if !matches!(head, "selwin" | "select" | "selectwin") {
        return None;
    }
    let mut score = 2u8;
    let mut design_width = None;
    for token in parts {
        if token.is_empty() {
            return None;
        }
        if token.bytes().all(|byte| byte.is_ascii_digit()) {
            let width = token.parse::<u32>().ok()?;
            design_width.get_or_insert(width);
            if width == base_width {
                score = 3;
            } else if width >= 320 {
                score = score.min(1);
            }
        } else if matches!(
            token,
            "en" | "zc" | "cn" | "ja" | "jp" | "zh" | "sc" | "tc" | "win"
        ) {
        } else {
            return None;
        }
    }
    Some((score, design_width))
}

fn row_bands(image: &Image, threshold: u8) -> Vec<(u32, u32)> {
    let width = image.width as usize;
    let height = image.height as usize;
    if width == 0 || height == 0 || image.pixels.len() < width * height * 4 {
        return Vec::new();
    }
    let mut bands = Vec::new();
    let mut start = None;
    for y in 0..height {
        let row = &image.pixels[y * width * 4..(y + 1) * width * 4];
        let visible = row.as_chunks::<4>().0.iter().any(|pixel| pixel[3] > threshold);
        if visible && start.is_none() {
            start = Some(y);
        } else if !visible && let Some(begin) = start.take() {
            bands.push((begin as u32, y as u32));
        }
    }
    if let Some(begin) = start {
        bands.push((begin as u32, height as u32));
    }
    bands
}

fn band_sprite(
    image: &Image,
    y0: u32,
    y1: u32,
    threshold: u8,
) -> Option<StateSprite> {
    let width = image.width as usize;
    let height = image.height as usize;
    let mut min_x = width;
    let mut max_x = 0usize;
    let mut weighted = 0f64;
    let mut alpha_sum = 0f64;
    for y in y0 as usize..(y1 as usize).min(height) {
        for x in 0..width {
            let at = (y * width + x) * 4;
            let alpha = image.pixels[at + 3];
            if alpha <= threshold {
                continue;
            }
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            let luma = (0.2126 * f64::from(image.pixels[at])
                + 0.7152 * f64::from(image.pixels[at + 1])
                + 0.0722 * f64::from(image.pixels[at + 2]))
                / 255.0;
            weighted += luma * f64::from(alpha);
            alpha_sum += f64::from(alpha);
        }
    }
    if max_x < min_x || alpha_sum <= 0.0 {
        return None;
    }
    Some(StateSprite {
        source: SourceRect {
            x: min_x as u32,
            y: y0,
            width: (max_x - min_x + 1) as u32,
            height: y1.saturating_sub(y0).max(1),
        },
        luminance: (weighted / alpha_sum) as f32,
    })
}

fn build_sheet(image: Arc<Image>) -> Option<SelectSheet> {
    let bands = row_bands(&image, STATE_ALPHA_THRESHOLD);
    let states: Vec<StateSprite> = bands
        .iter()
        .filter_map(|&(y0, y1)| band_sprite(&image, y0, y1, STATE_ALPHA_THRESHOLD))
        .collect();
    if states.is_empty() {
        return None;
    }
    let mut order: Vec<usize> = (0..states.len()).collect();
    order.sort_by(|&left, &right| {
        states[left]
            .luminance
            .total_cmp(&states[right].luminance)
            .then(left.cmp(&right))
    });
    let normal = order[0];
    let focused = *order.last().unwrap_or(&normal);
    let pressed = if order.len() >= 3 {
        order[order.len() - 2]
    } else {
        focused
    };
    let mut ordered: Vec<&StateSprite> = states.iter().collect();
    ordered.sort_by_key(|sprite| (sprite.source.y, sprite.source.x));
    let mut gaps = Vec::new();
    for pair in ordered.windows(2) {
        let end = pair[0].source.y.saturating_add(pair[0].source.height);
        gaps.push(pair[1].source.y.saturating_sub(end));
    }
    let gap = gaps.first().copied().unwrap_or(0);
    let item_width = states
        .iter()
        .map(|sprite| sprite.source.width)
        .max()
        .unwrap_or(1)
        .max(1);
    let item_height = states
        .iter()
        .map(|sprite| sprite.source.height)
        .max()
        .unwrap_or(1)
        .max(1);
    Some(SelectSheet {
        image,
        normal,
        focused,
        pressed,
        states,
        item_width,
        item_height,
        gap,
        scale: 1.0,
    })
}

/// Discover the choice-menu sheet from configured UI entry names.
pub fn discover_with_names(
    index: &ResourceIndex,
    names: &[String],
    config: &GlobalConfig,
    profile: Option<&EngineProfile>,
) -> SelectPlan {
    let base_width = config.screen.base_width.max(1);
    let mut profile_templates = 0usize;
    if let Some(engine) = profile {
        profile_templates = engine
            .templates()
            .iter()
            .filter(|template| {
                let lower = template.rsplit('/').next().unwrap_or(template).to_ascii_lowercase();
                matches!(lower.as_str(), "selwin" | "select" | "selectwin")
            })
            .count();
    }
    let mut candidates: Vec<(u8, String, u32)> = Vec::new();
    for name in names {
        let lower = base_lower(name);
        let Some((score, design_width)) = select_candidate_score(&lower, base_width) else {
            continue;
        };
        let Some((width, height)) = index.image_size(name) else {
            continue;
        };
        if width == 0 || height == 0 {
            continue;
        }
        let scale = design_width
            .filter(|width| *width >= 320)
            .map_or(1.0, |width| base_width as f32 / width as f32);
        candidates.push((score, name.clone(), scale.to_bits()));
    }
    candidates.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.cmp(&right.1))
    });
    for (_, name, scale_bits) in candidates {
        let Ok(image) = index.image(&name) else {
            continue;
        };
        if let Some(mut sheet) = build_sheet(image) {
            sheet.scale = f32::from_bits(scale_bits);
            let style=profile.and_then(EngineProfile::behavior).and_then(|p|p.choice_style.as_ref())
                .filter(|s|s.states.iter().all(|&i|i<sheet.states.len()) && u32::from(s.pitch)>=sheet.item_height)
                .cloned();
            if let Some(style)=&style {
                [sheet.normal,sheet.focused,sheet.pressed]=style.states;
                sheet.gap=u32::from(style.pitch)-sheet.item_height;
            }
            let diagnostics = SelectDiagnostics {
                sheets: 1,
                states: sheet.states.len(),
                item_width: scaled(sheet.item_width, sheet.scale).max(1),
                item_height: scaled(sheet.item_height, sheet.scale).max(1),
                gap: scaled(sheet.gap, sheet.scale),
                missing: false,
                fallback: false,
                profile_templates,
            };
            return SelectPlan {
                sheet: Some(sheet),
                style,
                diagnostics,
            };
        }
    }
    let mut plan = SelectPlan::empty();
    plan.diagnostics.profile_templates = profile_templates;
    plan
}



