//! Native script presentations. Blocking transitions own the pending task;
//! independent particle, camera and caption effects survive its completion.
use std::collections::BTreeMap;
use std::sync::Arc;

use super::draw_image;
use super::prologue_dialog::localized_word;
use crate::cz::Image;
use crate::error::LucaError;
use crate::profile::ResourceIndex;
use crate::profile_model::presentation::Presentation;
use crate::scene::{Canvas, animated::Animation};
use crate::task::TaskRequest;
use crate::text::render::FontFace;
use crate::vm::exec::decode_signed_label;
mod overlay;
mod resume;
use resume::Cue;
pub use resume::StageSnapshot;

fn invalid() -> LucaError {
    LucaError::Invalid("invalid task presentation operand".into())
}
fn word(b: &[u8], n: usize) -> Result<i16, LucaError> {
    let start = n.checked_mul(2).ok_or_else(invalid)?;
    Ok(i16::from_le_bytes(
        b.get(start..)
            .and_then(|d| d.get(..2))
            .ok_or_else(invalid)?
            .try_into()
            .unwrap(),
    ))
}
fn millis(b: &[u8], index: usize) -> Result<u64, LucaError> {
    let raw = b
        .get(2 * index..)
        .and_then(|d| d.get(..4))
        .ok_or_else(invalid)?;
    Ok(u64::from(u32::from_le_bytes(raw.try_into().unwrap())) * 1000)
}
fn localized(index: &ResourceIndex, id: u16, lang: &str) -> Result<Arc<Image>, LucaError> {
    index
        .image_by_id(localized_word(index, id, lang))
        .ok_or(LucaError::NotFound)
}

struct Pan {
    cue: Cue,
    image: Arc<Image>,
    start: u64,
    duration: u64,
    from: [i16; 2],
    to: [i16; 2],
    scale: f32,
    alternate: bool,
}
struct Particle {
    cue: Cue,
    tracks: Option<crate::scene::motion::curves::Tracks>,
    animation: Animation,
    blend: u8,
    size: [u32; 2],
    offset: [i32; 2],
    start: u64,
    lifetime: Option<u64>,
    opacity: f32,
}
struct Flash {
    cue: Cue,
    start: u64,
    attack: u64,
    plateau: u64,
    release: u64,
    cycles: u64,
    rgb: [u8; 3],
}
struct Roll {
    sheet: Arc<Image>,
    background: [u8; 3],
    backdrops: Vec<u16>,
    pixels_per_second: u16,
    start: u64,
    duration: u64,
}
enum Blocking {
    Fade {
        start: u64,
        duration: u64,
        level: u8,
    },
    Credits(Roll),
}
enum Content {
    Text(String),
    Sprite {
        image: Arc<Image>,
        row: u16,
        rows: u16,
    },
}
struct Caption {
    cue: Cue,
    content: Content,
    strip: Option<Arc<Image>>,
    offset: [i32; 2],
    start: u64,
    duration: u64,
}

pub(crate) struct Context<'a> {
    pub tracks: Option<&'a crate::scene::motion::curves::Tracks>,
    pub index: &'a ResourceIndex,
    pub language: &'a str,
    pub now: u64,
    pub names: &'a BTreeMap<i16, String>,
}

#[derive(Default)]
pub(crate) struct Stage {
    epoch: Option<(u64, u64)>,
    blocked: Option<Blocking>,
    pans: BTreeMap<u16, Pan>,
    overlays: BTreeMap<u16, overlay::Overlay>,
    particles: BTreeMap<(u16, i16), Particle>,
    flash: Option<Flash>,
    captions: BTreeMap<(u16, i16), Caption>,
    pub(crate) failures: u64,
}

impl Stage {
    pub(crate) fn idle(&self) -> bool {
        self.blocked.is_none() && self.pans.is_empty() && self.overlays.is_empty()
            && self.particles.is_empty() && self.flash.is_none() && self.captions.is_empty()
    }

    pub(crate) fn blocking(&self) -> bool {
        self.blocked.is_some()
    }
    pub(crate) fn release(&mut self, now: u64, skip: bool) -> bool {
        let now = self.local_time(now);
        let Some(block) = &self.blocked else {
            return true;
        };
        let (start, duration) = match block {
            Blocking::Fade {
                start, duration, ..
            } => (*start, *duration),
            Blocking::Credits(roll) => (roll.start, roll.duration),
        };
        if skip || now.saturating_sub(start) >= duration {
            self.blocked = None;
            return true;
        }
        false
    }

    pub(crate) fn start(
        &mut self,
        program: &Presentation,
        req: &TaskRequest,
        context: Context<'_>,
        expand: impl Fn(&str) -> String,
    ) -> Result<bool, LucaError> {
        let Context {
            tracks,
            index,
            language: lang,
            now,
            names,
        } = context;
        let now = self.local_time(now);
        let b = req.payload();
        let id = req.id;
        let cue = Cue::new(req, now);
        match program {
            Presentation::Overlay { frames } => {
                let Some(frame) = frames.iter().find(|frame| frame.accepts(&b)) else {
                    return Ok(false);
                };
                if frame.planes.is_empty() {
                    self.overlays.remove(&id);
                } else {
                    let overlay = overlay::Overlay::load(cue, frame, index, lang, tracks)?;
                    self.overlays.insert(id, overlay);
                }
            }
            Presentation::AllOut => {
                if !matches!(b.len(), 4 | 5) {
                    return Err(invalid());
                }
                let level = u8::try_from(word(&b, 0)?).map_err(|_| invalid())?;
                let ticks = word(&b, 1)? as u16;
                self.blocked = Some(Blocking::Fade {
                    start: now,
                    level,
                    duration: u64::from(ticks) * 1_000_000 / 60,
                });
            }
            Presentation::Flash => {
                if !matches!(b.len(), 8 | 14 | 16) {
                    return Err(invalid());
                }
                let component = |offset| word(&b, offset).unwrap_or(255).clamp(0, 255) as u8;
                self.flash = Some(Flash {
                    cue,
                    start: now,
                    attack: u64::from(word(&b, 0)? as u16) * 1000,
                    cycles: u64::from(word(&b, 1)? as u16),
                    plateau: u64::from(word(&b, 2)? as u16) * 1000,
                    release: u64::from(word(&b, 3)? as u16) * 1000,
                    rgb: [component(4), component(5), component(6)],
                });
            }
            Presentation::Panorama => {
                let mode = word(&b, 0)?;
                if b.len() == 2 && matches!(mode, 0 | 99) {
                    self.pans.remove(&id);
                    return Ok(true);
                }
                if b.len() != 22 || !matches!(mode, 1 | 2) {
                    return Err(invalid());
                }
                let image = index
                    .image_by_id(word(&b, 1)? as u16)
                    .ok_or(LucaError::NotFound)?;
                let duration = millis(&b, 7)?;
                let scale = f32::from(word(&b, 6)?) / 100.;
                if duration == 0 || scale <= 0. {
                    return Err(invalid());
                }
                self.pans.insert(
                    id,
                    Pan {
                        cue,
                        image,
                        start: now,
                        duration,
                        from: [word(&b, 2)?, word(&b, 4)?],
                        to: [word(&b, 3)?, word(&b, 5)?],
                        scale,
                        alternate: mode == 2,
                    },
                );
            }
            Presentation::Clip {
                words,
                blend,
                repeat,
                selector,
                stop,
                position,
                instance,
                delay,
                duration,
                opacity,
            } => {
                let command = word(&b, selector.unwrap_or(0))?;
                if stop.contains(&command) {
                    self.particles.retain(|&(task, _), _| task != id);
                    return Ok(true);
                }
                let which = if words.len() == 1 {
                    0
                } else {
                    usize::try_from(command).map_err(|_| invalid())?
                };
                let target = *words.get(which).ok_or_else(invalid)?;
                let header = index.animated_header(target).ok_or(LucaError::NotFound)?;
                let size = [
                    u32::from(header.display_width),
                    u32::from(header.display_height),
                ];
                let offset = match position {
                    Some([x, y]) => [i32::from(word(&b, *x)?), i32::from(word(&b, *y)?)],
                    None => [0, 0],
                };
                let lifetime = match duration {
                    Some(i) => match millis(&b, *i)? {
                        0 | 4_294_967_295_000 => None,
                        v => Some(v),
                    },
                    None => None,
                };
                let wait = if let Some(i) = delay {
                    u64::from(word(&b, *i)? as u16) * 1000
                } else {
                    0
                };
                let start = now.saturating_add(wait);
                let key = if let Some(i) = instance {
                    word(&b, *i)?
                } else {
                    0
                };
                let opacity = if let Some(i) = opacity {
                    f32::from(word(&b, *i)?.clamp(0, 255)) / 255.
                } else {
                    1.
                };
                let animation = Animation::from_word_repeated(index, target, start, *repeat)?;
                self.particles.insert(
                    (id, key),
                    Particle {
                        cue,
                        tracks: tracks.cloned(),
                        animation,
                        blend: *blend,
                        size,
                        offset,
                        start,
                        lifetime,
                        opacity,
                    },
                );
            }
            Presentation::Credits {
                word,
                background,
                backdrops,
                pixels_per_second,
            } => {
                let sheet = localized(index, *word, lang)?;
                let height = sheet.width * 9 / 16;
                let duration =
                    u64::from(height + sheet.height) * 1_000_000 / u64::from(*pixels_per_second);
                self.blocked = Some(Blocking::Credits(Roll {
                    sheet,
                    background: *background,
                    backdrops: backdrops.clone(),
                    pixels_per_second: *pixels_per_second,
                    start: now,
                    duration,
                }));
            }

            Presentation::Caption => {
                let slot = word(&b, 0)?;
                if slot < 0 {
                    self.captions.retain(|&(task, _), _| task != id);
                    return Ok(true);
                }
                let x = word(&b, 1)?;
                let y = word(&b, 2)?;
                let (text, tail) = decode_signed_label(&b[6..])?;
                if tail.len() != 6 {
                    return Err(invalid());
                }
                self.captions.insert(
                    (id, slot),
                    Caption {
                        cue,
                        content: Content::Text(expand(&text)),
                        strip: None,
                        offset: [i32::from(x), i32::from(y)],
                        start: now,
                        duration: u64::from(word(tail, 0)? as u16) * 1000,
                    },
                );
            }
            Presentation::CaptionAtlas {
                word: asset,
                rows,
                stages,
            } => {
                let row = word(&b, 0)?;
                if row < 0 {
                    self.captions.retain(|&(task, _), _| task != id);
                    return Ok(true);
                }
                if row as u16 >= *rows {
                    return Err(invalid());
                }
                let image = localized(index, *asset, lang)?;
                let (offset, duration) = if *stages {
                    if b.len() != 8 {
                        return Err(invalid());
                    }
                    if word(&b, 3)? == 2 {
                        self.captions.remove(&(id, row));
                        return Ok(true);
                    }
                    ([0, 0], u64::MAX)
                } else {
                    if b.len() != 16 {
                        return Err(invalid());
                    }
                    (
                        [i32::from(word(&b, 1)?), i32::from(word(&b, 2)?)],
                        u64::from(word(&b, 3)? as u16) * 1000,
                    )
                };
                self.captions.insert(
                    (id, row),
                    Caption {
                        cue,
                        content: Content::Sprite {
                            image,
                            row: row as u16,
                            rows: *rows,
                        },
                        strip: None,
                        offset,
                        start: now,
                        duration,
                    },
                );
            }
            Presentation::Notice { strip, duration_ms } => {
                let (mut text, rest) = decode_signed_label(&b)?;
                let key = word(rest, 0)?;
                let tail = rest.get(4..).ok_or_else(invalid)?;
                if !tail.is_empty() {
                    let (en, r) = decode_signed_label(tail)?;
                    let (zh, r) = decode_signed_label(r)?;
                    if !r.is_empty() {
                        return Err(invalid());
                    }
                    text = match crate::config::language_tag(lang).as_str() {
                        "en" if !en.is_empty() => en,
                        "zc" if !zh.is_empty() => zh,
                        _ => text,
                    };
                }
                if text.is_empty() {
                    let Some(label) = names.get(&key) else {
                        return Ok(false);
                    };
                    text = label.clone();
                }
                self.captions.insert(
                    (id, 0),
                    Caption {
                        cue,
                        content: Content::Text(expand(&text)),
                        strip: Some(localized(index, *strip, lang)?),
                        offset: [0, -312],
                        start: now,
                        duration: u64::from(*duration_ms) * 1000,
                    },
                );
            }
        }
        Ok(true)
    }

    pub(crate) fn draw(
        &mut self,
        canvas: &mut Canvas,
        index: &ResourceIndex,
        font: Option<&FontFace>,
        now: u64,
    ) {
        let now = self.local_time(now);
        let (w, h) = (canvas.width, canvas.height);
        let sx = w as f32 / 1920.;
        let sy = h as f32 / 1080.;
        for pan in self.pans.values() {
            let elapsed = now.saturating_sub(pan.start);
            let mut t = (elapsed % pan.duration) as f32 / pan.duration as f32;
            if pan.alternate && (elapsed / pan.duration) % 2 == 1 {
                t = 1. - t;
            }
            let coord = |k: usize| f32::from(pan.from[k]) * (1. - t) + f32::from(pan.to[k]) * t;
            let img = &pan.image;
            let width = (img.width as f32 * pan.scale * sx).round() as u32;
            let height = (img.height as f32 * pan.scale * sy).round() as u32;
            draw_image(
                canvas,
                img,
                0,
                0,
                img.width,
                img.height,
                (w as i32 - width as i32) / 2 + (coord(0) * sx).round() as i32,
                (h as i32 - height as i32) / 2 + (coord(1) * sy).round() as i32,
                width,
                height,
                1.,
            );
        }
        for overlay in self.overlays.values() {
            overlay.draw(canvas, now);
        }
        self.particles.retain(|_, p| {
            if now < p.start {
                return true;
            }
            if p.lifetime.is_some_and(|duration| now - p.start >= duration) {
                return false;
            }
            match p.animation.sample(now) {
                Ok(Some(img)) => {
                    let width = (p.size[0] as f32 * sx).round() as u32;
                    let height = (p.size[1] as f32 * sy).round() as u32;
                    let channel = |key: &str, initial: f32| {
                        p.tracks
                            .as_ref()
                            .and_then(|t| t.get(key))
                            .map_or(initial, |t| t.at(now - p.start))
                    };
                    let x = p.offset[0] as f32 + channel("dx", 0.);
                    let y = p.offset[1] as f32 + channel("dy", 0.);
                    let opacity = p.opacity * (channel("opacity", 100.) / 100.).clamp(0., 1.);
                    super::draw_image_blended(
                        canvas,
                        &img,
                        [0, 0, img.width, img.height],
                        [
                            (w as i32 - width as i32) / 2 + (x * sx).round() as i32,
                            (h as i32 - height as i32) / 2 + (y * sy).round() as i32,
                        ],
                        [width, height],
                        opacity,
                        p.blend,
                    );
                }
                Ok(None) => {}
                Err(_) => {
                    self.failures += 1;
                    return false;
                }
            }
            !p.animation.finished(now)
        });
        self.captions.retain(|_, caption| {
            let elapsed = now.saturating_sub(caption.start);
            if elapsed >= caption.duration {
                return false;
            }
            let cx = w as i32 / 2 + (caption.offset[0] as f32 * sx).round() as i32;
            let cy = h as i32 / 2 + (caption.offset[1] as f32 * sy).round() as i32;
            if let Some(strip) = &caption.strip {
                let sh = (strip.height as f32 * sy) as u32;
                draw_image(
                    canvas,
                    strip,
                    0,
                    0,
                    strip.width,
                    strip.height,
                    0,
                    cy - sh as i32 / 2,
                    w,
                    sh,
                    1.,
                );
            }
            match &caption.content {
                Content::Sprite { image, row, rows } => {
                    let height = image.height / u32::from(*rows);
                    let out_w = (image.width as f32 * sx).round() as u32;
                    let out_h = (height as f32 * sy).round() as u32;
                    draw_image(
                        canvas,
                        image,
                        0,
                        u32::from(*row) * height,
                        image.width,
                        height,
                        cx - out_w as i32 / 2,
                        cy - out_h as i32 / 2,
                        out_w,
                        out_h,
                        1.,
                    );
                }
                Content::Text(text) => {
                    if let Some(font) = font {
                        let sw = font.text_width(text);
                        let y = cy - font.size() as i32 / 2;
                        font.draw_text(canvas, text, cx - sw / 2 + 2, y + 2, [0, 0, 0], 0.85);
                        font.draw_text(canvas, text, cx - sw / 2, y, [255; 3], 1.);
                    }
                }
            }
            true
        });
        if let Some(flash) = &self.flash {
            let elapsed = now.saturating_sub(flash.start);
            let cycle = flash.attack + flash.plateau + flash.release;
            if cycle == 0 || elapsed >= cycle.saturating_mul(flash.cycles) {
                self.flash = None;
            } else {
                let t = elapsed % cycle;
                let opacity = if t < flash.attack {
                    t as f32 / flash.attack as f32
                } else if t < flash.attack + flash.plateau {
                    1.
                } else {
                    (cycle - t) as f32 / flash.release.max(1) as f32
                };
                let [r, g, b] = flash.rgb;
                canvas.fill_rect(0, 0, w, h, [r, g, b, (opacity * 255.).round() as u8]);
            }
        }
        match &self.blocked {
            Some(Blocking::Fade {
                start,
                duration,
                level,
            }) => {
                let elapsed = now.saturating_sub(*start);
                let alpha = (elapsed as f32 / (*duration).max(1) as f32).clamp(0., 1.);
                canvas.fill_rect(
                    0,
                    0,
                    w,
                    h,
                    [*level, *level, *level, (alpha * 255.).round() as u8],
                );
            }
            Some(Blocking::Credits(r)) => {
                let [red, green, blue] = r.background;
                canvas.fill_rect(0, 0, w, h, [red, green, blue, 255]);
                let elapsed = now.saturating_sub(r.start);
                let slot = elapsed.saturating_mul(r.backdrops.len() as u64) / r.duration.max(1);
                if let Some(bg) = r
                    .backdrops
                    .get(slot as usize)
                    .and_then(|&word| index.image_by_id(word))
                {
                    draw_image(canvas, &bg, 0, 0, bg.width, bg.height, 0, 0, w, h, 1.);
                }
                let sheet = &r.sheet;
                let scale = w as f32 / sheet.width.max(1) as f32;
                let scroll = elapsed as f32 * scale * f32::from(r.pixels_per_second) / 1_000_000.;
                draw_image(
                    canvas,
                    sheet,
                    0,
                    0,
                    sheet.width,
                    sheet.height,
                    0,
                    h as i32 - scroll as i32,
                    w,
                    (sheet.height as f32 * scale).round() as u32,
                    1.,
                );
            }
            None => {}
        }
    }
}
