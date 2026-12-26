//! Separable inverse mapping for unrotated layers without a pointwise
//! colour operation. Use the same pixel centres and f32 arithmetic as
//! the general compositor, including for mirrored or fractional scales.
use super::{Canvas, Image, blend_layer};

#[derive(Clone, Copy)]
pub(super) struct Axis {
    pub origin: f32,
    pub scale: f32,
    pub pivot: f32,
    pub start: usize,
    pub length: usize,
}

impl Axis {
    fn sample(self, at: i64) -> Option<usize> {
        let offset = (at as f32 + 0.5 - self.origin) / self.scale + self.pivot;
        (offset >= 0. && offset < self.length as f32).then(|| self.start + offset.floor() as usize)
    }
}

pub(super) fn draw(
    canvas: &mut Canvas,
    image: &Image,
    [x, y]: [Axis; 2],
    [left, top, right, bottom]: [i64; 4],
    alpha: f32,
    mode: u8,
) {
    if left >= right || top >= bottom {
        return;
    }
    let columns = (left..right).map(|i| x.sample(i)).collect::<Vec<_>>();
    let pitch = image.width as usize * 4;
    for v in top..bottom {
        let Some(row) = y.sample(v) else { continue };
        let start = (v as usize * canvas.width as usize + left as usize) * 4;
        let Some(dst) = canvas.pixels.get_mut(start..start + columns.len() * 4) else {
            continue;
        };
        let src = image.pixels[row * pitch..(row + 1) * pitch]
            .as_chunks::<4>()
            .0;
        for (d, &col) in dst.as_chunks_mut::<4>().0.iter_mut().zip(&columns) {
            let Some(col) = col else { continue };
            let pixel = &src[col];
            if pixel[3] == 0 {
                continue;
            }
            if mode == 0 && pixel[3] == u8::MAX && alpha == 1. {
                *d = *pixel;
            } else {
                blend_layer(d, pixel, f32::from(pixel[3]) / 255. * alpha, mode)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Layer, Scene, render};
    use super::*;
    use crate::scene::LayerId;
    use std::{collections::HashMap, sync::Arc};

    #[test]
    fn axis_aligned_transform_matches_pointwise_shader() {
        let image = Arc::new(Image {
            width: 8,
            height: 6,
            anchor: [-1, 1],
            canvas: None,
            pixels: (0..48u8)
                .flat_map(|n| [n * 2, 128 - n, n * 5, [0, 113, 179, 255][n as usize % 4]])
                .collect(),
        });
        let textures = HashMap::from([(11u16, image)]);
        let mut nonzero = false;
        for scale in [[0.75, 1.2], [1., 1.], [2.25, 1.75], [-1., 0.64], [1., -1.]] {
            for alpha in [1., 0.61] {
                for mode in 0..=7 {
                    for rect in [[0; 4], [0xfffe, 1, 8, 6], [3, 3, 20, 20]] {
                        let sample = |shader: bool| {
                            let mut scene = Scene::new();
                            let mut base = Layer::new(LayerId::from_bytes(0, 0));
                            base.image = Some(11);
                            scene.insert(base);
                            let mut layer = Layer::new(LayerId::from_bytes(1, 0));
                            layer.image = Some(11);
                            layer.uvwh = [1, 1, 6, 5];
                            layer.position = [2.375, 1.375];
                            layer.scale_origin = [3., 2.];
                            layer.scale = scale;
                            layer.opacity = alpha;
                            layer.scissor = rect;
                            layer.blend_flags = mode << 5;
                            // The neutral saturation forces the original per-pixel path.
                            layer.saturation_enabled = shader;
                            layer.saturation = 0x3c00;
                            scene.insert(layer);
                            render(&scene, 10, 8, &textures).unwrap().0
                        };
                        let fast = sample(false);
                        assert_eq!(fast, sample(true), "{scale:?} {rect:?} {alpha} mode={mode}");
                        nonzero |= fast.pixels.iter().any(|b| *b != 0);
                    }
                }
            }
        }
        assert!(nonzero);
    }
}
