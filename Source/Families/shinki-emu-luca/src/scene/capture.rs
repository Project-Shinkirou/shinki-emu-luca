//! Deterministic frame capture over the 60 Hz host timeline.
//!
//! A captured frame is a pure function of the scene state and the frame index:
//! the scene is sampled at timestamps derived from the frame number, rendered
//! through [`crate::scene::canvas::render`] and hashed with an explicit FNV-1a
//! 64 checksum. No wall clock, thread timing or randomly seeded hasher enters
//! the output, so repeating the same input yields the same checksum.
//!
//! `tasks/LUCA-SPEC.md` §4.21 records the timing and checksum contract.

use crate::error::LucaError;
use crate::scene::canvas::{self, Canvas, RenderStats, TextureSource};
use crate::scene::layer::Scene;

/// Host frame rate of the recorded timeline, matching the 60 Hz unit used by
/// `WAIT` and tween durations (`tasks/LUCA-SPEC.md` §4.8 and §4.13).
pub const FRAMES_PER_SECOND: u64 = 60;

/// FNV-1a 64-bit offset basis.
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
/// FNV-1a 64-bit prime.
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Host timestamp in microseconds of zero-based `frame`.
pub fn frame_micros(frame: u64) -> u64 {
    let micros = u128::from(frame) * 1_000_000 / u128::from(FRAMES_PER_SECOND);
    u64::try_from(micros).unwrap_or(u64::MAX)
}

/// Stable checksum of a canvas.
///
/// Width, height and pixels are consumed as little-endian bytes with FNV-1a
/// 64. The result does not depend on the standard library's randomly seeded
/// hasher, the iteration order of any container or the host architecture.
pub fn frame_hash(canvas: &Canvas) -> u64 {
    pixels_hash(canvas.width, canvas.height, &canvas.pixels)
}

/// Same FNV-1a 64 checksum over explicit dimensions and RGBA8 pixels.
pub fn pixels_hash(width: u32, height: u32, pixels: &[u8]) -> u64 {
    let mut hash = FNV_OFFSET;
    hash = fnv1a(&width.to_le_bytes(), hash);
    hash = fnv1a(&height.to_le_bytes(), hash);
    fnv1a(pixels, hash)
}

fn fnv1a(bytes: &[u8], mut hash: u64) -> u64 {
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// One frame rendered by [`capture`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedFrame {
    /// Zero-based frame index captured.
    pub frame: u64,
    /// Host timestamp the scene was sampled at, in microseconds.
    pub now_micros: u64,
    /// RGBA8 raster, top-left origin, row-major.
    pub canvas: Canvas,
    /// Stable checksum of `canvas`.
    pub hash: u64,
    /// What the compositing pass found.
    pub stats: RenderStats,
}

/// Advance `scene` through `frames` 60 Hz frames and render frame `at`.
///
/// Frame `f` samples the scene at [`frame_micros(f)`], so the result depends
/// only on the scene state at the call and the frame index. `at` must be less
/// than `frames`; a zero frame count and an out-of-range capture index are
/// rejected as [`LucaError::Invalid`]. Textures come from the caller because
/// the image word to package entry mapping is still open
/// (`tasks/LUCA-SPEC.md` §4.14); an unresolved reference leaves the canvas
/// transparent and is counted in [`RenderStats::missing`].
pub fn capture(
    scene: &mut Scene,
    width: u32,
    height: u32,
    frames: u64,
    at: u64,
    textures: &dyn TextureSource,
) -> Result<CapturedFrame, LucaError> {
    if frames == 0 {
        return Err(LucaError::Invalid(
            "frame capture needs at least one frame".to_string(),
        ));
    }
    if at >= frames {
        return Err(LucaError::Invalid(format!(
            "capture frame {at} is outside the {frames} simulated frames"
        )));
    }
    let mut captured = None;
    for frame in 0..frames {
        let now_micros = frame_micros(frame);
        scene.sample(now_micros);
        if frame == at {
            let (canvas, stats) = canvas::render(scene, width, height, textures)?;
            let hash = frame_hash(&canvas);
            captured = Some(CapturedFrame {
                frame,
                now_micros,
                canvas,
                hash,
                stats,
            });
        }
    }
    captured.ok_or_else(|| {
        LucaError::Invalid("frame capture did not render the requested frame".to_string())
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use super::*;
    use crate::cz::Image;
    use crate::scene::layer::{Layer, LayerId};
    use crate::scene::tween::{Easing, Tween, TweenKind};

    fn solid_image(width: u32, height: u32, rgba: [u8; 4]) -> Arc<Image> {
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..width * height {
            pixels.extend_from_slice(&rgba);
        }
        Arc::new(Image {
            width,
            height,
            pixels,
            anchor: [0, 0],
            canvas: None,
        })
    }

    fn moving_scene() -> Scene {
        let id = LayerId::from_bytes(0, 1);
        let mut scene = Scene::new();
        let mut layer = Layer::new(id);
        layer.image = Some(100);
        layer.position = [4.0, 4.0];
        scene.insert(layer);
        scene.start_tween(Tween::new(
            Some(id),
            TweenKind::Move {
                from: [4.0, 4.0],
                to: [12.0, 12.0],
            },
            0,
            Tween::ticks_to_micros(60),
            Easing::Linear,
        ));
        scene
    }

    fn textures() -> HashMap<u16, Arc<Image>> {
        HashMap::from([(100, solid_image(2, 2, [255, 0, 0, 255]))])
    }

    /// Three independent runs over the same input must agree on every pixel
    /// and on the checksum, while a later frame of an animated scene must
    /// differ from an earlier one so the capture is not merely a constant.
    #[test]
    fn frame_capture_is_reproducible() {
        let textures = textures();
        let mut hashes = Vec::new();
        let mut first_canvas = None;
        for run in 0..3 {
            let mut scene = moving_scene();
            let captured = capture(&mut scene, 16, 16, 31, 15, &textures).expect("frame renders");
            assert_eq!(captured.frame, 15);
            assert_eq!(captured.now_micros, 250_000);
            assert_eq!(
                captured.stats,
                RenderStats {
                    layers: 1,
                    drawn: 1,
                    missing: 0,
                }
            );
            assert!(captured.canvas.has_visible_pixel());
            match &first_canvas {
                Some(canvas) => assert_eq!(&captured.canvas, canvas, "run {run} diverged"),
                None => first_canvas = Some(captured.canvas.clone()),
            }
            hashes.push(captured.hash);
        }
        assert_eq!(hashes[0], hashes[1]);
        assert_eq!(hashes[1], hashes[2]);

        let mut later = moving_scene();
        let captured = capture(&mut later, 16, 16, 31, 30, &textures).expect("frame renders");
        assert_eq!(captured.now_micros, 500_000);
        assert_ne!(captured.hash, hashes[0], "motion must change the frame");
        assert_eq!(captured.hash, frame_hash(&captured.canvas));
    }

    #[test]
    fn frame_micros_matches_sixty_hz() {
        assert_eq!(frame_micros(0), 0);
        assert_eq!(frame_micros(15), 250_000);
        assert_eq!(frame_micros(30), 500_000);
        assert_eq!(frame_micros(60), 1_000_000);
        assert!(frame_micros(59) < frame_micros(60));
    }

    #[test]
    fn frame_hash_covers_dimensions_and_pixels() {
        let mut small = Canvas::new(2, 1).expect("canvas allocates");
        small.pixels[0] = 1;
        let mut changed_pixel = small.clone();
        changed_pixel.pixels[0] = 2;
        let mut other_size = Canvas::new(1, 2).expect("canvas allocates");
        other_size.pixels[0] = 1;
        assert_ne!(frame_hash(&small), frame_hash(&changed_pixel));
        assert_ne!(frame_hash(&small), frame_hash(&other_size));
        assert_eq!(frame_hash(&small), frame_hash(&small.clone()));
    }

    #[test]
    fn capture_rejects_invalid_frame_range() {
        let textures = textures();
        let mut scene = moving_scene();
        assert!(capture(&mut scene, 4, 4, 0, 0, &textures).is_err());
        assert!(capture(&mut scene, 4, 4, 10, 10, &textures).is_err());
        let captured = capture(&mut scene, 4, 4, 10, 9, &textures).expect("last frame is valid");
        assert_eq!(captured.frame, 9);
    }
}
