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
        self.items.iter().position(|item| item.rect.contains(x, y))
    }
}

/// Choice-menu presentation plan discovered from resources.
#[derive(Clone, Debug)]
pub struct SelectPlan {
    sheet: Option<SelectSheet>,
    pub diagnostics: SelectDiagnostics,
}

impl SelectPlan {
    pub fn empty() -> Self {
        Self {
            sheet: None,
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

    /// Width available to choice text, in base pixels.
    pub fn wrap_width(&self, config: &GlobalConfig) -> u16 {
        if let Some(sheet) = &self.sheet {
            let item_width = scaled(sheet.item_width, sheet.scale);
            let pad = (item_width / 4).max(1);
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
            let y0 = base_height.saturating_sub(total) / 2;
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
                items.push(SelectItemLayout {
                    rect,
                    state,
                    text_x: i32::try_from(rect.x.saturating_add(pad_x)).unwrap_or(i32::MAX),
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
                diagnostics,
            };
        }
    }
    let mut plan = SelectPlan::empty();
    plan.diagnostics.profile_templates = profile_templates;
    plan
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::fixtures::{PakEntry, PakPlan, build_pak, cz0_pixels};
    use crate::text::layout::Layout;
    use crate::text::select::{SelectItem, SelectMenu};

    fn temp_root(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "luca-select-{}-{}-{tag}",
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
        fs::write(root.join("parts.PAK"), bytes).expect("package");
    }

    /// Draw vertical state bands over a transparent sheet.
    fn state_sheet(
        width: u16,
        height: u16,
        bands: &[(u16, u16, u16, u16, [u8; 4])],
    ) -> Vec<u8> {
        let mut pixels = vec![[0u8; 4]; usize::from(width) * usize::from(height)];
        for &(x0, x1, y0, y1, color) in bands {
            for y in y0..y1 {
                for x in x0..x1 {
                    pixels[usize::from(y) * usize::from(width) + usize::from(x)] = color;
                }
            }
        }
        cz0_pixels(width, height, move |x, y| {
            pixels[usize::from(y) * usize::from(width) + usize::from(x)]
        })
    }

    fn menu(count: usize, focus: usize) -> SelectMenu {
        SelectMenu {
            variable: 6001,
            items: (0..count)
                .map(|index| SelectItem {
                    text: format!("choice {index}"),
                    choice: index,
                    layout: Layout::default(),
                    rect: Rect::default(),
                })
                .collect(),
            focus,
            chosen: None,
        }
    }

    fn render_hash(plan: &SelectPlan, menu: &SelectMenu, config: &GlobalConfig) -> u64 {
        let layout = plan.layout(config, menu);
        let mut canvas = Canvas::new(config.screen.base_width, config.screen.base_height)
            .expect("canvas");
        plan.draw(&mut canvas, menu, &layout, None);
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for byte in canvas.pixels {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }

    #[test]
    fn select_style_and_geometry_come_from_assets_not_constants() {
        let root = temp_root("styles");
        package(
            &root,
            &[
                (
                    "SELECT",
                    state_sheet(
                        200,
                        120,
                        &[
                            (20, 180, 8, 48, [220, 220, 250, 255]),
                            (20, 180, 58, 98, [30, 40, 80, 255]),
                        ],
                    ),
                ),
                (
                    "SELECT_four",
                    // Not a recognized select name; proves unrelated entries
                    // cannot steal the sheet.
                    state_sheet(80, 80, &[(0, 80, 0, 80, [255, 0, 0, 255])]),
                ),
            ],
        );
        let index = ResourceIndex::open(&root).expect("first index");
        let names = index.named_entries();
        let config = GlobalConfig::with_frame(640, 360);
        let first = discover_with_names(&index, &names, &config, None);
        assert!(first.has_sheet());
        assert_eq!(first.diagnostics.states, 2);
        assert_eq!(first.diagnostics.item_width, 160);
        assert_eq!(first.diagnostics.item_height, 40);
        assert_eq!(first.diagnostics.gap, 10);

        let second_root = temp_root("second");
        package(
            &second_root,
            &[(
                "SELWIN",
                state_sheet(
                    320,
                    150,
                    &[
                        (40, 280, 5, 45, [20, 120, 200, 255]),
                        (40, 280, 55, 100, [250, 250, 240, 255]),
                        (40, 280, 110, 145, [240, 210, 80, 255]),
                    ],
                ),
            )],
        );
        let second_index = ResourceIndex::open(&second_root).expect("second index");
        let second_names = second_index.named_entries();
        let second = discover_with_names(&second_index, &second_names, &config, None);
        assert_eq!(second.diagnostics.states, 3);
        assert_eq!(second.diagnostics.item_width, 240);
        assert_eq!(second.diagnostics.item_height, 45);
        assert_eq!(second.diagnostics.gap, 10);

        let third_root = temp_root("third");
        package(
            &third_root,
            &[(
                "SELECT_640",
                state_sheet(
                    480,
                    300,
                    &[
                        (40, 440, 4, 34, [230, 230, 230, 255]),
                        (40, 440, 40, 80, [10, 40, 120, 255]),
                        (40, 440, 86, 136, [120, 200, 90, 255]),
                        (40, 440, 142, 172, [250, 200, 40, 255]),
                    ],
                ),
            )],
        );
        let third_index = ResourceIndex::open(&third_root).expect("third index");
        let third_names = third_index.named_entries();
        let third = discover_with_names(&third_index, &third_names, &config, None);
        assert_eq!(third.diagnostics.states, 4);
        assert_eq!(third.diagnostics.item_width, 400);
        assert_eq!(third.diagnostics.item_height, 50);
        assert_eq!(third.diagnostics.gap, 6);

        let menu = menu(3, 1);
        let layouts = [
            first.layout(&config, &menu),
            second.layout(&config, &menu),
            third.layout(&config, &menu),
        ];
        let mut rects = Vec::new();
        for (plan, layout) in [&first, &second, &third].into_iter().zip(&layouts) {
            assert_eq!(layout.items.len(), 3);
            for (index, placed) in layout.items.iter().enumerate() {
                let (cx, cy) = placed.rect.center();
                assert_eq!(layout.hit(f64::from(cx), f64::from(cy)), Some(index));
            }
            assert_eq!(layout.hit(-1.0, 0.0), None);
            let outer_x = f64::from(layout.items[0].rect.x) - 1.0;
            let outer_y = f64::from(layout.items[0].rect.y);
            assert_eq!(layout.hit(outer_x, outer_y), None);
            // Drawing uses the sheet, so the rendered frame is non-empty and
            // depends on the chosen asset.
            let mut canvas = Canvas::new(640, 360).expect("canvas");
            plan.draw(&mut canvas, &menu, layout, None);
            assert!(canvas.has_visible_pixel());
            rects.push(layout.items[0].rect);
        }
        assert_ne!(rects[0], rects[1], "style changes geometry");
        assert_ne!(rects[0], rects[2], "style changes geometry");
        assert_ne!(rects[1], rects[2], "style changes geometry");

        let hashes = [
            render_hash(&first, &menu, &config),
            render_hash(&second, &menu, &config),
            render_hash(&third, &menu, &config),
        ];
        assert_ne!(hashes[0], hashes[1], "rendered frames differ by style");
        assert_ne!(hashes[0], hashes[2], "rendered frames differ by style");
        assert_ne!(hashes[1], hashes[2], "rendered frames differ by style");

        // State bands are chosen by measured luminance, not fixed row order.
        let first_layout = &layouts[0];
        assert_eq!(first_layout.items[0].state, SelectState::Normal);
        assert_eq!(first_layout.items[1].state, SelectState::Focused);
        assert!(first_layout.items[1].text_color[0] < first_layout.items[0].text_color[0]);
        let second_layout = &layouts[1];
        assert_eq!(second_layout.items[0].state, SelectState::Normal);
        assert_eq!(second_layout.items[1].state, SelectState::Focused);

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&second_root);
        let _ = fs::remove_dir_all(&third_root);
    }

    #[test]
    fn missing_select_assets_report_and_fall_back_to_text_layout() {
        let root = temp_root("missing");
        package(&root, &[("unrelated", state_sheet(32, 32, &[(0, 32, 0, 32, [1, 2, 3, 255])]))]);
        let index = ResourceIndex::open(&root).expect("index");
        let names = index.named_entries();
        let config = GlobalConfig::with_frame(640, 360);
        let plan = discover_with_names(&index, &names, &config, None);
        assert!(!plan.has_sheet());
        assert!(plan.diagnostics.missing);
        assert!(plan.diagnostics.fallback);
        assert_eq!(plan.diagnostics.states, 0);
        let font = fixture_font();
        let mut menu = menu(2, 0);
        for item in &mut menu.items {
            item.layout = crate::text::layout::wrap(
                &crate::text::layout::parse("cch"),
                font.metrics(),
                300,
            );
        }
        let layout = plan.layout(&config, &menu);
        assert_eq!(layout.items.len(), 2);
        assert_eq!(layout.items[0].rect.width, 320);
        let (cx, cy) = layout.items[0].rect.center();
        assert_eq!(layout.hit(f64::from(cx), f64::from(cy)), Some(0));
        let mut canvas = Canvas::new(640, 360).expect("canvas");
        plan.draw(&mut canvas, &menu, &layout, Some(&font));
        assert!(canvas.has_visible_pixel(), "text still renders without a sheet");
        let _ = fs::remove_dir_all(&root);
    }

    fn fixture_font() -> FontFace {
        use crate::cz::Image;
        use crate::font::Atlas;
        use crate::font::metrics::MetricsTable;
        let cell = 5usize;
        let width = 10usize;
        let height = 11usize;
        let mut pixels = vec![0u8; width * height * 4];
        for row in 0..2usize {
            for column in 0..2usize {
                let id = (row * 2 + column) as u8;
                let alpha = if id == 0 { 0 } else { 255 };
                for line in 0..cell {
                    let start = ((row * cell + line) * width + column * cell) * 4;
                    for pixel in 0..cell {
                        let at = start + pixel * 4;
                        pixels[at..at + 4].copy_from_slice(&[255, 255, 255, alpha]);
                    }
                }
            }
        }
        let metrics = MetricsTable::parse(&crate::fixtures::metrics_table(
            4,
            &[[0, 4, 0], [0, 4, 0], [0, 4, 0], [0, 4, 0]],
            &[(u32::from('c') as u16, 1), (u32::from('h') as u16, 2)],
            &[],
        ))
        .expect("fixture metrics");
        let image = Image {
            width: width as u32,
            height: height as u32,
            pixels,
            anchor: [0, 0],
            canvas: None,
        };
        FontFace::from_atlas(Atlas::new(image, metrics).expect("fixture atlas"))
    }
}
