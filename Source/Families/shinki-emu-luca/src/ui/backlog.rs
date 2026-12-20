//! Message log (backlog) presentation driven by the engine's `BACKLOG` assets.
//!
//! `task::MessageLog` / `task::BackLog` displays recorded lines over a
//! backlog backdrop and moves a grip handle along a vertical scroll track.
//! Discovery follows the engine's entry naming (`PARTS/BACKLOGBAR` with
//! optional resolution suffix and a backlog backdrop), measures the decoded
//! pixels for the backdrop palette and derives the list/track geometry from the
//! grip size instead of repository constants. A missing asset set is diagnosed
//! and falls back to a proportional layout without inventing pictures.

use std::sync::Arc;

use crate::config::GlobalConfig;
use crate::cz::Image;
use crate::exe::EngineProfile;
use crate::profile::ResourceIndex;
use crate::scene::canvas::Canvas;
use crate::text::layout::Layout;
use crate::text::render::FontFace;
use crate::ui::draw_image;
use crate::ui::message_win::{DARK_TEXT_COLOR, LIGHT_TEXT_COLOR, VoiceIcon, WindowRect};

const ALPHA_THRESHOLD: u8 = 16;
const LIGHT_TEXT_LUMINANCE: f32 = 0.55;
const FALLBACK_UNITS: u32 = 40;

/// Origin of one recorded message-log entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BacklogKind {
    Message,
    Choice,
    Log,
}

impl BacklogKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::Choice => "choice",
            Self::Log => "log",
        }
    }
}

/// One recorded line, already wrapped for the backlog list width.
#[derive(Clone, Debug)]
pub struct BacklogEntry {
    pub kind: BacklogKind,
    pub speaker: Option<String>,
    pub text: String,
    pub layout: Layout,
    pub voice_id: u16,
    pub chapter: usize,
    pub script: u32,
    pub pos: usize,
    pub log_header: Option<u16>,
    pub log_end_code: Option<u16>,
}

impl BacklogEntry {
    /// Number of list lines the entry occupies, including a speaker row.
    pub fn line_count(&self) -> usize {
        let speaker = usize::from(self.speaker.as_deref().is_some_and(|name| !name.is_empty()));
        speaker.saturating_add(self.layout.lines.len().max(1))
    }
}

/// Diagnostics of backlog asset discovery.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BacklogDiagnostics {
    pub bar_found: bool,
    pub background_found: bool,
    pub bar_width: u32,
    pub bar_height: u32,
    pub background_width: u32,
    pub background_height: u32,
    pub missing: bool,
    pub fallback: bool,
    pub profile_templates: usize,
    pub profile_log_voice: bool,
    pub profile_log_task: bool,
}

/// Placement of one recorded entry in the full list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BacklogEntryLayout {
    pub entry: usize,
    pub first_line: usize,
    pub lines: usize,
    pub rect: WindowRect,
}

/// Derived geometry of one backlog frame in base-canvas pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct BacklogLayout {
    pub width: u32,
    pub height: u32,
    pub list: WindowRect,
    pub track: WindowRect,
    pub bar: WindowRect,
    pub line_height: u32,
    pub visible_lines: usize,
    pub total_lines: usize,
    pub scroll: usize,
    pub max_scroll: usize,
    pub pages: usize,
    pub page: usize,
    pub entries: Vec<BacklogEntryLayout>,
    pub text_color: [u8; 3],
    pub speaker_color: [u8; 3],
    pub scale: f32,
}

impl BacklogLayout {
    /// Entry whose visible list span contains a base-canvas point.
    pub fn hit_entry(&self, x: f64, y: f64) -> Option<usize> {
        if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
            return None;
        }
        if x > f64::from(u32::MAX) || y > f64::from(u32::MAX) {
            return None;
        }
        let x = x.round() as u32;
        let y = y.round() as u32;
        if !rect_contains(self.list, x, y) {
            return None;
        }
        let line_height = self.line_height.max(1) as usize;
        let line = self
            .scroll
            .saturating_add((y.saturating_sub(self.list.y.max(0) as u32) as usize) / line_height);
        self.entries
            .iter()
            .find(|placed| {
                line >= placed.first_line
                    && line < placed.first_line.saturating_add(placed.lines)
                    && placed.rect.x >= 0
                    && x >= placed.rect.x as u32
                    && x < placed.rect.right().max(0) as u32
            })
            .map(|placed| placed.entry)
    }

    /// Whether a base-canvas point is inside the scrollbar track.
    pub fn hit_track(&self, x: f64, y: f64) -> bool {
        point_in_rect(self.track, x, y)
    }

    /// Scroll line for a grip top position along the track.
    pub fn scroll_for_thumb_top(&self, thumb_top: i32) -> usize {
        let usable = self.track.height.saturating_sub(self.bar.height);
        if self.max_scroll == 0 || usable == 0 {
            return 0;
        }
        let relative = (thumb_top - self.track.y).clamp(0, usable as i32) as f64;
        let scroll = (relative / f64::from(usable) * self.max_scroll as f64).round();
        if !scroll.is_finite() || scroll <= 0.0 {
            return 0;
        }
        (scroll as u64).min(self.max_scroll as u64) as usize
    }
}

/// Discovered backlog resources and their derived geometry.
#[derive(Clone, Default)]
pub struct BacklogPlan {
    bar: Option<Arc<Image>>,
    background: Option<Arc<Image>>,
    scale: f32,
    luminance: f32,
    pub diagnostics: BacklogDiagnostics,
}

impl BacklogPlan {
    pub fn empty() -> Self {
        Self {
            bar: None,
            background: None,
            scale: 1.0,
            luminance: 0.0,
            diagnostics: BacklogDiagnostics {
                missing: true,
                fallback: true,
                ..BacklogDiagnostics::default()
            },
        }
    }

    pub fn has_bar(&self) -> bool {
        self.bar.is_some()
    }

    pub fn has_background(&self) -> bool {
        self.background.is_some()
    }

    /// Width available to recorded text, in base pixels.
    pub fn wrap_width(&self, config: &GlobalConfig) -> u16 {
        let geometry = self.geometry(config);
        u16::try_from(geometry.list.width.max(1)).unwrap_or(u16::MAX)
    }

    /// Text colour derived from the backdrop palette and style overrides.
    pub fn text_color(&self, config: &GlobalConfig) -> [u8; 3] {
        if let Some(color) = config.message.text_color {
            return color;
        }
        if self.luminance > LIGHT_TEXT_LUMINANCE {
            DARK_TEXT_COLOR
        } else {
            LIGHT_TEXT_COLOR
        }
    }

    /// Speaker/focus colour derived from style overrides or the text colour.
    pub fn speaker_color(&self, config: &GlobalConfig) -> [u8; 3] {
        if let Some(color) = config.message.speaker_color {
            return color;
        }
        self.text_color(config)
    }

    fn geometry(&self, config: &GlobalConfig) -> Geometry {
        let base_width = config.screen.base_width.max(1);
        let base_height = config.screen.base_height.max(1);
        let (bar_width, bar_height) = if self.bar.is_some() {
            (
                self.diagnostics.bar_width.max(1),
                self.diagnostics.bar_height.max(1),
            )
        } else {
            let unit = (base_width / FALLBACK_UNITS).max(1);
            (unit, unit)
        };
        let margin_x = bar_width.min(base_width.saturating_sub(1) / 3).max(1);
        let margin_y = bar_height.min(base_height.saturating_sub(1) / 3).max(1);
        let gap = (bar_width / 4).max(1);
        let track_width = bar_width.min(base_width.saturating_sub(margin_x)).max(1);
        let track_x = base_width.saturating_sub(margin_x.saturating_add(track_width));
        let track_y = margin_y;
        let track_height = base_height.saturating_sub(margin_y.saturating_mul(2)).max(1);
        let list_x = margin_x;
        let list_y = margin_y;
        let list_width = track_x
            .saturating_sub(gap)
            .saturating_sub(list_x)
            .max(1);
        let list_height = track_height;
        Geometry {
            list: WindowRect {
                x: clamp_i32(i64::from(list_x)),
                y: clamp_i32(i64::from(list_y)),
                width: list_width,
                height: list_height,
            },
            track: WindowRect {
                x: clamp_i32(i64::from(track_x)),
                y: clamp_i32(i64::from(track_y)),
                width: track_width,
                height: track_height,
            },
            bar_size: (bar_width, bar_height),
        }
    }

    /// Lay out the recorded entries at `scroll` lines from the top.
    pub fn layout(
        &self,
        config: &GlobalConfig,
        entries: &[BacklogEntry],
        line_height: u32,
        scroll: usize,
    ) -> BacklogLayout {
        let geometry = self.geometry(config);
        let line_height = line_height.max(1);
        let visible_lines = (geometry.list.height / line_height).max(1) as usize;
        let mut placements = Vec::with_capacity(entries.len());
        let mut line = 0usize;
        for (index, entry) in entries.iter().enumerate() {
            let lines = entry.line_count();
            let top = i64::from(geometry.list.y).saturating_add(
                i64::try_from(line)
                    .unwrap_or(i64::MAX)
                    .saturating_mul(i64::from(line_height)),
            );
            let height = u64::try_from(lines)
                .unwrap_or(u64::MAX)
                .saturating_mul(u64::from(line_height))
                .min(u64::from(u32::MAX)) as u32;
            placements.push(BacklogEntryLayout {
                entry: index,
                first_line: line,
                lines,
                rect: WindowRect {
                    x: geometry.list.x,
                    y: clamp_i32(top),
                    width: geometry.list.width,
                    height,
                },
            });
            line = line.saturating_add(lines);
        }
        let total_lines = line;
        let max_scroll = total_lines.saturating_sub(visible_lines);
        let scroll = scroll.min(max_scroll);
        let pages = total_lines
            .max(1)
            .saturating_add(visible_lines - 1)
            / visible_lines;
        let page = (scroll / visible_lines.max(1)).min(pages.saturating_sub(1));
        let bar_width = geometry
            .bar_size
            .0
            .min(geometry.track.width)
            .max(1);
        let bar_height = geometry
            .bar_size
            .1
            .min(geometry.track.height)
            .max(1);
        let bar_x = geometry
            .track
            .x
            .saturating_add((geometry.track.width.saturating_sub(bar_width) / 2) as i32);
        let usable = geometry.track.height.saturating_sub(bar_height);
        let bar_y = if max_scroll == 0 || usable == 0 {
            geometry.track.y
        } else {
            let offset = (u64::from(usable).saturating_mul(scroll as u64))
                / (max_scroll as u64);
            geometry
                .track
                .y
                .saturating_add(clamp_i32(i64::try_from(offset).unwrap_or(i64::MAX)))
        };
        BacklogLayout {
            width: config.screen.base_width.max(1),
            height: config.screen.base_height.max(1),
            list: geometry.list,
            track: geometry.track,
            bar: WindowRect {
                x: bar_x,
                y: bar_y,
                width: bar_width,
                height: bar_height,
            },
            line_height,
            visible_lines,
            total_lines,
            scroll,
            max_scroll,
            pages,
            page,
            entries: placements,
            text_color: self.text_color(config),
            speaker_color: self.speaker_color(config),
            scale: self.scale,
        }
    }

    /// Paint the backdrop, recorded lines and grip handle.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &self,
        canvas: &mut Canvas,
        layout: &BacklogLayout,
        entries: &[BacklogEntry],
        font: Option<&FontFace>,
        focus: Option<usize>,
        voice: Option<&VoiceIcon>,
        alpha: f32,
    ) {
        if let Some(background) = &self.background {
            draw_image(
                canvas,
                background,
                0,
                0,
                background.width,
                background.height,
                0,
                0,
                layout.width,
                layout.height,
                alpha,
            );
        }
        if let Some(font) = font {
            let line_height = layout.line_height.max(1) as i64;
            let visible_start = layout.scroll;
            let visible_end = layout.scroll.saturating_add(layout.visible_lines);
            for placed in &layout.entries {
                let Some(entry) = entries.get(placed.entry) else {
                    continue;
                };
                let entry_start = placed.first_line;
                let entry_end = entry_start.saturating_add(placed.lines);
                let overlap_start = visible_start.max(entry_start);
                let overlap_end = visible_end.min(entry_end);
                if overlap_start >= overlap_end {
                    continue;
                }
                let speaker_lines = usize::from(
                    entry
                        .speaker
                        .as_deref()
                        .is_some_and(|name| !name.is_empty()),
                );
                let text_start = entry_start.saturating_add(speaker_lines);
                let focused = focus == Some(placed.entry);
                let color = if focused {
                    layout.speaker_color
                } else {
                    layout.text_color
                };
                let overlap_top = i64::from(layout.list.y).saturating_add(
                    i64::try_from(overlap_start.saturating_sub(visible_start))
                        .unwrap_or(i64::MAX)
                        .saturating_mul(line_height),
                );
                if speaker_lines == 1
                    && overlap_start <= entry_start
                    && overlap_end > entry_start
                    && let Some(speaker) = entry.speaker.as_deref()
                {
                    font.draw_text(
                        canvas,
                        speaker,
                        layout.list.x,
                        clamp_i32(overlap_top),
                        layout.speaker_color,
                        alpha,
                    );
                }
                let text_visible_start = overlap_start.max(text_start);
                let text_visible_end = overlap_end.min(entry_end);
                if text_visible_start < text_visible_end {
                    let line_from = text_visible_start.saturating_sub(text_start);
                    let line_to = text_visible_end
                        .saturating_sub(text_start)
                        .min(entry.layout.lines.len());
                    if line_from < line_to && line_from < entry.layout.lines.len() {
                        let sliced = Layout {
                            lines: entry.layout.lines[line_from..line_to].to_vec(),
                            line_height: entry.layout.line_height,
                            characters: entry.layout.characters,
                            pauses: entry.layout.pauses.clone(),
                            missing: entry.layout.missing,
                        };
                        let text_top = i64::from(layout.list.y).saturating_add(
                            i64::try_from(text_visible_start.saturating_sub(visible_start))
                                .unwrap_or(i64::MAX)
                                .saturating_mul(line_height),
                        );
                        font.draw_layout_with_color(
                            canvas,
                            &sliced,
                            layout.list.x,
                            clamp_i32(text_top),
                            usize::MAX,
                            alpha,
                            color,
                        );
                    }
                }
                if entry.voice_id != 0
                    && let Some(voice) = voice
                {
                    let scale = (layout.bar.height.max(1) as f32
                        / voice.frame_height.max(1) as f32)
                        .max(0.01);
                    let width = (voice.frame_width as f32 * scale).round().max(1.0) as u32;
                    let height = (voice.frame_height as f32 * scale).round().max(1.0) as u32;
                    let x = layout.list.right().saturating_sub(width as i32);
                    draw_image(
                        canvas,
                        &voice.image,
                        0,
                        0,
                        voice.frame_width.min(voice.image.width),
                        voice.frame_height.min(voice.image.height),
                        x,
                        clamp_i32(overlap_top),
                        width.min(layout.list.width),
                        height,
                        alpha,
                    );
                }
            }
        }
        if let Some(bar) = &self.bar {
            draw_image(
                canvas,
                bar,
                0,
                0,
                bar.width,
                bar.height,
                layout.bar.x,
                layout.bar.y,
                layout.bar.width,
                layout.bar.height,
                alpha,
            );
        }
    }

    /// Stable one-line summary used by probes and gated tests.
    pub fn summary(&self, config: &GlobalConfig) -> String {
        let geometry = self.geometry(config);
        let color = self.text_color(config);
        format!(
            "style={} bar={}x{} scale={:.4} background={}x{} luminance={:.4} text={:02x}{:02x}{:02x} track={},{},{}x{} list={},{},{}x{} profile_templates={} log_voice_task={} log_task={} missing={}",
            if self.background.is_some() {
                "backdrop"
            } else {
                "fallback"
            },
            self.diagnostics.bar_width,
            self.diagnostics.bar_height,
            self.scale,
            self.diagnostics.background_width,
            self.diagnostics.background_height,
            self.luminance,
            color[0],
            color[1],
            color[2],
            geometry.track.x,
            geometry.track.y,
            geometry.track.width,
            geometry.track.height,
            geometry.list.x,
            geometry.list.y,
            geometry.list.width,
            geometry.list.height,
            self.diagnostics.profile_templates,
            self.diagnostics.profile_log_voice,
            self.diagnostics.profile_log_task,
            self.diagnostics.missing,
        )
    }
}

struct Geometry {
    list: WindowRect,
    track: WindowRect,
    bar_size: (u32, u32),
}

fn clamp_i32(value: i64) -> i32 {
    value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

fn rect_contains(rect: WindowRect, x: u32, y: u32) -> bool {
    let right = rect.right().max(0) as u32;
    let bottom = rect.bottom().max(0) as u32;
    rect.x >= 0
        && rect.y >= 0
        && x >= rect.x as u32
        && y >= rect.y as u32
        && x < right
        && y < bottom
}

fn point_in_rect(rect: WindowRect, x: f64, y: f64) -> bool {
    if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
        return false;
    }
    if x > f64::from(u32::MAX) || y > f64::from(u32::MAX) {
        return false;
    }
    rect_contains(rect, x.round() as u32, y.round() as u32)
}

fn base_lower(name: &str) -> String {
    name.rsplit('/')
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase()
}

fn known_language(token: &str) -> bool {
    matches!(
        token,
        "en" | "zc" | "cn" | "ja" | "jp" | "zh" | "sc" | "tc" | "win"
    )
}

fn backlog_bar_score(lower: &str, base_width: u32) -> Option<(u8, Option<u32>)> {
    let mut parts = lower.split('_');
    let head = parts.next()?;
    let head_score = match head {
        "backlogbar" => 3u8,
        "messagelogbar" => 2u8,
        _ => return None,
    };
    let mut design_width = None;
    for token in parts {
        if token.is_empty() {
            return None;
        }
        if token.bytes().all(|byte| byte.is_ascii_digit()) {
            let width = token.parse::<u32>().ok()?;
            design_width.get_or_insert(width);
        } else if known_language(token) {
        } else {
            return None;
        }
    }
    let mut score = head_score * 2;
    if design_width == Some(base_width) {
        score = score.saturating_add(1);
    }
    Some((score, design_width))
}

fn backlog_background_score(lower: &str, base_width: u32) -> Option<(u8, Option<u32>)> {
    let mut parts = lower.split('_').filter(|part| !part.is_empty());
    let first = parts.next()?;
    let rest = first
        .strip_prefix("backlog")
        .or_else(|| first.strip_prefix("messagelog"))?;
    let mut role: Option<u8> = match rest {
        "texture" | "base" | "background" => Some(3),
        "bg" => Some(2),
        _ => None,
    };
    if !rest.is_empty() && role.is_none() {
        return None;
    }
    if rest == "bar" {
        return None;
    }
    let mut design_width = None;
    for token in parts {
        if token.bytes().all(|byte| byte.is_ascii_digit()) {
            let width = token.parse::<u32>().ok()?;
            design_width.get_or_insert(width);
        } else if known_language(token) {
        } else if role.is_none() && matches!(token, "texture" | "base" | "background") {
            role = Some(3);
        } else if role.is_none() && token == "bg" {
            role = Some(2);
        } else {
            return None;
        }
    }
    let role = role?;
    let mut score = role * 2;
    if design_width == Some(base_width) {
        score = score.saturating_add(1);
    }
    Some((score, design_width))
}

fn image_luminance(image: &Image) -> f32 {
    let width = image.width as usize;
    let height = image.height as usize;
    if width == 0 || height == 0 || image.pixels.len() < width * height * 4 {
        return 0.0;
    }
    let mut weighted = 0f64;
    let mut alpha_sum = 0f64;
    for &[red, green, blue, alpha] in image.pixels.as_chunks::<4>().0.iter().take(width * height) {
        if alpha <= ALPHA_THRESHOLD {
            continue;
        }
        let luma = (0.2126 * f64::from(red)
            + 0.7152 * f64::from(green)
            + 0.0722 * f64::from(blue))
            / 255.0;
        weighted += luma * f64::from(alpha);
        alpha_sum += f64::from(alpha);
    }
    if alpha_sum <= 0.0 {
        return 0.0;
    }
    (weighted / alpha_sum) as f32
}

/// Discover the backlog bar and backdrop from configured UI entry names.
pub fn discover_with_names(
    index: &ResourceIndex,
    names: &[String],
    config: &GlobalConfig,
    profile: Option<&EngineProfile>,
) -> BacklogPlan {
    let base_width = config.screen.base_width.max(1);
    let mut diagnostics = BacklogDiagnostics::default();
    if let Some(engine) = profile {
        diagnostics.profile_templates = engine
            .templates()
            .iter()
            .filter(|template| template.to_ascii_lowercase().contains("backlog"))
            .count();
        diagnostics.profile_log_voice = engine
            .tasks()
            .iter()
            .any(|task| task.eq_ignore_ascii_case("LogVoice"));
        diagnostics.profile_log_task = engine
            .tasks()
            .iter()
            .any(|task| task.eq_ignore_ascii_case("MessageLog") || task.eq_ignore_ascii_case("BackLog"));
    }
    let mut bar_candidates: Vec<(u8, String, Option<u32>)> = Vec::new();
    let mut background_candidates: Vec<(u8, String, Option<u32>)> = Vec::new();
    for name in names {
        let lower = base_lower(name);
        if let Some((score, design_width)) = backlog_bar_score(&lower, base_width)
            && index
                .image_size(name)
                .is_some_and(|(width, height)| width > 0 && height > 0)
        {
            bar_candidates.push((score, name.clone(), design_width));
        }
        if let Some((score, design_width)) = backlog_background_score(&lower, base_width)
            && index
                .image_size(name)
                .is_some_and(|(width, height)| width > 0 && height > 0)
        {
            background_candidates.push((score, name.clone(), design_width));
        }
    }
    bar_candidates.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.cmp(&right.1))
    });
    background_candidates.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.cmp(&right.1))
    });
    let mut plan = BacklogPlan {
        bar: None,
        background: None,
        scale: 1.0,
        luminance: 0.0,
        diagnostics,
    };
    for (_, name, design_width) in bar_candidates {
        let Ok(image) = index.image(&name) else {
            continue;
        };
        let scale = design_width
            .filter(|width| *width >= 320)
            .map_or(1.0, |width| base_width as f32 / width as f32)
            .max(0.0001);
        let width = (image.width as f32 * scale).round().max(1.0) as u32;
        let height = (image.height as f32 * scale).round().max(1.0) as u32;
        plan.diagnostics.bar_found = true;
        plan.diagnostics.bar_width = width;
        plan.diagnostics.bar_height = height;
        plan.scale = scale;
        plan.bar = Some(image);
        break;
    }
    for (_, name, _design_width) in background_candidates {
        let Ok(image) = index.image(&name) else {
            continue;
        };
        plan.diagnostics.background_found = true;
        plan.diagnostics.background_width = image.width;
        plan.diagnostics.background_height = image.height;
        plan.luminance = image_luminance(&image);
        plan.background = Some(image);
        break;
    }
    plan.diagnostics.missing = plan.bar.is_none() || plan.background.is_none();
    plan.diagnostics.fallback = plan.bar.is_none();
    plan
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::fixtures::{PakEntry, PakPlan, build_pak, cz0_pixels};
    use crate::text::layout::Layout;

    fn temp_root(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "luca-backlog-{}-{}-{tag}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |value| value.as_nanos())
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temp root");
        path
    }

    fn package(root: &Path, entries: &[(&str, Vec<u8>)]) {
        let bytes = build_pak(&PakPlan {
            flags: 0x0103_0603,
            block_size: 256,
            id_start: 1,
            subdir: None,
            entries: entries
                .iter()
                .map(|(name, data)| PakEntry::new(*name, data.clone()))
                .collect(),
        });
        let path = root.join("parts/backlog.PAK");
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent");
        }
        fs::write(path, bytes).expect("package");
    }

    fn entry(text: &str) -> BacklogEntry {
        BacklogEntry {
            kind: BacklogKind::Message,
            speaker: None,
            text: text.to_string(),
            layout: Layout::default(),
            voice_id: 0,
            chapter: 0,
            script: 0,
            pos: 0,
            log_header: None,
            log_end_code: None,
        }
    }

    /// Geometry, palette and drawing follow the discovered assets rather than
    /// repository constants, and missing assets report fallbacks.
    #[test]
    fn backlog_geometry_and_palette_come_from_assets() {
        let dark = temp_root("dark");
        package(
            &dark,
            &[
                (
                    "BackLogBar_640",
                    cz0_pixels(48, 24, |_, _| [170, 170, 170, 255]),
                ),
                (
                    "backlog_texture",
                    cz0_pixels(640, 360, |_, _| [20, 30, 60, 255]),
                ),
            ],
        );
        let bright = temp_root("bright");
        package(
            &bright,
            &[
                (
                    "BackLogBar_640",
                    cz0_pixels(96, 48, |_, _| [60, 60, 60, 255]),
                ),
                (
                    "BacklogBase",
                    cz0_pixels(320, 180, |_, _| [220, 210, 190, 255]),
                ),
            ],
        );
        let config = GlobalConfig::with_frame(640, 360);
        let index = ResourceIndex::open(&dark).expect("dark index");
        let names = index.named_entries();
        let dark_plan = discover_with_names(&index, &names, &config, None);
        assert!(dark_plan.has_bar() && dark_plan.has_background());
        assert!(!dark_plan.diagnostics.missing);
        let bright_index = ResourceIndex::open(&bright).expect("bright index");
        let bright_names = bright_index.named_entries();
        let bright_plan = discover_with_names(&bright_index, &bright_names, &config, None);
        assert!(bright_plan.has_bar() && bright_plan.has_background());
        assert_ne!(
            dark_plan.summary(&config),
            bright_plan.summary(&config),
            "different assets produce different geometry and palette"
        );
        assert_ne!(
            dark_plan.text_color(&config),
            bright_plan.text_color(&config),
            "backdrop luminance picks the text colour"
        );
        let entries = [entry("one"), entry("two")];
        let dark_layout = dark_plan.layout(&config, &entries, 10, 0);
        let bright_layout = bright_plan.layout(&config, &entries, 10, 0);
        assert_ne!(dark_layout.list.width, bright_layout.list.width);
        assert_ne!(dark_layout.visible_lines, bright_layout.visible_lines);
        assert_eq!(dark_layout.visible_lines, 31);
        assert_eq!(bright_layout.visible_lines, 26);
        let mut canvas = Canvas::new(640, 360).expect("canvas");
        dark_plan.draw(
            &mut canvas,
            &dark_layout,
            &entries,
            None,
            None,
            None,
            1.0,
        );
        assert!(
            canvas.pixels.as_chunks::<4>().0.iter().any(|pixel| {
                pixel[0] == 20 && pixel[1] == 30 && pixel[2] == 60 && pixel[3] == 255
            }),
            "the backdrop paints the frame"
        );
        assert!(
            canvas.pixels.as_chunks::<4>().0.iter().any(|pixel| {
                pixel[0] == 170 && pixel[1] == 170 && pixel[2] == 170 && pixel[3] == 255
            }),
            "the grip paints its own pixels"
        );
        let track_x = dark_layout.track.x as f64;
        let track_y = dark_layout.track.y as f64;
        assert!(dark_layout.hit_track(track_x + 1.0, track_y + 1.0));
        let list_x = dark_layout.list.x as f64 + 1.0;
        let list_y = dark_layout.list.y as f64 + 1.0;
        assert_eq!(dark_layout.hit_entry(list_x, list_y), Some(0));
        assert_eq!(
            dark_layout.hit_entry(list_x, list_y + f64::from(dark_layout.line_height)),
            Some(1)
        );
        let _ = fs::remove_dir_all(&dark);
        let _ = fs::remove_dir_all(&bright);

        let missing = temp_root("missing");
        let missing_index = ResourceIndex::open(&missing).expect("missing index");
        let names = missing_index.named_entries();
        let fallback = discover_with_names(&missing_index, &names, &config, None);
        assert!(fallback.diagnostics.missing);
        assert!(fallback.diagnostics.fallback);
        assert!(!fallback.has_bar() && !fallback.has_background());
        let layout = fallback.layout(&config, &entries, 10, 0);
        assert!(layout.list.width > 0 && layout.list.height > 0);
        assert!(fallback.wrap_width(&config) > 0);
        let _ = fs::remove_dir_all(&missing);
    }
}
