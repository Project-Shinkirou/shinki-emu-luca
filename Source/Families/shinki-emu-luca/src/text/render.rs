//! Rasterising laid-out text onto a CPU canvas.
//!
//! The reference work carries glyphs only as `CZ2` atlases under
//! `FONT_GOTHIC*`/`FONT_MINCHO`/`FONT_MODERN` together with per-size metric
//! tables under `FONT__INFO`. [`FontFace`] binds one size to its atlas and
//! draws each glyph from the same grid that supplied its metrics. A face
//! can use additional installed character sets and explicit patch grids.

use std::collections::BTreeMap;

use crate::config::{TextConfig, TextShadowConfig};
use crate::cz::Image;
use crate::error::LucaError;
use crate::font::atlas::{Atlas, GlyphView};
use crate::font::metrics::{DEFAULT_WIDTH_STYLE, MetricsTable};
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
    inline: BTreeMap<u16,Option<Box<FontFace>>>,
    family: Option<String>,
    language_hint:Option<String>,
    allow_fallback: bool,
}

/// One metric table found for an em size.
struct MetricRecord {
    /// Package directory/group owning this metric table.
    group: String,
    glyph_count: usize,
    patch:bool,
    bytes: Vec<u8>,
}

/// Font metric tables and entry inventory discovered from resource contents.
struct FontCatalog {
    entries: Vec<(String, String)>,
    /// `size -> metric tables`; selection prefers the group matching the atlas
    /// package so same-size language faces keep their own codepoint maps.
    metrics: BTreeMap<u16, Vec<MetricRecord>>,
}

fn package_group(package: &str) -> &str {
    package
        .rsplit_once('/')
        .map_or(package, |(directory, _)| directory)
}

fn is_patch(package:&str)->bool{
    package.rsplit('/').next().unwrap_or(package).split(['_','-','.']).any(|s|s.eq_ignore_ascii_case("patch"))
}

impl FontCatalog {
    fn discover(resources: &ResourceIndex) -> Self {
        let entries = resources.package_entries();
        let mut metrics: BTreeMap<u16, Vec<MetricRecord>> = BTreeMap::new();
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
            metrics.entry(size).or_default().push(MetricRecord {
                group: package_group(package).to_string(),
                glyph_count: table.glyph_count(),
                patch:is_patch(package),
                bytes,
            });
        }
        Self { entries, metrics }
    }

    fn sizes(&self) -> Vec<u16> {
        self.metrics.keys().copied().collect()
    }

    fn load_plain(
        &self,
        resources:&ResourceIndex,
        size:u16,
        family:Option<&str>,
        language:Option<&str>,
        allow_fallback:bool,
    )->Option<FontFace>{
        let records=self.metrics.get(&size)?;
        let locale=language.filter(|s|!s.is_empty()).map(str::to_ascii_lowercase);
        let hint=family.filter(|s|!s.is_empty()).map(str::to_ascii_lowercase);
        let candidates:Vec<_>=self.entries.iter().filter_map(|(package,entry)|{
            if !entry_matches_size(entry,size) || !package.to_ascii_lowercase().contains("font") {return None}
            let path=format!("{package}/{entry}");
            let preferred=hint.as_ref().is_none_or(|h|path.to_ascii_lowercase().contains(h));
            Some((path,package_group(package),preferred,is_patch(package)))
        }).collect();
        let mut order:Vec<_>=records.iter().collect();
        let matches=|r:&MetricRecord|{
            candidates.iter().any(|(_,g,preferred,patch)|*preferred && *g==r.group && *patch==r.patch)
        };
        let localized=|record:&MetricRecord|locale.as_ref().is_none_or(|tag|record.group.to_ascii_lowercase().contains(tag));
        order.sort_by_key(|r|(r.patch,!localized(r),!matches(r),std::cmp::Reverse(r.glyph_count)));
        let mut primary:Option<Atlas>=None;
        let mut active_groups=std::collections::BTreeSet::new();
        for record in order{
            if record.patch {
                if !active_groups.contains(record.group.as_str()){continue}
            }else if !allow_fallback && (primary.is_some() || !matches(record)) {
                continue
            }
            let mut matching:Vec<_>=candidates.iter().filter(|(_,group,_,patch)|
                *group==record.group && *patch==record.patch).collect();
            matching.sort_by_key(|(_,_,wanted,_)|!*wanted);
            for (name,_,wanted,_) in matching{
                if !record.patch && !*wanted && !allow_fallback {continue}
                let Ok(image)=resources.image(name)else{continue};
                let Ok(metrics)=MetricsTable::parse(&record.bytes)else{continue};
                let Ok(atlas)=Atlas::from_shared(image,metrics)else{continue};
                if atlas.size()!=size {continue}
                if let Some(base)=primary.as_mut(){
                    base.supplement(atlas,record.patch);
                }else{primary=Some(atlas)}
                active_groups.insert(record.group.as_str());
                break
            }
        }
        Some(FontFace{atlas:primary?,ruby:None,inline:BTreeMap::new(),family:family.map(str::to_owned),language_hint:language.map(str::to_owned),allow_fallback})
    }

    fn load_ruby(
        &self,
        resources: &ResourceIndex,
        size: u16,
        family: Option<&str>,
        language: Option<&str>,
        allow_fallback: bool,
    ) -> Option<FontFace> {
        let start = (size / 2).max(1);
        if start >= size {
            return None;
        }
        (start..size).find_map(|candidate| self.load_plain(resources, candidate, family, language,allow_fallback))
    }

    fn load(
        &self,
        resources: &ResourceIndex,
        size: u16,
        family: Option<&str>,
        language: Option<&str>,
        allow_fallback: bool,
    ) -> Option<FontFace> {
        let mut face = self.load_plain(resources, size, family, language,allow_fallback)?;
        face.ruby = self
            .load_ruby(resources, size, family, language,allow_fallback)
            .map(Box::new);
        Some(face)
    }
}

/// Select the requested size by the original registry rule: exact match when
/// present, otherwise the largest recorded size not above the target, else the
/// smallest recorded size.
fn select_font_size(sizes: &[u16], target: f32) -> Option<u16> {
    sizes
        .iter()
        .copied()
        .filter(|size| f32::from(*size) <= target)
        .max()
        .or_else(|| sizes.iter().copied().min())
}

fn metric_entry_size(name: &str) -> Option<u16> {
    let (prefix, digits) = name.rsplit_once("info")?;
    if !(prefix.is_empty()
        || prefix.ends_with('_')
        || prefix.ends_with('-')
        || prefix.ends_with('.'))
    {
        return None;
    }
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
        catalog.load(resources, size, family, None,true)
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
        Self::load_body_with_options(resources,text,base_height,family,language,true)
    }

    pub(crate) fn load_body_with_options(resources:&ResourceIndex,text:&TextConfig,base_height:u32,
        family:Option<&str>,language:Option<&str>,allow_fallback:bool)->Option<Self>{
        let catalog = FontCatalog::discover(resources);
        let target = text.font_size.map(f32::from).unwrap_or(
            (base_height as f32 * text.font_fraction).max(1.0),
        );
        let size = select_font_size(&catalog.sizes(), target)?;
        catalog.load(resources, size, family, language,allow_fallback)
    }

    /// Metrics of this face, used for wrapping and menu layout.
    pub fn metrics(&self) -> &MetricsTable {
        self.atlas.metrics()
    }

    /// Em size of the ruby face, or `None` when no ruby atlas is available.
    pub fn ruby_size(&self) -> Option<u16> {
        self.ruby.as_ref().map(|face| face.size())
    }

    /// Em size in pixels.
    pub fn size(&self) -> u16 {
        self.atlas.size()
    }

    /// Load only the additional em sizes requested by the current string.
    /// Cache negative lookups until the language or base face changes.
    pub(crate) fn prepare_inline(&mut self, raw:&str,resources:&ResourceIndex,language:&str) {
        if !raw.contains("$S") {return;}
        let mut catalog=None;
        for token in super::layout::parse(raw).tokens {
            let super::layout::Token::Size(size) = token else {continue};
            if size==0 || size==self.size() || self.inline.contains_key(&size) {continue;}
            let registry=catalog.get_or_insert_with(||FontCatalog::discover(resources));
            let face=registry.load_plain(resources,size,self.family.as_deref(),self.language_hint.as_deref().or(Some(language)),self.allow_fallback);
            self.inline.insert(size,face.map(Box::new));
        }
    }

    fn for_size(&self, requested: Option<u16>) -> &FontFace {
        requested.and_then(|size|self.inline.get(&size))
            .and_then(|face|face.as_deref()).unwrap_or(self)
    }

    pub(crate) fn wrap(&self, document:&super::layout::Document, width:u16)->Layout {
        super::layout::wrap_inline(document,self.metrics(),width,self.size(),self.ruby_size(),
            |size|Some(self.for_size(Some(size)).metrics()))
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
        self.draw_layout_with_color_and_shadow(
            canvas,
            layout,
            x,
            y,
            revealed,
            alpha,
            default_color,
            None,
        );
    }

    /// Draw a wrapped layout with an optional pixel-stamped shadow pass.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_layout_with_color_and_shadow(
        &self,
        canvas: &mut Canvas,
        layout: &Layout,
        x: i32,
        y: i32,
        revealed: usize,
        alpha: f32,
        default_color: [u8; 3],
        shadow: Option<&TextShadowConfig>,
    ) {
        let pitch = i32::from(layout.line_height.max(1));
        if let Some(shadow) = shadow.filter(|shadow| shadow.passes.iter().any(|pass| pass.alpha != 0)) {
            for (line_index, line) in layout.lines.iter().enumerate() {
                let line_y = y + line_index as i32 * pitch;
                for (glyph_index, glyph) in line.glyphs.iter().enumerate() {
                    if glyph.index >= revealed {
                        continue;
                    }
                    let face = self.for_size(glyph.style.size);
                    let half_em = i32::from(face.size() / 2);
                    let opening_shift = if glyph_index == 0
                        && crate::font::metrics::punctuation_class(glyph.ch as u32) == 6
                    {
                        half_em
                    } else {
                        0
                    };
                    face.draw_glyph_shadow(
                        canvas,
                        glyph.ch,
                        x + i32::from(glyph.x) - opening_shift,
                        line_y,
                        alpha,
                        shadow,
                    );
                }
            }
        }
        for (line_index, line) in layout.lines.iter().enumerate() {
            let line_y = y + line_index as i32 * pitch;
            for (glyph_index, glyph) in line.glyphs.iter().enumerate() {
                if glyph.index >= revealed {
                    continue;
                }
                let color = glyph
                    .style
                    .color
                    .map(|rgb| [rgb.red, rgb.green, rgb.blue])
                    .unwrap_or(default_color);
                let face = self.for_size(glyph.style.size);
                let half_em = i32::from(face.size() / 2);
                let opening_shift = if glyph_index == 0
                    && crate::font::metrics::punctuation_class(glyph.ch as u32) == 6
                {
                    half_em
                } else {
                    0
                };
                face.draw_glyph(
                    canvas,
                    glyph.ch,
                    x + i32::from(glyph.x) - opening_shift,
                    line_y,
                    color,
                    alpha,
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
        self.draw_text_with_shadow(canvas, text, x, y, color, alpha, None)
    }

    /// Draw one line of text with an optional pixel-stamped shadow pass.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_text_with_shadow(
        &self,
        canvas: &mut Canvas,
        text: &str,
        x: i32,
        y: i32,
        color: [u8; 3],
        alpha: f32,
        shadow: Option<&TextShadowConfig>,
    ) -> i32 {
        let chars: Vec<char> = text.chars().collect();
        let last = chars.len().saturating_sub(1);
        if let Some(shadow) = shadow.filter(|shadow| shadow.passes.iter().any(|pass| pass.alpha != 0)) {
            let mut pen = x;
            for (index, ch) in chars.iter().enumerate() {
                self.draw_glyph_shadow(canvas, *ch, pen, y, alpha, shadow);
                pen += self.run_glyph_advance(*ch, index == 0, index == last);
            }
        }
        let mut pen = x;
        for (index, ch) in chars.iter().enumerate() {
            self.draw_glyph(canvas, *ch, pen, y, color, alpha);
            pen += self.run_glyph_advance(*ch, index == 0, index == last);
        }
        pen - x
    }

    fn draw_glyph_shadow(
        &self,
        canvas: &mut Canvas,
        ch: char,
        x: i32,
        y: i32,
        alpha: f32,
        shadow: &TextShadowConfig,
    ) {
        for pass in &shadow.passes {
            let shadow_alpha = alpha * f32::from(pass.alpha) / 255.0;
            if shadow_alpha <= 0.0 {
                continue;
            }
            self.draw_glyph(
                canvas,
                ch,
                x + i32::from(pass.offset[0]),
                y + i32::from(pass.offset[1]),
                pass.color,
                shadow_alpha,
            );
        }
    }

    /// Advance of one character in pixels, using the metrics table.
    pub fn glyph_advance(&self, ch: char) -> i32 {
        self.atlas
            .metrics()
            .width_at_with_style(ch as u32, self.atlas.size(), DEFAULT_WIDTH_STYLE)
            .map(i32::from)
            .unwrap_or(i32::from(self.atlas.size()))
    }

    fn run_glyph_advance(&self, ch: char, first: bool, last: bool) -> i32 {
        self.atlas
            .metrics()
            .compressed_width_at(ch as u32, self.atlas.size(), DEFAULT_WIDTH_STYLE, first, last)
            .map(i32::from)
            .unwrap_or(i32::from(self.atlas.size()))
    }

    /// Pixel width of one line of text.
    pub fn text_width(&self, text: &str) -> i32 {
        i32::from(
            self.atlas
                .metrics()
                .run_width_at(text, self.atlas.size(), DEFAULT_WIDTH_STYLE),
        )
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
        let chars: Vec<char> = text.chars().collect();
        let last = chars.len().saturating_sub(1);
        let mut pen = x;
        for (index, ch) in chars.iter().enumerate() {
            if pen >= clip[2] {
                break;
            }
            self.draw_glyph_clipped(canvas, *ch, pen, y, color, alpha, Some(clip));
            pen += self.run_glyph_advance(*ch, index == 0, index == last);
        }
        pen - x
    }

    /// Paint one glyph from its 8-bit alpha mask with the requested colour.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_glyph(
        &self,
        canvas: &mut Canvas,
        ch: char,
        x: i32,
        y: i32,
        color: [u8; 3],
        alpha: f32,
    ) {
        self.draw_glyph_clipped(canvas, ch, x, y, color, alpha, None);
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
        clip: Option<[i32; 4]>,
    ) {
        let Some(glyph) = self.atlas.view(ch as u32) else {
            return;
        };
        if !alpha.is_finite() || alpha <= 0.0 {
            return;
        }
        paint_mask_bounded(canvas, &glyph, x, y, color, alpha, clip);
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
    glyph: &GlyphView<'_>,
    x: i32,
    y: i32,
    color: [u8; 3],
    alpha: f32,
    clip: Option<[i32; 4]>,
) {
    let [left,top,right,bottom]=clip.unwrap_or([0,0,canvas.width as i32,canvas.height as i32]);
    let x0=left.max(0).saturating_sub(x).clamp(0,glyph.cell as i32) as usize;
    let x1=right.min(canvas.width as i32).saturating_sub(x).clamp(0,glyph.cell as i32) as usize;
    if x1<=x0{return}
    for (j,line) in glyph.lines().enumerate(){
        let ty=y.saturating_add(j as i32);
        if ty<top || ty<0{continue}
        if ty>=bottom || ty>=canvas.height as i32{break}
        for (i,pixel) in line.as_chunks::<4>().0[x0..x1].iter().enumerate(){
            let mask=pixel[3];
            if mask==0{continue}
            let tx=x.saturating_add((x0+i) as i32);
            let value=(f32::from(mask)/255.0*alpha).clamp(0.0,1.0);
            canvas.blend_pixel(tx,ty,[color[0],color[1],color[2],(value*255.0+0.5) as u8]);
        }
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

    #[test]
    fn metric_entry_size_accepts_language_suffix_tables() {
        assert_eq!(metric_entry_size("info30"), Some(30));
        assert_eq!(metric_entry_size("zc_info30"), Some(30));
        assert_eq!(metric_entry_size("zcpatch_info35"), Some(35));
        assert_eq!(metric_entry_size("infosys41"), None);
    }

    #[test]
    fn font_size_selection_uses_registry_floor_and_first_fallback() {
        let sizes = [16, 20, 24, 30, 60];
        assert_eq!(select_font_size(&sizes, 30.0), Some(30));
        assert_eq!(select_font_size(&sizes, 29.9), Some(24));
        assert_eq!(select_font_size(&sizes, 10.0), Some(16));
        assert_eq!(select_font_size(&sizes, 100.0), Some(60));
        assert_eq!(select_font_size(&[], 30.0), None);
    }

    #[test]
    fn default_body_target_uses_recorded_size_forty_at_base_height() {
        let sizes = [16, 20, 24, 30, 40, 48, 60];
        let target = 1080.0 * crate::config::DEFAULT_FONT_FRACTION;
        assert_eq!(select_font_size(&sizes, target), Some(40));
        assert_eq!(crate::config::DEFAULT_BODY_FONT_SIZE, 40);
    }

    #[test]
    fn glyph_draw_paints_only_the_mask_without_a_fixed_outline() {
        let table = metrics_table(4, &[[0, 4, 0]], &[(u16::from(b'A'), 0)], &[]);
        let metrics = MetricsTable::parse(&table).expect("metrics parse");
        let mut pixels = vec![0u8; 5 * 5 * 4];
        pixels[3] = 255;
        let image = Image {
            width: 5,
            height: 5,
            pixels,
            anchor: [0, 0],
            canvas: None,
        };
        let face = FontFace {
            atlas: Atlas::new(image, metrics).expect("atlas"),
            ruby: None,
            inline: Default::default(),
            family: None,
            language_hint:None,
            allow_fallback:true,
        };
        let mut canvas = Canvas::new(32, 32).expect("canvas");
        face.draw_glyph(&mut canvas, 'A', 10, 10, [240, 120, 60], 1.0);
        assert_eq!(canvas.pixel(10, 10), Some([240, 120, 60, 255]));
        assert_eq!(canvas.pixel(8, 10), Some([0, 0, 0, 0]));
        assert_eq!(canvas.pixel(10, 8), Some([0, 0, 0, 0]));
    }
}



