//! Script-owned layers and subtitle spans share the regular renderer and
//! the log's localized text. Neither path synthesizes a task result.
use crate::profile_model::presentation::Display;
use crate::scene::{Canvas, Layer, LayerId};
use crate::text::{layout, render::FontFace};
use crate::vm::exec::Vm;

#[derive(Default)]
pub(crate) struct Subtitles {
    active: Option<(i32, u16)>,
    layout: Option<layout::Layout>,
    text: Option<String>,
}

impl Subtitles {
    pub(crate) fn show(&mut self, text: &str, font: Option<&FontFace>, width: u32) -> bool {
        if self.active.is_none() {
            return false;
        }
        let Some(font) = font else {
            return false;
        };
        self.text = Some(text.to_owned());
        let content = layout::parse(text);
        self.layout = Some(font.wrap(
            &content,
            (width.saturating_mul(9) / 10).min(u32::from(u16::MAX)) as u16,
        ));
        true
    }
    pub(crate) fn draw(&self, canvas: &mut Canvas, font: Option<&FontFace>) {
        let (Some((_, baseline)), Some(text), Some(font)) = (self.active, &self.layout, font)
        else {
            return;
        };
        let w = text.lines.iter().map(|line| line.width).max().unwrap_or(0);
        let x = (canvas.width as i32 - i32::from(w)) / 2;
        let y = (canvas.height.saturating_mul(u32::from(baseline)) / 1000)
            .saturating_sub(text.height() / 2) as i32;
        font.draw_layout_with_color(canvas, text, x + 2, y + 2, usize::MAX, 0.9, [0; 3]);
        font.draw_layout(canvas, text, x, y, usize::MAX, 1.);
    }
    fn change(&mut self, key: i32, baseline: u16, start: bool, stop: bool) -> bool {
        if start {
            self.active = Some((key, baseline));
        } else if stop && self.active.is_some_and(|(n, _)| n == key) {
            self.active = None;
        } else {
            return false;
        }
        self.layout = None;
        self.text = None;
        true
    }

    pub(crate) fn snapshot(&self) -> Option<(i32, u16, Option<String>)> {
        self.active
            .map(|(key, base)| (key, base, self.text.clone()))
    }
    pub(crate) fn restore(
        &mut self,
        stamp: Option<(i32, u16, Option<String>)>,
        font: Option<&FontFace>,
        width: u32,
    ) {
        *self = Self::default();
        if let Some((key, base, text)) = stamp {
            self.active = Some((key, base));
            if let Some(s) = text {
                self.show(&s, font, width);
            }
        }
    }

    pub(crate) fn dispatch(&mut self, program: &Display, payload: &[u8], vm: &mut Vm) -> bool {
        match program {
            Display::PartSequence {
                layer,
                source,
                frames,
                hz,
            } => {
                let id = LayerId::new(*layer);
                match payload {
                    [0, 0] => {
                        vm.scene_mut().cycles.stop_part(id, *source);
                        true
                    }
                    [1, 0]
                        if vm.scene().layer(id).is_some_and(|v| {
                            v.image == Some(*source) || v.sub_images.contains(source)
                        }) =>
                    {
                        vm.scene_mut().cycles.replace_part(id, *source, frames, *hz)
                    }
                    _ => false,
                }
            }
            Display::BackgroundTracking { group } => {
                let [slot, auto @ 0..=1] = payload else {
                    return false;
                };
                vm.scene_mut().track_background(*group, *slot, *auto != 0);
                true
            }
            Display::Emitter { model } => {
                let Some(id) = vm.pending_task().map(|r| r.id) else {
                    return false;
                };
                vm.scene_mut().ambient.emitter(id, model, payload)
            }
            Display::Camera { model } => {
                let Some(id) = vm.pending_task().map(|r| r.id) else {
                    return false;
                };
                vm.scene_mut().ambient.camera(id, *model, payload)
            }
            Display::LayerSequence { word, group, blend } => {
                let [a, b, 0xff, 0xff] = payload else {
                    return false;
                };
                let id = LayerId::from_bytes(*a, *b);
                let Some(&strip) = vm.state().tables.strips.get(word) else {
                    return false;
                };
                let scene = vm.scene_mut();
                let mut layer = Layer::new(id);
                layer.image = Some(*word);
                layer.image_default_word = Some(*word);
                layer.image_tag = Some(*group);
                layer.blend_flags = blend << 5;
                scene.stop_motion(id);
                scene.insert(layer);
                scene.cycles.start(id, strip);
                true
            }
            Display::Subtitle {
                plane,
                starts,
                stops,
                baseline,
            } => {
                let (d, tail) = payload.as_chunks::<4>();
                let [a, b, c] = d else {
                    return false;
                };
                if !tail.is_empty() || i32::from_le_bytes(*a) != *plane {
                    return false;
                }
                let key = i32::from_le_bytes(*b);
                let op = i32::from_le_bytes(*c);
                self.change(key, *baseline, starts.contains(&op), stops.contains(&op))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn an_unrelated_stop_does_not_erase_an_active_subtitle() {
        let mut subtitles = Subtitles::default();
        assert!(subtitles.change(3, 840, true, false));
        assert!(!subtitles.change(2, 0, false, true));
        assert_eq!(subtitles.active, Some((3, 840)));
        assert!(subtitles.change(3, 0, false, true));
        assert_eq!(subtitles.active, None);
    }
}
