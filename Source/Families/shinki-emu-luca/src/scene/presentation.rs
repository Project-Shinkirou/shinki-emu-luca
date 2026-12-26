//! Session-owned scene backing store. Message reveal, controls and modal UI
//! are drawn after the scene so they cannot leak into the next crossfade.

use super::{Canvas, RenderStats, Scene, TextureSource, Transition, TransitionKind, canvas};
use crate::{LucaError, cz::Image};

struct Base {
    scene: Scene,
    epoch: u64,
    pixels: Canvas,
    stats: RenderStats,
}

#[derive(Default)]
pub(crate) struct Presentation {
    base: Option<Base>,
    from: Option<Canvas>,
    from_scene: Option<Box<super::SceneSnapshot>>,
    transition: Option<Transition>,
}

impl Presentation {
    pub(crate) fn prepare_save(&self, scene: &mut Scene) {
        if scene.transition().is_some() && self.transition == scene.transition() {
            scene.previous = self.from_scene.clone();
        }
    }

    /// The epoch counts frame changes in layer movie textures. Full-screen
    /// movies provide their own surface and invalidate reuse while present.
    pub(crate) fn render(
        &mut self,
        scene: &Scene,
        size: [u32; 2],
        source: &dyn TextureSource,
        epoch: u64,
        now: u64,
        dynamic: bool,
    ) -> Result<(Canvas, RenderStats), LucaError> {
        let [width, height] = size;
        let same_size = |pixels: &Canvas| pixels.width == width && pixels.height == height;
        let transition = scene.transition();
        if self.transition != transition || self.from.as_ref().is_some_and(|c| !same_size(c)) {
            self.transition = transition;
            self.from_scene = None;
            self.from = if transition.is_some() {
                if let Some(old) = scene.previous.as_deref() {
                    let source_scene = Scene::from_snapshot(old.clone());
                    self.from_scene = Some(Box::new(source_scene.frozen_frame()));
                    Some(canvas::render(&source_scene, width, height, source)?.0)
                } else if let Some(base) = self.base.take().filter(|b| same_size(&b.pixels)) {
                    self.from_scene = Some(Box::new(base.scene.frozen_frame()));
                    Some(base.pixels)
                } else {
                    Some(Canvas::new(width, height)?)
                }
            } else {
                None
            };
        }
        if dynamic
            || !self.base.as_ref().is_some_and(|base| {
                same_size(&base.pixels) && base.epoch == epoch && base.scene.same_pixels(scene)
            })
        {
            let (pixels, stats) = canvas::render(scene, width, height, source)?;
            self.base = Some(Base {
                scene: scene.clone(),
                epoch,
                pixels,
                stats,
            });
        }
        let base = self.base.as_ref().expect("rendered scene");
        let mut canvas = base.pixels.clone();
        if let (Some(t), Some(from)) = (transition, &self.from) {
            let mask = match t.kind {
                TransitionKind::Wipe { style, pattern } => {
                    source.resolve(pattern).map(|im| (style, im))
                }
                _ => None,
            };
            mix(
                from,
                &mut canvas,
                t.progress(now),
                mask.as_ref().map(|(style, image)| (*style, image.as_ref())),
            );
        }
        Ok((canvas, base.stats))
    }
}

fn mix(from: &Canvas, into: &mut Canvas, progress: f32, mask: Option<(u16, &Image)>) {
    if progress >= 1.0 {
        return;
    }
    if progress <= 0.0 {
        into.pixels.copy_from_slice(&from.pixels);
        return;
    }
    let progress = (progress * 256.0).round() as u32;
    let mask = mask.filter(|(_, image)| {
        image.width > 0
            && image.height > 0
            && (image.width as usize)
                .checked_mul(image.height as usize)
                .and_then(|n| n.checked_mul(4))
                == Some(image.pixels.len())
    });
    let stride = into.width as usize * 4;
    if stride == 0 {
        return;
    }
    for (y, (a, b)) in from
        .pixels
        .chunks_exact(stride)
        .zip(into.pixels.chunks_exact_mut(stride))
        .enumerate()
    {
        if let Some((style, image)) = mask {
            let sy = y * image.height as usize / into.height as usize;
            let base = sy * image.width as usize;
            for (x, (src, dst)) in a
                .as_chunks::<4>()
                .0
                .iter()
                .zip(b.as_chunks_mut::<4>().0)
                .enumerate()
            {
                let sx = x * image.width as usize / into.width as usize;
                let level = u32::from(image.pixels[(base + sx) * 4]);
                let edge = match style {
                    14 | 15 => 255 - level,
                    _ => level,
                };
                // A soft mask edge. Exact edge width is still under comparison.
                let weight = (progress * 5).saturating_sub(edge * 4).min(256);
                interpolate(src, dst, weight);
            }
        } else {
            interpolate(a, b, progress);
        }
    }
}

fn interpolate(a: &[u8], b: &mut [u8], weight: u32) {
    let inverse = 256 - weight;
    for (old, new) in a.iter().zip(b) {
        *new = ((u32::from(*old) * inverse + u32::from(*new) * weight + 128) >> 8) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transition_blends_only_the_scene_and_honors_direction() {
        let black = Canvas {
            width: 2,
            height: 1,
            pixels: [0, 0, 0, 255].repeat(2),
        };
        let white = Canvas {
            width: 2,
            height: 1,
            pixels: vec![255; 8],
        };
        let mut out = white.clone();
        mix(&black, &mut out, 0.5, None);
        assert_eq!(out.pixel(0, 0), Some([128, 128, 128, 255]));
        let mask = Image {
            width: 2,
            height: 1,
            pixels: vec![0, 0, 0, 255, 255, 255, 255, 255],
            anchor: [0, 0],
            canvas: None,
        };
        for (style, expected) in [(11, 255), (14, 0)] {
            let mut out = white.clone();
            mix(&black, &mut out, 0.5, Some((style, &mask)));
            assert_eq!(out.pixels[0], expected);
            assert_eq!(out.pixels[4], 255 - expected);
        }
    }
}
