//! Engine record screen. Display rank is independent of the flag bank and
//! internal record id. Unknown flags stay locked. Only the script awards one.
use super::draw_image;
use crate::{
    profile::ResourceIndex, profile_model::records::Records, scene::Canvas, text::render::FontFace,
    vm::state::State,
};

#[derive(Default)]
pub(crate) struct Viewer {
    offset: Option<usize>,
    notice: Option<(u8, u64)>,
    saved: std::collections::BTreeSet<u8>,
}

fn variable(model: &Records, state: &State, id: u8) -> Option<u16> {
    state
        .tables
        .symbols
        .get(&model.variable(id as usize)?)
        .copied()
}

impl Viewer {
    pub(crate) fn notify(
        &mut self,
        model: &Records,
        state: &mut State,
        body: &[u8],
        now: u64,
    ) -> bool {
        let Ok(pair) = <[u8; 2]>::try_from(body) else {
            return false;
        };
        let Ok(id) = u8::try_from(i16::from_le_bytes(pair)) else {
            return false;
        };
        let Some(key) = variable(model, state, id) else {
            return false;
        };
        if state.int(key) == 0 {
            state.set_int(key, 1);
            self.notice = Some((id, now));
        }
        true
    }
    pub(crate) fn open(&mut self) {
        self.saved.clear();
        self.offset = Some(0);
    }
    pub(crate) fn open_progress(
        &mut self,
        model: &Records,
        index: &ResourceIndex,
        globals: &std::collections::BTreeMap<u16, i32>,
    ) -> Result<(), crate::LucaError> {
        let names = crate::vm::tables::ScriptTables::symbol_ids(&index.entry_bytes("_varname")?)?;
        self.saved = model
            .order
            .iter()
            .copied()
            .filter(|&id| {
                model
                    .variable(usize::from(id))
                    .and_then(|key| names.get(&key))
                    .and_then(|slot| globals.get(slot))
                    .is_some_and(|v| *v != 0)
            })
            .collect();
        self.offset = Some(0);
        Ok(())
    }
    pub(crate) fn draw_progress(
        &self,
        model: &Records,
        surface: &mut super::modal::Surface<'_>,
        face: Option<&FontFace>,
    ) {
        if let Some(offset) = self.offset {
            draw_list(
                model,
                surface.index,
                |id| self.saved.contains(&id),
                surface.canvas,
                face,
                surface.language,
                offset,
            );
        }
    }
    pub(crate) fn visible(&self) -> bool {
        self.offset.is_some()
    }
    pub(crate) fn notifying(&self) -> bool {
        self.notice.is_some()
    }
    pub(crate) fn close(&mut self) {
        self.offset = None;
    }
    pub(crate) fn navigate(&mut self, model: &Records, delta: i32) {
        let Some(current) = &mut self.offset else {
            return;
        };
        *current = (*current as i64 + i64::from(delta))
            .clamp(0, model.order.len().saturating_sub(model.rows) as i64)
            as usize;
    }
    pub(crate) fn draw(
        &mut self,
        model: &Records,
        state: &State,
        surface: &mut super::modal::Surface<'_>,
        face: Option<&FontFace>,
        now: u64,
    ) {
        let canvas = &mut *surface.canvas;
        let index = surface.index;
        let lang = surface.language;
        if let Some(offset) = self.offset {
            draw_list(
                model,
                index,
                |id| variable(model, state, id).is_some_and(|key| state.int(key) != 0),
                canvas,
                face,
                lang,
                offset,
            );
        } else if let Some((id, start)) = self.notice {
            let elapsed = now.saturating_sub(start);
            let duration = u64::from(model.duration_ms) * 1000;
            if elapsed >= duration {
                self.notice = None;
                return;
            }
            let a =
                (elapsed.min(duration - elapsed) as f32 / (duration as f32 * 0.1).max(1.)).min(1.);
            let (w, h) = (canvas.width, canvas.height);
            if let Some(img) = index.image_by_id(model.notification) {
                let height =
                    (u64::from(img.height) * u64::from(w) / u64::from(img.width.max(1))) as u32;
                draw_image(
                    canvas, &img, 0, 0, img.width, img.height, 0, 0, w, height, a,
                );
            }
            if let Some(font) = face {
                let label = format!("{}  {}", model.heading(lang), model.line(id, lang, true));
                let x = (w / 13) as i32;
                let y = (h / 20) as i32 - i32::from(font.size()) / 2;
                font.draw_text_clipped(
                    canvas,
                    &label,
                    x,
                    y,
                    [x, 0, (w - w / 32) as i32, h as i32],
                    [255; 3],
                    a,
                );
            }
        }
    }
}

fn draw_list(
    model: &Records,
    index: &ResourceIndex,
    unlocked: impl Fn(u8) -> bool,
    canvas: &mut Canvas,
    face: Option<&FontFace>,
    lang: &str,
    offset: usize,
) {
    let (width, height) = (canvas.width, canvas.height);
    if let Some(img) = index.image_by_id(model.background) {
        draw_image(
            canvas, &img, 0, 0, img.width, img.height, 0, 0, width, height, 1.,
        );
    }
    let x = |v: u32| ((u64::from(v) * u64::from(width) + 960) / 1920) as i32;
    let y = |v: u32| ((u64::from(v) * u64::from(height) + 540) / 1080) as i32;
    let total = model.order.len();
    let done = model.order.iter().filter(|&&id| unlocked(id)).count();
    if let Some(font) = face {
        let title = "RECORD";
        let count = format!(
            "{done} / {total}   {:.1}%",
            done as f64 * 100. / total.max(1) as f64
        );
        let top = y(48) - i32::from(font.size()) / 2;
        font.draw_text(canvas, title, x(95), top, [255; 3], 1.);
        font.draw_text(
            canvas,
            &count,
            x(1825) - font.text_width(&count),
            top,
            [255; 3],
            1.,
        );
    }
    let bars = model.bars.map(|id| index.image_by_id(id));
    let digits = model.digits.map(|id| index.image_by_id(id));
    let step = 840 / model.rows.max(1) as u32;
    for (row, &id) in model.order.iter().skip(offset).take(model.rows).enumerate() {
        let active = unlocked(id);
        let state_index = usize::from(active);
        let top = 140 + row as u32 * step;
        if let Some(img) = &bars[state_index] {
            draw_image(
                canvas,
                img,
                0,
                0,
                img.width,
                img.height,
                x(144),
                y(top),
                x(1632) as u32,
                y(72) as u32,
                1.,
            );
        }
        let ordinal = offset + row + 1;
        if let Some(img) = &digits[state_index] {
            let sw = img.width / 10;
            for (col, place) in [100, 10, 1].into_iter().enumerate() {
                let n = (ordinal / place % 10) as u32;
                draw_image(
                    canvas,
                    img,
                    n * sw,
                    0,
                    sw,
                    img.height,
                    x(275 + col as u32 * 30),
                    y(top),
                    x(30) as u32,
                    y(72) as u32,
                    1.,
                );
            }
        }
        if let Some(font) = face {
            let label = model.line(id, lang, active);
            let left = x(428);
            let right = x(1745);
            let color = if active {
                [27, 65, 73]
            } else {
                [111, 133, 136]
            };
            let lines = font.wrap(
                &crate::text::layout::parse(label),
                (right - left).clamp(1, i32::from(u16::MAX)) as u16,
            );
            let cy = y(top + 36);
            if lines.height() <= y(72) as u32 {
                font.draw_layout_with_color(
                    canvas,
                    &lines,
                    left,
                    cy - lines.height() as i32 / 2,
                    usize::MAX,
                    1.,
                    color,
                );
            } else {
                let len = font.text_width(label).max(1);
                if len > right - left
                    && len <= 16384
                    && let Ok(mut text) = Canvas::new(len as u32, u32::from(font.size()) * 2)
                {
                    font.draw_text(&mut text, label, 0, 0, color, 1.);
                    let (tw, th) = (text.width, text.height);
                    let img = crate::cz::Image {
                        width: tw,
                        height: th,
                        anchor: [0; 2],
                        canvas: None,
                        pixels: text.pixels,
                    };
                    draw_image(
                        canvas,
                        &img,
                        0,
                        0,
                        tw,
                        th,
                        left,
                        cy - i32::from(font.size()) / 2,
                        (right - left) as u32,
                        th,
                        1.,
                    );
                } else {
                    font.draw_text_clipped(
                        canvas,
                        label,
                        left,
                        cy - i32::from(font.size()) / 2,
                        [left, y(top), right, y(top + 72)],
                        color,
                        1.,
                    );
                }
            }
        }
    }
    let track = y(840).max(1);
    let knob = (track * model.rows as i32 / total.max(1) as i32).clamp(1, track);
    let pos =
        y(140) + (track - knob) * offset as i32 / total.saturating_sub(model.rows).max(1) as i32;
    canvas.fill_rect(
        x(1800),
        pos,
        x(8).max(1) as u32,
        knob as u32,
        [0, 173, 190, 255],
    );
}
