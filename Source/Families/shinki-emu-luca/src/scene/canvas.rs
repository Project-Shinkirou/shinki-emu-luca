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
//! Geometry is a working hypothesis until the reference work establishes the
//! layer anchor and angle unit: the layer position names the image centre, the
//! rotation is in degrees, scale multiplies the image size, and the scene-wide
//! tween displacement is added to every layer. Sampling is nearest-neighbour,
//! which keeps the output a pure function of the layer state.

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
        let Some(reference) = layer.image else {
            stats.missing += 1;
            continue;
        };
        let Some(image) = textures.resolve(reference) else {
            stats.missing += 1;
            continue;
        };
        stats.drawn += 1;
        composite_layer(canvas, layer, &image, displacement);
    }
    stats
}

fn composite_layer(canvas: &mut Canvas, layer: &Layer, image: &Image, displacement: [f32; 2]) {
    let opacity = layer.opacity.clamp(0.0, 1.0);
    if opacity <= 0.0 || !opacity.is_finite() {
        return;
    }
    let scale_x = layer.scale[0];
    let scale_y = layer.scale[1];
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

    let half_width = image.width as f32 / 2.0;
    let half_height = image.height as f32 / 2.0;
    let center_x = layer.position[0] + displacement[0];
    let center_y = layer.position[1] + displacement[1];
    if !center_x.is_finite()
        || !center_y.is_finite()
        || !layer.rotation.is_finite()
    {
        return;
    }

    let radians = layer.rotation.to_radians();
    let (sin, cos) = radians.sin_cos();

    // Corners of the transformed image bound the destination scan.
    let corners = [
        (-half_width, -half_height),
        (half_width, -half_height),
        (half_width, half_height),
        (-half_width, half_height),
    ];
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for (corner_x, corner_y) in corners {
        let sx = corner_x * scale_x;
        let sy = corner_y * scale_y;
        let x = center_x + sx * cos - sy * sin;
        let y = center_y + sx * sin + sy * cos;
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
            let relative_x = x as f32 + 0.5 - center_x;
            let relative_y = y as f32 + 0.5 - center_y;
            let unrotated_x = relative_x * cos + relative_y * sin;
            let unrotated_y = -relative_x * sin + relative_y * cos;
            let source_x = unrotated_x / scale_x + half_width;
            let source_y = unrotated_y / scale_y + half_height;
            if source_x < 0.0
                || source_y < 0.0
                || source_x >= image.width as f32
                || source_y >= image.height as f32
            {
                continue;
            }
            let source_x = source_x.floor() as usize;
            let source_y = source_y.floor() as usize;
            let source_at = (source_y * width + source_x) * 4;
            let Some(source) = image.pixels.get(source_at..source_at + 4) else {
                continue;
            };
            let alpha = f32::from(source[3]) / 255.0 * opacity;
            if alpha <= 0.0 {
                continue;
            }
            let destination_at = (y as usize * canvas.width as usize + x as usize) * 4;
            let Some(destination) = canvas.pixels.get_mut(destination_at..destination_at + 4) else {
                continue;
            };
            blend_source_over(destination, source, alpha);
        }
    }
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
    use crate::fixtures::{Instr, script as encode_script};
    use crate::scene::layer::LayerId;
    use crate::scene::{DISP, IMAGELOAD, IMAGEUPDATE, INIT, PRIORITY, Scene};
    use crate::script;
    use crate::vm::exec::{RunOutcome, Vm};

    const END: u8 = 25;

    fn words(values: &[u16]) -> Vec<u8> {
        values.iter().flat_map(|value| value.to_le_bytes()).collect()
    }

    fn solid_image(width: u32, height: u32, rgba: [u8; 4]) -> Arc<Image> {
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..width * height {
            pixels.extend_from_slice(&rgba);
        }
        Arc::new(Image {
            width,
            height,
            pixels,
        })
    }

    fn imageload_body(handle: u16, image: u16, tag: u16, x: f32, y: f32) -> Vec<u8> {
        let mut body = words(&[handle, image, tag]);
        body.extend_from_slice(&x.to_le_bytes());
        body.extend_from_slice(&y.to_le_bytes());
        body
    }

    fn with_fixed(flag: u8, body: &[u8]) -> Vec<u8> {
        let mut params = vec![0u8; usize::from(flag) * 2];
        params.extend_from_slice(body);
        params
    }

    /// A layer whose image cannot be resolved must draw nothing and be
    /// counted, not hidden or made to borrow neighbouring pixels.
    #[test]
    fn missing_image_falls_back_to_transparent() {
        let mut scene = Scene::new();
        let id = LayerId::from_bytes(1, 0);
        let mut layer = Layer::new(id);
        layer.image = Some(777);
        layer.position = [8.0, 8.0];
        scene.insert(layer);

        let textures = std::collections::HashMap::new();
        let (canvas, stats) = render(&scene, 16, 16, &textures).expect("canvas allocates");
        assert_eq!(
            stats,
            RenderStats {
                layers: 1,
                drawn: 0,
                missing: 1,
            }
        );
        assert!(!canvas.has_visible_pixel(), "missing image leaves transparency");
        assert!(canvas.pixels.iter().all(|&byte| byte == 0));
    }

    /// End to end from a fixture script: image instructions populate layers,
    /// texture requests match the image references in draw order, and the
    /// rendered canvas carries the expected composited pixels.
    #[test]
    fn sample_scene_frame() {
        let background = LayerId::from_bytes(0, 1);
        let foreground = LayerId::from_bytes(0, 2);

        let script_bytes = encode_script(&[
            Instr::new(
                IMAGELOAD,
                1,
                with_fixed(
                    1,
                    &imageload_body(background.raw(), 100, 0, 8.0, 8.0),
                ),
            ),
            Instr::new(
                IMAGELOAD,
                0,
                imageload_body(foreground.raw(), 200, 0, 8.0, 8.0),
            ),
            // Replace the background image reference through IMAGEUPDATE.
            Instr::new(IMAGEUPDATE, 0, words(&[background.raw(), 101])),
            Instr::new(PRIORITY, 0, words(&[background.raw(), 10])),
            Instr::new(PRIORITY, 0, words(&[foreground.raw(), 20])),
            Instr::new(DISP, 0, words(&[foreground.raw(), 0])),
            Instr::new(END, 0, Vec::new()),
        ]);
        let decoded = script::decode(&script_bytes).expect("fixture script decodes");

        let mut vm = Vm::with_seed(1);
        let mut no_loader = |_: &str| Err(LucaError::NotFound);
        assert!(matches!(
            vm.run("main", decoded, &mut no_loader).expect("script runs"),
            RunOutcome::Ended
        ));
        assert_eq!(vm.scene().len(), 2, "two layers were loaded");

        let requests = vm.scene().texture_requests();
        assert_eq!(
            requests,
            vec![
                crate::scene::TextureRequest {
                    layer: background,
                    image: 101,
                },
                crate::scene::TextureRequest {
                    layer: foreground,
                    image: 200,
                },
            ],
            "requests follow priority order and keep the updated image word"
        );

        let mut textures = std::collections::HashMap::new();
        textures.insert(101, solid_image(4, 4, [0, 0, 255, 255]));
        textures.insert(200, solid_image(4, 4, [255, 0, 0, 255]));

        let (canvas, stats) = render(vm.scene(), 16, 16, &textures).expect("canvas allocates");
        assert_eq!(
            stats,
            RenderStats {
                layers: 2,
                drawn: 2,
                missing: 0,
            }
        );
        assert!(canvas.has_visible_pixel());
        assert_eq!(canvas.pixel(8, 8), Some([255, 0, 0, 255]), "later priority wins");
        assert_eq!(canvas.pixel(0, 0), Some([0, 0, 0, 0]), "outside stays transparent");
    }

    /// `INIT` removes the layer from the scene, so a subsequent frame does not
    /// request its texture.
    #[test]
    fn init_clears_texture_request() {
        let id = LayerId::from_bytes(1, 0);
        let script_bytes = encode_script(&[
            Instr::new(
                IMAGELOAD,
                0,
                imageload_body(id.raw(), 55, 0, 8.0, 8.0),
            ),
            Instr::new(INIT, 0, id.raw().to_le_bytes().to_vec()),
            Instr::new(END, 0, Vec::new()),
        ]);
        let decoded = script::decode(&script_bytes).expect("fixture script decodes");
        let mut vm = Vm::with_seed(1);
        let mut no_loader = |_: &str| Err(LucaError::NotFound);
        assert!(matches!(
            vm.run("main", decoded, &mut no_loader).expect("script runs"),
            RunOutcome::Ended
        ));
        assert!(vm.scene().is_empty());
        assert!(vm.scene().texture_requests().is_empty());
    }
}
