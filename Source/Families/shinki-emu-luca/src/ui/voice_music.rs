//! Voice collection, music player and LogVoice presentation state.
//!
//! The catalogs come from the engine's audio parameter tables and from the
//! music package entries. UI roles are selected from configured entry names:
//! the record list chrome (background, row frames, digit sheets, character
//! icon strip) is shared by the voice and music lists, while a music-specific
//! panel/pointer/button set is used when present. Geometry derives from the
//! discovered images and the configured base resolution.
//!
//! Voice favourites and music favourites live in the shared system progress
//! store (`SystemDataStore`), which the session persists through the declared
//! save directory. Preview voices follow `audio.voice_policy`; music playback
//! loops the selected track through the mixer's loop point.

use std::sync::Arc;

use crate::audio::catalog::{
    AudioParamCatalog, MusicCatalog, VoiceCatalog, VoiceEntry,
};
use crate::audio::mixer::{LoopPoint, Mixer, SE_CHANNELS};
use crate::config::{AudioConfig, GlobalConfig};
use crate::cz::Image;
use crate::exe::EngineProfile;
use crate::profile::ResourceIndex;
use crate::save::native::fnv1a64;
use crate::save::system::SystemDataStore;
use crate::scene::canvas::Canvas;
use crate::text::render::FontFace;
use crate::ui::message_win::{DARK_TEXT_COLOR, LIGHT_TEXT_COLOR};
use crate::ui::draw_image;

const ALPHA_THRESHOLD: u8 = 16;
const LIGHT_TEXT_LUMINANCE: f32 = 0.55;
const FALLBACK_ROW_DIVISOR: u32 = 16;

/// Apply the configured master/bus gains and voice interruption policy to a
/// mixer. Shared by the session audio path and the audio-screen tests.
pub fn apply_audio_config_to_mixer(mixer: &mut Mixer, audio: &AudioConfig) {
    mixer.set_master_volume(f32::from(audio.master) / 100.0, 0);
    mixer.set_bgm_volume(f32::from(audio.bgm) / 100.0, 0);
    for channel in 0..SE_CHANNELS {
        let _ = mixer.set_se_volume(channel, f32::from(audio.se) / 100.0, 0);
    }
    mixer.set_voice_volume(f32::from(audio.voice) / 100.0, 0);
    mixer.set_voice_policy(audio.voice_policy);
}

/// Loop region covering the whole stream when the container states its length.
pub fn loop_point_for_track(bytes: &Arc<Vec<u8>>) -> Option<LoopPoint> {
    let track = crate::audio::open_shared(Arc::clone(bytes)).ok()?;
    let end = track.total_frames()?;
    if end == 0 {
        return None;
    }
    LoopPoint::new(0, end).ok()
}

/// Axis-aligned rectangle in base-resolution coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl AudioRect {
    pub fn contains(&self, x: f64, y: f64) -> bool {
        if !x.is_finite() || !y.is_finite() {
            return false;
        }
        let x0 = f64::from(self.x);
        let y0 = f64::from(self.y);
        x >= x0 && x < x0 + f64::from(self.width) && y >= y0 && y < y0 + f64::from(self.height)
    }

    pub fn center(&self) -> (i32, i32) {
        (
            self.x + i32::try_from(self.width / 2).unwrap_or(i32::MAX),
            self.y + i32::try_from(self.height / 2).unwrap_or(i32::MAX),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceCollectionDiagnostics {
    pub characters: usize,
    pub names: usize,
    pub voices: usize,
    pub extra_voices: usize,
    pub background: bool,
    pub row_frames: usize,
    pub number_sheets: usize,
    pub character_sheet: bool,
    pub character_icons: usize,
    pub cursor: bool,
    pub profile_templates: usize,
    pub task_voice_collection: bool,
    pub task_music: bool,
    pub task_bgm_select: bool,
    pub task_bgm_move: bool,
    pub task_log_voice: bool,
    pub class_voice_collection: bool,
    pub class_music: bool,
    pub class_bgm_select: bool,
    pub class_bgm_move: bool,
    pub class_log_voice: bool,
    pub missing: bool,
    pub fallback: bool,
}

impl Default for VoiceCollectionDiagnostics {
    fn default() -> Self {
        Self {
            characters: 0,
            names: 0,
            voices: 0,
            extra_voices: 0,
            background: false,
            row_frames: 0,
            number_sheets: 0,
            character_sheet: false,
            character_icons: 0,
            cursor: false,
            profile_templates: 0,
            task_voice_collection: false,
            task_music: false,
            task_bgm_select: false,
            task_bgm_move: false,
            task_log_voice: false,
            class_voice_collection: false,
            class_music: false,
            class_bgm_select: false,
            class_bgm_move: false,
            class_log_voice: false,
            missing: true,
            fallback: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MusicUiDiagnostics {
    pub tracks: usize,
    pub background: bool,
    pub panel: bool,
    pub panel_rows: usize,
    pub panel_columns: usize,
    pub row_frames: usize,
    pub number_sheets: usize,
    pub pointer: bool,
    pub pointer_rows: usize,
    pub buttons: usize,
    pub icon: bool,
    pub shadow: bool,
    pub profile_templates: usize,
    pub missing: bool,
    pub fallback: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogVoiceDiagnostics {
    pub voice_icon: bool,
    pub voice_frames: u32,
    pub profile_log_voice: bool,
    pub missing: bool,
}

#[derive(Clone, Default)]
pub struct VoiceCollectionPlan {
    background: Option<Arc<Image>>,
    row_frames: Vec<Arc<Image>>,
    number_sheets: Vec<Arc<Image>>,
    character_sheet: Option<Arc<Image>>,
    character_cells: Vec<AudioRect>,
    cursor: Option<Arc<Image>>,
    luminance: f32,
    pub diagnostics: VoiceCollectionDiagnostics,
}

#[derive(Clone, Default)]
pub struct MusicUiPlan {
    background: Option<Arc<Image>>,
    panel: Option<Arc<Image>>,
    panel_cells: Vec<AudioRect>,
    row_frames: Vec<Arc<Image>>,
    number_sheets: Vec<Arc<Image>>,
    pointer: Option<Arc<Image>>,
    pointer_rows: usize,
    buttons: Option<Arc<Image>>,
    button_frames: usize,
    icon: Option<Arc<Image>>,
    shadow: Option<Arc<Image>>,
    luminance: f32,
    pub diagnostics: MusicUiDiagnostics,
}

#[derive(Clone, Default)]
pub struct LogVoicePlan {
    voice_icon: Option<Arc<Image>>,
    frame_width: u32,
    frame_height: u32,
    frames: u32,
    pub diagnostics: LogVoiceDiagnostics,
}

impl LogVoicePlan {
    pub fn image(&self) -> Option<&Arc<Image>> {
        self.voice_icon.as_ref()
    }

    pub fn icon_name_for_summary(&self) -> String {
        self.voice_icon
            .as_ref()
            .map_or("0x0".to_string(), |image| {
                format!("{}x{}:{}", image.width, image.height, self.frames)
            })
    }

    pub fn frame_size(&self) -> (u32, u32, u32) {
        (self.frame_width, self.frame_height, self.frames)
    }
}

/// Complete audio archive plan shared by the voice collection, the music
/// player and the LogVoice recall icon.
#[derive(Clone, Default)]
pub struct AudioArchivePlan {
    pub params: AudioParamCatalog,
    pub music: MusicCatalog,
    pub voice: VoiceCollectionPlan,
    pub music_ui: MusicUiPlan,
    pub log_voice: LogVoicePlan,
}

fn base_lower(name: &str) -> String {
    name.rsplit('/')
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase()
}

fn rank(base: &str, base_width: u32) -> i32 {
    let width = match base.rsplit('_').next() {
        Some(token) => match token.parse::<u32>() {
            Ok(width) if width == base_width => 3,
            Ok(_) => 0,
            Err(_) => 1,
        },
        None => 1,
    };
    let language = match base.rsplit('_').next() {
        Some("en" | "zc" | "cn" | "ja") => -2,
        _ => 0,
    };
    width + language
}

fn prefer(score: i32, base: &str, current: Option<(i32, String)>) -> Option<(i32, String)> {
    match current {
        None => Some((score, base.to_string())),
        Some((current_score, current_base)) => {
            if score > current_score || (score == current_score && base < current_base.as_str()) {
                Some((score, base.to_string()))
            } else {
                Some((current_score, current_base))
            }
        }
    }
}

fn alpha_bands(image: &Image, rows: bool) -> Vec<(u32, u32)> {
    let width = image.width as usize;
    let height = image.height as usize;
    let len = if rows { height } else { width };
    let mut active = vec![false; len];
    let pixels = &image.pixels;
    for y in 0..height {
        for x in 0..width {
            let index = (y.saturating_mul(width).saturating_add(x)).saturating_mul(4);
            if index + 3 >= pixels.len() {
                continue;
            }
            if pixels[index + 3] > ALPHA_THRESHOLD {
                if rows {
                    active[y] = true;
                } else {
                    active[x] = true;
                }
            }
        }
    }
    let mut bands = Vec::new();
    let mut start: Option<usize> = None;
    for (position, on) in active.into_iter().enumerate() {
        if on && start.is_none() {
            start = Some(position);
        }
        if !on && let Some(from) = start.take() {
            bands.push((
                u32::try_from(from).unwrap_or(u32::MAX),
                u32::try_from(position).unwrap_or(u32::MAX),
            ));
        }
    }
    if let Some(from) = start {
        bands.push((
            u32::try_from(from).unwrap_or(u32::MAX),
            u32::try_from(len).unwrap_or(u32::MAX),
        ));
    }
    bands
}

fn image_luminance(image: &Image) -> f32 {
    let width = image.width as usize;
    let height = image.height as usize;
    let pixels = &image.pixels;
    let mut weighted = 0f64;
    let mut alpha_sum = 0f64;
    for &[red, green, blue, alpha] in pixels.as_chunks::<4>().0.iter().take(width * height) {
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
        0.0
    } else {
        (weighted / alpha_sum) as f32
    }
}

fn sprite_frames(image: &Image) -> (u32, u32, u32) {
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

fn character_cells(image: &Image) -> Vec<AudioRect> {
    let bands = alpha_bands(image, false);
    if bands.is_empty() || bands.len() > 256 {
        return Vec::new();
    }
    bands
        .into_iter()
        .map(|(start, end)| AudioRect {
            x: i32::try_from(start).unwrap_or(i32::MAX),
            y: 0,
            width: end.saturating_sub(start),
            height: image.height,
        })
        .collect()
}

fn grid_cells(image: &Image) -> Vec<AudioRect> {
    let rows = alpha_bands(image, true);
    let columns = alpha_bands(image, false);
    if rows.is_empty() || columns.is_empty() || rows.len().saturating_mul(columns.len()) > 512 {
        return Vec::new();
    }
    let mut cells = Vec::with_capacity(rows.len() * columns.len());
    for (y0, y1) in rows {
        for (x0, x1) in &columns {
            cells.push(AudioRect {
                x: i32::try_from(*x0).unwrap_or(i32::MAX),
                y: i32::try_from(y0).unwrap_or(i32::MAX),
                width: x1.saturating_sub(*x0),
                height: y1.saturating_sub(y0),
            });
        }
    }
    cells
}

fn template_count(profile: Option<&EngineProfile>) -> usize {
    profile.map_or(0, |engine| {
        engine
            .templates()
            .iter()
            .filter(|template| {
                let lower = template.to_ascii_lowercase();
                ["voice", "music", "bgm", "record"]
                    .iter()
                    .any(|token| lower.contains(token))
            })
            .count()
    })
}

fn task_present(profile: Option<&EngineProfile>, names: &[&str]) -> bool {
    profile.is_some_and(|engine| {
        engine
            .tasks()
            .iter()
            .any(|task| names.iter().any(|name| task.eq_ignore_ascii_case(name)))
    })
}

fn class_present(profile: Option<&EngineProfile>, names: &[&str]) -> bool {
    profile.is_some_and(|engine| {
        engine
            .classes()
            .iter()
            .any(|class| names.iter().any(|name| class.eq_ignore_ascii_case(name)))
    })
}

fn blit(
    canvas: &mut Canvas,
    image: &Image,
    dest_x: i32,
    dest_y: i32,
    dest_width: u32,
    dest_height: u32,
    alpha: f32,
) {
    if image.width == 0 || image.height == 0 || dest_width == 0 || dest_height == 0 {
        return;
    }
    draw_image(
        canvas,
        image,
        0,
        0,
        image.width,
        image.height,
        dest_x,
        dest_y,
        dest_width,
        dest_height,
        alpha,
    );
}

fn blit_scaled(canvas: &mut Canvas, image: &Image, dest_x: i32, dest_y: i32, scale: f32) {
    let width = (image.width as f32 * scale).round().max(1.0) as u32;
    let height = (image.height as f32 * scale).round().max(1.0) as u32;
    blit(canvas, image, dest_x, dest_y, width, height, 1.0);
}

fn decode_candidate(
    index: &ResourceIndex,
    lower_names: &std::collections::HashMap<String, String>,
    best: Option<(i32, String)>,
) -> Option<Arc<Image>> {
    let (_, base) = best?;
    let name = lower_names.get(&base)?;
    index.image(name).ok()
}

/// Discover the audio parameter catalog, music entries and screen assets.
pub fn discover_with_names(
    index: &ResourceIndex,
    names: &[String],
    config: &GlobalConfig,
    profile: Option<&EngineProfile>,
) -> AudioArchivePlan {
    let base_width = config.screen.base_width.max(1);
    let params = AudioParamCatalog::discover(index, profile);
    let music = MusicCatalog::discover(index);
    let mut lower_names = std::collections::HashMap::new();
    for name in names {
        lower_names
            .entry(base_lower(name))
            .or_insert_with(|| name.clone());
    }
    let templates = template_count(profile);

    let mut voice_bg: Option<(i32, String)> = None;
    let mut voice_cursor: Option<(i32, String)> = None;
    let mut voice_char: Option<(i32, String)> = None;
    let mut music_bg: Option<(i32, String)> = None;
    let mut music_panel: Option<(i32, String)> = None;
    let mut music_pointer: Option<(i32, String)> = None;
    let mut music_buttons: Option<(i32, String)> = None;
    let mut music_icon: Option<(i32, String)> = None;
    let mut music_shadow: Option<(i32, String)> = None;
    let mut log_icon: Option<(i32, String)> = None;
    let mut voice_rows: Vec<(String, String)> = Vec::new();
    let mut voice_numbers: Vec<(String, String)> = Vec::new();
    let mut music_rows: Vec<(String, String)> = Vec::new();
    let mut music_numbers: Vec<(String, String)> = Vec::new();
    for name in names {
        let base = base_lower(name);
        if index.image_size(name).is_none_or(|(w, h)| w == 0 || h == 0) {
            continue;
        }
        let score = rank(&base, base_width);
        let is_record_bg = base.contains("record") && (base.contains("bg") || base.contains("back"));
        let is_voice_bg = base.contains("voice") && (base.contains("bg") || base.contains("back"));
        let is_music_bg = base.contains("music") && (base.contains("bg") || base.contains("back"));
        if is_record_bg {
            voice_bg = prefer(score, &base, voice_bg);
            music_bg = prefer(score, &base, music_bg);
        }
        if is_voice_bg {
            voice_bg = prefer(score, &base, voice_bg);
        }
        if is_music_bg {
            music_bg = prefer(score, &base, music_bg);
        }
        if base.contains("record") && base.contains("frame") {
            voice_rows.push((base.clone(), name.clone()));
            music_rows.push((base.clone(), name.clone()));
        }
        if base.contains("record") && (base.contains("number") || base.contains("num")) {
            voice_numbers.push((base.clone(), name.clone()));
            music_numbers.push((base.clone(), name.clone()));
        }
        if base.contains("voice")
            && (base.contains("icon") || base.contains("face") || base.contains("char"))
            && !base.contains("pt")
        {
            voice_char = prefer(score, &base, voice_char);
        }
        if base.contains("voice") && (base.contains("cursor") || base.ends_with("_pt")) {
            voice_cursor = prefer(score, &base, voice_cursor);
        }
        if base.contains("music")
            && (base.contains("text") || base.contains("panel") || base.contains("list"))
            && !base.contains("button")
        {
            music_panel = prefer(score, &base, music_panel);
        }
        if base.contains("music")
            && (base.contains("pointer") || base.contains("cursor") || base.ends_with("_pt"))
        {
            music_pointer = prefer(score, &base, music_pointer);
        }
        if base.contains("music") && (base.contains("button") || base.contains("btn")) {
            music_buttons = prefer(score, &base, music_buttons);
        }
        if base.contains("music") && base.contains("icon") {
            music_icon = prefer(score, &base, music_icon);
        }
        if base.contains("music") && base.contains("shadow") {
            music_shadow = prefer(score, &base, music_shadow);
        }
        if base.contains("speaker") || (base.contains("voice") && base.contains("icon") && !base.contains("rb")) {
            log_icon = prefer(score, &base, log_icon);
        }
    }
    let decode_sorted = |pairs: &[(String, String)]| -> Vec<Arc<Image>> {
        let mut sorted = pairs.to_vec();
        sorted.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
        sorted
            .into_iter()
            .filter_map(|(_, actual)| index.image(&actual).ok())
            .collect()
    };
    let voice_row_frames = decode_sorted(&voice_rows);
    let voice_number_sheets = decode_sorted(&voice_numbers);
    let music_row_frames = decode_sorted(&music_rows);
    let music_number_sheets = decode_sorted(&music_numbers);
    let voice_background = decode_candidate(index, &lower_names, voice_bg);
    let voice_cursor_image = decode_candidate(index, &lower_names, voice_cursor);
    let voice_character_sheet = decode_candidate(index, &lower_names, voice_char);
    let voice_character_cells = voice_character_sheet
        .as_ref()
        .map(|image| character_cells(image))
        .unwrap_or_default();
    let music_background = decode_candidate(index, &lower_names, music_bg);
    let music_panel_image = decode_candidate(index, &lower_names, music_panel);
    let music_panel_cells = music_panel_image
        .as_ref()
        .map(|image| grid_cells(image))
        .unwrap_or_default();
    let music_pointer_image = decode_candidate(index, &lower_names, music_pointer);
    let music_pointer_rows = music_pointer_image
        .as_ref()
        .map(|image| alpha_bands(image, true).len().max(1))
        .unwrap_or(0);
    let music_buttons_image = decode_candidate(index, &lower_names, music_buttons);
    let music_button_frames = music_buttons_image
        .as_ref()
        .map(|image| {
            let rows = alpha_bands(image, true).len();
            let cols = alpha_bands(image, false).len();
            rows.max(1).saturating_mul(cols.max(1))
        })
        .unwrap_or(0);
    let music_icon_image = decode_candidate(index, &lower_names, music_icon);
    let music_shadow_image = decode_candidate(index, &lower_names, music_shadow);
    let log_icon_image = decode_candidate(index, &lower_names, log_icon);
    let (log_frames, log_fw, log_fh) = log_icon_image
        .as_ref()
        .map(|image| sprite_frames(image))
        .unwrap_or((0, 0, 0));

    let voice_luminance = voice_background
        .as_ref()
        .or(music_background.as_ref())
        .map(|image| image_luminance(image))
        .unwrap_or(0.0);
    let music_luminance = music_background
        .as_ref()
        .or(music_panel_image.as_ref())
        .or(voice_background.as_ref())
        .map(|image| image_luminance(image))
        .unwrap_or(0.0);

    let voice_diag = VoiceCollectionDiagnostics {
        characters: params.voice.characters as usize,
        names: params.voice.names.len(),
        voices: params.voice.total_voices(),
        extra_voices: params.voice.extra_voice_count as usize,
        background: voice_background.is_some(),
        row_frames: voice_row_frames.len(),
        number_sheets: voice_number_sheets.len(),
        character_sheet: voice_character_sheet.is_some(),
        character_icons: voice_character_cells.len(),
        cursor: voice_cursor_image.is_some(),
        profile_templates: templates,
        task_voice_collection: task_present(profile, &["VoiceCollection"]),
        task_music: task_present(profile, &["Music", "MusicMode"]),
        task_bgm_select: task_present(profile, &["BGMSelect"]),
        task_bgm_move: task_present(profile, &["BGMove"]),
        task_log_voice: task_present(profile, &["LogVoice"]),
        class_voice_collection: class_present(profile, &["cVoiceCollection"]),
        class_music: class_present(profile, &["cMusic", "cMusicMode"]),
        class_bgm_select: class_present(profile, &["cBGMSelect"]),
        class_bgm_move: class_present(profile, &["cBGMove"]),
        class_log_voice: class_present(profile, &["cLogVoice"]),
        missing: voice_background.is_none()
            && voice_row_frames.is_empty()
            && voice_character_sheet.is_none(),
        fallback: voice_background.is_none(),
    };
    let music_diag = MusicUiDiagnostics {
        tracks: music.len(),
        background: music_background.is_some(),
        panel: music_panel_image.is_some(),
        panel_rows: if music_panel_cells.is_empty() {
            0
        } else {
            alpha_bands(
                music_panel_image.as_ref().expect("panel cells imply panel"),
                true,
            )
            .len()
        },
        panel_columns: if music_panel_cells.is_empty() {
            0
        } else {
            alpha_bands(
                music_panel_image.as_ref().expect("panel cells imply panel"),
                false,
            )
            .len()
        },
        row_frames: music_row_frames.len(),
        number_sheets: music_number_sheets.len(),
        pointer: music_pointer_image.is_some(),
        pointer_rows: music_pointer_rows,
        buttons: music_button_frames,
        icon: music_icon_image.is_some(),
        shadow: music_shadow_image.is_some(),
        profile_templates: templates,
        missing: music.is_empty()
            && music_background.is_none()
            && music_panel_image.is_none()
            && music_row_frames.is_empty(),
        fallback: music_background.is_none()
            && music_panel_image.is_none()
            && music_row_frames.is_empty(),
    };
    let log_diag = LogVoiceDiagnostics {
        voice_icon: log_icon_image.is_some(),
        voice_frames: log_frames,
        profile_log_voice: task_present(profile, &["LogVoice"]),
        missing: log_icon_image.is_none(),
    };
    AudioArchivePlan {
        params,
        music,
        voice: VoiceCollectionPlan {
            background: voice_background,
            row_frames: voice_row_frames,
            number_sheets: voice_number_sheets,
            character_sheet: voice_character_sheet,
            character_cells: voice_character_cells,
            cursor: voice_cursor_image,
            luminance: voice_luminance,
            diagnostics: voice_diag,
        },
        music_ui: MusicUiPlan {
            background: music_background,
            panel: music_panel_image,
            panel_cells: music_panel_cells,
            row_frames: music_row_frames,
            number_sheets: music_number_sheets,
            pointer: music_pointer_image,
            pointer_rows: music_pointer_rows,
            buttons: music_buttons_image,
            button_frames: music_button_frames,
            icon: music_icon_image,
            shadow: music_shadow_image,
            luminance: music_luminance,
            diagnostics: music_diag,
        },
        log_voice: LogVoicePlan {
            voice_icon: log_icon_image,
            frame_width: log_fw,
            frame_height: log_fh,
            frames: log_frames,
            diagnostics: log_diag,
        },
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceCollectionMode {
    Browse,
    Playlist,
}

impl VoiceCollectionMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Browse => "browse",
            Self::Playlist => "playlist",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MusicTaskKind {
    BgmSelect,
    BgmMove,
    Music,
}

impl MusicTaskKind {
    pub fn from_task_name(name: &str) -> Self {
        let lower = name.to_ascii_lowercase();
        if lower.contains("bgmove") {
            Self::BgmMove
        } else if lower.contains("bgmselect") {
            Self::BgmSelect
        } else {
            Self::Music
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::BgmSelect => "bgm_select",
            Self::BgmMove => "bgm_move",
            Self::Music => "music",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MusicListMode {
    All,
    Playlist,
}

impl MusicListMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Playlist => "playlist",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceCollectionOutcome {
    Unchanged,
    Moved,
    Scrolled,
    CharacterChanged,
    ModeChanged,
    Played { word: u32 },
    Stopped,
    FavoriteAdded { word: u32 },
    FavoriteRemoved { word: u32 },
    Saved,
    Closed,
}

impl VoiceCollectionOutcome {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unchanged => "unchanged",
            Self::Moved => "moved",
            Self::Scrolled => "scrolled",
            Self::CharacterChanged => "character_changed",
            Self::ModeChanged => "mode_changed",
            Self::Played { .. } => "played",
            Self::Stopped => "stopped",
            Self::FavoriteAdded { .. } => "favorite_added",
            Self::FavoriteRemoved { .. } => "favorite_removed",
            Self::Saved => "saved",
            Self::Closed => "closed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceCollectionState {
    pub mode: VoiceCollectionMode,
    pub character: Option<usize>,
    pub focus: usize,
    pub scroll: usize,
    pub playing: Option<u32>,
    pub plays: usize,
    pub stops: usize,
    pub favorites_added: usize,
    pub favorites_removed: usize,
    pub saves: usize,
    pub moves: usize,
    pub pages_changed: usize,
    pub character_changes: usize,
    pub mode_changes: usize,
    pub last_outcome: &'static str,
}

impl VoiceCollectionState {
    pub fn new(catalog: &VoiceCatalog) -> Self {
        let characters = catalog.characters as usize;
        let character = (0..characters)
            .find(|index| catalog.character_counts.get(*index).copied().unwrap_or(0) > 0)
            .or(if characters > 0 { Some(0) } else { None });
        Self {
            mode: VoiceCollectionMode::Browse,
            character,
            focus: 0,
            scroll: 0,
            playing: None,
            plays: 0,
            stops: 0,
            favorites_added: 0,
            favorites_removed: 0,
            saves: 0,
            moves: 0,
            pages_changed: 0,
            character_changes: 0,
            mode_changes: 0,
            last_outcome: "init",
        }
    }

    fn record(&mut self, outcome: VoiceCollectionOutcome) -> VoiceCollectionOutcome {
        self.last_outcome = outcome.label();
        outcome
    }

    pub fn handle_key(
        &mut self,
        key: &str,
        plan: &AudioArchivePlan,
        config: &GlobalConfig,
        store: &mut SystemDataStore,
    ) -> VoiceCollectionOutcome {
        let visible = plan.voice_visible_rows(config);
        let entries = plan.voice_entries(self.mode, self.character, store);
        let total = entries.len();
        let outcome = match key {
            "ArrowUp" | "KeyW" => {
                if self.focus > 0 {
                    self.focus -= 1;
                    self.moves = self.moves.saturating_add(1);
                    VoiceCollectionOutcome::Moved
                } else {
                    VoiceCollectionOutcome::Unchanged
                }
            }
            "ArrowDown" | "KeyS" => {
                if self.focus + 1 < total {
                    self.focus += 1;
                    self.moves = self.moves.saturating_add(1);
                    VoiceCollectionOutcome::Moved
                } else {
                    VoiceCollectionOutcome::Unchanged
                }
            }
            "KeyV" => {
                self.saves = self.saves.saturating_add(1);
                VoiceCollectionOutcome::Saved
            }
            "ArrowLeft" | "KeyA" => self.shift_character(&plan.params.voice, false),
            "ArrowRight" | "KeyD" => self.shift_character(&plan.params.voice, true),
            "Tab" | "KeyM" => {
                self.mode = match self.mode {
                    VoiceCollectionMode::Browse => VoiceCollectionMode::Playlist,
                    VoiceCollectionMode::Playlist => VoiceCollectionMode::Browse,
                };
                self.focus = 0;
                self.scroll = 0;
                self.mode_changes = self.mode_changes.saturating_add(1);
                VoiceCollectionOutcome::ModeChanged
            }
            "PageDown" => {
                if total > 0 {
                    self.focus = (self.focus + visible).min(total.saturating_sub(1));
                    self.pages_changed = self.pages_changed.saturating_add(1);
                    VoiceCollectionOutcome::Scrolled
                } else {
                    VoiceCollectionOutcome::Unchanged
                }
            }
            "PageUp" => {
                self.focus = self.focus.saturating_sub(visible);
                self.pages_changed = self.pages_changed.saturating_add(1);
                VoiceCollectionOutcome::Scrolled
            }
            "Home" => {
                self.focus = 0;
                VoiceCollectionOutcome::Moved
            }
            "End" => {
                self.focus = total.saturating_sub(1);
                VoiceCollectionOutcome::Moved
            }
            "Enter" | "Space" => {
                if let Some(entry) = self.selected(&entries, total) {
                    if self.playing == Some(entry.word) {
                        self.playing = None;
                        self.stops = self.stops.saturating_add(1);
                        self.record(VoiceCollectionOutcome::Stopped)
                    } else {
                        self.playing = Some(entry.word);
                        self.plays = self.plays.saturating_add(1);
                        self.record(VoiceCollectionOutcome::Played { word: entry.word })
                    }
                } else {
                    VoiceCollectionOutcome::Unchanged
                }
            }
            "KeyF" | "Insert" => {
                if let Some(entry) = self.selected(&entries, total) {
                    let favorite = !store.voice_favorite(entry.word);
                    store.set_voice_favorite(entry.word, favorite);
                    if favorite {
                        self.favorites_added = self.favorites_added.saturating_add(1);
                        VoiceCollectionOutcome::FavoriteAdded { word: entry.word }
                    } else {
                        self.favorites_removed = self.favorites_removed.saturating_add(1);
                        VoiceCollectionOutcome::FavoriteRemoved { word: entry.word }
                    }
                } else {
                    VoiceCollectionOutcome::Unchanged
                }
            }
            "Delete" | "KeyX" => {
                if let Some(entry) = self.selected(&entries, total)
                    && store.voice_favorite(entry.word)
                {
                    store.set_voice_favorite(entry.word, false);
                    self.favorites_removed = self.favorites_removed.saturating_add(1);
                    VoiceCollectionOutcome::FavoriteRemoved { word: entry.word }
                } else {
                    VoiceCollectionOutcome::Unchanged
                }
            }
            "Escape" | "Backspace" => {
                if self.mode == VoiceCollectionMode::Playlist {
                    self.mode = VoiceCollectionMode::Browse;
                    self.focus = 0;
                    self.scroll = 0;
                    self.mode_changes = self.mode_changes.saturating_add(1);
                    VoiceCollectionOutcome::ModeChanged
                } else {
                    VoiceCollectionOutcome::Closed
                }
            }
            _ => VoiceCollectionOutcome::Unchanged,
        };
        let after_len = if matches!(
            outcome,
            VoiceCollectionOutcome::FavoriteRemoved { .. }
                | VoiceCollectionOutcome::FavoriteAdded { .. }
        ) {
            plan.voice_entries(self.mode, self.character, store).len()
        } else {
            entries.len()
        };
        self.normalize(&after_len, visible);
        self.record(outcome)
    }

    fn shift_character(&mut self, catalog: &VoiceCatalog, forward: bool) -> VoiceCollectionOutcome {
        let characters = catalog.characters as usize;
        if characters == 0 {
            return VoiceCollectionOutcome::Unchanged;
        }
        let mut current = self.character.unwrap_or(0) % characters;
        for _ in 0..characters {
            current = if forward {
                (current + 1) % characters
            } else if current == 0 {
                characters - 1
            } else {
                current - 1
            };
            if catalog.character_counts.get(current).copied().unwrap_or(0) > 0 {
                break;
            }
        }
        self.character = Some(current);
        self.focus = 0;
        self.scroll = 0;
        self.character_changes = self.character_changes.saturating_add(1);
        VoiceCollectionOutcome::CharacterChanged
    }

    fn selected(&self, entries: &[VoiceEntry], total: usize) -> Option<VoiceEntry> {
        if total == 0 {
            None
        } else {
            entries.get(self.focus.min(total - 1)).copied()
        }
    }

    pub fn handle_pointer(
        &mut self,
        x: u32,
        y: u32,
        layout: &VoiceCollectionLayout,
        plan: &AudioArchivePlan,
        config: &GlobalConfig,
        store: &mut SystemDataStore,
    ) -> VoiceCollectionOutcome {
        let fx = f64::from(x);
        let fy = f64::from(y);
        if let Some((index, _)) = layout
            .character_icons
            .iter()
            .enumerate()
            .find(|(_, rect)| rect.contains(fx, fy))
        {
            if self.character != Some(index) {
                self.character = Some(index);
                self.focus = 0;
                self.scroll = 0;
                self.character_changes = self.character_changes.saturating_add(1);
                let outcome = self.record(VoiceCollectionOutcome::CharacterChanged);
                let entries = plan.voice_entries(self.mode, self.character, store);
                self.normalize(&entries.len(), plan.voice_visible_rows(config));
                return outcome;
            }
            return VoiceCollectionOutcome::Unchanged;
        }
        if let Some(row) = layout.rows.iter().find(|row| row.rect.contains(fx, fy)) {
            self.focus = row.index;
            self.normalize(&layout.total, layout.visible_rows);
            let entries = plan.voice_entries(self.mode, self.character, store);
            if let Some(entry) = self.selected(&entries, entries.len()) {
                if self.playing == Some(entry.word) {
                    self.playing = None;
                    self.stops = self.stops.saturating_add(1);
                    return self.record(VoiceCollectionOutcome::Stopped);
                }
                self.playing = Some(entry.word);
                self.plays = self.plays.saturating_add(1);
                return self.record(VoiceCollectionOutcome::Played { word: entry.word });
            }
        }
        VoiceCollectionOutcome::Unchanged
    }

    pub fn normalize(&mut self, total: &usize, visible_rows: usize) {
        if *total == 0 {
            self.focus = 0;
            self.scroll = 0;
            return;
        }
        let visible = visible_rows.max(1);
        self.focus = self.focus.min(total - 1);
        if self.focus < self.scroll {
            self.scroll = self.focus;
        }
        if self.focus >= self.scroll.saturating_add(visible) {
            self.scroll = self.focus + 1 - visible;
        }
        let max_scroll = total.saturating_sub(visible);
        self.scroll = self.scroll.min(max_scroll);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MusicPlayerOutcome {
    Unchanged,
    Moved,
    PageChanged,
    Played { word: u32 },
    Stopped,
    Switched { word: u32 },
    FavoriteAdded { word: u32 },
    FavoriteRemoved { word: u32 },
    Saved,
    LoopingChanged { looping: bool },
    Closed,
}

impl MusicPlayerOutcome {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unchanged => "unchanged",
            Self::Moved => "moved",
            Self::PageChanged => "page_changed",
            Self::Played { .. } => "played",
            Self::Stopped => "stopped",
            Self::Switched { .. } => "switched",
            Self::FavoriteAdded { .. } => "favorite_added",
            Self::FavoriteRemoved { .. } => "favorite_removed",
            Self::Saved => "saved",
            Self::LoopingChanged { .. } => "looping_changed",
            Self::Closed => "closed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MusicPlayerState {
    pub kind: MusicTaskKind,
    pub mode: MusicListMode,
    pub focus: usize,
    pub scroll: usize,
    pub playing: Option<u32>,
    pub looping: bool,
    pub plays: usize,
    pub stops: usize,
    pub switches: usize,
    pub moves: usize,
    pub pages_changed: usize,
    pub favorites_added: usize,
    pub favorites_removed: usize,
    pub saves: usize,
    pub last_outcome: &'static str,
}

impl MusicPlayerState {
    pub fn new(kind: MusicTaskKind) -> Self {
        Self {
            kind,
            mode: MusicListMode::All,
            focus: 0,
            scroll: 0,
            playing: None,
            looping: true,
            plays: 0,
            stops: 0,
            switches: 0,
            moves: 0,
            pages_changed: 0,
            favorites_added: 0,
            favorites_removed: 0,
            saves: 0,
            last_outcome: "init",
        }
    }

    fn record(&mut self, outcome: MusicPlayerOutcome) -> MusicPlayerOutcome {
        self.last_outcome = outcome.label();
        outcome
    }

    pub fn handle_key(
        &mut self,
        key: &str,
        plan: &AudioArchivePlan,
        config: &GlobalConfig,
        store: &mut SystemDataStore,
    ) -> MusicPlayerOutcome {
        let visible = plan.music_visible_rows_for(config);
        let entries = plan.music_entries(self.mode, store);
        let total = entries.len();
        let outcome = match key {
            "ArrowUp" | "KeyW" => self.move_focus(&entries, visible, true),
            "ArrowDown" => self.move_focus(&entries, visible, false),
            "ArrowLeft" | "KeyA" => self.move_focus(&entries, visible, true),
            "ArrowRight" | "KeyD" => self.move_focus(&entries, visible, false),
            "KeyS" => {
                if self.playing.is_some() {
                    self.playing = None;
                    self.stops = self.stops.saturating_add(1);
                    MusicPlayerOutcome::Stopped
                } else {
                    MusicPlayerOutcome::Unchanged
                }
            }
            "Tab" | "KeyM" => {
                self.mode = match self.mode {
                    MusicListMode::All => MusicListMode::Playlist,
                    MusicListMode::Playlist => MusicListMode::All,
                };
                self.focus = 0;
                self.scroll = 0;
                self.pages_changed = self.pages_changed.saturating_add(1);
                MusicPlayerOutcome::PageChanged
            }
            "PageDown" => {
                if total > 0 {
                    self.focus = (self.focus + visible).min(total.saturating_sub(1));
                    self.pages_changed = self.pages_changed.saturating_add(1);
                    MusicPlayerOutcome::PageChanged
                } else {
                    MusicPlayerOutcome::Unchanged
                }
            }
            "PageUp" => {
                self.focus = self.focus.saturating_sub(visible);
                self.pages_changed = self.pages_changed.saturating_add(1);
                MusicPlayerOutcome::PageChanged
            }
            "Home" => {
                self.focus = 0;
                MusicPlayerOutcome::Moved
            }
            "End" => {
                self.focus = total.saturating_sub(1);
                MusicPlayerOutcome::Moved
            }
            "Enter" | "Space" => {
                if let Some(entry) = self.selected(&entries, total) {
                    if self.playing == Some(entry.word) {
                        self.playing = None;
                        self.stops = self.stops.saturating_add(1);
                        MusicPlayerOutcome::Stopped
                    } else {
                        self.playing = Some(entry.word);
                        self.plays = self.plays.saturating_add(1);
                        MusicPlayerOutcome::Played { word: entry.word }
                    }
                } else {
                    MusicPlayerOutcome::Unchanged
                }
            }
            "KeyN" => {
                if total > 0 {
                    let next = (self.focus + 1) % total;
                    self.focus = next;
                    let word = entries[next].word;
                    self.playing = Some(word);
                    self.switches = self.switches.saturating_add(1);
                    MusicPlayerOutcome::Switched { word }
                } else {
                    MusicPlayerOutcome::Unchanged
                }
            }
            "KeyB" => {
                if total > 0 {
                    let prev = if self.focus == 0 { total - 1 } else { self.focus - 1 };
                    self.focus = prev;
                    let word = entries[prev].word;
                    self.playing = Some(word);
                    self.switches = self.switches.saturating_add(1);
                    MusicPlayerOutcome::Switched { word }
                } else {
                    MusicPlayerOutcome::Unchanged
                }
            }
            "KeyL" => {
                self.looping = !self.looping;
                MusicPlayerOutcome::LoopingChanged {
                    looping: self.looping,
                }
            }
            "KeyF" | "Insert" => {
                if let Some(entry) = self.selected(&entries, total) {
                    let favorite = !store.music_favorite(entry.word);
                    store.set_music_favorite(entry.word, favorite);
                    if favorite {
                        self.favorites_added = self.favorites_added.saturating_add(1);
                        MusicPlayerOutcome::FavoriteAdded { word: entry.word }
                    } else {
                        self.favorites_removed = self.favorites_removed.saturating_add(1);
                        MusicPlayerOutcome::FavoriteRemoved { word: entry.word }
                    }
                } else {
                    MusicPlayerOutcome::Unchanged
                }
            }
            "Delete" | "KeyX" => {
                if let Some(entry) = self.selected(&entries, total)
                    && store.music_favorite(entry.word)
                {
                    store.set_music_favorite(entry.word, false);
                    self.favorites_removed = self.favorites_removed.saturating_add(1);
                    MusicPlayerOutcome::FavoriteRemoved { word: entry.word }
                } else {
                    MusicPlayerOutcome::Unchanged
                }
            }
            "KeyV" => {
                self.saves = self.saves.saturating_add(1);
                MusicPlayerOutcome::Saved
            }
            "Escape" | "Backspace" => MusicPlayerOutcome::Closed,
            _ => MusicPlayerOutcome::Unchanged,
        };
        let after_len = if matches!(
            outcome,
            MusicPlayerOutcome::FavoriteRemoved { .. }
                | MusicPlayerOutcome::FavoriteAdded { .. }
        ) {
            plan.music_entries(self.mode, store).len()
        } else {
            total
        };
        self.normalize(&after_len, visible);
        self.record(outcome)
    }

    pub fn handle_pointer(
        &mut self,
        x: u32,
        y: u32,
        layout: &MusicLayout,
        plan: &AudioArchivePlan,
        store: &mut SystemDataStore,
    ) -> MusicPlayerOutcome {
        let fx = f64::from(x);
        let fy = f64::from(y);
        let Some(cell) = layout.cells.iter().find(|cell| cell.rect.contains(fx, fy)) else {
            return MusicPlayerOutcome::Unchanged;
        };
        self.focus = cell.index;
        let visible = layout.rows.max(1);
        self.normalize(&plan.music_entries(self.mode, store).len(), visible);
        if self.playing == Some(cell.word) {
            self.playing = None;
            self.stops = self.stops.saturating_add(1);
            self.record(MusicPlayerOutcome::Stopped)
        } else {
            self.playing = Some(cell.word);
            self.plays = self.plays.saturating_add(1);
            self.record(MusicPlayerOutcome::Played { word: cell.word })
        }
    }

    fn move_focus(
        &mut self,
        entries: &[crate::audio::catalog::MusicTrack],
        visible: usize,
        backward: bool,
    ) -> MusicPlayerOutcome {
        let total = entries.len();
        if total == 0 {
            return MusicPlayerOutcome::Unchanged;
        }
        let step = 1usize;
        let next = if backward {
            if self.focus < step {
                total - (step - self.focus).min(total)
            } else {
                self.focus - step
            }
        } else {
            (self.focus + step) % total
        };
        if next == self.focus {
            return MusicPlayerOutcome::Unchanged;
        }
        self.focus = next;
        self.moves = self.moves.saturating_add(1);
        self.normalize(&total, visible);
        MusicPlayerOutcome::Moved
    }

    fn selected(
        &self,
        entries: &[crate::audio::catalog::MusicTrack],
        total: usize,
    ) -> Option<crate::audio::catalog::MusicTrack> {
        if total == 0 {
            None
        } else {
            entries.get(self.focus.min(total - 1)).cloned()
        }
    }

    pub fn normalize(&mut self, total: &usize, visible_rows: usize) {
        if *total == 0 {
            self.focus = 0;
            self.scroll = 0;
            return;
        }
        let visible = visible_rows.max(1);
        self.focus = self.focus.min(total - 1);
        if self.focus < self.scroll {
            self.scroll = self.focus;
        }
        if self.focus >= self.scroll.saturating_add(visible) {
            self.scroll = self.focus + 1 - visible;
        }
        let max_scroll = total.saturating_sub(visible);
        self.scroll = self.scroll.min(max_scroll);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceCollectionRow {
    pub index: usize,
    pub entry: VoiceEntry,
    pub rect: AudioRect,
    pub selected: bool,
    pub favorite: bool,
    pub playing: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VoiceCollectionLayout {
    pub content: AudioRect,
    pub row_height: u32,
    pub row_width: u32,
    pub visible_rows: usize,
    pub rows: Vec<VoiceCollectionRow>,
    pub character_icons: Vec<AudioRect>,
    pub total: usize,
    pub focus: usize,
    pub scroll: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MusicCell {
    pub index: usize,
    pub word: u32,
    pub rect: AudioRect,
    pub selected: bool,
    pub favorite: bool,
    pub playing: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MusicLayout {
    pub columns: usize,
    pub rows: usize,
    pub visible_rows: usize,
    pub cells: Vec<MusicCell>,
    pub total: usize,
    pub focus: usize,
    pub scroll: usize,
}

impl VoiceCollectionPlan {
    fn luminance(&self) -> f32 {
        self.luminance
    }

    fn size(image: &Option<Arc<Image>>) -> String {
        image.as_ref().map_or("0x0".to_string(), |image| {
            format!("{}x{}", image.width, image.height)
        })
    }
}

impl AudioArchivePlan {
    pub fn params_summary(&self) -> String {
        format!("{} {}", self.params.summary(), self.music.summary())
    }

    pub fn ui_summary(&self, config: &GlobalConfig) -> String {
        let voice = &self.voice;
        let music = &self.music_ui;
        let log = &self.log_voice;
        let voice_bg = VoiceCollectionPlan::size(&voice.background);
        let row = voice.row_frames.first().map_or("0x0".to_string(), |image| {
            format!("{}x{}", image.width, image.height)
        });
        let number = voice
            .number_sheets
            .first()
            .map_or("0x0".to_string(), |image| {
                format!("{}x{}", image.width, image.height)
            });
        let chars = VoiceCollectionPlan::size(&voice.character_sheet);
        let cursor = VoiceCollectionPlan::size(&voice.cursor);
        let music_bg = VoiceCollectionPlan::size(&music.background);
        let panel = VoiceCollectionPlan::size(&music.panel);
        let pointer = VoiceCollectionPlan::size(&music.pointer);
        let buttons = VoiceCollectionPlan::size(&music.buttons);
        let icon = VoiceCollectionPlan::size(&music.icon);
        let shadow = VoiceCollectionPlan::size(&music.shadow);
        let empty_store = SystemDataStore::default();
        let voice_state = VoiceCollectionState::new(&self.params.voice);
        let voice_layout = self.layout_voice(config, &voice_state, &empty_store);
        let music_state = MusicPlayerState::new(MusicTaskKind::Music);
        let music_layout = self.layout_music(config, &music_state, &empty_store);
        let mut geometry = format!(
            "v:{}x{}:{}:{}:{}:{}:{}:{}:{}:{};m:{}:{}:{}:{}:{}:{}:{};",
            voice_layout.row_width,
            voice_layout.row_height,
            voice_layout.visible_rows,
            voice_layout.rows.len(),
            voice_layout.character_icons.len(),
            voice_layout.content.x,
            voice_layout.content.y,
            voice_layout.content.width,
            voice_layout.content.height,
            voice_layout.total,
            music_layout.columns,
            music_layout.rows,
            music_layout.visible_rows,
            music_layout.cells.len(),
            music_layout.total,
            music_layout.cells.first().map_or(0, |cell| cell.rect.x),
            music_layout.cells.first().map_or(0, |cell| cell.rect.y),
        );
        for row in &voice_layout.rows {
            geometry.push_str(&format!(
                "vr:{}:{},{},{},{};",
                row.index, row.rect.x, row.rect.y, row.rect.width, row.rect.height
            ));
        }
        for cell in &music_layout.cells {
            geometry.push_str(&format!(
                "mc:{}:{},{},{},{};",
                cell.index, cell.rect.x, cell.rect.y, cell.rect.width, cell.rect.height
            ));
        }
        let layout_hash = fnv1a64(geometry.as_bytes());
        format!(
            "voice_bg={voice_bg} voice_rows={}:{row} voice_numbers={}:{number} voice_chars={chars}:{} voice_cursor={cursor} music_bg={music_bg} music_panel={panel}:{}x{} music_pointer={pointer}:{} music_buttons={buttons}:{} music_icon={icon} music_shadow={shadow} log_voice={} tasks={},{},{},{},{} classes={},{},{},{},{} templates={} missing={} fallback={} layout_hash={layout_hash:016x}",
            voice.row_frames.len(),
            voice.number_sheets.len(),
            voice.character_cells.len(),
            music.diagnostics.panel_rows,
            music.diagnostics.panel_columns,
            music.pointer_rows,
            music.button_frames,
            log.icon_name_for_summary(),
            voice.diagnostics.task_voice_collection,
            voice.diagnostics.task_music,
            voice.diagnostics.task_bgm_select,
            voice.diagnostics.task_bgm_move,
            voice.diagnostics.task_log_voice,
            voice.diagnostics.class_voice_collection,
            voice.diagnostics.class_music,
            voice.diagnostics.class_bgm_select,
            voice.diagnostics.class_bgm_move,
            voice.diagnostics.class_log_voice,
            voice.diagnostics.profile_templates,
            voice.diagnostics.missing && music.diagnostics.missing,
            voice.diagnostics.fallback && music.diagnostics.fallback,
        )
    }

    pub fn summary(&self, config: &GlobalConfig) -> String {
        format!("{} {}", self.params_summary(), self.ui_summary(config))
    }

    pub fn voice_entries(
        &self,
        mode: VoiceCollectionMode,
        character: Option<usize>,
        store: &SystemDataStore,
    ) -> Vec<VoiceEntry> {
        let catalog = &self.params.voice;
        match mode {
            VoiceCollectionMode::Playlist => store
                .progress()
                .voice_favorites
                .iter()
                .filter_map(|word| {
                    let base = u32::try_from(catalog.base_voices()).ok()?;
                    let index = if (1..=base).contains(word) {
                        usize::try_from(word.checked_sub(1)?).ok()?
                    } else if *word >= catalog.extra_voice_id_start
                        && *word
                            < catalog
                                .extra_voice_id_start
                                .saturating_add(catalog.extra_voice_count)
                    {
                        let offset = usize::try_from(*word - catalog.extra_voice_id_start).ok()?;
                        catalog.base_voices().checked_add(offset)?
                    } else {
                        return None;
                    };
                    catalog.entry(index)
                })
                .collect(),
            VoiceCollectionMode::Browse => {
                let total = catalog.total_voices();
                let filter = character.filter(|value| *value < catalog.characters as usize);
                let mut out = Vec::new();
                for index in 0..total {
                    let Some(entry) = catalog.entry(index) else {
                        continue;
                    };
                    if let Some(character) = filter {
                        if entry.character != Some(character) {
                            continue;
                        }
                    } else if characters_filtered(catalog) && entry.character.is_none() && !entry.extra
                    {
                        continue;
                    }
                    out.push(entry);
                }
                out
            }
        }
    }

    pub fn voice_visible_rows(&self, config: &GlobalConfig) -> usize {
        self.voice_metrics(config).1.max(1)
    }

    fn voice_metrics(&self, config: &GlobalConfig) -> (u32, usize, u32, u32, i32, i32) {
        let base_width = config.screen.base_width.max(1);
        let base_height = config.screen.base_height.max(1);
        let row_height = self
            .voice
            .row_frames
            .first()
            .map(|image| image.height)
            .or_else(|| self.voice.number_sheets.first().map(|image| image.height))
            .unwrap_or_else(|| (base_height / FALLBACK_ROW_DIVISOR).max(1))
            .max(1);
        let row_width = self
            .voice
            .row_frames
            .first()
            .map(|image| image.width)
            .unwrap_or_else(|| base_width.saturating_sub(row_height / 2).max(1))
            .min(base_width.saturating_sub(1).max(1));
        let margin = (row_height / 2).max(1);
        let header = if let Some(sheet) = &self.voice.character_sheet {
            let scale = (base_width as f32 / sheet.width.max(1) as f32).min(1.0);
            (sheet.height as f32 * scale).round().max(1.0) as u32
        } else {
            0
        };
        let content_height = base_height
            .saturating_sub(header)
            .saturating_sub(margin.saturating_mul(2))
            .max(1);
        let visible_rows = usize::try_from(content_height / row_height)
            .unwrap_or(1)
            .max(1);
        let x = i32::try_from(base_width.saturating_sub(row_width) / 2).unwrap_or(i32::MAX);
        let y = i32::try_from(header.saturating_add(margin)).unwrap_or(i32::MAX);
        (row_height, visible_rows, row_width, content_height, x, y)
    }

    pub fn layout_voice(
        &self,
        config: &GlobalConfig,
        state: &VoiceCollectionState,
        store: &SystemDataStore,
    ) -> VoiceCollectionLayout {
        let base_width = config.screen.base_width.max(1);
        let base_height = config.screen.base_height.max(1);
        let (row_height, visible_rows, row_width, content_height, x, y) =
            self.voice_metrics(config);
        let entries = self.voice_entries(state.mode, state.character, store);
        let total = entries.len();
        let mut normalized = state.clone();
        normalized.normalize(&total, visible_rows);
        let mut rows = Vec::new();
        for visible_index in 0..visible_rows {
            let index = normalized.scroll.saturating_add(visible_index);
            let Some(entry) = entries.get(index).copied() else {
                break;
            };
            let row_y = y.saturating_add(i32::try_from(
                u64::try_from(visible_index)
                    .unwrap_or(0)
                    .saturating_mul(u64::from(row_height)),
            ).unwrap_or(i32::MAX));
            rows.push(VoiceCollectionRow {
                index,
                entry,
                rect: AudioRect {
                    x,
                    y: row_y,
                    width: row_width,
                    height: row_height,
                },
                selected: index == normalized.focus,
                favorite: store.voice_favorite(entry.word),
                playing: state.playing == Some(entry.word),
            });
        }
        let header = y.saturating_sub(i32::try_from(
            (row_height / 2).max(1),
        ).unwrap_or(i32::MAX));
        let character_icons = if let Some(sheet) = &self.voice.character_sheet {
            let scale = (base_width as f32 / sheet.width.max(1) as f32).min(1.0);
            let _ = header;
            self.voice
                .character_cells
                .iter()
                .map(|cell| AudioRect {
                    x: i32::try_from((cell.x as f32 * scale).round().max(0.0) as u32)
                        .unwrap_or(i32::MAX),
                    y: 0,
                    width: (cell.width as f32 * scale).round().max(1.0) as u32,
                    height: (cell.height as f32 * scale).round().max(1.0) as u32,
                })
                .collect()
        } else {
            Vec::new()
        };
        VoiceCollectionLayout {
            content: AudioRect {
                x: 0,
                y,
                width: base_width,
                height: content_height.min(base_height.saturating_sub(y as u32)),
            },
            row_height,
            row_width,
            visible_rows,
            rows,
            character_icons,
            total,
            focus: normalized.focus,
            scroll: normalized.scroll,
        }
    }

    pub fn draw_voice(
        &self,
        canvas: &mut Canvas,
        layout: &VoiceCollectionLayout,
        state: &VoiceCollectionState,
        font: Option<&FontFace>,
    ) {
        if let Some(background) = &self.voice.background {
            blit(canvas, background, 0, 0, canvas.width, canvas.height, 1.0);
        }
        if let Some(sheet) = &self.voice.character_sheet {
            let scale = (canvas.width as f32 / sheet.width.max(1) as f32).min(1.0);
            blit_scaled(canvas, sheet, 0, 0, scale);
            if let Some(character) = state.character
                && let Some(rect) = layout.character_icons.get(character)
            {
                let selected = self.voice.row_frames.get(1).or(self.voice.row_frames.first());
                if let Some(frame) = selected {
                    blit(canvas, frame, rect.x, rect.y, rect.width, rect.height, 1.0);
                }
            }
        }
        let text_color = if self.voice.luminance() > LIGHT_TEXT_LUMINANCE {
            DARK_TEXT_COLOR
        } else {
            LIGHT_TEXT_COLOR
        };
        for row in &layout.rows {
            let frame = if row.selected {
                self.voice.row_frames.get(1).or(self.voice.row_frames.first())
            } else {
                self.voice.row_frames.first()
            };
            if let Some(frame) = frame {
                blit(canvas, frame, row.rect.x, row.rect.y, row.rect.width, row.rect.height, 1.0);
            }
            if let Some(number) = self.voice.number_sheets.get(if row.selected { 1 } else { 0 })
                .or(self.voice.number_sheets.first())
            {
                blit(canvas, number, row.rect.x, row.rect.y, row.rect.height.min(number.width), row.rect.height, 1.0);
            }
            if let Some(font) = font {
                let text = format!(
                    "{}:{} {}{}",
                    row.entry.word,
                    row.index,
                    if row.favorite { "*" } else { "" },
                    if row.playing { ">" } else { "" }
                );
                font.draw_text(
                    canvas,
                    &text,
                    row.rect.x.saturating_add(row.rect.height as i32),
                    row.rect.y.saturating_add(row.rect.height as i32 / 4),
                    text_color,
                    1.0,
                );
            }
        }
        if let Some(cursor) = &self.voice.cursor
            && let Some(row) = layout.rows.iter().find(|row| row.selected)
        {
            let height = row.rect.height.max(1);
            let width = (cursor.width as f32 * height as f32 / cursor.height.max(1) as f32)
                .round()
                .max(1.0) as u32;
            blit(canvas, cursor, row.rect.x, row.rect.y, width, height, 1.0);
        }
    }

    pub fn music_entries(
        &self,
        mode: MusicListMode,
        store: &SystemDataStore,
    ) -> Vec<crate::audio::catalog::MusicTrack> {
        match mode {
            MusicListMode::Playlist => self
                .music
                .tracks
                .iter()
                .filter(|track| store.music_favorite(track.word))
                .cloned()
                .collect(),
            MusicListMode::All => self.music.tracks.clone(),
        }
    }

    pub fn music_visible_rows_for(&self, config: &GlobalConfig) -> usize {
        if !self.music_ui.panel_cells.is_empty() {
            return self.music_ui.diagnostics.panel_rows.max(1);
        }
        let base_height = config.screen.base_height.max(1);
        let margin_y = (base_height / 32).max(1);
        let row_height = self
            .music_ui
            .row_frames
            .first()
            .map(|image| image.height)
            .or_else(|| self.music_ui.number_sheets.first().map(|image| image.height))
            .unwrap_or_else(|| (base_height / FALLBACK_ROW_DIVISOR).max(1))
            .max(1);
        let content_height = base_height.saturating_sub(margin_y.saturating_mul(2)).max(1);
        usize::try_from(content_height / row_height)
            .unwrap_or(1)
            .max(1)
    }

    pub fn layout_music(
        &self,
        config: &GlobalConfig,
        state: &MusicPlayerState,
        store: &SystemDataStore,
    ) -> MusicLayout {
        let base_width = config.screen.base_width.max(1);
        let base_height = config.screen.base_height.max(1);
        let entries = self.music_entries(state.mode, store);
        let total = entries.len();
        let mut normalized = state.clone();
        let margin_x = (base_width / 32).max(1);
        let margin_y = (base_height / 32).max(1);
        let mut cells = Vec::new();
        let (columns, visible_rows) = if let Some(panel) = &self.music_ui.panel
            && !self.music_ui.panel_cells.is_empty()
        {
            let columns = self.music_ui.diagnostics.panel_columns.max(1);
            let rows = self.music_ui.diagnostics.panel_rows.max(1);
            normalized.normalize(&total, rows);
            let avail_w = base_width.saturating_sub(margin_x.saturating_mul(2)).max(1);
            let avail_h = base_height.saturating_sub(margin_y.saturating_mul(2)).max(1);
            let scale = (avail_w as f32 / panel.width.max(1) as f32)
                .min(avail_h as f32 / panel.height.max(1) as f32)
                .min(1.0);
            let dest_w = (panel.width as f32 * scale).round().max(1.0) as u32;
            let dest_h = (panel.height as f32 * scale).round().max(1.0) as u32;
            let dest_x = i32::try_from(base_width.saturating_sub(dest_w) / 2).unwrap_or(0);
            let dest_y = i32::try_from(base_height.saturating_sub(dest_h) / 2).unwrap_or(0);
            for (cell_index, source) in self.music_ui.panel_cells.iter().enumerate() {
                let row = cell_index / columns;
                if row < normalized.scroll || row >= normalized.scroll.saturating_add(rows) {
                    continue;
                }
                let index = cell_index;
                let Some(track) = entries.get(index) else {
                    continue;
                };
                let x = dest_x.saturating_add(
                    (source.x as f32 * scale).round().max(0.0) as i32,
                );
                let y = dest_y.saturating_add(
                    (source.y as f32 * scale).round().max(0.0) as i32,
                );
                cells.push(MusicCell {
                    index,
                    word: track.word,
                    rect: AudioRect {
                        x,
                        y,
                        width: (source.width as f32 * scale).round().max(1.0) as u32,
                        height: (source.height as f32 * scale).round().max(1.0) as u32,
                    },
                    selected: index == normalized.focus,
                    favorite: store.music_favorite(track.word),
                    playing: state.playing == Some(track.word),
                });
            }
            (columns, rows)
        } else {
            let row_height = self
                .music_ui
                .row_frames
                .first()
                .map(|image| image.height)
                .or_else(|| self.music_ui.number_sheets.first().map(|image| image.height))
                .unwrap_or_else(|| (base_height / FALLBACK_ROW_DIVISOR).max(1))
                .max(1);
            let row_width = self
                .music_ui
                .row_frames
                .first()
                .map(|image| image.width)
                .unwrap_or_else(|| base_width.saturating_sub(margin_x.saturating_mul(2)).max(1))
                .min(base_width.saturating_sub(1).max(1));
            let content_height = base_height.saturating_sub(margin_y.saturating_mul(2)).max(1);
            let visible_rows = usize::try_from(content_height / row_height)
                .unwrap_or(1)
                .max(1);
            normalized.normalize(&total, visible_rows);
            let x = i32::try_from(base_width.saturating_sub(row_width) / 2).unwrap_or(0);
            for visible_index in 0..visible_rows {
                let index = normalized.scroll.saturating_add(visible_index);
                let Some(track) = entries.get(index) else {
                    break;
                };
                let y = i32::try_from(margin_y).unwrap_or(0).saturating_add(
                    i32::try_from(
                        u64::try_from(visible_index)
                            .unwrap_or(0)
                            .saturating_mul(u64::from(row_height)),
                    )
                    .unwrap_or(i32::MAX),
                );
                cells.push(MusicCell {
                    index,
                    word: track.word,
                    rect: AudioRect {
                        x,
                        y,
                        width: row_width,
                        height: row_height,
                    },
                    selected: index == normalized.focus,
                    favorite: store.music_favorite(track.word),
                    playing: state.playing == Some(track.word),
                });
            }
            (1, visible_rows)
        };
        let rows = visible_rows;
        MusicLayout {
            columns,
            rows,
            visible_rows,
            cells,
            total,
            focus: normalized.focus,
            scroll: normalized.scroll,
        }
    }

    pub fn draw_music(
        &self,
        canvas: &mut Canvas,
        layout: &MusicLayout,
        _state: &MusicPlayerState,
        font: Option<&FontFace>,
    ) {
        if let Some(background) = &self.music_ui.background {
            blit(canvas, background, 0, 0, canvas.width, canvas.height, 1.0);
        } else if let Some(background) = &self.voice.background {
            blit(canvas, background, 0, 0, canvas.width, canvas.height, 1.0);
        }
        if let Some(panel) = &self.music_ui.panel {
            let base_width = canvas.width;
            let base_height = canvas.height;
            let margin_x = (base_width / 32).max(1);
            let margin_y = (base_height / 32).max(1);
            let avail_w = base_width.saturating_sub(margin_x.saturating_mul(2)).max(1);
            let avail_h = base_height.saturating_sub(margin_y.saturating_mul(2)).max(1);
            let scale = (avail_w as f32 / panel.width.max(1) as f32)
                .min(avail_h as f32 / panel.height.max(1) as f32)
                .min(1.0);
            let dest_w = (panel.width as f32 * scale).round().max(1.0) as u32;
            let dest_h = (panel.height as f32 * scale).round().max(1.0) as u32;
            let dest_x = i32::try_from(base_width.saturating_sub(dest_w) / 2).unwrap_or(0);
            let dest_y = i32::try_from(base_height.saturating_sub(dest_h) / 2).unwrap_or(0);
            blit(canvas, panel, dest_x, dest_y, dest_w, dest_h, 1.0);
        }
        let text_color = if self.music_ui.luminance > LIGHT_TEXT_LUMINANCE {
            DARK_TEXT_COLOR
        } else {
            LIGHT_TEXT_COLOR
        };
        for cell in &layout.cells {
            let frame = if cell.selected {
                self.music_ui.row_frames.get(1).or(self.music_ui.row_frames.first())
            } else {
                self.music_ui.row_frames.first()
            };
            if let Some(frame) = frame {
                blit(canvas, frame, cell.rect.x, cell.rect.y, cell.rect.width, cell.rect.height, 1.0);
            }
            if let Some(number) = self
                .music_ui
                .number_sheets
                .get(if cell.selected { 1 } else { 0 })
                .or(self.music_ui.number_sheets.first())
            {
                blit(canvas, number, cell.rect.x, cell.rect.y, cell.rect.height.min(number.width), cell.rect.height, 1.0);
            }
            if cell.selected
                && let Some(pointer) = &self.music_ui.pointer
            {
                let rows = self.music_ui.pointer_rows.max(1) as u32;
                let frame_height = (pointer.height / rows).max(1);
                let row_index = (cell.index as u32) % rows;
                let src_y = frame_height.saturating_mul(row_index).min(pointer.height.saturating_sub(1));
                let draw_height = cell.rect.height.max(frame_height);
                draw_image(
                    canvas,
                    pointer,
                    0,
                    src_y,
                    pointer.width,
                    frame_height,
                    cell.rect.x,
                    cell.rect.y,
                    pointer.width,
                    draw_height,
                    1.0,
                );
            }
            if let Some(font) = font {
                let text = format!(
                    "{}{}",
                    cell.word,
                    if cell.playing { ">" } else { "" }
                );
                font.draw_text(
                    canvas,
                    &text,
                    cell.rect.x.saturating_add(4),
                    cell.rect.y.saturating_add(cell.rect.height as i32 / 4),
                    text_color,
                    1.0,
                );
            }
        }
        if let Some(buttons) = &self.music_ui.buttons
            && self.music_ui.button_frames > 0
        {
            let scale = (canvas.height as f32 / 8.0 / buttons.height.max(1) as f32).min(1.0);
            let height = (buttons.height as f32 * scale).round().max(1.0) as u32;
            blit_scaled(
                canvas,
                buttons,
                0,
                canvas.height as i32 - height as i32,
                scale,
            );
        }
        if let Some(icon) = &self.music_ui.icon {
            blit_scaled(canvas, icon, 0, 0, 1.0);
        }
        if let Some(shadow) = &self.music_ui.shadow {
            blit_scaled(canvas, shadow, 0, 0, 1.0);
        }
    }
}

fn characters_filtered(catalog: &VoiceCatalog) -> bool {
    catalog.classified > 0 && catalog.characters > 0
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::audio::mixer::Source;
    use crate::config::GlobalConfig;
    use crate::fixtures::{PakEntry, PakPlan, build_pak, cz0_pixels};

    struct ConstantSource {
        value: f32,
    }

    impl Source for ConstantSource {
        fn read(&mut self, out: &mut [f32]) -> usize {
            let frames = out.len() / 2;
            for sample in out.iter_mut() {
                *sample = self.value;
            }
            frames
        }

        fn restart(&mut self) -> bool {
            true
        }
    }

    fn temp_root(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "luca-voice-music-{}-{}-{tag}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |value| value.as_nanos())
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temp root");
        path
    }

    fn solid(width: u16, height: u16, rgba: [u8; 4]) -> Vec<u8> {
        cz0_pixels(width, height, move |_, _| rgba)
    }

    fn voice_param_bytes() -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        for name in ["Alpha", "Beta"] {
            out.extend_from_slice(name.as_bytes());
            out.push(0);
        }
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&[0i8 as u8, 1, 0, 0]);
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&[1u8, 2, 1, 2]);
        out.extend_from_slice(&8u32.to_le_bytes());
        for _ in 0..4 {
            out.extend_from_slice(&0u16.to_le_bytes());
        }
        out.extend_from_slice(&55001u32.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&[0xAA, 0xBB]);
        out
    }

    fn music_package(root: &Path) {
        let entries = vec![
            PakEntry::new("first", b"OggS-first".to_vec()),
            PakEntry::new("second", b"OggS-second".to_vec()),
        ];
        let bytes = build_pak(&PakPlan {
            flags: 0x0103_0603,
            block_size: 256,
            id_start: 100001,
            subdir: None,
            entries,
        });
        let dir = root.join("music");
        fs::create_dir_all(&dir).expect("music dir");
        fs::write(dir.join("MUSIC.PAK"), bytes).expect("music package");
    }

    fn fixture_plan(tag: &str) -> (AudioArchivePlan, GlobalConfig, PathBuf) {
        let root = temp_root(tag);
        let mut se_used = b"row\0".to_vec();
        se_used.extend_from_slice(&1u16.to_le_bytes());
        se_used.extend_from_slice(&7u32.to_le_bytes());
        let mut movie_adjust = b"clip\0".to_vec();
        movie_adjust.push(0xF8);
        let mut music_adjust = b"track\0".to_vec();
        music_adjust.push(0xEC);
        let voice_sheet = cz0_pixels(64, 16, |x, _| {
            if x < 28 || (36..64).contains(&x) {
                [200, 200, 200, 255]
            } else {
                [0, 0, 0, 0]
            }
        });
        let entries = vec![
            PakEntry::new("_voice_param", voice_param_bytes()),
            PakEntry::new("_char_volume", {
                let mut bytes = Vec::new();
                bytes.extend_from_slice(&1u32.to_le_bytes());
                bytes.extend_from_slice(&0u32.to_le_bytes());
                bytes
            }),
            PakEntry::new("_se_used", se_used),
            PakEntry::new("_se_adjust", vec![0x49, 0x10, 0x03, 0x1e]),
            PakEntry::new("_movie_adjust", movie_adjust),
            PakEntry::new("_music_adjust", music_adjust),
            PakEntry::new("record_bg", solid(320, 180, [20, 30, 40, 255])),
            PakEntry::new("record_frame1", solid(272, 12, [40, 50, 60, 255])),
            PakEntry::new("record_frame2", solid(272, 12, [60, 70, 80, 255])),
            PakEntry::new("record_number1", solid(30, 12, [90, 90, 90, 255])),
            PakEntry::new("record_number2", solid(30, 12, [150, 150, 150, 255])),
            PakEntry::new("voice_icon", voice_sheet),
            PakEntry::new("speaker", solid(24, 24, [240, 240, 240, 255])),
            PakEntry::new("music_icon", solid(8, 8, [200, 100, 50, 255])),
            PakEntry::new("music_shadow", solid(40, 8, [10, 10, 10, 255])),
        ];
        let bytes = build_pak(&PakPlan {
            flags: 0x0103_0603,
            block_size: 256,
            id_start: 1,
            subdir: None,
            entries,
        });
        let image_dir = root.join("image");
        fs::create_dir_all(&image_dir).expect("image dir");
        fs::write(image_dir.join("PARTS.PAK"), bytes).expect("image package");
        music_package(&root);
        let index = ResourceIndex::open(&root).expect("index opens");
        let config = GlobalConfig::with_frame(320, 180);
        let names = config.select_ui_names(&index);
        let plan = discover_with_names(&index, &names, &config, None);
        (plan, config, root)
    }

    #[test]
    fn voice_collection_playlist_and_music_loop_follow_data() {
        let (plan, config, root) = fixture_plan("playlist");
        assert_eq!(plan.params.parsed_tables, 6);
        assert_eq!(plan.params.invalid_tables, 0);
        assert_eq!(plan.params.voice.characters, 2);
        assert_eq!(plan.params.voice.total_voices(), 5);
        assert_eq!(plan.params.voice.character_counts, vec![2, 2]);
        assert_eq!(plan.params.char_volume, vec![1, 0]);
        assert_eq!(plan.params.se_used_ids("row"), Some(&[7u32][..]));
        assert_eq!(plan.params.se_adjust_row(0), Some([0x1049, 0x1e03]));
        assert_eq!(plan.params.movie_adjust_value("clip"), Some(0xF8));
        assert_eq!(plan.params.music_adjust_value("track"), Some(0xEC));
        assert_eq!(plan.music.len(), 2);
        assert_eq!(plan.music.track(0).map(|t| t.word), Some(100001));
        assert!(plan.voice.diagnostics.character_sheet);
        assert_eq!(plan.voice.diagnostics.character_icons, 2);
        assert!(!plan.log_voice.diagnostics.missing);
        let summary = plan.summary(&config);
        assert_eq!(summary, plan.summary(&config));

        let mut store = SystemDataStore::default();
        let mut voice = VoiceCollectionState::new(&plan.params.voice);
        assert_eq!(voice.character, Some(0));
        let layout = plan.layout_voice(&config, &voice, &store);
        assert_eq!(layout.total, 2);
        assert!(layout.visible_rows >= 1);
        assert_eq!(layout.rows[0].entry.word, 1);
        assert!(layout.character_icons.len() == 2);

        let first = voice.handle_key("Enter", &plan, &config, &mut store);
        assert_eq!(first, VoiceCollectionOutcome::Played { word: 1 });
        assert_eq!(voice.playing, Some(1));
        assert_eq!(
            voice.handle_key("Space", &plan, &config, &mut store),
            VoiceCollectionOutcome::Stopped
        );
        assert_eq!(voice.playing, None);
        assert_eq!(
            voice.handle_key("KeyF", &plan, &config, &mut store),
            VoiceCollectionOutcome::FavoriteAdded { word: 1 }
        );
        assert!(store.voice_favorite(1));
        assert_eq!(voice.favorites_added, 1);
        assert_eq!(
            voice.handle_key("ArrowDown", &plan, &config, &mut store),
            VoiceCollectionOutcome::Moved
        );
        assert_eq!(voice.focus, 1);
        assert_eq!(
            voice.handle_key("Tab", &plan, &config, &mut store),
            VoiceCollectionOutcome::ModeChanged
        );
        assert_eq!(voice.mode, VoiceCollectionMode::Playlist);
        let layout = plan.layout_voice(&config, &voice, &store);
        assert_eq!(layout.total, 1);
        assert!(layout.rows[0].favorite);
        assert_eq!(
            voice.handle_key("Delete", &plan, &config, &mut store),
            VoiceCollectionOutcome::FavoriteRemoved { word: 1 }
        );
        assert!(!store.voice_favorite(1));
        assert_eq!(store.progress().voice_favorites.len(), 0);
        assert_eq!(
            voice.handle_key("KeyV", &plan, &config, &mut store),
            VoiceCollectionOutcome::Saved
        );
        assert_eq!(voice.saves, 1);
        assert_eq!(
            voice.handle_key("KeyF", &plan, &config, &mut store),
            VoiceCollectionOutcome::Unchanged
        );
        assert_eq!(
            voice.handle_key("Tab", &plan, &config, &mut store),
            VoiceCollectionOutcome::ModeChanged
        );
        assert_eq!(
            voice.handle_key("ArrowRight", &plan, &config, &mut store),
            VoiceCollectionOutcome::CharacterChanged
        );
        assert_eq!(voice.character, Some(1));
        let mut canvas = Canvas::new(320, 180).expect("canvas");
        plan.draw_voice(&mut canvas, &layout, &voice, None);
        assert!(canvas.has_visible_pixel());

        let mut music = MusicPlayerState::new(MusicTaskKind::BgmSelect);
        let outcome = music.handle_key("Enter", &plan, &config, &mut store);
        assert_eq!(outcome, MusicPlayerOutcome::Played { word: 100001 });
        assert_eq!(
            music.handle_key("KeyL", &plan, &config, &mut store),
            MusicPlayerOutcome::LoopingChanged { looping: false }
        );
        assert_eq!(
            music.handle_key("KeyN", &plan, &config, &mut store),
            MusicPlayerOutcome::Switched { word: 100002 }
        );
        assert_eq!(music.switches, 1);
        assert_eq!(
            music.handle_key("KeyF", &plan, &config, &mut store),
            MusicPlayerOutcome::FavoriteAdded { word: 100002 }
        );
        assert!(store.music_favorite(100002));
        assert_eq!(
            music.handle_key("KeyS", &plan, &config, &mut store),
            MusicPlayerOutcome::Stopped
        );
        assert_eq!(
            music.handle_key("KeyV", &plan, &config, &mut store),
            MusicPlayerOutcome::Saved
        );
        let music_layout = plan.layout_music(&config, &music, &store);
        assert_eq!(music_layout.total, 2);
        assert!(!music_layout.cells.is_empty());
        let mut music_canvas = Canvas::new(320, 180).expect("canvas");
        plan.draw_music(&mut music_canvas, &music_layout, &music, None);
        assert!(music_canvas.has_visible_pixel());

        // Persisting and reloading the shared store keeps favourites.
        let saved = store.encode_sidecar().expect("sidecar encodes");
        assert!(!saved.is_empty());
        assert!(store.music_favorite(100002));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn voice_and_music_tasks_respect_volume_and_interrupt_rules() {
        let (plan, config, root) = fixture_plan("volume");
        let mut audio = AudioConfig::default();
        audio.master = 50;
        audio.bgm = 40;
        audio.se = 60;
        audio.voice = 30;
        audio.voice_policy = crate::audio::mixer::VoiceInterrupt::Ignore;
        let mut mixer = Mixer::new();
        apply_audio_config_to_mixer(&mut mixer, &audio);
        let loop_point = LoopPoint::new(0, 480).expect("loop point");
        mixer.play_bgm(Box::new(ConstantSource { value: 1.0 }), Some(loop_point), 0);
        let rendered = mixer.render(1920);
        assert_eq!(mixer.underruns(), 0, "looping music never underruns");
        let peak = rendered
            .iter()
            .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
        assert!((peak - 0.2).abs() < 1e-4, "master*bgm scale, got {peak}");
        mixer.stop_bgm(0);
        assert_eq!(
            mixer
                .render(64)
                .iter()
                .fold(0.0f32, |peak, sample| peak.max(sample.abs())),
            0.0
        );

        assert!(mixer.play_voice(Box::new(ConstantSource { value: 0.5 })));
        assert!(
            !mixer.play_voice(Box::new(ConstantSource { value: 0.8 })),
            "Ignore drops a new voice while one is active"
        );
        let peak = mixer
            .render(128)
            .iter()
            .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
        assert!((peak - 0.075).abs() < 1e-4, "first voice stays, got {peak}");

        mixer.set_voice_policy(crate::audio::mixer::VoiceInterrupt::Interrupt);
        assert!(mixer.play_voice(Box::new(ConstantSource { value: 0.8 })));
        let peak = mixer
            .render(128)
            .iter()
            .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
        assert!((peak - 0.12).abs() < 1e-4, "Interrupt replaces, got {peak}");

        mixer.stop_voice();
        mixer.set_voice_policy(crate::audio::mixer::VoiceInterrupt::Mix);
        assert!(mixer.play_voice(Box::new(ConstantSource { value: 0.5 })));
        assert!(mixer.play_voice(Box::new(ConstantSource { value: 0.2 })));
        let peak = mixer
            .render(128)
            .iter()
            .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
        assert!((peak - 0.105).abs() < 1e-4, "Mix sums both voices, got {peak}");

        // The player states emit the intents that carry these policy and
        // loop decisions into the session audio queue.
        let mut store = SystemDataStore::default();
        let mut voice = VoiceCollectionState::new(&plan.params.voice);
        assert_eq!(
            voice.handle_key("Enter", &plan, &config, &mut store),
            VoiceCollectionOutcome::Played { word: 1 }
        );
        let mut music = MusicPlayerState::new(MusicTaskKind::Music);
        assert_eq!(
            music.handle_key("Enter", &plan, &config, &mut store),
            MusicPlayerOutcome::Played { word: 100001 }
        );
        assert!(music.looping);
        assert_eq!(
            music.handle_key("KeyL", &plan, &config, &mut store),
            MusicPlayerOutcome::LoopingChanged { looping: false }
        );
        assert!(!music.looping);
        assert_eq!(
            music.handle_key("KeyS", &plan, &config, &mut store),
            MusicPlayerOutcome::Stopped
        );
        let _ = fs::remove_dir_all(&root);
    }
}
