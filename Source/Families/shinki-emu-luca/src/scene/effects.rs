//! Resolve image parents and their material state once per layer. Scissor
//! geometry is defined in the parent's coordinate system and follows its
//! translation even when the content is a composition of several images.
use super::layer::BackdropSlot;
use super::{Layer, Scene, TextureSource};
use crate::cz::Image;
use std::sync::Arc;

pub(super) struct Effects<'a> {
    parent: Option<&'a BackdropSlot>,
    mask: Option<(Arc<Image>, [i32; 2])>,
    pub displacement: [f32; 2],
    pub rotation: f32,
    pub gain: f32,
    pub camera:super::ambient::View,
    pub opacity: f32,
    pub sepia: u8,
    color: [u8; 9],
}

impl<'a> Effects<'a> {
    pub fn resolve(scene: &'a Scene, layer: &Layer, textures: &dyn TextureSource) -> Self {
        let parent = scene.parent(layer);
        let mut displacement = scene.displacement();
        let local = scene.motion.transform(layer.id, layer.position);
        let group = layer
            .image_tag
            .or_else(|| layer.image_trailer.map(u16::from))
            .unwrap_or(0);
        let group_transform = u8::try_from(group)
            .ok()
            .map(|slot| {
                scene.motion.transform(
                    super::LayerId::from_bytes(0xff, slot),
                    parent.map_or([0.; 2], |p| p.position),
                )
            })
            .unwrap_or_default();
        for (i, v) in displacement.iter_mut().enumerate() {
            *v += local.offset[i] + group_transform.offset[i];
        }
        if let Some(back) = parent {
            displacement[0] += back.position[0] + back.shake_offset[0];
            displacement[1] += back.position[1] + back.shake_offset[1];
        }
        let mask = layer.mask.and_then(|id| {
            let source = scene.layer(id).filter(|m| m.visible)?;
            let image = textures.resolve(scene.cycles.visible_word(source.id, source.image?))?;
            let parent = scene.parent(source);
            let motion = scene.motion.transform(source.id, source.position);
            let start = std::array::from_fn(|i| {
                let base = source.position[i]
                    + motion.offset[i]
                    + scene.displacement()[i]
                    + source.shake_offset[i]
                    + parent.map_or(0., |p| p.position[i] + p.shake_offset[i]);
                (base.round() as i32).saturating_add(image.anchor[i])
            });
            Some((image, start))
        });
        Self {
            camera:scene.ambient.view(),
            parent,
            mask,
            displacement,
            rotation: layer.rotation + local.rotation + group_transform.rotation,
            gain: local.gain * group_transform.gain,
            opacity: parent.and_then(|p| p.opacity).unwrap_or(1.0),
            sepia: parent.map_or(layer.sepia, |p| p.sepia.max(layer.sepia)),
            color: scene
                .sepia_color
                .unwrap_or([213, 213, 213, 42, 16, 5, 0, 0, 0]),
        }
    }

    pub(super) fn unrestricted(&self) -> bool {
        self.mask.is_none()
            && self.parent.is_none_or(|p| {
                p.triangles.is_empty() && (p.rect[2] as i16 <= 0 || p.rect[3] as i16 <= 0)
            })
    }

    pub fn visible(&self, x: i64, y: i64) -> bool {
        let Some(p) = self.parent else {
            return true;
        };
        let [left, top, width, height] = p.rect.map(|v| i32::from(v as i16));
        if (width <= 0 || height <= 0) && p.triangles.is_empty() {
            return true;
        }
        let x = x as f32 + 0.5 - self.displacement[0];
        let y = y as f32 + 0.5 - self.displacement[1];
        if width > 0
            && height > 0
            && (x < left as f32
                || x >= (left + width) as f32
                || y < top as f32
                || y >= (top + height) as f32)
        {
            return false;
        }
        p.triangles.is_empty() || p.triangles.iter().any(|tri| inside(tri, x, y))
    }

    pub fn mask(&self, x: i64, y: i64, alpha: u8) -> u8 {
        let Some((image, [left, top])) = &self.mask else {
            return alpha;
        };
        let (u, v) = (x - i64::from(*left), y - i64::from(*top));
        if u < 0 || v < 0 || u >= i64::from(image.width) || v >= i64::from(image.height) {
            return 0;
        }
        let offset = (v as usize * image.width as usize + u as usize) * 4;
        let red = image.pixels.get(offset).copied().unwrap_or(0);
        ((u16::from(red) * u16::from(alpha) + 127) / 255) as u8
    }

    pub fn tint(&self, rgba: &mut [u8; 4]) {
        let luma =
            0.299 * f32::from(rgba[0]) + 0.587 * f32::from(rgba[1]) + 0.114 * f32::from(rgba[2]);
        let t = f32::from(self.sepia) / 255.;
        // The observed color commands all carry neutral gamma.
        for (k, channel) in rgba.iter_mut().take(3).enumerate() {
            let transformed =
                luma * (f32::from(self.color[k]) / 255.) + f32::from(self.color[k + 3]);
            let before = f32::from(*channel);
            *channel = (before + t * (transformed - before))
                .round()
                .clamp(0., 255.) as u8;
        }
    }
}

fn inside(tri: &[[i16; 2]; 3], x: f32, y: f32) -> bool {
    fn side(a: [i16; 2], b: [i16; 2], x: f32, y: f32) -> f32 {
        let [ax, ay] = a.map(f32::from);
        let [bx, by] = b.map(f32::from);
        (bx - ax) * (y - ay) - (by - ay) * (x - ax)
    }
    let [a, b, c] = *tri;
    let orient = side(a, b, f32::from(c[0]), f32::from(c[1]));
    if orient == 0. {
        return false;
    }
    let values = [side(a, b, x, y), side(b, c, x, y), side(c, a, x, y)];
    if orient > 0. {
        values.iter().all(|v| *v >= 0.)
    } else {
        values.iter().all(|v| *v <= 0.)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn triangle_accepts_both_windings_and_excludes_degenerate_edges() {
        let triangle = [[0, 0], [3, 0], [0, 3]];
        assert!(inside(&triangle, 0.5, 0.5));
        assert!(inside(&[triangle[1], triangle[0], triangle[2]], 0.5, 0.5));
        assert!(!inside(&triangle, 2.5, 2.5));
        assert!(!inside(&[[0, 0]; 3], 0., 0.));
    }
    #[test]
    fn white_tint_uses_shader_luminance_and_keeps_alpha() {
        let fx = Effects {
            camera:Default::default(),
            parent: None,
            gain: 1.,
            rotation: 0.,
            opacity: 1.0,
            mask: None,
            displacement: [0., 0.],
            sepia: 255,
            color: [255, 255, 255, 0, 0, 0, 0, 0, 0],
        };
        let mut red = [255, 0, 0, 128];
        fx.tint(&mut red);
        assert_eq!(red, [76, 76, 76, 128]);
    }
}
