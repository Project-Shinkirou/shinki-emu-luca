//! Script-driven custom map selector. Keep the VM suspended while the player
//! is choosing. Only the selected result is returned to the script.
use super::draw_image;
use crate::cz::Image;
use crate::error::LucaError;
use crate::profile::ResourceIndex;
use crate::profile_model::MapModel;
use crate::scene::canvas::Canvas;
use crate::vm::state::State;
use std::sync::Arc;

struct Marker {
    value: i32,
    center: [i32; 2],
    row: u16,
    image: Arc<Image>,
}

pub(crate) struct ScenarioMap {
    model: Arc<MapModel>,
    markers: Vec<Marker>,
    selected: usize,
    date: Option<(u8, u8, bool)>,
    background: Arc<Image>,
    preview: Arc<Image>,
    calendar: Arc<Image>,
    digits: Arc<Image>,
    language: String,
    start_us: u64,
    effect: Option<crate::scene::animated::Animation>,
    effect_error: Option<LucaError>,
    pub(crate) confirmed: Option<i32>,
}

fn localized(index: &ResourceIndex, name: &str, language: &str) -> Result<Arc<Image>, LucaError> {
    let tag = crate::config::language_tag(language);
    if matches!(tag.as_str(), "zc" | "en") {
        match index.image(&format!("{name}{tag}")) {
            Ok(image) => return Ok(image),
            Err(LucaError::NotFound) => {}
            Err(error) => return Err(error),
        }
    }
    index.image(name)
}

fn parse_date(text: &str) -> Option<(u8, u8, bool)> {
    let head = text.get(..4)?;
    if !head.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let month = head[..2].parse().ok()?;
    let day = head[2..].parse().ok()?;
    let pm = match text.as_bytes().get(4)?.to_ascii_lowercase() {
        b'a' => false,
        b'b' => true,
        _ => return None,
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some((month, day, pm))
}

impl ScenarioMap {
    pub(crate) fn new(
        model: &MapModel,
        index: &ResourceIndex,
        state: &State,
        language: &str,
        menu: u16,
        date: &str,
        destinations: &[i32],
    ) -> Result<Self, LucaError> {
        let mut markers = Vec::new();
        let overrides = model.preview_by_selector.get(&menu);
        for &value in destinations {
            let point = model
                .points
                .get(&value)
                .ok_or_else(|| LucaError::Invalid("map destination has no layout".into()))?;
            if point.require.iter().any(|id| state.int(*id) == 0)
                || point.exclude.iter().any(|id| state.int(*id) != 0)
            {
                continue;
            }
            let row = overrides
                .and_then(|rows| rows.get(&value).copied())
                .unwrap_or(point.preview);
            let center = model
                .locations
                .get(usize::from(row))
                .ok_or(LucaError::NotFound)?
                .map(i32::from);
            let image = if let Some(name) = &point.icon {
                index.image(name)?
            } else {
                let id = *model.icons.get(value as usize).ok_or(LucaError::NotFound)?;
                index.image_by_id(id).ok_or(LucaError::NotFound)?
            };
            markers.push(Marker {
                value,
                center,
                image,
                row,
            });
        }
        if markers.is_empty() {
            return Err(LucaError::Invalid("map has no enabled destinations".into()));
        }
        // Some character and location entries can share a map point.
        // Keep all of them independently clickable without changing results.
        distribute(&mut markers, model.reference);
        Ok(Self {
            background: localized(index, &model.background, language)?,
            preview: localized(index, &model.preview, language)?,
            calendar: index.image(&model.calendar)?,
            digits: index.image(&model.digits)?,
            language: language.to_owned(),
            start_us: 0,
            effect: None,
            effect_error: None,
            model: Arc::new(model.clone()),
            markers,
            selected: 0,
            date: parse_date(date),
            confirmed: None,
        })
    }

    pub(crate) fn start(&mut self, index: &ResourceIndex, now: u64) {
        self.start_us = now;
        if let Some(id) = self.model.animation {
            match crate::scene::animated::Animation::from_word_repeated(index, id, now, true) {
                Ok(effect) => self.effect = Some(effect),
                Err(e) => self.effect_error = Some(e),
            }
        }
    }

    pub(crate) fn language(&mut self, index: &ResourceIndex, language: &str) {
        if self.language == language {
            return;
        }
        if let (Ok(bg), Ok(preview)) = (
            localized(index, &self.model.background, language),
            localized(index, &self.model.preview, language),
        ) {
            self.background = bg;
            self.preview = preview;
            self.language = language.to_owned();
        }
    }

    pub(crate) fn targets(&self) -> Vec<(i32, [i32; 2])> {
        self.markers.iter().map(|m| (m.value, m.center)).collect()
    }

    pub(crate) fn pointer(&mut self, pos: (f64, f64), base: [u32; 2], confirm: bool) {
        if self.confirmed.is_some() {
            return;
        }
        let x = pos.0 * f64::from(self.model.reference[0]) / f64::from(base[0].max(1));
        let y = pos.1 * f64::from(self.model.reference[1]) / f64::from(base[1].max(1));
        let nearest = self
            .markers
            .iter()
            .enumerate()
            .filter_map(|(i, m)| {
                let dx = x - f64::from(m.center[0]);
                let dy = y - f64::from(m.center[1]);
                let radius = (f64::from(m.image.width).min(f64::from(m.image.height) / 2.)) * 0.5;
                let d2 = dx * dx + dy * dy;
                (d2 <= radius * radius).then_some((i, d2))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1));
        if let Some((index, _)) = nearest {
            self.selected = index;
            if confirm {
                self.confirm();
            }
        }
    }

    pub(crate) fn cycle(&mut self, reverse: bool) {
        if self.confirmed.is_some() {
            return;
        }
        let len = self.markers.len();
        self.selected = if reverse {
            (self.selected + len - 1) % len
        } else {
            (self.selected + 1) % len
        };
    }

    pub(crate) fn confirm(&mut self) {
        self.confirmed
            .get_or_insert(self.markers[self.selected].value);
    }

    pub(crate) fn draw(&mut self, canvas: &mut Canvas, now: u64) -> Result<(), LucaError> {
        let [width, height] = self.model.reference.map(u32::from);
        let scale_x = canvas.width as f32 / width as f32;
        let scale_y = canvas.height as f32 / height as f32;
        let mut draw =
            |image: &Image, start_y: u32, h: u32, x: i32, y: i32, w: u32, target_h: u32| {
                draw_image(
                    canvas,
                    image,
                    0,
                    start_y,
                    image.width,
                    h,
                    (x as f32 * scale_x).round() as i32,
                    (y as f32 * scale_y).round() as i32,
                    (w as f32 * scale_x).round() as u32,
                    (target_h as f32 * scale_y).round() as u32,
                    1.0,
                );
            };
        let bg = &self.background;
        let bg_h = bg.height / 2;
        draw(bg, 0, bg_h, 0, 0, width, height);
        if let Some(effect) = &mut self.effect {
            match effect.sample(now) {
                Ok(Some(frame)) => draw(&frame, 0, frame.height, 0, 0, width, height),
                Ok(None) => {}
                Err(e) => {
                    self.effect = None;
                    self.effect_error = Some(e)
                }
            }
        }
        draw(bg, bg_h, bg_h, 0, 0, width, height);
        if let Some((month, day, pm)) = self.date {
            let [x, y] = self.model.calendar_position.map(i32::from);
            let h = self.calendar.height / 2;
            draw(
                &self.calendar,
                u32::from(pm) * h,
                h,
                x,
                y,
                self.calendar.width,
                h,
            );
            let digit_h = self.digits.height / 10;
            for (value, center) in [
                (month, self.model.month_position),
                (day, self.model.day_position),
            ] {
                let count = if value >= 10 { 2 } else { 1 };
                let [cx, cy] = center.map(i32::from);
                let w = self.digits.width as i32;
                for j in 0..count {
                    let digit = if count == 2 && j == 0 {
                        value / 10
                    } else {
                        value % 10
                    };
                    draw(
                        &self.digits,
                        u32::from(digit) * digit_h,
                        digit_h,
                        cx - count * w / 2 + j * w,
                        cy - digit_h as i32 / 2,
                        self.digits.width,
                        digit_h,
                    );
                }
            }
        }
        let selected = &self.markers[self.selected];
        let preview = &self.preview;
        let rows = u32::from(self.model.preview_rows);
        let h = preview.height / rows;
        let [x, y] = self.model.preview_position.map(i32::from);
        let sy = u32::from(selected.row) * (preview.height + 1) / rows;
        draw(preview, sy, h, x, y, preview.width, h);
        let offset = self.model.focus.as_ref().map_or(0, |track| {
            track.at(now.saturating_sub(self.start_us)).round() as i32
        });
        for (i, m) in self.markers.iter().enumerate() {
            let image = &m.image;
            let h = image.height / 2;
            let sy = if i == self.selected { h } else { 0 };
            draw(
                image,
                sy,
                h,
                m.center[0] - image.width as i32 / 2,
                m.center[1] - h as i32 / 2 - if i == self.selected { offset } else { 0 },
                image.width,
                h,
            );
        }
        self.effect_error.take().map_or(Ok(()), Err)
    }
}

fn distribute(markers: &mut [Marker], [width, height]: [u16; 2]) {
    for i in 0..markers.len() {
        let point = markers[i].center;
        let radius = (markers[i].image.width.min(markers[i].image.height / 2) / 2) as i32;
        let fits = |[x, y]: [i32; 2]| {
            markers[..i].iter().all(|m| {
                let dx = i64::from(x - m.center[0]);
                let dy = i64::from(y - m.center[1]);
                let gap = i64::from(radius + (m.image.width.min(m.image.height / 2) / 2) as i32);
                dx * dx + dy * dy >= gap * gap
            })
        };
        if fits(point) {
            continue;
        }
        let step = 2 * radius;
        for [dx, dy] in [
            [1, 0],
            [-1, 0],
            [0, 1],
            [0, -1],
            [1, 1],
            [-1, 1],
            [1, -1],
            [-1, -1],
        ] {
            let candidate = [point[0] + dx * step, point[1] + dy * step];
            if candidate[0] >= radius
                && candidate[0] + radius <= i32::from(width)
                && candidate[1] >= radius
                && candidate[1] + radius <= i32::from(height)
                && fits(candidate)
            {
                markers[i].center = candidate;
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn date_can_have_a_route_suffix() {
        assert_eq!(parse_date("0305a_optional"), Some((3, 5, false)));
        assert_eq!(parse_date("1210B"), Some((12, 10, true)));
        assert_eq!(parse_date("0004a"), None);
        assert_eq!(parse_date("0329"), None);
        assert_eq!(parse_date("日付a"), None);
    }
}
