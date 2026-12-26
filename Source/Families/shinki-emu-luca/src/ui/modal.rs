//! Common input and atlas coordinates for script-owned modal screens.
use super::draw_image;
use super::prologue_dialog::localized_word;
use crate::profile::ResourceIndex;
use crate::scene::Canvas;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Command {
    Up,
    Down,
    Left,
    Right,
    Confirm,
    Cancel,
    Point { x: i32, y: i32, click: bool },
}

pub(crate) fn inside([cx, cy]: [i32; 2], [w, h]: [i32; 2], x: i32, y: i32) -> bool {
    (cx - w / 2..cx - w / 2 + w).contains(&x) && (cy - h / 2..cy - h / 2 + h).contains(&y)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Target<T> {
    pub action: T,
    pub center: [i32; 2],
    pub size: [i32; 2],
}

impl<T: Copy + Eq> Target<T> {
    pub(crate) fn at(action: T, [x, y]: [i32; 2], size: [i32; 2]) -> Self {
        Self {
            action,
            center: [x + size[0] / 2, y + size[1] / 2],
            size,
        }
    }

    /// Irregular grids and overlapping atlas tiles use the same centers
    /// for pointer hit testing and directional focus.
    pub(crate) fn focus(list: &[Self], current: T, cmd: Command) -> Option<T> {
        if let Command::Point { x, y, .. } = cmd {
            return list
                .iter()
                .filter(|b| inside(b.center, b.size, x, y))
                .min_by_key(|b| {
                    b.center[0]
                        .abs_diff(x)
                        .saturating_add(b.center[1].abs_diff(y))
                })
                .map(|b| b.action);
        }
        let [dx, dy] = match cmd {
            Command::Left => [-1, 0],
            Command::Right => [1, 0],
            Command::Up => [0, -1],
            Command::Down => [0, 1],
            _ => return None,
        };
        let [x, y] = list.iter().find(|b| b.action == current)?.center;
        list.iter()
            .filter_map(|b| {
                let rx = i64::from(b.center[0]) - i64::from(x);
                let ry = i64::from(b.center[1]) - i64::from(y);
                let forward = rx * dx + ry * dy;
                let off = (rx * dy - ry * dx).abs();
                (forward > 0).then_some(((off > forward, forward + off * 2), b.action))
            })
            .min_by_key(|v| v.0)
            .map(|v| v.1)
    }
}

pub(crate) struct Surface<'a> {
    pub canvas: &'a mut Canvas,
    pub index: &'a ResourceIndex,
    pub language: &'a str,
    pub reference: [u16; 2],
}

impl Surface<'_> {
    pub fn picture(&mut self, word: u16, center: [i32; 2], size: [u32; 2]) {
        if let Some(img) = self.index.image_by_id(word) {
            self.cell(word, [0, 0, img.width, img.height], center, size);
        }
    }

    pub fn label(
        &mut self,
        font: Option<&crate::text::render::FontFace>,
        text: &str,
        center: [i32; 2],
        width: u32,
        color: [u8; 3],
    ) {
        if let Some(font) = font {
            let sx = self.canvas.width as f32 / f32::from(self.reference[0].max(1));
            let sy = self.canvas.height as f32 / f32::from(self.reference[1].max(1));
            let cx = (center[0] as f32 * sx).round() as i32;
            let y = (center[1] as f32 * sy).round() as i32 - i32::from(font.size()) / 2;
            let half = (width as f32 * sx / 2.).round() as i32;
            let left = (cx - font.text_width(text) / 2).max(cx - half);
            font.draw_text_clipped(
                self.canvas,
                text,
                left,
                y,
                [cx - half, 0, cx + half, self.canvas.height as i32],
                color,
                1.,
            );
        }
    }
    pub fn outline(&mut self, [cx, cy]: [i32; 2], [w, h]: [u32; 2]) {
        let sx = self.canvas.width as f32 / f32::from(self.reference[0].max(1));
        let sy = self.canvas.height as f32 / f32::from(self.reference[1].max(1));
        let (x, y) = (
            ((cx - w as i32 / 2) as f32 * sx).round() as i32,
            ((cy - h as i32 / 2) as f32 * sy).round() as i32,
        );
        let (w, h) = (
            (w as f32 * sx).round() as u32,
            (h as f32 * sy).round() as u32,
        );
        let stroke = (4. * sx.min(sy)).round().max(1.) as u32;
        let color = [255, 222, 25, 235];
        for dy in [0, h.saturating_sub(stroke)] {
            self.canvas.fill_rect(x, y + dy as i32, w, stroke, color);
        }
        for dx in [0, w.saturating_sub(stroke)] {
            self.canvas.fill_rect(x + dx as i32, y, stroke, h, color);
        }
    }

    pub fn scrollbar(&mut self, [cx, cy]: [i32; 2], width: u32, count: usize, focus: usize) {
        if count < 2 {
            return;
        }
        let sx = self.canvas.width as f32 / f32::from(self.reference[0].max(1));
        let sy = self.canvas.height as f32 / f32::from(self.reference[1].max(1));
        let w = (width as f32 * sx).round() as u32;
        let h = (16. * sy).round().max(1.) as u32;
        let x = (cx as f32 * sx).round() as i32 - w as i32 / 2;
        let y = (cy as f32 * sy).round() as i32 - h as i32 / 2;
        let knob = (w / (count as u32).max(1)).max(h.saturating_mul(2)).min(w);
        let dx = u64::from(w - knob) * focus.min(count - 1) as u64 / (count - 1) as u64;
        self.canvas.fill_rect(x, y, w, h, [22, 72, 91, 180]);
        self.canvas
            .fill_rect(x + dx as i32, y, knob, h, [255, 231, 119, 255]);
    }

    pub fn localized(&self, word: u16) -> u16 {
        localized_word(self.index, word, self.language)
    }

    pub fn full(&mut self, word: u16) {
        let Some(img) = self.index.image_by_id(word) else {
            return;
        };
        draw_image(
            self.canvas,
            &img,
            0,
            0,
            img.width,
            img.height,
            0,
            0,
            self.canvas.width,
            self.canvas.height,
            1.0,
        );
    }

    pub fn tile(&mut self, word: u16, [column, row]: [u32; 2], cell: [u32; 2], center: [i32; 2]) {
        let [w, h] = cell;
        let (Some(x), Some(y)) = (w.checked_mul(column), h.checked_mul(row)) else {
            return;
        };
        self.cell(word, [x, y, w, h], center, cell);
    }

    pub fn cell(&mut self, word: u16, src: [u32; 4], center: [i32; 2], size: [u32; 2]) {
        let Some(img) = self.index.image_by_id(word) else {
            return;
        };
        let [left, top, w, h] = src;
        let [cx, cy] = center;
        let [rw, rh] = self.reference.map(u32::from);
        let sx = self.canvas.width as f32 / rw.max(1) as f32;
        let sy = self.canvas.height as f32 / rh.max(1) as f32;
        draw_image(
            self.canvas,
            &img,
            left,
            top,
            w,
            h,
            ((cx - size[0] as i32 / 2) as f32 * sx).round() as i32,
            ((cy - size[1] as i32 / 2) as f32 * sy).round() as i32,
            (size[0] as f32 * sx).round() as u32,
            (size[1] as f32 * sy).round() as u32,
            1.0,
        );
    }

    pub fn number(&mut self, word: u16, cell: [u32; 2], center: [i32; 2], n: u32) {
        let [w, h] = cell;
        let text = n.to_string();
        let offset = (text.len() as i32 - 1) * w as i32 / 2;
        for (i, ch) in text.bytes().enumerate() {
            let sx = u32::from(ch - b'0') * w;
            self.cell(
                word,
                [sx, 0, w, h],
                [center[0] - offset + i as i32 * w as i32, center[1]],
                cell,
            );
        }
    }
}
