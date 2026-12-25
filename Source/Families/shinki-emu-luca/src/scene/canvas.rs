//! CPU compositing of scene layers onto an RGBA8 canvas.
//!
//! Layers are drawn in [`Scene::render_order`] order. Each layer resolves its
//! image reference through [`TextureSource`]; a layer whose reference is absent
//! or cannot be resolved is skipped and counted as missing, leaving the canvas
//! transparent at that layer's footprint. The rendered frame uses the host
//! convention recorded in `tasks/LUCA-SPEC.md`: top-left origin, row-major RGBA8.
//!
//! The image reference word comes from `IMAGELOAD` and `IMAGEUPDATE`. How a
//! reference maps onto a package entry is still open, so this module accepts
//! the mapping from its caller rather than guessing a package offset.
//!
//! Geometry: a layer position names the layer's anchor point on the screen and
//! the image hangs at [`Image::anchor`] from it, so a decoded header with a
//! placement block keeps its anchor point under the script coordinates while a
//! plain header puts its top-left corner there. Rotation in degrees and scale
//! act around that anchor point, and the scene-wide tween displacement is added
//! to every layer. Sampling is nearest-neighbour, which keeps the output a pure
//! function of the layer state.

use std::sync::Arc;

use crate::cz::Image;
use crate::error::LucaError;
use crate::scene::layer::{Layer, Scene};

/// Default host frame width recorded for the reference work.
pub const DEFAULT_WIDTH: u32 = 1920;
/// Default host frame height recorded for the reference work.
pub const DEFAULT_HEIGHT: u32 = 1080;

/// Resolve an image reference word to decoded pixels.
///
/// Returning `None` means the reference has no image; the caller still draws
/// the rest of the scene and reports the gap in [`RenderStats::missing`].
pub trait TextureSource {
    fn resolve(&self, image: u16) -> Option<Arc<Image>>;
}

impl TextureSource for std::collections::HashMap<u16, Arc<Image>> {
    fn resolve(&self, image: u16) -> Option<Arc<Image>> {
        self.get(&image).cloned()
    }
}

/// RGBA8 raster with top-left origin and 4 bytes per pixel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Canvas {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl Canvas {
    /// Allocate a transparent canvas.
    pub fn new(width: u32, height: u32) -> Result<Self, LucaError> {
        let pixels = usize::try_from(width)
            .ok()
            .and_then(|w| {
                usize::try_from(height)
                    .ok()
                    .and_then(|h| w.checked_mul(h))
            })
            .and_then(|count| count.checked_mul(4))
            .ok_or_else(|| LucaError::Invalid("canvas dimensions overflow".to_string()))?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(pixels)
            .map_err(|_| LucaError::Invalid("canvas allocation exceeds memory".to_string()))?;
        bytes.resize(pixels, 0);
        Ok(Self {
            width,
            height,
            pixels: bytes,
        })
    }

    pub fn clear(&mut self) {
        self.pixels.fill(0);
    }

    /// Pixel at `(x, y)`, or `None` outside the canvas.
    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let at = (y as usize * self.width as usize + x as usize) * 4;
        let slice = self.pixels.get(at..at + 4)?;
        Some([slice[0], slice[1], slice[2], slice[3]])
    }

    /// Whether any pixel has non-zero alpha.
    pub fn has_visible_pixel(&self) -> bool {
        self.pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[3] != 0)
    }

    /// Composite one straight-alpha source pixel at `(x, y)`.
    pub fn blend_pixel(&mut self, x: i32, y: i32, source: [u8; 4]) {
        if x < 0 || y < 0 || source[3] == 0 {
            return;
        }
        let (Ok(x), Ok(y)) = (u32::try_from(x), u32::try_from(y)) else {
            return;
        };
        if x >= self.width || y >= self.height {
            return;
        }
        let at = (y as usize * self.width as usize + x as usize) * 4;
        let Some(destination) = self.pixels.get_mut(at..at + 4) else {
            return;
        };
        blend_source_over(destination, &source, f32::from(source[3]) / 255.0);
    }

    /// Fill an axis-aligned rectangle with a straight-alpha colour.
    ///
    /// Coordinates outside the canvas are clipped instead of rejected.
    pub fn fill_rect(&mut self, x: i32, y: i32, width: u32, height: u32, color: [u8; 4]) {
        if color[3] == 0 || width == 0 || height == 0 {
            return;
        }
        let x0 = i64::from(x).max(0);
        let y0 = i64::from(y).max(0);
        let x1 = (i64::from(x) + i64::from(width)).min(i64::from(self.width));
        let y1 = (i64::from(y) + i64::from(height)).min(i64::from(self.height));
        for py in y0..y1 {
            for px in x0..x1 {
                self.blend_pixel(px as i32, py as i32, color);
            }
        }
    }
}

/// What one compositing pass found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderStats {
    /// Visible layers considered, in draw order.
    pub layers: usize,
    /// Layers whose texture resolved and was composited.
    pub drawn: usize,
    /// Layers with no image reference or an unresolved reference.
    pub missing: usize,
}

/// Scale `source` to `width` x `height` using nearest-neighbour sampling.
///
/// Used when the host frame differs from the configured base resolution: the
/// frame is composed at the base resolution and mapped to the host frame, so
/// image anchors and every layout coordinate share one mapping. An exact
/// match still copies the pixels through the same deterministic path.
pub fn scale_canvas(source: &Canvas, width: u32, height: u32) -> Result<Canvas, LucaError> {
    let mut canvas = Canvas::new(width, height)?;
    if source.width == 0 || source.height == 0 || width == 0 || height == 0 {
        return Ok(canvas);
    }
    let src = &source.pixels;
    let dst = &mut canvas.pixels;
    let sw = source.width as usize;
    let sh = source.height as usize;
    if src.len() < sw * sh * 4 {
        return Ok(canvas);
    }
    if sw == width as usize && sh == height as usize {
        dst.copy_from_slice(src);
        return Ok(canvas);
    }
    let scale_x = sw as f64 / width as f64;
    let scale_y = sh as f64 / height as f64;
    let mut x_left = Vec::with_capacity(width as usize);
    let mut x_right = Vec::with_capacity(width as usize);
    let mut x_weight = Vec::with_capacity(width as usize);
    for x in 0..width {
        let position = ((x as f64 + 0.5) * scale_x - 0.5).clamp(0.0, (sw - 1) as f64);
        let left = position.floor() as usize;
        let right = (left + 1).min(sw - 1);
        x_left.push(left * 4);
        x_right.push(right * 4);
        x_weight.push(((position - left as f64) * 256.0).round() as u32);
    }
    let width_usize = width as usize;
    let stride = width_usize * 4;
    let bands = if dst.len() >= 512 * 1024 {
        std::thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(1)
            .clamp(1, 8)
    } else {
        1
    };
    let rows_per_band = (height as usize).div_ceil(bands).max(1);
    let mut band_start = 0usize;
    std::thread::scope(|scope| {
        for band in dst.chunks_mut(stride * rows_per_band) {
            let y_start = band_start;
            band_start += band.len().div_ceil(stride);
            let x_left = &x_left;
            let x_right = &x_right;
            let x_weight = &x_weight;
            scope.spawn(move || {
                for (row_index, out_row) in band.chunks_mut(stride).enumerate() {
                    let y = y_start + row_index;
                    let position = ((y as f64 + 0.5) * scale_y - 0.5).clamp(0.0, (sh - 1) as f64);
                    let top = position.floor() as usize;
                    let bottom = (top + 1).min(sh - 1);
                    let wy = ((position - top as f64) * 256.0).round() as u32;
                    let iwy = 256 - wy;
                    let top_row = top * sw * 4;
                    let bottom_row = bottom * sw * 4;
                    for x in 0..width_usize {
                        let left = x_left[x];
                        let right = x_right[x];
                        let wx = x_weight[x];
                        let iwx = 256 - wx;
                        let tl = top_row + left;
                        let tr = top_row + right;
                        let bl = bottom_row + left;
                        let br = bottom_row + right;
                        let to = x * 4;
                        for channel in 0..4 {
                            let top_value = u32::from(src[tl + channel]) * iwx
                                + u32::from(src[tr + channel]) * wx;
                            let bottom_value = u32::from(src[bl + channel]) * iwx
                                + u32::from(src[br + channel]) * wx;
                            let value = (top_value * iwy + bottom_value * wy + 32_768) >> 16;
                            out_row[to + channel] = value.min(255) as u8;
                        }
                    }
                }
            });
        }
    });
    Ok(canvas)
}

/// Scale `source` into an aspect-fit content rectangle centered in a black
/// `width` × `height` frame, leaving letterbox bars untouched.
pub fn scale_canvas_fit(
    source: &Canvas,
    width: u32,
    height: u32,
    content_x: f64,
    content_y: f64,
    content_width: f64,
    content_height: f64,
) -> Result<Canvas, LucaError> {
    let mut canvas = Canvas::new(width, height)?;
    if source.width == 0
        || source.height == 0
        || width == 0
        || height == 0
        || !content_width.is_finite()
        || !content_height.is_finite()
        || content_width <= 0.0
        || content_height <= 0.0
    {
        return Ok(canvas);
    }
    let left = content_x.max(0.0).round().min(f64::from(width)) as u32;
    let top = content_y.max(0.0).round().min(f64::from(height)) as u32;
    let right = (content_x + content_width)
        .max(0.0)
        .round()
        .min(f64::from(width)) as u32;
    let bottom = (content_y + content_height)
        .max(0.0)
        .round()
        .min(f64::from(height)) as u32;
    let dest_width = right.saturating_sub(left);
    let dest_height = bottom.saturating_sub(top);
    if dest_width == 0 || dest_height == 0 {
        return Ok(canvas);
    }
    let scaled = scale_canvas(source, dest_width, dest_height)?;
    for y in 0..dest_height {
        let src_row = y as usize * dest_width as usize * 4;
        let dst_row = (top + y) as usize * width as usize * 4 + left as usize * 4;
        let count = dest_width as usize * 4;
        if let (Some(src), Some(dst)) = (
            scaled.pixels.get(src_row..src_row + count),
            canvas.pixels.get_mut(dst_row..dst_row + count),
        ) {
            dst.copy_from_slice(src);
        }
    }
    Ok(canvas)
}

/// Render `scene` into a fresh transparent canvas.
pub fn render(
    scene: &Scene,
    width: u32,
    height: u32,
    textures: &dyn TextureSource,
) -> Result<(Canvas, RenderStats), LucaError> {
    let mut canvas = Canvas::new(width, height)?;
    let stats = render_into(scene, &mut canvas, textures);
    Ok((canvas, stats))
}

/// Composite `scene` onto `canvas`, clearing it first.
pub fn render_into(
    scene: &Scene,
    canvas: &mut Canvas,
    textures: &dyn TextureSource,
) -> RenderStats {
    canvas.clear();
    let mut stats = RenderStats::default();
    let displacement = scene.displacement();
    for layer in scene.render_order() {
        stats.layers += 1;
        let mut drew = false;
        let references: Vec<u16> = if layer.sub_images.is_empty() {
            [layer.image, layer.update_image]
                .into_iter()
                .flatten()
                .collect()
        } else {
            layer.sub_images.clone()
        };
        for reference in references {
            let Some(image) = textures.resolve(reference) else {
                continue;
            };
            drew = true;
            composite_layer(canvas, layer, &image, displacement);
        }
        if drew {
            stats.drawn += 1;
        } else {
            stats.missing += 1;
        }
    }
    stats
}

fn composite_layer(canvas: &mut Canvas, layer: &Layer, image: &Image, displacement: [f32; 2]) {
    let opacity = layer.opacity.clamp(0.0, 1.0);
    if opacity <= 0.0 || !opacity.is_finite() {
        return;
    }
    // The engine stores 0x7FC00000 (quiet NaN) as its "unset scale" sentinel;
    // NaN components fall back to 1.0, while zero/non-finite remain rejected.
    let scale_x = if layer.scale[0].is_nan() { 1.0 } else { layer.scale[0] };
    let scale_y = if layer.scale[1].is_nan() { 1.0 } else { layer.scale[1] };
    if !scale_x.is_finite()
        || !scale_y.is_finite()
        || scale_x == 0.0
        || scale_y == 0.0
        || image.width == 0
        || image.height == 0
    {
        return;
    }
    let width = image.width as usize;
    let height = image.height as usize;
    if image.pixels.len() < width.saturating_mul(height).saturating_mul(4) {
        return;
    }
    // UVWH is a source-image pixel crop rectangle; w <= 0 uses native size.
    let (crop_x, crop_y, crop_w, crop_h) = if let Some(rect) = layer.uvwh_f32 {
        let x = rect[0].max(0.0).floor() as usize;
        let y = rect[1].max(0.0).floor() as usize;
        let w = (rect[2].floor() as i32).max(0) as usize;
        let h = (rect[3].floor() as i32).max(0) as usize;
        if w == 0 || h == 0 {
            (0usize, 0usize, width, height)
        } else {
            let w = w.min(width.saturating_sub(x));
            let h = h.min(height.saturating_sub(y));
            if w == 0 || h == 0 {
                return;
            }
            (x, y, w, h)
        }
    } else {
        let [raw_u, raw_v, raw_w, raw_h] = layer.uvwh.map(|word| word as i16);
        if raw_w <= 0 {
            (0usize, 0usize, width, height)
        } else {
            let x = raw_u.max(0) as usize;
            let y = raw_v.max(0) as usize;
            let w = (raw_w as usize).min(width.saturating_sub(x));
            let h = (raw_h.max(0) as usize).min(height.saturating_sub(y));
            if w == 0 || h == 0 {
                return;
            }
            (x, y, w, h)
        }
    };
    // `anchor` places the image relative to the layer position: an image
    // without placement metadata starts at the position itself (top-left), a
    // padded sprite hangs so that its header anchor point sits on it.
    let anchor_x = layer.position[0] + displacement[0];
    let anchor_y = layer.position[1] + displacement[1];
    if !anchor_x.is_finite() || !anchor_y.is_finite() || !layer.rotation.is_finite() {
        return;
    }
    // The image pixel that sits on the layer anchor point.
    let image_anchor = layer.image_anchor.unwrap_or(image.anchor);
    let pivot_x = -(image_anchor[0] as f32);
    let pivot_y = -(image_anchor[1] as f32);
    let width_f = crop_w as f32;
    let height_f = crop_h as f32;
    // SCISSOR stores (x, y, w, h) in signed pixel coordinates; w5 is background
    // tween duration and is not kept on the layer.
    let scissor = {
        let [x, y, w, h] = layer.scissor.map(|word| word as i16);
        (w > 0 && h > 0).then(|| {
            (
                i64::from(x),
                i64::from(y),
                i64::from(x) + i64::from(w),
                i64::from(y) + i64::from(h),
            )
        })
    };

    let radians = layer.rotation.to_radians();
    let (sin, cos) = radians.sin_cos();

    // Corners of the transformed image bound the destination scan.
    let corners = [
        (-pivot_x, -pivot_y),
        (width_f - pivot_x, -pivot_y),
        (width_f - pivot_x, height_f - pivot_y),
        (-pivot_x, height_f - pivot_y),
    ];
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for (corner_x, corner_y) in corners {
        let sx = corner_x * scale_x;
        let sy = corner_y * scale_y;
        let x = anchor_x + sx * cos - sy * sin;
        let y = anchor_y + sx * sin + sy * cos;
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    }

    let x_start = (min_x.floor().max(0.0) as i64).clamp(0, i64::from(canvas.width));
    let x_end = (max_x.ceil().min(canvas.width as f32) as i64).clamp(0, i64::from(canvas.width));
    let y_start = (min_y.floor().max(0.0) as i64).clamp(0, i64::from(canvas.height));
    let y_end = (max_y.ceil().min(canvas.height as f32) as i64).clamp(0, i64::from(canvas.height));

    for y in y_start..y_end {
        for x in x_start..x_end {
            if let Some((x0, y0, x1, y1)) = scissor
                && (x < x0 || x >= x1 || y < y0 || y >= y1)
            {
                continue;
            }
            let relative_x = x as f32 + 0.5 - anchor_x;
            let relative_y = y as f32 + 0.5 - anchor_y;
            let unrotated_x = relative_x * cos + relative_y * sin;
            let unrotated_y = -relative_x * sin + relative_y * cos;
            let source_x = unrotated_x / scale_x + pivot_x;
            let source_y = unrotated_y / scale_y + pivot_y;
            if source_x < 0.0
                || source_y < 0.0
                || source_x >= width_f
                || source_y >= height_f
            {
                continue;
            }
            let source_x = source_x.floor() as usize;
            let source_y = source_y.floor() as usize;
            let image_x = crop_x + source_x;
            let image_y = crop_y + source_y;
            let source_at = (image_y * image.width as usize + image_x) * 4;
            let Some(source) = image.pixels.get(source_at..source_at + 4) else {
                continue;
            };
            let mut source = [source[0], source[1], source[2], source[3]];
            if layer.tone_enabled {
                for (channel, bits) in layer.tone.iter().enumerate() {
                    let level = crate::audio::mixer::half_float(*bits);
                    let value = (f32::from(source[channel]) * level).trunc();
                    source[channel] = value.clamp(0.0, 255.0) as u8;
                }
            }
            if layer.sepia != 0 {
                let amount = f32::from(layer.sepia) / 255.0;
                let red = f32::from(source[0]);
                let green = f32::from(source[1]);
                let blue = f32::from(source[2]);
                let sepia = [
                    (0.393 * red + 0.769 * green + 0.189 * blue).min(255.0),
                    (0.349 * red + 0.686 * green + 0.168 * blue).min(255.0),
                    (0.272 * red + 0.534 * green + 0.131 * blue).min(255.0),
                ];
                for channel in 0..3 {
                    let original = f32::from(source[channel]);
                    source[channel] = (original + (sepia[channel] - original) * amount) as u8;
                }
            }
            if layer.color_level_enabled {
                let [a, b, c, d] = layer.color_level.map(|level| f32::from(level) / 255.0);
                source[0] = (f32::from(source[0]) * d) as u8;
                source[1] = (f32::from(source[1]) * c) as u8;
                source[2] = (f32::from(source[2]) * b) as u8;
                source[3] = (f32::from(source[3]) * a) as u8;
            }
            if layer.saturation_enabled {
                let level = crate::audio::mixer::half_float(layer.saturation);
                let sat = (level * 128.0).trunc().clamp(0.0, 255.0) / 128.0;
                if (sat - 1.0).abs() > f32::EPSILON {
                    let gray = 0.299 * f32::from(source[0])
                        + 0.587 * f32::from(source[1])
                        + 0.114 * f32::from(source[2]);
                    for value in source.iter_mut().take(3) {
                        let adjusted = gray + (f32::from(*value) - gray) * sat;
                        *value = adjusted.clamp(0.0, 255.0) as u8;
                    }
                }
            }
            if layer.contrast_enabled {
                let level = crate::audio::mixer::half_float(layer.contrast);
                let con = (level * 127.0 + 128.0).trunc().clamp(0.0, 255.0) / 128.0;
                if (con - 1.0).abs() > f32::EPSILON {
                    for value in source.iter_mut().take(3) {
                        let adjusted = (f32::from(*value) - 127.5) * con + 127.5;
                        *value = adjusted.clamp(0.0, 255.0) as u8;
                    }
                }
            }
            if layer.nega_enabled {
                source[0] = 255 - source[0];
                source[1] = 255 - source[1];
                source[2] = 255 - source[2];
            }
            let alpha = f32::from(source[3]) / 255.0 * opacity;
            if alpha <= 0.0 {
                continue;
            }
            let destination_at = (y as usize * canvas.width as usize + x as usize) * 4;
            let Some(destination) = canvas.pixels.get_mut(destination_at..destination_at + 4) else {
                continue;
            };
            blend_layer(destination, &source, alpha, (layer.blend_flags >> 5) & 7);
        }
    }
}

/// Apply the recorded blend mode; mode 0 is straight-alpha source-over.
fn blend_layer(destination: &mut [u8], source: &[u8], source_alpha: f32, mode: u8) {
    if mode == 0 || mode >= 5 {
        blend_source_over(destination, source, source_alpha);
        return;
    }
    let destination_alpha = f32::from(destination[3]) / 255.0;
    let out_alpha = source_alpha + destination_alpha * (1.0 - source_alpha);
    for channel in 0..3 {
        let src = f32::from(source[channel]) / 255.0;
        let dst = f32::from(destination[channel]) / 255.0;
        let out = match mode {
            1 => src * source_alpha + dst,
            2 => src * (1.0 - dst) + dst,
            3 => dst - src * source_alpha,
            4 => dst * src,
            _ => src * source_alpha + dst * destination_alpha * (1.0 - source_alpha),
        };
        destination[channel] = (out.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    }
    destination[3] = (out_alpha.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
}

/// Straight-alpha source-over blend of one pixel.
fn blend_source_over(destination: &mut [u8], source: &[u8], source_alpha: f32) {
    let destination_alpha = f32::from(destination[3]) / 255.0;
    let out_alpha = source_alpha + destination_alpha * (1.0 - source_alpha);
    if out_alpha <= 0.0 {
        destination.fill(0);
        return;
    }
    for channel in 0..3 {
        let source_value = f32::from(source[channel]) / 255.0;
        let destination_value = f32::from(destination[channel]) / 255.0;
        let out = (source_value * source_alpha
            + destination_value * destination_alpha * (1.0 - source_alpha))
            / out_alpha;
        destination[channel] = (out.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    }
    destination[3] = (out_alpha.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::layer::{Layer, LayerId, Scene};

    #[test]
    fn nan_scale_sentinel_renders_at_unit_scale() {
        let image = Arc::new(Image {
            width: 1,
            height: 1,
            pixels: vec![255, 0, 0, 255],
            anchor: [0, 0],
            canvas: None,
        });
        let textures = std::collections::HashMap::from([(7u16, image)]);
        let mut scene = Scene::new();
        let id = LayerId::from_bytes(0, 1);
        let mut layer = Layer::new(id);
        layer.image = Some(7);
        layer.position = [1.0, 1.0];
        layer.scale = [f32::NAN, f32::NAN];
        scene.insert(layer);
        let (canvas, stats) = render(&scene, 4, 4, &textures).expect("render");
        assert_eq!(stats.drawn, 1);
        assert_eq!(canvas.pixel(1, 1), Some([255, 0, 0, 255]));
    }
}
