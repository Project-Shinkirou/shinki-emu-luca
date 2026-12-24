//! Native `PrologueDialog` host task first screen.
//!
//! The A reference shows a modal prompt after START when old save data is
//! present: a full-screen localized background (`__SYS_TM_SETBTN_BG00a`,
//! image word 25214) with YES/NO text sprites (`__SYS_TM_SETBTN01/02`,
//! 25226/25227) at base coordinates measured from the original run.

use crate::profile::ResourceIndex;
use crate::scene::canvas::Canvas;
use crate::ui::draw_image;

pub const PROLOGUE_BACKGROUND: u16 = 25214;
pub const PROLOGUE_YES: u16 = 25226;
pub const PROLOGUE_NO: u16 = 25227;
pub const YES_RECT: (i32, i32, u32, u32) = (720, 460, 192, 96);
pub const NO_RECT: (i32, i32, u32, u32) = (1008, 460, 192, 96);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrologueDialogState {
    pub selection: Option<usize>,
    pub confirmed: Option<i32>,
}

impl PrologueDialogState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn hit(&self, x: f64, y: f64) -> Option<usize> {
        for (index, (rx, ry, rw, rh)) in [YES_RECT, NO_RECT].into_iter().enumerate() {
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
        self.selection = Some(match self.selection {
            Some(0) | None => 1,
            Some(_) => 0,
        });
    }

    pub fn select_next(&mut self) {
        self.selection = Some(match self.selection {
            Some(1) | None => 0,
            Some(_) => 1,
        });
    }

    pub fn activate(&mut self, index: usize) {
        let index = index.min(1);
        self.selection = Some(index);
        // YES skips the prologue, NO keeps it.
        self.confirmed = Some(if index == 0 { 1 } else { 0 });
    }

    pub fn activate_selected(&mut self) {
        if let Some(index) = self.selection {
            self.activate(index);
        }
    }

    pub fn draw(&self, canvas: &mut Canvas, index: &ResourceIndex, language: &str) {
        let background_word = localized_word(index, PROLOGUE_BACKGROUND, language);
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
        let sx = canvas.width as f32 / 1920.0;
        let sy = canvas.height as f32 / 1080.0;
        for (slot, image_word, (rx, ry, rw, rh)) in [
            (0usize, PROLOGUE_YES, YES_RECT),
            (1usize, PROLOGUE_NO, NO_RECT),
        ] {
            let Some(image) = index.image_by_id(image_word) else {
                continue;
            };
            let half = image.height / 2;
            let selected = self.selection == Some(slot);
            let src_y = if selected && slot == 0 { 0 } else { half };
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

    #[test]
    fn pointer_hits_yes_and_no_rectangles() {
        let state = PrologueDialogState::new();
        assert_eq!(state.hit(800.0, 480.0), Some(0));
        assert_eq!(state.hit(1100.0, 480.0), Some(1));
        assert_eq!(state.hit(10.0, 10.0), None);
    }
}
