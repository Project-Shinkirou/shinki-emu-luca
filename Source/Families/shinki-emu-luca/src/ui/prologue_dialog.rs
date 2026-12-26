//! Native image-button dialogs, including the prologue prompt.
//!
//! The task asks a yes/no question when the script requests the skip-prologue
//! prompt. Asset words, hit rectangles, result values and reference geometry
//! come from the executable-keyed behavior profile; the core only implements
//! the generic two-stage selection/confirm drawing and input logic.

use std::sync::Arc;

use crate::profile::ResourceIndex;
use crate::profile_model::{PrologueDialogModel, PrologueOptionModel};
use crate::scene::canvas::Canvas;
use crate::ui::draw_image;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrologueDialogState {
    pub selection: Option<usize>,
    pub confirmed: Option<i32>,
    model: Option<Arc<PrologueDialogModel>>,
}

impl PrologueDialogState {
    pub fn new(model: Option<Arc<PrologueDialogModel>>) -> Self {
        Self {
            selection: model.as_ref().and_then(|m| m.style.initial),
            confirmed: None,
            model,
        }
    }

    fn options(&self) -> &[PrologueOptionModel] {
        self.model
            .as_deref()
            .map(|model| model.options.as_slice())
            .unwrap_or(&[])
    }

    pub fn hit(&self, x: f64, y: f64) -> Option<usize> {
        let model = self.model.as_deref()?;
        self.hit_in(x, y, "ja", [model.reference_width, model.reference_height])
    }

    pub(crate) fn hit_in(&self, x: f64, y: f64, language: &str, size: [u32; 2]) -> Option<usize> {
        let model = self.model.as_deref()?;
        let cells = strip(model, language);
        (0..model.options.len()).find(|&index| {
            let [left, top, right, bottom] = destination(model, index, cells, size);
            x >= f64::from(left)
                && x < f64::from(right)
                && y >= f64::from(top)
                && y < f64::from(bottom)
        })
    }

    pub fn select_previous(&mut self) {
        let count = self.options().len();
        if count == 0 {
            return;
        }
        self.selection = Some(match self.selection {
            Some(0) | None => count - 1,
            Some(index) => index.saturating_sub(1),
        });
    }

    pub fn select_next(&mut self) {
        let count = self.options().len();
        if count == 0 {
            return;
        }
        self.selection = Some(match self.selection {
            Some(index) => (index + 1) % count,
            None => 0,
        });
    }

    pub fn activate(&mut self, index: usize) {
        if self.confirmed.is_some() {
            return;
        }
        let Some(option) = self.options().get(index) else {
            return;
        };
        let result = option.result;
        self.selection = Some(index);
        self.confirmed = Some(result);
    }

    pub fn activate_selected(&mut self) {
        if let Some(index) = self.selection {
            self.activate(index);
        }
    }

    pub fn draw(&self, canvas: &mut Canvas, index: &ResourceIndex, language: &str) {
        let Some(model) = self.model.as_deref() else {
            return;
        };
        let sx = canvas.width as f32 / model.reference_width.max(1) as f32;
        let sy = canvas.height as f32 / model.reference_height.max(1) as f32;
        let boundaries = strip(model, language);
        let background_word = localized_word(index, model.background_word, language);
        if let Some(background) = index.image_by_id(background_word) {
            let [x, y, w, h] = model.style.background_rect.unwrap_or([
                0,
                0,
                model.reference_width as i32,
                model.reference_height as i32,
            ]);
            draw_image(
                canvas,
                &background,
                0,
                0,
                background.width,
                background.height,
                (x as f32 * sx).round() as i32,
                (y as f32 * sy).round() as i32,
                (w as f32 * sx).round() as u32,
                (h as f32 * sy).round() as u32,
                1.0,
            );
        }
        for (slot, option) in model.options.iter().enumerate() {
            let word = localized_word(index, option.word, language);
            let Some(image) = index.image_by_id(word) else {
                continue;
            };
            let half = image.height / 2;
            let selected = self.selection == Some(slot);
            let src_y = if selected == (model.style.focus_row == 1) {
                half
            } else {
                0
            };
            let (left, right) = boundaries
                .and_then(|bounds| Some((*bounds.get(slot)?, *bounds.get(slot + 1)?)))
                .unwrap_or((0, image.width));
            if left >= right || right > image.width {
                continue;
            }
            let [x0, y0, x1, y1] =
                destination(model, slot, boundaries, [canvas.width, canvas.height]);
            draw_image(
                canvas,
                &image,
                left,
                src_y,
                right - left,
                half,
                x0,
                y0,
                (x1 - x0).max(0) as u32,
                (y1 - y0).max(0) as u32,
                1.0,
            );
        }
    }
}

fn strip<'a>(model: &'a PrologueDialogModel, language: &str) -> Option<&'a [u32]> {
    let tag = crate::config::language_tag(language);
    model
        .style
        .boundaries
        .get(&tag)
        .or_else(|| model.style.boundaries.get("ja"))
        .map(Vec::as_slice)
}

// Use the same rounded edges for painting and hit-testing. In a localized
// strip the glyphs keep their native aspect and the total width can change.
fn destination(
    model: &PrologueDialogModel,
    slot: usize,
    cells: Option<&[u32]>,
    [w, h]: [u32; 2],
) -> [i32; 4] {
    let [x, y, width, height] = model.options[slot].rect;
    let (left, right) = if let (Some(center), Some(bounds)) = (model.style.strip_center, cells)
        && bounds.len() == model.options.len() + 1
    {
        let base = i64::from(center) - i64::from(bounds[bounds.len() - 1] / 2);
        (
            base + i64::from(bounds[slot]),
            base + i64::from(bounds[slot + 1]),
        )
    } else {
        (i64::from(x), i64::from(x) + i64::from(width))
    };
    let sx = f64::from(w) / f64::from(model.reference_width.max(1));
    let sy = f64::from(h) / f64::from(model.reference_height.max(1));
    [
        (left as f64 * sx).round() as i32,
        (f64::from(y) * sy).round() as i32,
        (right as f64 * sx).round() as i32,
        ((f64::from(y) + f64::from(height)) * sy).round() as i32,
    ]
}

/// Pick a suffixed localized image word (`...zc`/`...en`) when present.
pub(crate) fn localized_word(index: &ResourceIndex, base: u16, language: &str) -> u16 {
    let suffix = match crate::config::language_tag(language).as_str() {
        "zc" => Some("zc"),
        "en" => Some("en"),
        _ => None,
    };
    let Some(suffix) = suffix else {
        return base;
    };
    index.localized_image(base, suffix).unwrap_or(base)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_model() -> PrologueDialogModel {
        PrologueDialogModel {
            reference_width: 1920,
            reference_height: 1080,
            background_word: 1,
            style: Default::default(),
            options: vec![
                PrologueOptionModel {
                    word: 2,
                    rect: [720, 460, 192, 96],
                    result: 1,
                },
                PrologueOptionModel {
                    word: 3,
                    rect: [1008, 460, 192, 96],
                    result: 0,
                },
            ],
        }
    }

    #[test]
    fn pointer_hits_profile_options() {
        let state = PrologueDialogState::new(Some(Arc::new(fixture_model())));
        assert_eq!(state.hit(800.0, 480.0), Some(0));
        assert_eq!(state.hit(1100.0, 480.0), Some(1));
        assert_eq!(state.hit(10.0, 10.0), None);
    }

    #[test]
    fn localized_cells_are_centered_at_native_width_and_hit_the_same_pixels() {
        let mut model = fixture_model();
        model.style.strip_center = Some(960);
        model
            .style
            .boundaries
            .insert("en".into(), vec![0, 220, 320]);
        model
            .style
            .boundaries
            .insert("ja".into(), vec![0, 180, 480]);
        model.validate().unwrap();
        let state = PrologueDialogState::new(Some(Arc::new(model)));
        let size = [960, 540];
        assert_eq!(state.hit_in(399., 230., "en", size), None);
        assert_eq!(state.hit_in(400., 230., "en", size), Some(0));
        assert_eq!(state.hit_in(509., 230., "en", size), Some(0));
        assert_eq!(state.hit_in(510., 230., "en", size), Some(1));
        assert_eq!(state.hit_in(560., 230., "en", size), None);
        assert_eq!(state.hit_in(490., 230., "ja", size), Some(1));
        assert_eq!(state.hit_in(490., 230., "en", size), Some(0));
    }

    #[test]
    fn absent_profile_model_is_inert() {
        let mut state = PrologueDialogState::new(None);
        assert_eq!(state.hit(800.0, 480.0), None);
        state.select_next();
        state.activate(0);
        assert_eq!(state.selection, None);
        assert_eq!(state.confirmed, None);
    }
}
