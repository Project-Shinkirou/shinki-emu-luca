//! Message window frame discovery, geometry and drawing.
//!
//! The frame comes from the running game's own resource entries. Frames named
//! with the engine's message-window token carry either one base background or
//! a family of mask variants whose raised top tab width selects the variant
//! that fits the current speaker label. Text placement, padding, opacity,
//! tint and colours are configuration values, while the frame image decides
//! its own scale and bottom-aligned placement.

use std::sync::Arc;

use crate::config::{GlobalConfig, UiLayout};
use crate::cz::Image;
use crate::exe::EngineProfile;
use crate::profile::ResourceIndex;
use crate::scene::canvas::Canvas;

/// Engine resource token for message-window frames.
pub const WINDOW_TOKEN: &str = "mwin";
/// Host ticks per advance-cursor animation frame.
pub const CURSOR_TICKS_PER_FRAME: u64 = 4;
/// Text colour used on dark window backgrounds when none is configured.
pub const LIGHT_TEXT_COLOR: [u8; 3] = [248, 248, 252];
/// Text colour used on bright window backgrounds when none is configured.
pub const DARK_TEXT_COLOR: [u8; 3] = [24, 28, 40];

/// Source-pixel rectangle on the base canvas.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl WindowRect {
    pub fn right(self) -> i32 {
        self.x.saturating_add(self.width.min(i32::MAX as u32) as i32)
    }

    pub fn bottom(self) -> i32 {
        self.y.saturating_add(self.height.min(i32::MAX as u32) as i32)
    }
}

/// Engine message window updates a fixed set of layered image elements.
pub const MESSAGE_ELEMENT_SLOTS: usize = 10;

/// Fade state of one message-window element.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MessageElementState {
    pub state: u8,
    pub progress: u32,
    pub duration: u32,
    pub alpha_max: u8,
    pub visible: bool,
    pub aux: u32,
}

impl Default for MessageElementState {
    fn default() -> Self {
        Self {
            state: 0,
            progress: 0,
            duration: 0,
            alpha_max: 255,
            visible: true,
            aux: 0,
        }
    }
}

/// Resolve one element's alpha byte from its state and progress curve.
pub fn element_alpha(base_alpha: u8, element: &MessageElementState) -> u8 {
    if !element.visible || (element.state == 1 && element.aux != 0) {
        return 0;
    }
    let max = base_alpha.min(element.alpha_max);
    let base = u16::from(max);
    let value = match element.state {
        0 => 0,
        1 => {
            if element.duration == 0 {
                base
            } else {
                base.saturating_mul(u16::try_from(element.progress).unwrap_or(u16::MAX))
                    / u16::try_from(element.duration).unwrap_or(u16::MAX)
            }
        }
        2 => base,
        3 => {
            if element.duration == 0 {
                base
            } else {
                let faded = base.saturating_mul(u16::try_from(element.progress).unwrap_or(u16::MAX))
                    / u16::try_from(element.duration).unwrap_or(u16::MAX);
                base.saturating_sub(faded)
            }
        }
        _ => 0,
    };
    value.min(255) as u8
}

/// Apply the original message-window fade curve to a linear alpha byte.
///
/// The reference update uses `x = (255-A)*pi/510`, `s = sin(x)`, then
/// `A' = (1 - sin(|s|*pi/2))*255`, so 0 and 255 remain fixed and the ramp is
/// ease-in instead of linear.
pub fn window_fade_curve(alpha: u8) -> u8 {
    use std::f64::consts::PI;
    let linear = f64::from(alpha).clamp(0.0, 255.0);
    let s = ((255.0 - linear) * PI / 510.0).sin().abs();
    let u = (s * PI * 0.5).sin().abs();
    ((1.0 - u) * 255.0) as u8
}

/// Resolve the full ten-element alpha table for one window update.
pub fn element_alphas(
    base_alpha: u8,
    elements: &[MessageElementState; MESSAGE_ELEMENT_SLOTS],
) -> [u8; MESSAGE_ELEMENT_SLOTS] {
    std::array::from_fn(|index| element_alpha(base_alpha, &elements[index]))
}

/// Alpha-derived shape facts of one window frame image.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameShape {
    /// Bounding box of non-transparent pixels in source coordinates.
    pub bbox: WindowRect,
    /// Top edge of the main window body in source coordinates.
    pub main_top: i32,
    /// Width of the raised speaker tab along the left edge, in source pixels.
    pub tab_width: u32,
    /// Alpha-weighted mean luminance in `0..=1`.
    pub luminance: f32,
}

impl FrameShape {
    pub fn analyze(image: &Image) -> Self {
        let width = image.width as usize;
        let height = image.height as usize;
        if width == 0
            || height == 0
            || image.pixels.len() < width.saturating_mul(height).saturating_mul(4)
        {
            return Self::default();
        }
        let mut min_x = usize::MAX;
        let mut min_y = usize::MAX;
        let mut max_x = 0usize;
        let mut max_y = 0usize;
        let mut top_by_column = vec![None::<usize>; width];
        let mut alpha_sum = 0.0f64;
        let mut color_sum = [0.0f64; 3];
        let mut visible = false;
        for y in 0..height {
            for x in 0..width {
                let at = (y * width + x) * 4;
                let alpha = image.pixels[at + 3];
                if alpha == 0 {
                    continue;
                }
                visible = true;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
                if let Some(top) = top_by_column.get_mut(x)
                    && top.is_none()
                {
                    *top = Some(y);
                }
                let weight = f64::from(alpha);
                alpha_sum += weight;
                for channel in 0..3 {
                    color_sum[channel] += f64::from(image.pixels[at + channel]) * weight;
                }
            }
        }
        if !visible || alpha_sum <= 0.0 {
            return Self::default();
        }
        let bbox = WindowRect {
            x: i32::try_from(min_x).unwrap_or(i32::MAX),
            y: i32::try_from(min_y).unwrap_or(i32::MAX),
            width: u32::try_from(max_x - min_x + 1).unwrap_or(u32::MAX),
            height: u32::try_from(max_y - min_y + 1).unwrap_or(u32::MAX),
        };
        let right_start = min_x + (max_x - min_x).div_ceil(2);
        let mut right_tops: Vec<usize> = (right_start..=max_x)
            .filter_map(|x| top_by_column[x])
            .collect();
        right_tops.sort_unstable();
        let main_top = right_tops
            .get(right_tops.len() / 2)
            .copied()
            .unwrap_or(min_y) as i32;
        const TAB_RISE: i32 = 4;
        let mut tab_width = 0u32;
        for &top_opt in &top_by_column[min_x..=max_x] {
            let Some(top) = top_opt else {
                break;
            };
            if (top as i32) <= main_top - TAB_RISE {
                tab_width = tab_width.saturating_add(1);
            } else {
                break;
            }
        }
        let luminance = ((color_sum[0] + color_sum[1] + color_sum[2])
            / (3.0 * 255.0 * alpha_sum)) as f32;
        Self {
            bbox,
            main_top,
            tab_width,
            luminance: luminance.clamp(0.0, 1.0),
        }
    }
}

/// One discovered message-window frame image.
#[derive(Clone)]
pub struct WindowFrame {
    pub name: String,
    pub word: Option<u16>,
    pub image: Arc<Image>,
    pub shape: FrameShape,
    pub variant_index: Option<usize>,
}

/// Discovered advance-cursor sprite strip.
#[derive(Clone)]
pub struct CursorSprite {
    pub name: String,
    pub image: Arc<Image>,
    pub frame_width: u32,
    pub frame_height: u32,
    pub frames: u32,
    pub frame_interval_ms: u32,
}

/// Discovered speaker/voice icon strip.
#[derive(Clone)]
pub struct VoiceIcon {
    pub name: String,
    pub image: Arc<Image>,
    pub frame_width: u32,
    pub frame_height: u32,
    pub frames: u32,
}

/// Diagnostics of message-window asset discovery.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MessageWindowDiagnostics {
    pub frames: usize,
    pub variants: usize,
    pub masked: bool,
    pub texture: bool,
    pub cursor_frames: u32,
    pub voice_frames: u32,
    pub missing_frame: bool,
    pub fallback_geometry: bool,
    pub profile_templates: usize,
}

/// Discovered message-window assets and their selection rules.
#[derive(Clone, Default)]
pub struct MessageWindowPlan {
    frames: Vec<WindowFrame>,
    texture: Option<Arc<Image>>,
    cursor: Option<CursorSprite>,
    voice: Option<VoiceIcon>,
    masked: bool,
    pair_frames: bool,
    pub diagnostics: MessageWindowDiagnostics,
}

impl MessageWindowPlan {
    pub fn empty() -> Self {
        Self {
            diagnostics: MessageWindowDiagnostics {
                missing_frame: true,
                fallback_geometry: true,
                ..MessageWindowDiagnostics::default()
            },
            ..Self::default()
        }
    }

    pub fn frames(&self) -> &[WindowFrame] {
        &self.frames
    }

    pub fn cursor(&self) -> Option<&CursorSprite> {
        self.cursor.as_ref()
    }

    pub fn voice(&self) -> Option<&VoiceIcon> {
        self.voice.as_ref()
    }

    pub fn texture(&self) -> Option<&Arc<Image>> {
        self.texture.as_ref()
    }

    pub fn is_masked(&self) -> bool {
        self.masked
    }

    /// Layout the window for one message. `speaker_width` is measured in base
    /// pixels; `forced_variant` comes from `MESSAGE_AR_SET` when present.
    pub fn layout(
        &self,
        config: &GlobalConfig,
        speaker_width: u32,
        forced_variant: Option<usize>,
    ) -> MessageWindowLayout {
        let base_width = config.screen.base_width.max(1);
        let base_height = config.screen.base_height.max(1);
        let layout = &config.layout;
        let frame_index = self.select_frame(config, speaker_width, forced_variant);
        let frame = frame_index.and_then(|index| self.frames.get(index));
        let (scale, image_rect, visible_rect, luminance) = match frame {
            Some(frame) => {
                let image = &frame.image;
                let (dest_x, dest_y, dest_width, dest_height, scale_x, scale_y) =
                    if let Some(rect) = layout.message_frame {
                        let dest_x = (base_width as f32 * rect[0]).round() as i32;
                        let dest_y = (base_height as f32 * rect[1]).round() as i32;
                        let dest_width = (base_width as f32 * rect[2]).round().max(1.0) as u32;
                        let dest_height = (base_height as f32 * rect[3]).round().max(1.0) as u32;
                        (
                            dest_x,
                            dest_y,
                            dest_width,
                            dest_height,
                            dest_width as f32 / image.width.max(1) as f32,
                            dest_height as f32 / image.height.max(1) as f32,
                        )
                    } else {
                        let width_scale = base_width as f32 / image.width.max(1) as f32;
                        let height_scale = base_height as f32 / image.height.max(1) as f32;
                        let scale = width_scale.min(height_scale).max(0.0001);
                        let dest_width = (image.width as f32 * scale).round().max(1.0) as u32;
                        let dest_height = (image.height as f32 * scale).round().max(1.0) as u32;
                        let dest_x = (base_width.saturating_sub(dest_width) / 2) as i32;
                        let dest_y = (base_height.saturating_sub(dest_height)) as i32;
                        (dest_x, dest_y, dest_width, dest_height, scale, scale)
                    };
                let bbox = frame.shape.bbox;
                let visible = WindowRect {
                    x: dest_x + (bbox.x as f32 * scale_x).round() as i32,
                    y: dest_y + (bbox.y as f32 * scale_y).round() as i32,
                    width: (bbox.width as f32 * scale_x).round().max(1.0) as u32,
                    height: (bbox.height as f32 * scale_y).round().max(1.0) as u32,
                };
                (
                    scale_y,
                    WindowRect {
                        x: dest_x,
                        y: dest_y,
                        width: dest_width,
                        height: dest_height,
                    },
                    visible,
                    frame.shape.luminance,
                )
            }
            None => {
                let top = layout.message_band_top(base_height).max(0);
                let height = base_height.saturating_sub(top as u32).max(1);
                let rect = WindowRect {
                    x: 0,
                    y: top,
                    width: base_width,
                    height,
                };
                (base_width as f32 / 1920.0, rect, rect, 0.0)
            }
        };
        let text_x = layout.message_text_left(base_width);
        let text_y = if self.pair_frames {
            visible_rect.y.saturating_add(
                (visible_rect.height as f32 * layout.message_text_top)
                    .round()
                    .max(0.0) as i32,
            )
        } else {
            let raw_top = (base_height as f32 * layout.message_text_top).round() as i32;
            image_rect.y.saturating_add(raw_top)
        };
        let right_panel = layout.message_right_panel(base_width).max(0);
        let configured_width = (base_width as i32)
            .saturating_sub(text_x)
            .saturating_sub(right_panel)
            .max(1);
        let visible_space = if frame.is_some() {
            visible_rect
                .right()
                .saturating_sub(text_x)
                .saturating_sub(1)
                .max(1)
        } else {
            configured_width
        };
        let text_width = u16::try_from(configured_width.min(visible_space)).unwrap_or(u16::MAX);
        let text_height = visible_rect
            .bottom()
            .saturating_sub(text_y)
            .max(1) as u32;
        let speaker_x = layout.message_speaker_left(base_width);
        let speaker_y = if self.pair_frames {
            visible_rect.y.saturating_add(
                (visible_rect.height as f32 * layout.message_speaker_top)
                    .round()
                    .max(0.0) as i32,
            )
        } else {
            image_rect
                .y
                .saturating_add(layout.message_speaker_top(base_height))
        };
        let tint = config.message.window_tint.unwrap_or([255, 255, 255]);
        let text_color = config.message.text_color.unwrap_or({
            if luminance > 0.55 {
                DARK_TEXT_COLOR
            } else {
                LIGHT_TEXT_COLOR
            }
        });
        let speaker_color = config.message.speaker_color.unwrap_or(text_color);
        let (cursor_scale, cursor_x, cursor_y) = if let Some(indicator) = config.message.indicator {
            let x = (base_width as f32 * indicator.x).round() as i32;
            let y = (base_height as f32 * indicator.y).round() as i32;
            let width = (base_width as f32 * indicator.width).round().max(1.0);
            let cursor_scale = self.cursor.as_ref().map_or(scale, |cursor| {
                width / cursor.frame_width.max(1) as f32
            });
            (cursor_scale, x, y)
        } else {
            let cursor_size = self.cursor.as_ref().map(|cursor| {
                (
                    (cursor.frame_width as f32 * scale).round().max(1.0) as i32,
                    (cursor.frame_height as f32 * scale).round().max(1.0) as i32,
                )
            });
            let (cursor_x, cursor_y) = match cursor_size {
                Some((width, height)) => (
                    visible_rect
                        .right()
                        .saturating_sub(width)
                        .saturating_sub(layout.indicator_right_margin(base_width)),
                    visible_rect
                        .bottom()
                        .saturating_sub(height)
                        .saturating_sub(layout.indicator_bottom_margin(base_height)),
                ),
                None => (visible_rect.right(), visible_rect.bottom()),
            };
            (scale, cursor_x, cursor_y)
        };
        let voice_size = self.voice.as_ref().map(|voice| {
            (
                (voice.frame_width as f32 * scale).round().max(1.0) as i32,
                (voice.frame_height as f32 * scale).round().max(1.0) as i32,
            )
        });
        let (voice_x, voice_y) = match voice_size {
            Some((width, _height)) => (
                visible_rect
                    .right()
                    .saturating_sub(width)
                    .saturating_sub(layout.indicator_right_margin(base_width)),
                visible_rect
                    .y
                    .saturating_add(layout.indicator_bottom_margin(base_height)),
            ),
            None => (visible_rect.right(), visible_rect.y),
        };
        MessageWindowLayout {
            frame_index,
            frame_name: frame.map(|frame| frame.name.clone()),
            image_rect,
            visible_rect,
            text_rect: WindowRect {
                x: text_x,
                y: text_y,
                width: u32::from(text_width),
                height: text_height,
            },
            text_x,
            text_y,
            text_width,
            speaker_x,
            speaker_y,
            cursor_x,
            cursor_y,
            cursor_scale,
            voice_x,
            voice_y,
            scale,
            luminance,
            tint,
            alpha: config.message.window_alpha.clamp(0.0, 1.0),
            cursor_alpha: config.message.cursor_alpha.clamp(0.0, 1.0),
            text_color,
            speaker_color,
        }
    }

    /// Selected frame index for a speaker width and optional forced variant.
    pub fn select_frame(
        &self,
        config: &GlobalConfig,
        speaker_width: u32,
        forced_variant: Option<usize>,
    ) -> Option<usize> {
        if self.frames.is_empty() {
            return None;
        }
        if let Some(index) = forced_variant
            && index < self.frames.len()
        {
            return Some(index);
        }
        if self.frames.len() == 1 || !self.masked {
            if self.pair_frames && self.frames.len() == 2 {
                let first = &self.frames[0].shape.bbox;
                let second = &self.frames[1].shape.bbox;
                let extended = if second.height > first.height
                    || (second.height == first.height && second.y < first.y)
                {
                    1
                } else {
                    0
                };
                return Some(if speaker_width == 0 {
                    1 - extended
                } else {
                    extended
                });
            }
            return Some(0);
        }
        let base_width = config.screen.base_width.max(1);
        let padding = config.layout.message_tab_padding(base_width).max(0);
        if speaker_width == 0 {
            return self
                .frames
                .iter()
                .enumerate()
                .min_by_key(|(_, frame)| (frame.shape.tab_width, frame.shape.tab_width))
                .map(|(index, _)| index);
        }
        let desired_base = speaker_width.saturating_add(padding as u32);
        let mut best: Option<(usize, u32)> = None;
        let mut largest: Option<(usize, u32)> = None;
        for (index, frame) in self.frames.iter().enumerate() {
            let scale = base_width as f32 / frame.image.width.max(1) as f32;
            let desired_source = (desired_base as f32 / scale.max(0.0001)).ceil() as u32;
            let tab = frame.shape.tab_width;
            if tab >= desired_source
                && best.is_none_or(|(_, current)| tab < current)
            {
                best = Some((index, tab));
            }
            if largest.is_none_or(|(_, current)| tab > current) {
                largest = Some((index, tab));
            }
        }
        best.or(largest).map(|(index, _)| index)
    }

    /// True when the message window can draw a frame image.
    pub fn has_frame(&self) -> bool {
        !self.frames.is_empty()
    }

    pub fn draw_window(
        &self,
        canvas: &mut Canvas,
        layout: &MessageWindowLayout,
        fade_alpha: f32,
    ) {
        let Some(index) = layout.frame_index else {
            return;
        };
        let Some(frame) = self.frames.get(index) else {
            return;
        };
        let alpha = (layout.alpha * fade_alpha).clamp(0.0, 1.0);
        if alpha <= 0.0 {
            return;
        }
        let image = &frame.image;
        let width = image.width as usize;
        let height = image.height as usize;
        if width == 0 || height == 0 || image.pixels.len() < width * height * 4 {
            return;
        }
        let dest = layout.image_rect;
        if dest.width == 0 || dest.height == 0 {
            return;
        }
        let scale_x = image.width as f32 / dest.width as f32;
        let scale_y = image.height as f32 / dest.height as f32;
        if image.width == dest.width && image.height == dest.height {
            // Most frames use their native extent. Avoid bilinear sampling
            // four identical texels for every pixel of the dialogue window.
            let tint = layout.tint;
            let opacity = (alpha * 255.0).round() as u32;
            for (y, row) in image.pixels.chunks_exact(width * 4).enumerate() {
                let ty = dest.y.saturating_add(y as i32);
                if ty < 0 || ty as u32 >= canvas.height { continue; }
                for (x, px) in row.as_chunks::<4>().0.iter().enumerate() {
                    if px[3] == 0 { continue; }
                    let color = |c: usize| ((u32::from(px[c]) * u32::from(tint[c]) + 127) / 255) as u8;
                    let a = ((u32::from(px[3]) * opacity + 127) / 255) as u8;
                    canvas.blend_pixel(dest.x.saturating_add(x as i32), ty, [color(0),color(1),color(2),a]);
                }
            }
            return;
        }
        for row in 0..dest.height {
            let fy = (row as f32 * scale_y).clamp(0.0, (height - 1) as f32);
            let y0 = fy.floor() as usize;
            let y1 = (y0 + 1).min(height - 1);
            let wy = fy - y0 as f32;
            let ty = dest.y.saturating_add(row as i32);
            for column in 0..dest.width {
                let fx = (column as f32 * scale_x).clamp(0.0, (width - 1) as f32);
                let x0 = fx.floor() as usize;
                let x1 = (x0 + 1).min(width - 1);
                let wx = fx - x0 as f32;
                let at00 = (y0 * width + x0) * 4;
                let at10 = (y0 * width + x1) * 4;
                let at01 = (y1 * width + x0) * 4;
                let at11 = (y1 * width + x1) * 4;
                let mut sample = [0.0f32; 4];
                for channel in 0..4 {
                    let top = f32::from(image.pixels[at00 + channel]) * (1.0 - wx)
                        + f32::from(image.pixels[at10 + channel]) * wx;
                    let bottom = f32::from(image.pixels[at01 + channel]) * (1.0 - wx)
                        + f32::from(image.pixels[at11 + channel]) * wx;
                    sample[channel] = top * (1.0 - wy) + bottom * wy;
                }
                let mut color = [sample[0], sample[1], sample[2]];
                let pixel_alpha = sample[3] / 255.0;
                for (channel, tint) in layout.tint.iter().enumerate() {
                    color[channel] *= f32::from(*tint) / 255.0;
                }
                let scaled = (pixel_alpha * alpha * 255.0).round().clamp(0.0, 255.0) as u8;
                if scaled == 0 {
                    continue;
                }
                let tx = dest.x.saturating_add(column as i32);
                canvas.blend_pixel(
                    tx,
                    ty,
                    [
                        color[0].round().clamp(0.0, 255.0) as u8,
                        color[1].round().clamp(0.0, 255.0) as u8,
                        color[2].round().clamp(0.0, 255.0) as u8,
                        scaled,
                    ],
                );
            }
        }
    }

    pub fn draw_cursor(
        &self,
        canvas: &mut Canvas,
        layout: &MessageWindowLayout,
        fade_alpha: f32,
        now_micros: u64,
    ) {
        let Some(cursor) = &self.cursor else {
            return;
        };
        let alpha = (layout.cursor_alpha * fade_alpha).clamp(0.0, 1.0);
        if alpha <= 0.0 {
            return;
        }
        let frame = if cursor.frames > 1 {
            let period = if cursor.frame_interval_ms > 0 {
                u64::from(cursor.frame_interval_ms).saturating_mul(1_000)
            } else {
                crate::scene::capture::frame_micros(CURSOR_TICKS_PER_FRAME)
            };
            now_micros
                .checked_div(period)
                .map_or(0, |ticks| (ticks % u64::from(cursor.frames)) as u32)
        } else {
            0
        };
        draw_sprite_frame(
            canvas,
            &cursor.image,
            frame,
            cursor.frame_width,
            cursor.frame_height,
            layout.cursor_x,
            layout.cursor_y,
            layout.cursor_scale,
            alpha,
        );
    }

    pub fn draw_voice_icon(
        &self,
        canvas: &mut Canvas,
        layout: &MessageWindowLayout,
        fade_alpha: f32,
        now_micros: u64,
    ) {
        let Some(voice) = &self.voice else {
            return;
        };
        let alpha = fade_alpha.clamp(0.0, 1.0);
        if alpha <= 0.0 {
            return;
        }
        let frame = if voice.frames > 1 {
            let period = crate::scene::capture::frame_micros(CURSOR_TICKS_PER_FRAME);
            now_micros
                .checked_div(period)
                .map_or(0, |ticks| (ticks % u64::from(voice.frames)) as u32)
        } else {
            0
        };
        draw_sprite_frame(
            canvas,
            &voice.image,
            frame,
            voice.frame_width,
            voice.frame_height,
            layout.voice_x,
            layout.voice_y,
            layout.scale,
            alpha,
        );
    }

    /// Stable one-line summary used by probes and gated tests.
    pub fn summary(&self, config: &GlobalConfig) -> String {
        let layout = self.layout(config, 0, None);
        format!(
            "frames={} variants={} masked={} texture={} cursor_frames={} voice_frames={} missing={} fallback={} scale={:.4} rect={},{},{}x{} visible={},{},{}x{} text={},{},{}",
            self.frames.len(),
            self.diagnostics.variants,
            self.masked,
            self.diagnostics.texture,
            self.diagnostics.cursor_frames,
            self.diagnostics.voice_frames,
            self.diagnostics.missing_frame,
            self.diagnostics.fallback_geometry,
            layout.scale,
            layout.image_rect.x,
            layout.image_rect.y,
            layout.image_rect.width,
            layout.image_rect.height,
            layout.visible_rect.x,
            layout.visible_rect.y,
            layout.visible_rect.width,
            layout.visible_rect.height,
            layout.text_x,
            layout.text_y,
            layout.text_width,
        )
    }
}

/// Resolved geometry and colours of one message window instance.
#[derive(Clone, Debug, PartialEq)]
pub struct MessageWindowLayout {
    pub frame_index: Option<usize>,
    pub frame_name: Option<String>,
    pub image_rect: WindowRect,
    pub visible_rect: WindowRect,
    pub text_rect: WindowRect,
    pub text_x: i32,
    pub text_y: i32,
    pub text_width: u16,
    pub speaker_x: i32,
    pub speaker_y: i32,
    pub cursor_x: i32,
    pub cursor_y: i32,
    pub cursor_scale: f32,
    pub voice_x: i32,
    pub voice_y: i32,
    pub scale: f32,
    pub luminance: f32,
    pub tint: [u8; 3],
    pub alpha: f32,
    pub cursor_alpha: f32,
    pub text_color: [u8; 3],
    pub speaker_color: [u8; 3],
}

#[allow(clippy::too_many_arguments)]
fn draw_sprite_frame(
    canvas: &mut Canvas,
    image: &Image,
    frame: u32,
    frame_width: u32,
    frame_height: u32,
    x: i32,
    y: i32,
    scale: f32,
    alpha: f32,
) {
    let width = image.width as usize;
    let height = image.height as usize;
    if width == 0
        || height == 0
        || frame_width == 0
        || frame_height == 0
        || image.pixels.len() < width * height * 4
    {
        return;
    }
    let src_x = frame.saturating_mul(frame_width);
    if src_x >= image.width {
        return;
    }
    let draw_width = (frame_width as f32 * scale).round().max(1.0) as u32;
    let draw_height = (frame_height as f32 * scale).round().max(1.0) as u32;
    for row in 0..draw_height {
        let sy = ((u64::from(row) * u64::from(frame_height)) / u64::from(draw_height)) as usize;
        if sy >= frame_height as usize {
            continue;
        }
        let ty = y.saturating_add(row as i32);
        for column in 0..draw_width {
            let sx_in = ((u64::from(column) * u64::from(frame_width)) / u64::from(draw_width))
                as usize;
            if sx_in >= frame_width as usize {
                continue;
            }
            let sx = src_x as usize + sx_in;
            if sx >= width {
                continue;
            }
            let tx = x.saturating_add(column as i32);
            let at = (sy * width + sx) * 4;
            let pixel = [
                image.pixels[at],
                image.pixels[at + 1],
                image.pixels[at + 2],
                image.pixels[at + 3],
            ];
            super::blend_pixel(canvas, tx, ty, pixel, alpha);
        }
    }
}

#[derive(Clone, Debug)]
enum FrameRole {
    Base,
    Variant(usize),
    Resolution { width: Option<u32>, order: usize },
}

fn base_lower(name: &str) -> String {
    name.rsplit('/')
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase()
}

fn frame_role(lower: &str) -> Option<FrameRole> {
    if let Some(rest) = lower.strip_prefix(WINDOW_TOKEN) {
        if rest == "base" || rest.ends_with("_base") {
            return Some(FrameRole::Base);
        }
        if !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit()) {
            let index = rest.parse::<usize>().unwrap_or(usize::MAX);
            return Some(FrameRole::Variant(index));
        }
        if let Some((resolution, order_text)) = rest.rsplit_once('_')
            && !resolution.is_empty()
            && resolution.bytes().all(|byte| byte.is_ascii_digit())
            && order_text.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Some(FrameRole::Resolution {
                width: resolution.parse::<u32>().ok(),
                order: order_text.parse::<usize>().unwrap_or(usize::MAX),
            });
        }
    }
    if lower.contains("base") && lower.contains("mwin") {
        return Some(FrameRole::Base);
    }
    None
}

fn resolution_token_score(lower: &str, base_width: u32) -> u8 {
    let active = base_width.to_string();
    let mut best = 2u8;
    let mut digits = String::new();
    for ch in lower.chars().chain(std::iter::once('_')) {
        if ch.is_ascii_digit() {
            digits.push(ch);
        } else if !digits.is_empty() {
            if digits == active {
                return 3;
            }
            if digits.len() >= 3 {
                best = best.min(1);
            }
            digits.clear();
        }
    }
    best
}

/// Discover the message-window assets using configuration-selected entry names.
pub fn discover_with_names(
    index: &ResourceIndex,
    names: &[String],
    config: &GlobalConfig,
    profile: Option<&EngineProfile>,
) -> MessageWindowPlan {
    let base_width = config.screen.base_width.max(1);
    let mut base_frames: Vec<(usize, WindowFrame)> = Vec::new();
    let mut variant_frames: Vec<(usize, WindowFrame)> = Vec::new();
    let mut resolution_frames: Vec<(u32, usize, WindowFrame)> = Vec::new();
    let mut texture_name: Option<String> = None;
    let mut cursor_names: Vec<(u8, String)> = Vec::new();
    let mut voice_names: Vec<(u8, String)> = Vec::new();
    let mut profile_templates = 0usize;
    if let Some(engine) = profile {
        profile_templates = engine
            .templates()
            .iter()
            .filter(|template| template.to_ascii_lowercase().contains(WINDOW_TOKEN))
            .count();
    }
    for name in names {
        let lower = base_lower(name);
        if let Some(role) = frame_role(&lower) {
            let Some((width, height)) = index.image_size(name) else {
                continue;
            };
            if width == 0 || height == 0 {
                continue;
            }
            let Ok(image) = index.image(name) else {
                continue;
            };
            let frame = WindowFrame {
                name: name.clone(),
                word: index.image_word_of(name),
                shape: FrameShape::analyze(&image),
                image,
                variant_index: match role {
                    FrameRole::Variant(index) => Some(index),
                    _ => None,
                },
            };
            match role {
                FrameRole::Base => base_frames.push((0, frame)),
                FrameRole::Variant(index) => variant_frames.push((index, frame)),
                FrameRole::Resolution { width, order } => {
                    resolution_frames.push((width.unwrap_or(0), order, frame));
                }
            }
            continue;
        }
        if lower.contains("dialog") && lower.contains("texture") {
            texture_name.get_or_insert_with(|| name.clone());
            continue;
        }
        if lower.contains("tf_frame") {
            cursor_names.push((0, name.clone()));
            continue;
        }
        if lower.contains("cursor") && (lower.contains("nl") || lower.contains("next")) {
            cursor_names.push((1, name.clone()));
            continue;
        }
        if lower.contains("speaker") {
            let score = resolution_token_score(&lower, base_width);
            voice_names.push((score, name.clone()));
        }
    }
    let masked;
    let mut pair_frames = false;
    let matching_resolution = resolution_frames
        .iter()
        .any(|(width, _, _)| *width == base_width);
    let frames: Vec<WindowFrame> = if !base_frames.is_empty() {
        masked = false;
        base_frames.sort_by(|left, right| left.1.name.cmp(&right.1.name));
        base_frames.into_iter().map(|(_, frame)| frame).collect()
    } else if !variant_frames.is_empty() {
        masked = true;
        variant_frames.sort_by_key(|(index, frame)| (*index, frame.name.clone()));
        variant_frames.into_iter().map(|(_, frame)| frame).collect()
    } else if matching_resolution {
        masked = false;
        let mut active: Vec<(usize, WindowFrame)> = resolution_frames
            .into_iter()
            .filter(|(width, _, _)| *width == base_width)
            .map(|(_, order, frame)| (order, frame))
            .collect();
        active.sort_by(|left, right| {
            (left.0, left.1.name.clone()).cmp(&(right.0, right.1.name.clone()))
        });
        pair_frames = active.len() == 2;
        active.into_iter().map(|(_, frame)| frame).collect()
    } else if !resolution_frames.is_empty() {
        masked = true;
        resolution_frames.sort_by(|left, right| {
            (left.0, left.1, left.2.name.clone()).cmp(&(right.0, right.1, right.2.name.clone()))
        });
        resolution_frames.into_iter().map(|(_, _, frame)| frame).collect()
    } else {
        masked = false;
        Vec::new()
    };
    let mut plan = MessageWindowPlan {
        frames,
        texture: None,
        cursor: None,
        voice: None,
        masked,
        pair_frames,
        diagnostics: MessageWindowDiagnostics {
            profile_templates,
            ..MessageWindowDiagnostics::default()
        },
    };
    if masked
        && let Some(name) = texture_name
        && let Ok(image) = index.image(&name)
    {
        plan.texture = Some(image);
    }
    cursor_names.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    if let Some(indicator) = config.message.indicator {
        if let Some(image) = index.image_by_id(indicator.word) {
            let fits = indicator.frame_width > 0
                && indicator.frame_height > 0
                && image.width >= indicator.frame_width
                && image.height >= indicator.frame_height
                && u64::from(indicator.frames)
                    .saturating_mul(u64::from(indicator.frame_width))
                    <= u64::from(image.width);
            if fits {
                plan.cursor = Some(CursorSprite {
                    name: format!("word:{}", indicator.word),
                    image,
                    frame_width: indicator.frame_width,
                    frame_height: indicator.frame_height,
                    frames: indicator.frames,
                    frame_interval_ms: indicator.frame_interval_ms,
                });
            }
        }
    } else if let Some((_, name)) = cursor_names.first()
        && let Ok(image) = index.image(name)
    {
        let (frames, frame_width, frame_height) = sprite_grid(&image);
        plan.cursor = Some(CursorSprite {
            name: name.clone(),
            image,
            frame_width,
            frame_height,
            frames,
            frame_interval_ms: 0,
        });
    }
    voice_names.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.cmp(&right.1))
    });
    if let Some((_, name)) = voice_names.first()
        && let Ok(image) = index.image(name)
    {
        let (frames, frame_width, frame_height) = sprite_grid(&image);
        plan.voice = Some(VoiceIcon {
            name: name.clone(),
            image,
            frame_width,
            frame_height,
            frames,
        });
    }
    plan.diagnostics.frames = plan.frames.len();
    plan.diagnostics.variants = plan
        .frames
        .iter()
        .filter(|frame| frame.variant_index.is_some())
        .count();
    plan.diagnostics.masked = plan.masked;
    plan.diagnostics.texture = plan.texture.is_some();
    plan.diagnostics.cursor_frames = plan.cursor.as_ref().map_or(0, |cursor| cursor.frames);
    plan.diagnostics.voice_frames = plan.voice.as_ref().map_or(0, |voice| voice.frames);
    plan.diagnostics.missing_frame = plan.frames.is_empty();
    plan.diagnostics.fallback_geometry = plan.frames.is_empty();
    plan
}

fn sprite_grid(image: &Image) -> (u32, u32, u32) {
    if image.width == 0 || image.height == 0 {
        return (1, image.width.max(1), image.height.max(1));
    }
    if image.width > image.height && image.width.is_multiple_of(image.height) {
        (image.width / image.height, image.height, image.height)
    } else if image.height > image.width && image.height.is_multiple_of(image.width) {
        (image.height / image.width, image.width, image.width)
    } else {
        (1, image.width, image.height)
    }
}

/// `UiLayout` text helpers exposed for callers that only need the offsets.
pub fn text_origin(layout: &UiLayout, width: u32, height: u32) -> (i32, i32, u16) {
    let x = layout.message_text_left(width);
    let y = (height as f32 * layout.message_text_top).round() as i32;
    let available = (width as i32)
        .saturating_sub(x)
        .saturating_sub(layout.message_right_panel(width).max(0))
        .max(1);
    (x, y, u16::try_from(available).unwrap_or(u16::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_fade_curve_matches_ida_formula() {
        assert_eq!(window_fade_curve(0), 0);
        assert_eq!(window_fade_curve(255), 255);
        assert_eq!(window_fade_curve(128), 26);
        assert!(window_fade_curve(64) < window_fade_curve(128));
        assert!(window_fade_curve(128) < window_fade_curve(192));
        assert!(window_fade_curve(192) < 255);
    }

    #[test]
    fn element_alpha_matches_ida_state_formulas() {
        assert_eq!(
            element_alpha(
                255,
                &MessageElementState {
                    state: 1,
                    progress: 50,
                    duration: 100,
                    ..MessageElementState::default()
                }
            ),
            127
        );
        assert_eq!(
            element_alpha(
                255,
                &MessageElementState {
                    state: 1,
                    progress: 0,
                    duration: 0,
                    ..MessageElementState::default()
                }
            ),
            255
        );
        assert_eq!(
            element_alpha(
                200,
                &MessageElementState {
                    state: 2,
                    progress: 0,
                    duration: 100,
                    ..MessageElementState::default()
                }
            ),
            200
        );
        assert_eq!(
            element_alpha(
                255,
                &MessageElementState {
                    state: 3,
                    progress: 50,
                    duration: 100,
                    ..MessageElementState::default()
                }
            ),
            128
        );
        assert_eq!(
            element_alpha(
                255,
                &MessageElementState {
                    state: 3,
                    progress: 0,
                    duration: 0,
                    ..MessageElementState::default()
                }
            ),
            255
        );
        assert_eq!(
            element_alpha(
                255,
                &MessageElementState {
                    state: 0,
                    progress: 50,
                    duration: 100,
                    ..MessageElementState::default()
                }
            ),
            0
        );
    }

    #[test]
    fn message_element_defaults_are_visible_at_full_alpha() {
        let element = MessageElementState::default();
        assert_eq!(element.alpha_max, 255);
        assert!(element.visible);
        assert_eq!(element.aux, 0);
    }

    #[test]
    fn element_alpha_respects_visibility_aux_and_alpha_max() {
        let hidden = MessageElementState {
            state: 2,
            visible: false,
            ..MessageElementState::default()
        };
        assert_eq!(element_alpha(255, &hidden), 0);

        let gated = MessageElementState {
            state: 1,
            progress: 50,
            duration: 100,
            aux: 1,
            ..MessageElementState::default()
        };
        assert_eq!(element_alpha(255, &gated), 0);
        assert_eq!(
            element_alpha(
                255,
                &MessageElementState {
                    state: 1,
                    progress: 50,
                    duration: 100,
                    aux: 0,
                    ..MessageElementState::default()
                }
            ),
            127
        );

        let capped = MessageElementState {
            state: 2,
            alpha_max: 100,
            ..MessageElementState::default()
        };
        assert_eq!(element_alpha(255, &capped), 100);
        assert_eq!(element_alpha(80, &capped), 80);

        let fading = MessageElementState {
            state: 3,
            progress: 25,
            duration: 100,
            alpha_max: 200,
            ..MessageElementState::default()
        };
        assert_eq!(element_alpha(255, &fading), 150);
        assert_eq!(
            element_alpha(
                255,
                &MessageElementState {
                    state: 3,
                    progress: 25,
                    duration: 0,
                    alpha_max: 200,
                    ..MessageElementState::default()
                }
            ),
            200
        );
    }
}



