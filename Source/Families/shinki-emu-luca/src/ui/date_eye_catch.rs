//! Profile-driven `DateEyeCatch` overlay.
//!
//! The script task supplies a date key; every work-specific asset id, layout
//! transform and glyph placement comes from the executable-keyed behavior
//! profile (`SHINKI_LUCA_MODEL_PROFILE`). The core only implements the generic
//! compositing algorithm: opaque card background, alpha mask, additive
//! particle movie and atlas glyph placements.

use std::sync::Arc;

use crate::cz::Image;
use crate::profile::ResourceIndex;
use crate::profile_model::{DateCardEntry, DateCardModel};
use crate::scene::canvas::{Canvas, TextureSource};
use crate::scene::movie::MovieStage;
use crate::ui::draw_image;

const PARTICLES_SURFACE: u16 = 61000;

pub struct DateEyeCatchState {
    started_micros: Option<u64>,
    date: String,
    model: Option<Arc<DateCardModel>>,
    background: Option<Arc<Image>>,
    backdrop: Option<(u32, u32, Vec<u8>)>,
    particles: Option<MovieStage>,
}

impl DateEyeCatchState {
    pub fn new(date: impl Into<String>, model: Option<Arc<DateCardModel>>) -> Self {
        Self {
            started_micros: None,
            date: date.into(),
            model,
            background: None,
            backdrop: None,
            particles: None,
        }
    }

    pub fn date(&self) -> &str {
        &self.date
    }

    fn draw_background(
        &mut self,
        canvas: &mut Canvas,
        index: &ResourceIndex,
        model: &DateCardModel,
        entry: &DateCardEntry,
    ) {
        if self.background.is_none() {
            self.background = index.image_by_id(entry.background_word);
        }
        let Some(background) = self.background.as_deref() else {
            return;
        };
        let (canvas_w, canvas_h) = (canvas.width, canvas.height);
        let pixels_len = canvas_w as usize * canvas_h as usize * 4;
        if self.backdrop.as_ref().is_none_or(|(w, h, data)| {
            *w != canvas_w || *h != canvas_h || data.len() != pixels_len
        }) {
            let scale = canvas_w as f32 / model.reference_width.max(1) as f32;
            let placement = model.background;
            let dest_x = placement.dest_x * scale;
            let dest_y = placement.dest_y * scale;
            let image_scale = placement.scale * scale;
            let bw = background.width as i32;
            let bh = background.height as i32;
            let src = background.pixels.as_slice();
            let mut out = vec![255u8; pixels_len];
            for y in 0..canvas_h {
                let fy = (((y as f32 + 0.5) - dest_y) / image_scale - 0.5)
                    .clamp(0.0, (bh - 1) as f32);
                let y0 = fy.floor() as i32;
                let y1 = (y0 + 1).min(bh - 1);
                let wy = fy - y0 as f32;
                for x in 0..canvas_w {
                    let fx = (((x as f32 + 0.5) - dest_x) / image_scale - 0.5)
                        .clamp(0.0, (bw - 1) as f32);
                    let x0 = fx.floor() as i32;
                    let x1 = (x0 + 1).min(bw - 1);
                    let wx = fx - x0 as f32;
                    let p00 = (y0 * bw + x0) as usize * 4;
                    let p10 = (y0 * bw + x1) as usize * 4;
                    let p01 = (y1 * bw + x0) as usize * 4;
                    let p11 = (y1 * bw + x1) as usize * 4;
                    let at = (y as usize * canvas_w as usize + x as usize) * 4;
                    for channel in 0..3 {
                        let top = f32::from(src[p00 + channel]) * (1.0 - wx)
                            + f32::from(src[p10 + channel]) * wx;
                        let bottom = f32::from(src[p01 + channel]) * (1.0 - wx)
                            + f32::from(src[p11 + channel]) * wx;
                        out[at + channel] =
                            (top * (1.0 - wy) + bottom * wy).round() as u8;
                    }
                }
            }
            if let Some(mask) = index.image_by_id(model.mask.word) {
                let mw = mask.width as usize;
                let mh = mask.height as usize;
                if mw > 0 && mh > 0 {
                    let mask_scale = model.mask.scale * scale;
                    let mask_x = model.mask.dest_x * scale;
                    let mask_y = model.mask.dest_y * scale;
                    let [red, green, blue] = model.mask.color;
                    for y in 0..canvas_h as usize {
                        let source_y = (y as f32 + 0.5 - mask_y) / mask_scale - 0.5;
                        if source_y < 0.0 || source_y >= mh as f32 {
                            continue;
                        }
                        let my = (source_y.round() as usize).min(mh - 1);
                        for x in 0..canvas_w as usize {
                            let source_x = (x as f32 + 0.5 - mask_x) / mask_scale - 0.5;
                            if source_x < 0.0 || source_x >= mw as f32 {
                                continue;
                            }
                            let mx = (source_x.round() as usize).min(mw - 1);
                            let at_mask = (my * mw + mx) * 4;
                            let Some(alpha) = mask.pixels.get(at_mask + 3).copied() else {
                                continue;
                            };
                            if alpha == 0 {
                                continue;
                            }
                            let a = f32::from(alpha) / 255.0;
                            let inv = 1.0 - a;
                            let at = (y * canvas_w as usize + x) * 4;
                            out[at] = (f32::from(red) * a + f32::from(out[at]) * inv)
                                .round()
                                .clamp(0.0, 255.0) as u8;
                            out[at + 1] =
                                (f32::from(green) * a + f32::from(out[at + 1]) * inv)
                                    .round()
                                    .clamp(0.0, 255.0) as u8;
                            out[at + 2] =
                                (f32::from(blue) * a + f32::from(out[at + 2]) * inv)
                                    .round()
                                    .clamp(0.0, 255.0) as u8;
                        }
                    }
                }
            }
            self.backdrop = Some((canvas_w, canvas_h, out));
        }
        if let Some((_, _, data)) = self.backdrop.as_ref()
            && data.len() == canvas.pixels.len()
        {
            canvas.pixels.copy_from_slice(data);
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

    fn draw_text(
        canvas: &mut Canvas,
        index: &ResourceIndex,
        model: &DateCardModel,
        entry: &DateCardEntry,
    ) {
        let scale = canvas.width as f32 / model.reference_width.max(1) as f32;
        for glyph in &entry.glyphs {
            let Some(sheet) = index.image_by_id(glyph.sheet) else {
                continue;
            };
            let [sx, sy, sw, sh] = glyph.src;
            let [dx, dy] = glyph.dest;
            let dest_x = (dx as f32 * scale).round() as i32;
            let dest_y = (dy as f32 * scale).round() as i32;
            draw_image(
                canvas,
                &sheet,
                sx,
                sy,
                sw,
                sh,
                dest_x,
                dest_y,
                (sw as f32 * glyph.scale * scale).round() as u32,
                (sh as f32 * glyph.scale * scale).round() as u32,
                1.0,
            );
        }
    }

    fn ensure_particles(&mut self, index: &ResourceIndex, name: &str) {
        if self.particles.is_some() {
            return;
        }
        let Ok(source) = index.movie(name) else {
            return;
        };
        let mut stage = MovieStage::new();
        stage.open(name, Some(PARTICLES_SURFACE), source);
        self.particles = Some(stage);
    }

    fn particle_frame(&mut self, index: &ResourceIndex, name: &str) -> Option<Arc<Image>> {
        self.ensure_particles(index, name);
        let stage = self.particles.as_mut()?;
        stage.poll();
        stage.resolve(PARTICLES_SURFACE)
    }

    /// Draw the date card; returns whether it is still active.
    pub fn draw(
        &mut self,
        canvas: &mut Canvas,
        index: &ResourceIndex,
        now_micros: u64,
    ) -> bool {
        let Some(model) = self.model.as_ref().map(Arc::clone) else {
            return false;
        };
        let Some(entry) = model.dates.get(&self.date) else {
            return false;
        };
        let lifetime_us = u64::from(model.lifetime_ticks) * 1_000_000 / 60;
        let started = *self.started_micros.get_or_insert(now_micros);
        if now_micros.saturating_sub(started) >= lifetime_us {
            return false;
        }
        self.draw_background(canvas, index, &model, entry);
        if let Some(name) = model.particles.as_deref()
            && let Some(frame) = self.particle_frame(index, name)
        {
            Self::blend_particles(canvas, &frame);
        }
        Self::draw_text(canvas, index, &model, entry);
        true
    }
}
