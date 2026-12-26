//! Calendar cards assembled from the package's cropped sprite components.
//! The alternate layout has already-lettered daily artwork. Keep those
//! sprites intact and use the numeric atlas only on the ordinary layout.
use super::draw_image;
use crate::cz::Image;
use crate::error::LucaError;
use crate::profile::ResourceIndex;
use crate::profile_model::CalendarModel;
use crate::scene::{Canvas, animated::Animation};
use crate::vm::exec::decode_signed_label;
use std::sync::Arc;

fn ordinal(day: u8) -> &'static str {
    if (11..=13).contains(&day) {
        return "th";
    }
    match day % 10 {
        1 => "st",
        2 => "nd",
        3 => "rd",
        _ => "th",
    }
}

fn calendar_date(payload: &[u8]) -> Result<(u8, u8), LucaError> {
    let (raw, tail) = decode_signed_label(payload)?;
    if !tail.is_empty() {
        // A route name, or an explicit zero-length route. Never read it as
        // part of the date or use it as a resource path.
        let (_, rest) = decode_signed_label(tail)?;
        if !rest.is_empty() {
            return Err(LucaError::Invalid("unexpected date task operands".into()));
        }
    }
    if raw.len() != 4 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(LucaError::Invalid("expected a four-digit date".into()));
    }
    let digits = raw.as_bytes();
    let pair = |a: u8, b: u8| (a - b'0') * 10 + (b - b'0');
    Ok((pair(digits[0], digits[1]), pair(digits[2], digits[3])))
}

pub(crate) struct Calendar {
    start: u64,
    reference: [u16; 2],
    duration: u64,
    letters: Vec<Arc<Image>>,
    digit: Option<(Arc<Image>, [u16; 2], u8)>,
    digit_size: [u16; 2],
    digit_step: u16,
    mask: Arc<Image>,
    particles: Option<Animation>,
}

impl Calendar {
    pub(crate) fn new(
        index: &ResourceIndex,
        model: &CalendarModel,
        payload: &[u8],
        now: u64,
    ) -> Result<Self, LucaError> {
        let (month, day) = calendar_date(payload)?;
        let group = model
            .groups
            .iter()
            .find(|g| {
                g.month == month
                    && (g.days[0]..=g.days[1]).contains(&day)
                    && g.ordinal.as_deref().is_none_or(|s| s == ordinal(day))
            })
            .ok_or_else(|| LucaError::Unsupported("no sprite group for this date".into()))?;
        let sprite = |word| index.image_by_id(word).ok_or(LucaError::NotFound);
        let mut letters = Vec::new();
        for i in 0..group.count {
            let word = group.first.checked_add(i).ok_or(LucaError::NotFound)?;
            letters.push(sprite(word)?);
        }
        let digit = if let Some(base) = group.first_day_sprite {
            let word = base
                .checked_add(u16::from(day - group.days[0]))
                .ok_or(LucaError::NotFound)?;
            letters.push(sprite(word)?);
            None
        } else {
            let center = group.digit_center.ok_or(LucaError::NotFound)?;
            Some((
                sprite(model.digits.ok_or(LucaError::NotFound)?)?,
                center,
                day,
            ))
        };
        Ok(Self {
            start: now,
            reference: model.reference,
            duration: u64::from(model.duration_ticks) * 1_000_000 / 60,
            letters,
            digit,
            mask: sprite(model.mask)?,
            digit_size: model.digit_size,
            digit_step: model.digit_step,
            particles: Some(Animation::from_word(index, model.particles, now)?),
        })
    }

    pub(crate) fn draw(&mut self, canvas: &mut Canvas, now: u64) -> bool {
        if now.saturating_sub(self.start) >= self.duration {
            return false;
        }
        let [rw, rh] = self.reference.map(i32::from);
        let sx = canvas.width as f32 / rw as f32;
        let sy = canvas.height as f32 / rh as f32;
        let mut draw = |image: &Image, y0: u32, h: u32, x: i32, y: i32, width: u32, height: u32| {
            draw_image(
                canvas,
                image,
                0,
                y0,
                image.width,
                h,
                (x as f32 * sx).round() as i32,
                (y as f32 * sy).round() as i32,
                (width as f32 * sx).round() as u32,
                (height as f32 * sy).round() as u32,
                1.0,
            );
        };
        draw(
            &self.mask,
            0,
            self.mask.height,
            (rw - self.mask.width as i32) / 2,
            (rh - self.mask.height as i32) / 2,
            self.mask.width,
            self.mask.height,
        );
        if let Some(animation) = &mut self.particles {
            match animation.sample(now) {
                Ok(Some(frame)) => draw(
                    &frame,
                    0,
                    frame.height,
                    (rw - frame.width as i32) / 2,
                    (rh - frame.height as i32) / 2,
                    frame.width,
                    frame.height,
                ),
                Ok(None) => {}
                Err(_) => self.particles = None,
            }
        }
        for sprite in &self.letters {
            draw(
                sprite,
                0,
                sprite.height,
                sprite.anchor[0],
                sprite.anchor[1],
                sprite.width,
                sprite.height,
            );
        }
        if let Some((sheet, [cx, cy], day)) = &self.digit {
            let src_h = sheet.height / 10;
            let [width, height] = self.digit_size.map(u32::from);
            let spacing = i32::from(self.digit_step);
            let count = if *day >= 10 { 2 } else { 1 };
            for i in 0..count {
                let digit = if count == 2 && i == 0 {
                    *day / 10
                } else {
                    *day % 10
                };
                draw(
                    sheet,
                    src_h * u32::from(digit),
                    src_h,
                    i32::from(*cx) - width as i32 / 2 + (2 * i + 1 - count) * spacing / 2,
                    i32::from(*cy) - height as i32 / 2,
                    width,
                    height,
                );
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ordinary_and_precomposed_date_records_have_distinct_tails() {
        let mut b = vec![252, 255, b'0', b'8', b'1', b'2', 0];
        assert_eq!(calendar_date(&b).unwrap(), (8, 12));
        b.extend([0, 0]);
        assert_eq!(calendar_date(&b).unwrap(), (8, 12));
        b.push(7);
        assert!(calendar_date(&b).is_err());
        assert_eq!(
            [1, 2, 3, 11, 12, 13, 20, 21, 22, 23, 31].map(ordinal),
            [
                "st", "nd", "rd", "th", "th", "th", "th", "st", "nd", "rd", "st"
            ]
        );
    }
}
