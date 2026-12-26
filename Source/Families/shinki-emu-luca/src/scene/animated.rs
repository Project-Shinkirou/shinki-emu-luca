//! MVT textures referenced by the normal IMAGELOAD/IMAGEUPDATE word domain.
//! Clock selection lives here, independently of full-screen MOVIE commands.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::cz::Image;
use crate::error::LucaError;
use crate::mvt::{MvtDecoder, MvtFrame, MvtHeader, MvtLoop, MvtNext};
use crate::profile::ResourceIndex;
use crate::scene::{Scene, TextureSource};

pub(crate) struct Animation {
    decoder: MvtDecoder,
    start_us: u64,
    offset_us: u64,
    next: Option<MvtFrame>,
    current: Option<Arc<Image>>,
    cycle: u32,
    cycle_offset: u64,
    cycle_end: u64,
}

impl Animation {
    pub(crate) fn from_word(index: &ResourceIndex, word: u16, now: u64) -> Result<Self, LucaError> {
        Self::from_word_repeated(index, word, now, false)
    }

    pub(crate) fn from_word_repeated(
        index: &ResourceIndex,
        word: u16,
        now: u64,
        repeat: bool,
    ) -> Result<Self, LucaError> {
        let header = index.animated_header(word).ok_or(LucaError::NotFound)?;
        Self::open_with_policy(&index.animated_bytes(word)?, header, now, repeat)
    }

    pub(crate) fn sample(&mut self, now: u64) -> Result<Option<Arc<Image>>, LucaError> {
        self.poll(now)?;
        Ok(self.current.clone())
    }

    pub(crate) fn finished(&self, now: u64) -> bool {
        self.decoder.finished() && self.next.is_none() && self.elapsed(now) >= self.cycle_end
    }
    fn elapsed(&self, now: u64) -> u64 {
        now.saturating_sub(self.start_us)
            .saturating_add(self.offset_us)
    }

    fn open(bytes: &[u8], header: MvtHeader, now: u64) -> Result<Self, LucaError> {
        Self::open_with_policy(bytes, header, now, false)
    }

    fn open_with_policy(
        bytes: &[u8],
        header: MvtHeader,
        now: u64,
        repeat: bool,
    ) -> Result<Self, LucaError> {
        let looping = if repeat || header.flags[0] == 0 {
            MvtLoop::Forever
        } else {
            MvtLoop::Once
        };
        Ok(Self {
            decoder: MvtDecoder::open(bytes, looping)?,
            start_us: now,
            offset_us: 0,
            current: None,
            next: None,
            cycle: 0,
            cycle_offset: 0,
            cycle_end: 0,
        })
    }

    fn poll(&mut self, now: u64) -> Result<bool, LucaError> {
        let elapsed = self.elapsed(now);
        // Catch up without spinning on a pending worker or stalling input
        // after a long focus change. Only unpack the last eligible frame.
        let mut latest = None;
        for _ in 0..8 {
            if self.next.is_none() {
                let MvtNext::Frame(mut frame) = self.decoder.try_next()? else {
                    break;
                };
                let cycle = self.decoder.loops_completed();
                if self.cycle != cycle {
                    self.cycle = cycle;
                    let period = self.cycle_end.saturating_sub(self.cycle_offset);
                    // Once the decoded duration is known, seek across full
                    // cycles by time without queueing redundant frames.
                    self.cycle_offset = match elapsed.checked_div(period) {
                        Some(turns) => self.cycle_end.max(turns.saturating_mul(period)),
                        None => self.cycle_end,
                    };
                }
                frame.pts_us = self.cycle_offset.saturating_add(frame.pts_us);
                self.cycle_end = frame.pts_us.saturating_add(frame.duration_us.max(1));
                self.next = Some(frame);
            }
            if self
                .next
                .as_ref()
                .is_some_and(|frame| frame.pts_us > elapsed)
            {
                break;
            }
            latest = self.next.take();
        }
        if let Some(frame) = latest {
            self.current = Some(unpack(frame.image, self.decoder.header().flags[1])?);
            return Ok(true);
        }
        Ok(false)
    }
}

/// Packed-alpha streams put a greyscale mask in the first half of the
/// decoded frame and the RGB plane in the other half. Separate the planes
/// before scaling to the logical extent in the MVT header.
fn unpack(frame: Arc<Image>, packing: u8) -> Result<Arc<Image>, LucaError> {
    let (w, h) = (frame.width as usize, frame.height as usize);
    let (width, height, offset) = match packing {
        0 => return Ok(frame),
        1 if w.is_multiple_of(2) => (w / 2, h, w / 2),
        2 if h.is_multiple_of(2) => (w, h / 2, w * (h / 2)),
        _ => return Err(LucaError::Unsupported("unknown MVT alpha layout".into())),
    };
    if width == 0
        || height == 0
        || w.checked_mul(h).and_then(|n| n.checked_mul(4)) != Some(frame.pixels.len())
    {
        return Err(LucaError::Invalid("invalid MVT frame extent".into()));
    }
    let mut pixels = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        let mask = &frame.pixels[y * w * 4..][..width * 4];
        let rgb = &frame.pixels[(y * w + offset) * 4..][..width * 4];
        for (alpha, color) in mask.as_chunks::<4>().0.iter().zip(rgb.as_chunks::<4>().0) {
            pixels.extend_from_slice(&[color[0], color[1], color[2], alpha[0]]);
        }
    }
    Ok(Arc::new(Image {
        width: width as u32,
        height: height as u32,
        pixels,
        anchor: frame.anchor,
        canvas: frame.canvas,
    }))
}

#[derive(Default)]
pub(crate) struct AnimatedLayers {
    resume: BTreeMap<u16, u64>,
    // Retain a failed slot until the layer leaves the scene. A corrupt
    // stream must not be reopened or logged on every frame.
    active: BTreeMap<u16, Option<Animation>>,
    pub(crate) presented: u64,
    pub(crate) failed: u64,
}

impl AnimatedLayers {
    pub(crate) fn positions(&self, now: u64) -> BTreeMap<u16, u64> {
        self.active
            .iter()
            .filter_map(|(&id, clip)| {
                let player = clip.as_ref()?;
                Some((id, player.elapsed(now).saturating_sub(player.cycle_offset)))
            })
            .collect()
    }
    pub(crate) fn resume(positions: BTreeMap<u16, u64>) -> Self {
        Self {
            resume: positions,
            ..Default::default()
        }
    }
    pub(crate) fn update(&mut self, scene: &Scene, index: &ResourceIndex, now: u64) {
        let mut visible = BTreeSet::new();
        for request in scene.texture_requests() {
            let word = request.image;
            let Some(header) = index.animated_header(word) else {
                continue;
            };
            visible.insert(word);
            if self.active.contains_key(&word) {
                continue;
            }
            let mut stream = index
                .animated_bytes(word)
                .and_then(|bytes| Animation::open(&bytes, header, now));
            if let Ok(animation) = stream.as_mut() {
                animation.offset_us = self.resume.remove(&word).unwrap_or_default();
            }
            if stream.is_err() {
                self.failed = self.failed.saturating_add(1);
            }
            self.active.insert(word, stream.ok());
        }
        self.resume.clear();
        self.active.retain(|word, _| visible.contains(word));
        for slot in self.active.values_mut() {
            let Some(animation) = slot else { continue };
            match animation.poll(now) {
                Ok(true) => self.presented = self.presented.saturating_add(1),
                Ok(false) => {}
                Err(_) => {
                    *slot = None;
                    self.failed = self.failed.saturating_add(1);
                }
            }
        }
    }
}

impl TextureSource for AnimatedLayers {
    fn resolve(&self, image: u16) -> Option<Arc<Image>> {
        self.active.get(&image)?.as_ref()?.current.clone()
    }

    fn display_extent(&self, image: u16) -> Option<[u32; 2]> {
        let header = self.active.get(&image)?.as_ref()?.decoder.header();
        (header.display_width > 0 && header.display_height > 0).then_some([
            u32::from(header.display_width),
            u32::from(header.display_height),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(width: u32, height: u32) -> Arc<Image> {
        Arc::new(Image {
            width,
            height,
            anchor: [0, 0],
            canvas: None,
            pixels: vec![
                0, 0, 0, 255, 129, 129, 129, 255, 43, 88, 12, 255, 91, 100, 231, 255,
            ],
        })
    }

    #[test]
    fn packed_alpha_uses_the_mask_plane_before_display_scaling() {
        let expected = [43, 88, 12, 0, 91, 100, 231, 129];
        for (image, mode) in [(sample(4, 1), 1), (sample(2, 2), 2)] {
            let out = unpack(image, mode).unwrap();
            assert_eq!((out.width, out.height), (2, 1));
            assert_eq!(out.pixels, expected);
        }
        let plain = sample(1, 4);
        assert!(Arc::ptr_eq(&plain, &unpack(plain.clone(), 0).unwrap()));
        assert!(unpack(plain.clone(), 1).is_err());
        assert!(unpack(plain, 3).is_err());
    }
}
