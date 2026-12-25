//! Native `PrologueDialog` host task overlay.
//!
//! The task asks a yes/no question when an old save triggers the skip-prologue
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
            selection: None,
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
        for (index, option) in self.options().iter().enumerate() {
            let [rx, ry, rw, rh] = option.rect;
            let x0 = f64::from(rx);
            let y0 = f64::from(ry);
            let x1 = x0 + f64::from(rw);
            let y1 = y0 + f64::from(rh);
            if x >= x0 && x < x1 && y >= y0 && y < y1 {
                return Some(index);
            }
        }
        None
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
        let background_word = localized_word(index, model.background_word, language);
        if let Some(background) = index.image_by_id(background_word) {
            draw_image(
                canvas,
                &background,
                0,
                0,
                background.width,
                background.height,
                0,
                0,
                canvas.width,
                canvas.height,
                1.0,
            );
        }
        let sx = canvas.width as f32 / model.reference_width.max(1) as f32;
        let sy = canvas.height as f32 / model.reference_height.max(1) as f32;
        for (slot, option) in model.options.iter().enumerate() {
            let Some(image) = index.image_by_id(option.word) else {
                continue;
            };
            let half = image.height / 2;
            let selected = self.selection == Some(slot);
            let src_y = if selected { 0 } else { half };
            let [rx, ry, rw, rh] = option.rect;
            draw_image(
                canvas,
                &image,
                0,
                src_y,
                image.width,
                half,
                (rx as f32 * sx).round() as i32,
                (ry as f32 * sy).round() as i32,
                (rw as f32 * sx).round() as u32,
                (rh as f32 * sy).round() as u32,
                1.0,
            );
        }
    }
}

/// Pick a suffixed localized image word (`...zc`/`...en`) when present.
fn localized_word(index: &ResourceIndex, base: u16, language: &str) -> u16 {
    let suffix = match crate::config::language_tag(language).as_str() {
        "zc" => Some("zc"),
        "en" => Some("en"),
        _ => None,
    };
    let Some(suffix) = suffix else {
        return base;
    };
    let Some(qualified) = index.qualified_name_of_word(base) else {
        return base;
    };
    let bare = qualified.rsplit('/').next().unwrap_or(&qualified);
    let candidate = format!("{bare}{suffix}");
    index.image_word_of(&candidate).unwrap_or(base)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_model() -> PrologueDialogModel {
        PrologueDialogModel {
            reference_width: 1920,
            reference_height: 1080,
            background_word: 1,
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
    fn absent_profile_model_is_inert() {
        let mut state = PrologueDialogState::new(None);
        assert_eq!(state.hit(800.0, 480.0), None);
        state.select_next();
        state.activate(0);
        assert_eq!(state.selection, None);
        assert_eq!(state.confirmed, None);
    }
}
