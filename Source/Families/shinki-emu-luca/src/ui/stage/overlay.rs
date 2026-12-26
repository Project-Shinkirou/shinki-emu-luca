use super::{Cue, invalid, localized};
use crate::{
    cz::Image,
    error::LucaError,
    profile::ResourceIndex,
    profile_model::presentation::{Frame, Plane},
    scene::Canvas,
    scene::motion::curves::{Timeline, Tracks},
    ui::draw_image,
};
use std::sync::Arc;

struct Part {
    image: Arc<Image>,
    placement: Plane,
    source: [u32; 4],
    opacity: Option<Timeline>,
    motion: Option<[Timeline; 2]>,
}

pub(super) struct Overlay {
    pub(super) cue: Cue,
    parts: Vec<Part>,
}

fn position(plane: &Plane, elapsed_us: u64) -> [f32; 2] {
    let mut pos = plane.origin.map(f32::from);
    if let Some(end) = plane.end {
        let t = (elapsed_us as f64 / (f64::from(plane.duration_ms.max(1)) * 1000.)).min(1.) as f32;
        for (c, z) in pos.iter_mut().zip(end) {
            *c += (f32::from(z) - *c) * t
        }
    }
    pos
}

impl Overlay {
    pub(super) fn load(
        cue: Cue,
        frame: &Frame,
        index: &ResourceIndex,
        language: &str,
        tracks: Option<&Tracks>,
    ) -> Result<Self, LucaError> {
        let mut parts = Vec::with_capacity(frame.planes.len());
        for placement in &frame.planes {
            let image = localized(index, placement.word, language)?;
            let source = placement
                .source
                .map_or([0, 0, image.width, image.height], |v| v.map(u32::from));
            let [x, y, w, h] = source;
            if x.checked_add(w).is_none_or(|end| end > image.width)
                || y.checked_add(h).is_none_or(|end| end > image.height)
            {
                return Err(invalid());
            }
            let resolve = |key: &str| tracks.and_then(|t| t.get(key)).cloned().ok_or_else(invalid);
            let opacity = placement.opacity.as_deref().map(resolve).transpose()?;
            let motion = match &placement.motion {
                Some([x, y]) => Some([resolve(x)?, resolve(y)?]),
                None => None,
            };
            parts.push(Part {
                opacity,
                motion,
                image,
                placement: placement.clone(),
                source,
            })
        }
        Ok(Self { cue, parts })
    }

    pub(super) fn draw(&self, canvas: &mut Canvas, now: u64) {
        let sx = canvas.width as f32 / 1920.;
        let sy = canvas.height as f32 / 1080.;
        for part in &self.parts {
            let [left, top, w, h] = part.source;
            let elapsed = now.saturating_sub(self.cue.start_at());
            let [mut x, mut y] = position(&part.placement, elapsed);
            if let Some([tx, ty]) = &part.motion {
                x += tx.at(elapsed);
                y += ty.at(elapsed);
            }
            let mut alpha = part.opacity.as_ref().map_or(1., |t| t.at(elapsed) / 255.);
            if let Some([from, to]) = part.placement.fade {
                let ratio =
                    (elapsed as f32 / (part.placement.duration_ms.max(1) as f32 * 1000.)).min(1.);
                alpha *= (f32::from(from) * (1. - ratio) + f32::from(to) * ratio) / 255.;
            }
            if alpha <= 0. {
                continue;
            }
            let [width, height] = part.placement.size;
            draw_image(
                canvas,
                &part.image,
                left,
                top,
                w,
                h,
                (x * sx).round() as i32,
                (y * sy).round() as i32,
                (f32::from(width) * sx).round() as u32,
                (f32::from(height) * sy).round() as u32,
                alpha.min(1.),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile_model::presentation::Presentation;

    #[test]
    fn close_requires_the_full_tuple_and_motion_stops_at_the_last_point() {
        let p = Plane {
            word: 1,
            origin: [-80, 0],
            size: [150, 150],
            source: None,
            opacity: None,
            motion: None,
            fade: None,
            end: Some([20, 100]),
            duration_ms: 1000,
        };
        assert_eq!(position(&p, 500_000), [-30., 50.]);
        assert_eq!(position(&p, 3_000_000), [20., 100.]);
        let f = Frame {
            args: vec![-1, 0],
            planes: vec![],
        };
        assert!(f.accepts(&[255, 255, 0, 0]));
        assert!(!f.accepts(&[255, 255]));
        assert!(!f.accepts(&[255, 255, 0, 0, 0]));
        assert!(!f.accepts(&[255, 255, 1, 0]));
        assert!(
            Presentation::Overlay {
                frames: vec![f.clone(), f]
            }
            .validate()
            .is_err()
        );
    }
}
