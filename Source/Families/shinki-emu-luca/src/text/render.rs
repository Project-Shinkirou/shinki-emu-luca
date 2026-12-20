//! Rasterising laid-out text onto a CPU canvas.
//!
//! The reference work carries glyphs only as `CZ2` atlases under
//! `FONT_GOTHIC*`/`FONT_MINCHO`/`FONT_MODERN` together with per-size metric
//! tables under `FONT__INFO`. [`FontFace`] binds one size to its atlas and
//! paints laid-out glyphs with an outline so light and dark backgrounds stay
//! readable. Missing glyphs are skipped, never substituted with borrowed
//! pixels.

use std::collections::BTreeMap;

use crate::config::TextConfig;
use crate::cz::Image;
use crate::error::LucaError;
use crate::font::atlas::{Atlas, Glyph};
use crate::font::metrics::MetricsTable;
use crate::profile::ResourceIndex;
use crate::scene::canvas::Canvas;
use crate::text::layout::Layout;

/// One em size of the reference font, ready to draw glyphs.
///
/// A face also carries a smaller ruby face when the packages provide one; the
/// ruby face is chosen as the smallest recorded size at or above half the base
/// size, which gives 16 px for the 30 px message face.
pub struct FontFace {
    atlas: Atlas,
    ruby: Option<Box<FontFace>>,
}

/// Font metric tables and entry inventory discovered from resource contents.
struct FontCatalog {
    entries: Vec<(String, String)>,
    /// `size -> (glyph record count, metric table bytes)`; the fullest table
    /// wins so patch tables with the same size cannot shadow the main table.
    metrics: BTreeMap<u16, (usize, Vec<u8>)>,
}

impl FontCatalog {
    fn discover(resources: &ResourceIndex) -> Self {
        let entries = resources.package_entries();
        let mut metrics = BTreeMap::new();
        for (package, entry) in &entries {
            let Some(size) = metric_entry_size(entry) else {
                continue;
            };
            let qualified = format!("{package}/{entry}");
            let Ok(bytes) = resources.entry_bytes(&qualified) else {
                continue;
            };
            let Ok(table) = MetricsTable::parse(&bytes) else {
                continue;
            };
            if table.size() != size {
                continue;
            }
            let count = table.glyph_count();
            let replace = metrics
                .get(&size)
                .is_none_or(|(current, _)| count > *current);
            if replace {
                metrics.insert(size, (count, bytes));
            }
        }
        Self { entries, metrics }
    }

    fn sizes(&self) -> Vec<u16> {
        self.metrics.keys().copied().collect()
    }

    fn load_plain(
        &self,
        resources: &ResourceIndex,
        size: u16,
        family: Option<&str>,
        language: Option<&str>,
    ) -> Option<FontFace> {
        let (_, bytes) = self.metrics.get(&size)?;
        let hint = family.map(str::to_ascii_lowercase);
        let mut hinted = Vec::new();
        let mut rest = Vec::new();
        for (package, entry) in &self.entries {
            if !entry_matches_size(entry, size)
                || !package.to_ascii_lowercase().contains("font")
            {
                continue;
            }
            let qualified = format!("{package}/{entry}");
            let is_hint = hint.as_ref().is_some_and(|family| {
                package.to_ascii_lowercase().contains(family)
                    || entry.to_ascii_lowercase().contains(family)
            });
            if is_hint {
                hinted.push(qualified);
            } else {
                rest.push(qualified);
            }
        }
        let mut candidates: Vec<String> = if hinted.is_empty() { rest } else { hinted };
        if let Some(language) = language {
            let mut scored: Vec<(u8, usize, String)> = candidates
                .into_iter()
                .enumerate()
                .map(|(order, name)| {
                    let lower = name.to_ascii_lowercase();
                    let zc = lower.contains("zc");
                    let score = match language {
                        "zc" => {
                            if zc {
                                2
                            } else {
                                0
                            }
                        }
                        "ja" | "jp" => {
                            if zc {
                                0
                            } else {
                                2
                            }
                        }
                        _ => {
                            if zc {
                                0
                            } else {
                                1
                            }
                        }
                    };
                    (score, order, name)
                })
                .collect();
            scored.sort_by(|left, right| {
                right
                    .0
                    .cmp(&left.0)
                    .then_with(|| left.1.cmp(&right.1))
            });
            candidates = scored.into_iter().map(|(_, _, name)| name).collect();
        }
        for name in candidates {
            let Ok(image) = resources.image(&name) else {
                continue;
            };
            let Ok(metrics) = MetricsTable::parse(bytes) else {
                continue;
            };
            if let Ok(atlas) = Atlas::new(image.as_ref().clone(), metrics)
                && atlas.size() == size
            {
                return Some(FontFace { atlas, ruby: None });
            }
        }
        None
    }

    fn load_ruby(
        &self,
        resources: &ResourceIndex,
        size: u16,
        family: Option<&str>,
        language: Option<&str>,
    ) -> Option<FontFace> {
        let start = (size / 2).max(1);
        if start >= size {
            return None;
        }
        (start..size).find_map(|candidate| self.load_plain(resources, candidate, family, language))
    }

    fn load(
        &self,
        resources: &ResourceIndex,
        size: u16,
        family: Option<&str>,
        language: Option<&str>,
    ) -> Option<FontFace> {
        let mut face = self.load_plain(resources, size, family, language)?;
        face.ruby = self
            .load_ruby(resources, size, family, language)
            .map(Box::new);
        Some(face)
    }
}

fn metric_entry_size(name: &str) -> Option<u16> {
    let digits = name.strip_prefix("info")?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u16>().ok().filter(|size| *size > 0)
}

fn entry_matches_size(entry: &str, size: u16) -> bool {
    if metric_entry_size(entry).is_some() || entry.starts_with("infosys") {
        return false;
    }
    let suffix = size.to_string();
    let Some(prefix) = entry.strip_suffix(&suffix) else {
        return false;
    };
    !prefix.is_empty() && !prefix.as_bytes().last().is_some_and(u8::is_ascii_digit)
}

impl std::fmt::Debug for FontFace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FontFace")
            .field("atlas", &self.atlas)
            .field("ruby_size", &self.ruby_size())
            .finish()
    }
}

impl FontFace {
    /// Load the metric table and atlas of `size` from `resources`.
    ///
    /// Returns `None` when the workspace has no matching font package; the
    /// session still runs, it just cannot paint glyphs.
    pub fn load(resources: &ResourceIndex, size: u16) -> Option<Self> {
        Self::load_with_family(resources, size, None)
    }

    /// Load one em size, preferring entries of the family whose package or
    /// entry name contains `family` (case-insensitive).
    pub fn load_with_family(
        resources: &ResourceIndex,
        size: u16,
        family: Option<&str>,
    ) -> Option<Self> {
        let catalog = FontCatalog::discover(resources);
        catalog.load(resources, size, family, None)
    }

    /// Recorded em sizes found in the font packages, ascending.
    pub fn available_sizes(resources: &ResourceIndex) -> Vec<u16> {
        FontCatalog::discover(resources).sizes()
    }

    /// Load the body face selected by the text configuration.
    pub fn load_body(
        resources: &ResourceIndex,
        text: &TextConfig,
        base_height: u32,
        family: Option<&str>,
    ) -> Option<Self> {
        Self::load_body_for_language(resources, text, base_height, family, None)
    }

    /// Load the body face, preferring typefaces matching the active language
    /// script when several script variants are present.
    pub fn load_body_for_language(
        resources: &ResourceIndex,
        text: &TextConfig,
        base_height: u32,
        family: Option<&str>,
        language: Option<&str>,
    ) -> Option<Self> {
        let catalog = FontCatalog::discover(resources);
        let target = text.font_size.map(f32::from).unwrap_or(
            (base_height as f32 * text.font_fraction).max(1.0),
        );
        let size = catalog.sizes().into_iter().min_by(|left, right| {
            (f32::from(*left) - target)
                .abs()
                .total_cmp(&(f32::from(*right) - target).abs())
                .then_with(|| left.cmp(right))
        })?;
        catalog.load(resources, size, family, language)
    }

    /// Metrics of this face, used for wrapping and menu layout.
    pub fn metrics(&self) -> &MetricsTable {
        self.atlas.metrics()
    }

    /// Em size of the ruby face, or `None` when no ruby atlas is available.
    pub fn ruby_size(&self) -> Option<u16> {
        self.ruby.as_ref().map(|face| face.size())
    }

    /// Wrap an atlas directly (tests build one from fixtures).
    #[cfg(test)]
    pub(crate) fn from_atlas(atlas: Atlas) -> Self {
        Self { atlas, ruby: None }
    }

    /// Em size in pixels.
    pub fn size(&self) -> u16 {
        self.atlas.size()
    }

    /// Draw a wrapped layout with only the first `revealed` characters shown.
    pub fn draw_layout(
        &self,
        canvas: &mut Canvas,
        layout: &Layout,
        x: i32,
        y: i32,
        revealed: usize,
        alpha: f32,
    ) {
        self.draw_layout_with_color(canvas, layout, x, y, revealed, alpha, [248, 248, 252]);
    }

    /// Draw a wrapped layout with an explicit default colour for glyphs that
    /// do not carry an inline `$C` colour.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_layout_with_color(
        &self,
        canvas: &mut Canvas,
        layout: &Layout,
        x: i32,
        y: i32,
        revealed: usize,
        alpha: f32,
        default_color: [u8; 3],
    ) {
        let pitch = i32::from(layout.line_height.max(1));
        for (line_index, line) in layout.lines.iter().enumerate() {
            let line_y = y + line_index as i32 * pitch;
            for glyph in &line.glyphs {
                if glyph.index >= revealed {
                    continue;
                }
                let color = glyph
                    .style
                    .color
                    .map(|rgb| [rgb.red, rgb.green, rgb.blue])
                    .unwrap_or(default_color);
                self.draw_glyph(
                    canvas,
                    glyph.ch,
                    x + i32::from(glyph.x),
                    line_y,
                    color,
                    alpha,
                    glyph.style.bold,
                );
                if let (Some(ruby), Some(ruby_face)) = (&glyph.ruby, self.ruby.as_deref()) {
                    let ruby_y = line_y - i32::from(ruby_face.metrics().line_height());
                    let unit_x = x + i32::from(ruby.x);
                    for segment in &ruby.segments {
                        if segment.text.is_empty() {
                            continue;
                        }
                        ruby_face.draw_text(
                            canvas,
                            &segment.text,
                            unit_x + segment.x,
                            ruby_y,
                            color,
                            alpha,
                        );
                    }
                }
            }
        }
    }

    /// Draw one line of text and return its pixel width.
    pub fn draw_text(
        &self,
        canvas: &mut Canvas,
        text: &str,
        x: i32,
        y: i32,
        color: [u8; 3],
        alpha: f32,
    ) -> i32 {
        let mut pen = x;
        for ch in text.chars() {
            self.draw_glyph(canvas, ch, pen, y, color, alpha, false);
            pen += self.glyph_advance(ch);
        }
        pen - x
    }

    /// Advance of one character in pixels, using the metrics table.
    pub fn glyph_advance(&self, ch: char) -> i32 {
        self.atlas
            .metrics()
            .width(ch as u32)
            .map(i32::from)
            .unwrap_or(i32::from(self.atlas.size()))
    }

    /// Pixel width of one line of text.
    pub fn text_width(&self, text: &str) -> i32 {
        text.chars().map(|ch| self.glyph_advance(ch)).sum()
    }

    /// Draw one line of text clipped to `clip` (`x0, y0, x1, y1`) and return
    /// the width of the whole line even when glyphs fall outside the clip.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_text_clipped(
        &self,
        canvas: &mut Canvas,
        text: &str,
        x: i32,
        y: i32,
        clip: [i32; 4],
        color: [u8; 3],
        alpha: f32,
    ) -> i32 {
        let mut pen = x;
        for ch in text.chars() {
            if pen >= clip[2] {
                break;
            }
            self.draw_glyph_clipped(canvas, ch, pen, y, color, alpha, false, Some(clip));
            pen += self.glyph_advance(ch);
        }
        pen - x
    }

    /// Paint one glyph with a dark outline so it reads on any background.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_glyph(
        &self,
        canvas: &mut Canvas,
        ch: char,
        x: i32,
        y: i32,
        color: [u8; 3],
        alpha: f32,
        bold: bool,
    ) {
        self.draw_glyph_clipped(canvas, ch, x, y, color, alpha, bold, None);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_glyph_clipped(
        &self,
        canvas: &mut Canvas,
        ch: char,
        x: i32,
        y: i32,
        color: [u8; 3],
        alpha: f32,
        bold: bool,
        clip: Option<[i32; 4]>,
    ) {
        let Some(glyph) = self.atlas.glyph(ch as u32) else {
            return;
        };
        if !alpha.is_finite() || alpha <= 0.0 {
            return;
        }
        let outline = alpha * 0.85;
        for (dx, dy) in [(-2, 0), (2, 0), (0, -2), (0, 2)] {
            paint_mask_bounded(canvas, &glyph, x + dx, y + dy, [4, 6, 12], outline, clip);
        }
        paint_mask_bounded(canvas, &glyph, x, y, color, alpha, clip);
        if bold {
            paint_mask_bounded(canvas, &glyph, x + 1, y, color, alpha, clip);
        }
    }
}

/// Number of glyphs the face could not resolve since loading.
pub fn missing_glyphs(face: &FontFace) -> u32 {
    let ruby = face
        .ruby
        .as_ref()
        .map_or(0, |ruby| ruby.atlas.missing());
    face.atlas.missing().saturating_add(ruby)
}

/// Blend one glyph mask coloured by `color` at `alpha`.
fn paint_mask_bounded(
    canvas: &mut Canvas,
    glyph: &Glyph,
    x: i32,
    y: i32,
    color: [u8; 3],
    alpha: f32,
    clip: Option<[i32; 4]>,
) {
    let width = glyph.width as usize;
    let height = glyph.height as usize;
    if width == 0 || height == 0 {
        return;
    }
    let bounds = clip.unwrap_or([i32::MIN, i32::MIN, i32::MAX, i32::MAX]);
    for (index, pixel) in glyph.pixels.as_chunks::<4>().0.iter().enumerate() {
        let mask = pixel[3];
        if mask == 0 {
            continue;
        }
        let px = (index % width) as i32;
        let py = (index / width) as i32;
        if px >= width as i32 || py >= height as i32 {
            break;
        }
        let tx = x + px;
        let ty = y + py;
        if tx < bounds[0] || ty < bounds[1] || tx >= bounds[2] || ty >= bounds[3] {
            continue;
        }
        let value = (f32::from(mask) / 255.0 * alpha).clamp(0.0, 1.0);
        let source = [
            color[0],
            color[1],
            color[2],
            (value * 255.0 + 0.5) as u8,
        ];
        canvas.blend_pixel(tx, ty, source);
    }
}

/// Draw a translucent box with a thin border.
pub fn draw_box(
    canvas: &mut Canvas,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    fill: [u8; 4],
    border: [u8; 4],
) {
    canvas.fill_rect(x, y, width, height, fill);
    if width == 0 || height == 0 {
        return;
    }
    canvas.fill_rect(x, y, width, 2, border);
    canvas.fill_rect(x, y + height as i32 - 2, width, 2, border);
    canvas.fill_rect(x, y, 2, height, border);
    canvas.fill_rect(x + width as i32 - 2, y, 2, height, border);
}

/// Decode an image entry through `resources` (exposed for tests and probes).
pub fn load_image(resources: &ResourceIndex, name: &str) -> Result<Image, LucaError> {
    resources.image(name).map(|image| image.as_ref().clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::metrics_table;

    fn face() -> FontFace {
        // 5 px cells (4 px em + 1 px pitch) in a 2x2 grid; record 1 is solid.
        let cell = 5usize;
        let width = 10usize;
        let height = 11usize;
        let mut pixels = vec![0u8; width * height * 4];
        for row in 0..2usize {
            for column in 0..2usize {
                let id = (row * 2 + column) as u8;
                for line in 0..cell {
                    let start = ((row * cell + line) * width + column * cell) * 4;
                    for pixel in 0..cell {
                        let at = start + pixel * 4;
                        let alpha = if id == 0 { 0 } else { 255 };
                        pixels[at..at + 4].copy_from_slice(&[255, 255, 255, alpha]);
                    }
                }
            }
        }
        let metrics = MetricsTable::parse(&metrics_table(
            4,
            &[[0, 4, 0], [0, 4, 0], [0, 4, 0], [0, 4, 0]],
            &[(u32::from('A') as u16, 1), (u32::from('B') as u16, 2)],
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
        FontFace {
            atlas: Atlas::new(image, metrics).expect("fixture atlas"),
            ruby: None,
        }
    }

    /// Installed glyphs paint opaque pixels tinted with the requested colour
    /// and an outline around them; missing glyphs leave the canvas untouched.
    #[test]
    fn draws_tinted_glyphs_with_outline() {
        let font = face();
        let mut canvas = Canvas::new(24, 16).expect("canvas");
        let document = crate::text::layout::parse("A");
        let layout = crate::text::layout::wrap(&document, font.metrics(), 24);
        font.draw_layout(&mut canvas, &layout, 4, 4, 1, 1.0);

        let center = canvas.pixel(5, 5).expect("inside canvas");
        assert_eq!(center[0], 248, "default text colour is near-white");
        assert_eq!(center[3], 255);

        let outline = canvas.pixel(2, 5).expect("outline pixel");
        assert!(outline[3] > 0, "outline is painted around the glyph");
        assert!(outline[0] < 32, "outline is dark");

        // Revealing zero characters paints nothing.
        let mut empty = Canvas::new(24, 16).expect("canvas");
        font.draw_layout(&mut empty, &layout, 4, 4, 0, 1.0);
        assert_eq!(empty.pixels, vec![0; empty.pixels.len()]);

        // U+4E00 is not mapped by the fixture metrics to record 2, but the
        // table falls back to record 0, so only a non-BMP codepoint misses.
        let mut missing = Canvas::new(24, 16).expect("canvas");
        font.draw_glyph(&mut missing, '\u{1F600}', 4, 4, [255, 255, 255], 1.0, false);
        assert_eq!(missing.pixels, vec![0; missing.pixels.len()]);
    }

    /// Ruby segments are painted above the base line; hiding the base glyph
    /// also hides its annotation.
    #[test]
    fn paints_ruby_segments_above_the_base_line() {
        let mut font = face();
        font.ruby = Some(Box::new(face()));
        let mut canvas = Canvas::new(32, 24).expect("canvas");
        let document = crate::text::layout::parse("$[A$/B$]");
        let layout = crate::text::layout::wrap_with_ruby_at(&document, font.metrics(), 32, 4, Some(4));
        font.draw_layout(&mut canvas, &layout, 4, 10, 1, 1.0);

        // Ruby sits one ruby pitch (5 px) above the base line: rows 5..10 while
        // the base glyph occupies rows 10..15.
        let ruby_pixel = canvas.pixel(5, 6).expect("ruby pixel");
        assert!(ruby_pixel[3] > 0, "ruby glyph is painted above the base");
        let base_pixel = canvas.pixel(5, 11).expect("base pixel");
        assert!(base_pixel[3] > 0, "base glyph is painted on its line");

        let mut hidden = Canvas::new(32, 24).expect("canvas");
        font.draw_layout(&mut hidden, &layout, 4, 10, 0, 1.0);
        assert_eq!(hidden.pixels, vec![0; hidden.pixels.len()]);
    }

    /// A box fills its interior and keeps the border distinct from the fill.
    #[test]
    fn draws_box_with_border() {
        let mut canvas = Canvas::new(12, 12).expect("canvas");
        draw_box(
            &mut canvas,
            2,
            2,
            8,
            8,
            [10, 20, 30, 200],
            [200, 200, 200, 255],
        );
        let inside = canvas.pixel(5, 5).expect("interior");
        assert_eq!(inside[3], 200);
        assert_eq!(inside[0], 10);
        let border = canvas.pixel(2, 5).expect("border");
        assert_eq!(border[0], 200);
        assert_eq!(canvas.pixel(0, 0).expect("outside")[3], 0);
    }

    #[test]
    fn language_preference_selects_native_typeface_before_script_variant() {
        use crate::config::TextConfig;
        use crate::fixtures::{PakEntry, PakPlan, build_pak, cz0_pixels};
        use crate::profile::ResourceIndex;

        let root = std::env::temp_dir().join(format!(
            "luca-font-language-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |value| value.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let table = metrics_table(16, &[[0, 17, 0]; 4], &[], &[]);
        let write_package = |relative: &str, entries: Vec<PakEntry>| {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("parent");
            let bytes = build_pak(&PakPlan {
                flags: 0x0103_0603,
                block_size: 256,
                id_start: 1,
                subdir: None,
                entries,
            });
            std::fs::write(path, bytes).expect("package");
        };
        write_package(
            "aa_fontzc/FONTZC_GOTHIC.PAK",
            vec![
                PakEntry::new("info16", table.clone()),
                PakEntry::new("FONTZC_GOTHIC16", cz0_pixels(34, 35, |_, _| [255, 0, 0, 255])),
            ],
        );
        write_package(
            "zz_font/FONT_GOTHIC.PAK",
            vec![
                PakEntry::new("info16", table),
                PakEntry::new("FONT_GOTHIC16", cz0_pixels(51, 35, |_, _| [0, 0, 255, 255])),
            ],
        );
        let index = ResourceIndex::open(&root).expect("index");
        let text = TextConfig::default();
        let native = FontFace::load_body_for_language(&index, &text, 410, None, Some("ja"))
            .expect("native typeface");
        assert_eq!(native.atlas.columns(), 3);
        let variant = FontFace::load_body_for_language(&index, &text, 410, None, Some("zc"))
            .expect("variant typeface");
        assert_eq!(variant.atlas.columns(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }
}
