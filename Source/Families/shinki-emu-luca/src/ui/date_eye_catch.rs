//! Native `DateEyeCatch` overlay.
//!
//! A's startup script reaches `TASK id3` (`DateEyeCatch`) after `PrologueDialog`.
//! The host starts the date card asynchronously while the startup script loads
//! the following room scene.  The card is an overlay, not a replacement scene:
//! a white vertical-gradient mask (`25108`), the particle movie
//! (`__sys_day_filter02`), and the cyan date lettering assembled from the
//! DAY01 (`25001`) and NUM01 (`25111`) atlases for `"0729"` (July 29th).

use std::sync::Arc;

use crate::cz::Image;
use crate::profile::ResourceIndex;
use crate::scene::canvas::{Canvas, TextureSource};
use crate::scene::movie::MovieStage;
use crate::ui::draw_image;

pub const FILTER_MASK: u16 = 25108;
pub const DAY_SHEET: u16 = 25001;
pub const NUM_SHEET: u16 = 25111;
const PARTICLES_SURFACE: u16 = 61000;
const LIFETIME_US: u64 = 7_500_000;
const FRAME_US: u64 = 16_667;
const GLYPH_SCALE: f32 = 0.72;

struct GlyphPiece {
    src: (u32, u32, u32, u32),
    dest: (i32, i32),
}

/// Tight alpha bounds in the DAY01 (`432x5528`) atlas for July's letters.
const JULY_GLYPHS: [GlyphPiece; 6] = [
    GlyphPiece { src: (15, 15, 80, 114), dest: (1275, 501) },
    GlyphPiece { src: (68, 1123, 67, 67), dest: (1329, 527) },
    GlyphPiece { src: (119, 2167, 53, 104), dest: (1380, 492) },
    GlyphPiece { src: (126, 3282, 77, 98), dest: (1386, 527) },
    GlyphPiece { src: (323, 4354, 52, 75), dest: (1584, 518) },
    GlyphPiece { src: (352, 5407, 67, 104), dest: (1613, 492) },
];

/// Tight alpha bounds in the NUM01 (`88x1060`) atlas, index 0..=9.
const NUM_GLYPHS: [(u32, u32, u32, u32); 10] = [
    (8, 6, 70, 93),
    (10, 113, 59, 93),
    (4, 218, 72, 94),
    (5, 324, 68, 97),
    (8, 432, 68, 92),
    (7, 535, 68, 98),
    (7, 639, 73, 96),
    (12, 748, 72, 94),
    (7, 854, 71, 94),
    (10, 960, 68, 96),
];

/// Digits 2 and 9 positions for July 29th, measured from the original card.
const DATE_DIGITS: [GlyphPiece; 2] = [
    GlyphPiece { src: NUM_GLYPHS[2], dest: (1475, 495) },
    GlyphPiece { src: NUM_GLYPHS[9], dest: (1530, 493) },
];

pub struct DateEyeCatchState {
    elapsed_us: u64,
    date: String,
    particles: Option<MovieStage>,
}

impl DateEyeCatchState {
    pub fn new(date: impl Into<String>) -> Self {
        Self {
            elapsed_us: 0,
            date: date.into(),
            particles: None,
        }
    }

    pub fn date(&self) -> &str {
        &self.date
    }

    fn mask_overlay(canvas: &mut Canvas, mask: &Image) {
        let width = canvas.width as usize;
        let height = canvas.height as usize;
        if mask.width == 0 || mask.height == 0 {
            return;
        }
        let mw = mask.width as usize;
        let mh = mask.height as usize;
        let ox = (mask.width as i32 - canvas.width as i32) / 2;
        for y in 0..height {
            let my = (y as f32 * mh as f32 / height as f32) as usize;
            let my = my.min(mh - 1);
            for x in 0..width {
                let mx = (x as i32 - ox) as f32 * mw as f32 / canvas.width as f32;
                let mx = mx.round().max(0.0) as usize;
                let mx = mx.min(mw - 1);
                let at = (my * mw + mx) * 4;
                let Some(alpha) = mask.pixels.get(at + 3).copied() else {
                    continue;
                };
                if alpha != 0 {
                    canvas.blend_pixel(x as i32, y as i32, [255, 255, 255, alpha]);
                }
            }
        }
    }

    fn blend_particles(canvas: &mut Canvas, frame: &Image) {
        if frame.width != canvas.width || frame.height != canvas.height {
            return;
        }
        if frame.pixels.len() < canvas.pixels.len() {
            return;
        }
        let (dst_pixels, _) = canvas.pixels.as_chunks_mut::<4>();
        let (src_pixels, _) = frame.pixels.as_chunks::<4>();
        for (dst, src) in dst_pixels.iter_mut().zip(src_pixels) {
            if src[3] == 0 || (src[0] == 0 && src[1] == 0 && src[2] == 0) {
                continue;
            }
            // The MVT particles are authored on black; add them as light.
            let weight = f32::from(src[3]) / 255.0;
            dst[0] = dst[0].saturating_add((f32::from(src[0]) * weight) as u8);
            dst[1] = dst[1].saturating_add((f32::from(src[1]) * weight) as u8);
            dst[2] = dst[2].saturating_add((f32::from(src[2]) * weight) as u8);
            dst[3] = 255;
        }
    }

    fn draw_text(canvas: &mut Canvas, index: &ResourceIndex, date: &str) {
        if date != "0729" {
            return;
        }
        if let Some(sheet) = index.image_by_id(DAY_SHEET) {
            for piece in JULY_GLYPHS {
                let (sx, sy, sw, sh) = piece.src;
                let (dx, dy) = piece.dest;
                draw_image(
                    canvas,
                    &sheet,
                    sx,
                    sy,
                    sw,
                    sh,
                    dx,
                    dy,
                    (sw as f32 * GLYPH_SCALE).round() as u32,
                    (sh as f32 * GLYPH_SCALE).round() as u32,
                    1.0,
                );
            }
        }
        if let Some(sheet) = index.image_by_id(NUM_SHEET) {
            for piece in DATE_DIGITS {
                let (sx, sy, sw, sh) = piece.src;
                let (dx, dy) = piece.dest;
                draw_image(
                    canvas,
                    &sheet,
                    sx,
                    sy,
                    sw,
                    sh,
                    dx,
                    dy,
                    (sw as f32 * GLYPH_SCALE).round() as u32,
                    (sh as f32 * GLYPH_SCALE).round() as u32,
                    1.0,
                );
            }
        }
    }

    fn ensure_particles(&mut self, index: &ResourceIndex) {
        if self.particles.is_some() {
            return;
        }
        let Ok(source) = index.movie("__sys_day_filter02") else {
            return;
        };
        let mut stage = MovieStage::new();
        stage.open(
            "__sys_day_filter02",
            Some(PARTICLES_SURFACE),
            source,
        );
        self.particles = Some(stage);
    }

    fn particle_frame(&mut self, index: &ResourceIndex) -> Option<Arc<Image>> {
        self.ensure_particles(index);
        let stage = self.particles.as_mut()?;
        stage.poll();
        stage.resolve(PARTICLES_SURFACE)
    }

    /// Draw the date card; returns whether it is still active.
    pub fn draw(
        &mut self,
        canvas: &mut Canvas,
        index: &ResourceIndex,
        _now_micros: u64,
    ) -> bool {
        self.elapsed_us = self.elapsed_us.saturating_add(FRAME_US);
        if self.elapsed_us >= LIFETIME_US {
            return false;
        }
        if let Some(mask) = index.image_by_id(FILTER_MASK) {
            Self::mask_overlay(canvas, &mask);
        }
        if let Some(frame) = self.particle_frame(index) {
            Self::blend_particles(canvas, &frame);
        }
        Self::draw_text(canvas, index, &self.date);
        true
    }
}
