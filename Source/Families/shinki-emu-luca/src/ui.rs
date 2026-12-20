//! Engine-generic presentation for the boot, title, in-game and system UI.
//!
//! Assets are discovered from the configured entry-name selection, the
//! executable's task references and the pixel structure of the resources
//! themselves; layout defaults come from [`GlobalConfig`]. Unmatched
//! categories are recorded in [`UiDiagnostics`] instead of failing silently,
//! and no entry name, geometry or colour of a particular work is assumed.

use std::sync::Arc;

use crate::config::GlobalConfig;
use crate::cz::Image;
use crate::exe::EngineProfile;
use crate::oracle::trace::{self, TraceKind};
use crate::profile::ResourceIndex;
use crate::scene::canvas::Canvas;
use crate::text::render::FontFace;

pub mod backlog;
pub mod boot_logo;
pub mod gallery;
pub mod hud;
pub mod input;
pub mod message_win;
pub mod options;
pub mod save_load;
pub mod voice_music;
pub mod select;
pub mod system_menu;
pub mod title;
pub use backlog::{
    BacklogDiagnostics, BacklogEntry, BacklogEntryLayout, BacklogKind, BacklogLayout, BacklogPlan,
};
pub use boot_logo::{BootLogoPlan, BootLogoTiming};
pub use gallery::{
    GalleryAction, GalleryCatalog, GalleryDiagnostics, GalleryItem, GalleryLayout, GalleryMode,
    GalleryOutcome, GalleryPage, GalleryPlan, GalleryRect, GalleryState, GalleryVisuals,
};
pub use hud::{
    HudAction, HudButton, HudButtonLayout, HudButtonState, HudControlPlan, HudDiagnostics,
    HudLayout, HudSkin,
};
pub use message_win::{
    MessageWindowDiagnostics, MessageWindowLayout, MessageWindowPlan, WindowRect,
};
pub use options::{
    OptionsAction, OptionsControlKind, OptionsDiagnostics, OptionsLayout, OptionsOutcome,
    OptionsPageKind, OptionsPlan, OptionsRect, OptionsSetting, OptionsState,
};
pub use save_load::{
    AutosaveIndicator, SaveConfirmKind, SaveLoadAction, SaveLoadDiagnostics, SaveLoadLayout,
    SaveLoadMode, SaveLoadOutcome, SaveLoadPlan, SaveLoadState, SaveSlotView,
};
pub use select::{
    SelectDiagnostics, SelectItemLayout, SelectLayout, SelectPlan, SelectState,
};
pub use voice_music::{
    AudioArchivePlan, AudioRect, LogVoiceDiagnostics, LogVoicePlan, MusicCell, MusicLayout,
    MusicListMode, MusicPlayerOutcome, MusicPlayerState, MusicTaskKind, MusicUiDiagnostics,
    MusicUiPlan, VoiceCollectionDiagnostics, VoiceCollectionLayout, VoiceCollectionMode,
    VoiceCollectionOutcome, VoiceCollectionPlan, VoiceCollectionRow, VoiceCollectionState,
};
pub use title::{
    TitleAnimationPlan, TitleAudioPlan, TitleDiagnostics, TitleLayerRef, TitleMenuAction,
    TitleMovieLayer, TitleRole, draw_title, draw_title_animated,
};
pub use system_menu::{
    LanguageListLayout, LanguageListOutcome, LanguageListState, SystemMenuAction,
    SystemMenuConfirmKind, SystemMenuDiagnostics, SystemMenuItem, SystemMenuLayout,
    SystemMenuLayoutKind, SystemMenuOutcome, SystemMenuPlan, SystemMenuState, SystemRect,
};

/// One image placed at a position on the frame.
#[derive(Clone)]
pub struct PlacedImage {
    pub image: Arc<Image>,
    pub x: i32,
    pub y: i32,
    pub scale: f32,
}

/// Source rectangle inside an atlas or sprite sheet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Destination rectangle on the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DestRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// One item of the title menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MenuItem {
    /// Hit rectangle used for pointer input and selection highlight.
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    /// Unselected label cell in the menu sheet.
    pub normal: SourceRect,
    /// Selected label cell when the sheet carries separate state columns.
    pub selected: Option<SourceRect>,
    pub normal_dest: DestRect,
    pub selected_dest: Option<DestRect>,
}

/// Title menu sheet, either a horizontal row of labels or a grid of rows and
/// state columns.
pub struct MenuStrip {
    pub image: Arc<Image>,
    pub scale: f32,
    pub items: Vec<MenuItem>,
    /// Whether the selected item is marked with a translucent highlight box.
    pub selection_box: bool,
}

/// Categories reported as missing during frontend asset discovery.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UiDiagnostics {
    pub boot_logos: usize,
    pub boot_fallbacks: usize,
    pub missing_boot_logo: bool,
    pub missing_title_background: bool,
    pub missing_title_logo: bool,
    pub missing_title_menu: bool,
    pub missing_title_menu_background: bool,
    pub missing_title_glow: bool,
    pub missing_title_arrow: bool,
    pub missing_title_bar: bool,
    pub missing_title_copyright: bool,
    pub title_references: usize,
    pub title_fallback: bool,
    pub message_window_frames: usize,
    pub missing_message_window: bool,
    pub message_window_fallback: bool,
    pub hud_buttons: usize,
    pub missing_hud: bool,
    pub select_states: usize,
    pub missing_select: bool,
    pub select_fallback: bool,
    pub backlog_bar: bool,
    pub backlog_background: bool,
    pub missing_backlog: bool,
    pub options_tabs: usize,
    pub missing_options: bool,
    pub save_load_pages: usize,
    pub save_load_labels: usize,
    pub missing_save_load: bool,
    pub gallery_pages: usize,
    pub gallery_items: usize,
    pub missing_gallery: bool,
    pub voice_entries: usize,
    pub music_tracks: usize,
    pub missing_audio_archive: bool,
    pub system_menu_items: usize,
    pub missing_system_menu: bool,
    pub missing_body_font: bool,
}

impl UiDiagnostics {
    /// Number of optional categories that could not be found.
    pub fn missing_count(&self) -> usize {
        [
            self.missing_boot_logo,
            self.missing_title_background,
            self.missing_title_logo,
            self.missing_title_menu,
            self.missing_title_menu_background,
            self.missing_title_glow,
            self.missing_title_arrow,
            self.missing_title_bar,
            self.missing_title_copyright,
            self.missing_message_window,
            self.missing_hud,
            self.missing_select,
            self.missing_backlog,
            self.missing_audio_archive,
            self.missing_body_font,
        ]
        .into_iter()
        .filter(|missing| *missing)
        .count()
    }
}

/// Clickable/highlight arrow sheet carried by the title task.
pub struct ArrowSheet {
    pub image: Arc<Image>,
    pub scale: f32,
}

/// Everything the title screen needs.
pub struct TitleScreen {
    pub background: Option<PlacedImage>,
    pub background_id: Option<u16>,
    pub background_name: Option<String>,
    pub logo: Option<PlacedImage>,
    pub logo_glow: Option<PlacedImage>,
    pub bar: Option<PlacedImage>,
    pub bar_alpha: f32,
    pub menu_background: Option<PlacedImage>,
    pub menu: Option<MenuStrip>,
    pub menu_selected: Option<Arc<Image>>,
    pub menu_glow: Option<Arc<Image>>,
    pub arrow: Option<ArrowSheet>,
    pub copyright: Vec<PlacedImage>,
    pub effects: Vec<TitleLayerRef>,
    pub movies: Vec<TitleMovieLayer>,
    pub animation: TitleAnimationPlan,
    pub audio: TitleAudioPlan,
    pub menu_routes: Vec<TitleMenuAction>,
    pub transition_ticks: u32,
    pub items: Vec<MenuItem>,
    pub design_scale: f32,
    pub band_y: i32,
}

/// Assets used by the frontend and the in-game overlay.
pub struct UiPack {
    pub boot_logo: BootLogoPlan,
    pub title: Option<TitleScreen>,
    pub message_window: MessageWindowPlan,
    pub hud: HudControlPlan,
    pub select: SelectPlan,
    pub backlog: BacklogPlan,
    pub options: OptionsPlan,
    pub save_load: SaveLoadPlan,
    pub gallery: GalleryPlan,
    pub audio_archive: AudioArchivePlan,
    pub system_menu: SystemMenuPlan,
    pub diagnostics: UiDiagnostics,
    pub body_font: Option<FontFace>,
}

impl UiPack {
    /// Discover engine assets from the resources of the running game.
    pub fn load(
        index: &ResourceIndex,
        frame_width: u32,
        frame_height: u32,
        profile: Option<&EngineProfile>,
    ) -> Self {
        let config = GlobalConfig::with_frame(frame_width, frame_height);
        Self::load_with_config(index, &config, profile)
    }

    /// Discover engine assets using the configured language, base resolution
    /// and font/text settings.
    pub fn load_with_config(
        index: &ResourceIndex,
        config: &GlobalConfig,
        profile: Option<&EngineProfile>,
    ) -> Self {
        let names = trace::with_purpose("discovery", || config.select_ui_names(index));
        let frame_width = config.screen.base_width;
        let frame_height = config.screen.base_height;
        let mut diagnostics = UiDiagnostics::default();
        let boot_logo = trace::with_purpose("boot", || {
            boot_logo::discover_with_names(index, &names, profile, frame_width, frame_height)
        });
        trace_boot_diagnostics("boot", &boot_logo.diagnostics);
        diagnostics.boot_logos = boot_logo.entries.len();
        diagnostics.boot_fallbacks = boot_logo.diagnostics.fallback_count();
        let title_discovery = trace::with_purpose("title", || {
            title::discover_with_names_layout(
                index,
                &names,
                frame_width,
                frame_height,
                profile,
                &config.layout,
            )
        });
        trace_title_diagnostics("title", &title_discovery.diagnostics);
        let title = title_discovery.screen;

        let title_diagnostics = title_discovery.diagnostics;
        let message_window = trace::with_purpose("menu", || {
            message_win::discover_with_names(index, &names, config, profile)
        });
        trace_menu_diagnostics("menu", &message_window.diagnostics);
        let hud = trace::with_purpose("hud", || {
            hud::discover_with_names(index, &names, config, profile)
        });
        trace_hud_diagnostics("hud", &hud.diagnostics);
        let select = trace::with_purpose("select", || {
            select::discover_with_names(index, &names, config, profile)
        });
        trace_select_diagnostics("select", &select.diagnostics);
        let backlog = trace::with_purpose("backlog", || {
            backlog::discover_with_names(index, &names, config, profile)
        });
        trace_backlog_diagnostics("backlog", &backlog.diagnostics);
        let options = trace::with_purpose("options", || {
            options::discover_with_names(index, &names, config, profile)
        });
        trace_options_diagnostics("options", &options.diagnostics);
        let save_load = trace::with_purpose("save_load", || {
            save_load::discover_with_names(index, &names, config, profile)
        });
        trace_save_load_diagnostics("save_load", &save_load.diagnostics);
        let gallery = trace::with_purpose("gallery", || {
            gallery::discover_with_names(index, &names, config, profile)
        });
        trace_gallery_diagnostics("gallery", &gallery.diagnostics);
        let audio_archive = trace::with_purpose("voice_music", || {
            voice_music::discover_with_names(index, &names, config, profile)
        });
        trace_voice_music_diagnostics("voice_music", &audio_archive);
        let system_menu = trace::with_purpose("system_menu", || {
            system_menu::discover_with_names(index, &names, config, profile)
        });
        trace_system_menu_diagnostics("system_menu", &system_menu.diagnostics);
        diagnostics.missing_boot_logo = boot_logo.entries.is_empty();
        diagnostics.missing_title_background = title_diagnostics.missing_background;
        diagnostics.missing_title_logo = title_diagnostics.missing_logo;
        diagnostics.missing_title_menu = title_diagnostics.missing_menu;
        diagnostics.missing_title_menu_background = title_diagnostics.missing_menu_background;
        diagnostics.missing_title_glow = title_diagnostics.missing_glow;
        diagnostics.missing_title_arrow = title_diagnostics.missing_arrow;
        diagnostics.missing_title_bar = title_diagnostics.missing_bar;
        diagnostics.missing_title_copyright = title_diagnostics.missing_copyright;
        diagnostics.title_references = title_diagnostics.profile_references;
        diagnostics.title_fallback = title_diagnostics.profile_fallback;
        diagnostics.message_window_frames = message_window.diagnostics.frames;
        diagnostics.missing_message_window = message_window.diagnostics.missing_frame;
        diagnostics.message_window_fallback = message_window.diagnostics.fallback_geometry;
        diagnostics.hud_buttons = hud.diagnostics.buttons;
        diagnostics.missing_hud = hud.diagnostics.missing;
        diagnostics.select_states = select.diagnostics.states;
        diagnostics.missing_select = select.diagnostics.missing;
        diagnostics.select_fallback = select.diagnostics.fallback;
        diagnostics.backlog_bar = backlog.diagnostics.bar_found;
        diagnostics.backlog_background = backlog.diagnostics.background_found;
        diagnostics.missing_backlog = backlog.diagnostics.missing;
        diagnostics.options_tabs = options.diagnostics.tab_sheets;
        diagnostics.missing_options = options.diagnostics.missing;
        diagnostics.save_load_pages = save_load.diagnostics.pages;
        diagnostics.save_load_labels = save_load.diagnostics.page_labels;
        diagnostics.missing_save_load = save_load.diagnostics.missing;
        diagnostics.gallery_pages = gallery.diagnostics.pages;
        diagnostics.gallery_items = gallery.diagnostics.items;
        diagnostics.missing_gallery = gallery.diagnostics.missing;
        diagnostics.voice_entries = audio_archive.params.voice.total_voices();
        diagnostics.music_tracks = audio_archive.music.len();
        diagnostics.missing_audio_archive = audio_archive.voice.diagnostics.missing
            && audio_archive.music_ui.diagnostics.missing;
        diagnostics.system_menu_items = system_menu.diagnostics.items;
        diagnostics.missing_system_menu = system_menu.diagnostics.missing;
        let body_font = trace::with_purpose("font", || config.body_font(index));
        diagnostics.missing_body_font = body_font.is_none();
        Self {
            boot_logo,
            title,
            message_window,
            hud,
            select,
            backlog,
            options,
            save_load,
            gallery,
            audio_archive,
            system_menu,
            diagnostics,
            body_font,
        }
    }

    /// Take the discovered body font out of the pack for the text layer.
    pub fn take_body_font(&mut self) -> Option<FontFace> {
        self.body_font.take()
    }
}

/// Record boot-logo derived fallbacks and missing categories into the trace.
pub fn trace_boot_diagnostics(
    purpose: &'static str,
    diagnostics: &boot_logo::BootLogoDiagnostics,
) {
    if diagnostics.token_fallback {
        trace::record_fallback(purpose, TraceKind::Discovery, "boot:token");
    }
    if diagnostics.order_fallback {
        trace::record_fallback(purpose, TraceKind::Discovery, "boot:order");
    }
    if diagnostics.timing_fallback {
        trace::record_fallback(purpose, TraceKind::Discovery, "boot:timing");
    }
    if diagnostics.missing_logo {
        trace::record_missing(purpose, TraceKind::Image, "boot:logo");
    }
}

/// Record title derived fallbacks and missing categories into the trace.
pub fn trace_title_diagnostics(purpose: &'static str, diagnostics: &title::TitleDiagnostics) {
    if diagnostics.profile_fallback {
        trace::record_fallback(purpose, TraceKind::Discovery, "title:profile");
    }
    if diagnostics.animation_timing_fallback {
        trace::record_fallback(purpose, TraceKind::Discovery, "title:animation_timing");
    }
    if diagnostics.audio_missing > 0 {
        trace::record_missing(purpose, TraceKind::Audio, "title:audio");
    }
    if diagnostics.missing_background {
        trace::record_missing(purpose, TraceKind::Image, "title:background");
    }
    if diagnostics.missing_logo {
        trace::record_missing(purpose, TraceKind::Image, "title:logo");
    }
    if diagnostics.missing_menu {
        trace::record_missing(purpose, TraceKind::Image, "title:menu");
    }
    if diagnostics.missing_menu_background {
        trace::record_missing(purpose, TraceKind::Image, "title:menu_background");
    }
    if diagnostics.missing_glow {
        trace::record_missing(purpose, TraceKind::Image, "title:glow");
    }
    if diagnostics.missing_arrow {
        trace::record_missing(purpose, TraceKind::Image, "title:arrow");
    }
    if diagnostics.missing_bar {
        trace::record_missing(purpose, TraceKind::Image, "title:bar");
    }
    if diagnostics.missing_copyright {
        trace::record_missing(purpose, TraceKind::Image, "title:copyright");
    }
}

/// Record message-window derived geometry fallbacks and missing categories.
pub fn trace_menu_diagnostics(
    purpose: &'static str,
    diagnostics: &message_win::MessageWindowDiagnostics,
) {
    if diagnostics.missing_frame {
        trace::record_missing(purpose, TraceKind::Image, "menu:window_frame");
    }
    if diagnostics.fallback_geometry {
        trace::record_fallback(purpose, TraceKind::Discovery, "menu:geometry");
    }
}

/// Record HUD missing categories into the trace.
pub fn trace_hud_diagnostics(purpose: &'static str, diagnostics: &hud::HudDiagnostics) {
    if diagnostics.missing {
        trace::record_missing(purpose, TraceKind::Image, "hud:controls");
    }
}

/// Record select derived geometry fallbacks and missing categories.
pub fn trace_select_diagnostics(purpose: &'static str, diagnostics: &select::SelectDiagnostics) {
    if diagnostics.missing {
        trace::record_missing(purpose, TraceKind::Image, "select:sheet");
    }
    if diagnostics.fallback {
        trace::record_fallback(purpose, TraceKind::Discovery, "select:geometry");
    }
}

/// Record backlog derived geometry fallbacks and missing categories.
pub fn trace_backlog_diagnostics(
    purpose: &'static str,
    diagnostics: &backlog::BacklogDiagnostics,
) {
    if diagnostics.missing {
        trace::record_missing(purpose, TraceKind::Image, "backlog:assets");
    }
    if !diagnostics.bar_found {
        trace::record_missing(purpose, TraceKind::Image, "backlog:bar");
    }
    if !diagnostics.background_found {
        trace::record_missing(purpose, TraceKind::Image, "backlog:background");
    }
    if diagnostics.fallback {
        trace::record_fallback(purpose, TraceKind::Discovery, "backlog:geometry");
    }
}

/// Record options derived style fallbacks and missing categories.
pub fn trace_options_diagnostics(
    purpose: &'static str,
    diagnostics: &options::OptionsDiagnostics,
) {
    if diagnostics.missing {
        trace::record_missing(purpose, TraceKind::Image, "options:assets");
    }
    if diagnostics.fallback {
        trace::record_fallback(purpose, TraceKind::Discovery, "options:style");
    }
}

/// Record save/load derived geometry fallbacks and missing categories.
pub fn trace_save_load_diagnostics(
    purpose: &'static str,
    diagnostics: &save_load::SaveLoadDiagnostics,
) {
    if diagnostics.missing {
        trace::record_missing(purpose, TraceKind::Image, "save_load:assets");
    }
    if diagnostics.fallback {
        trace::record_fallback(purpose, TraceKind::Discovery, "save_load:geometry");
    }
}

/// Record gallery derived layout fallbacks and missing previews.
pub fn trace_gallery_diagnostics(
    purpose: &'static str,
    diagnostics: &gallery::GalleryDiagnostics,
) {
    if diagnostics.missing {
        trace::record_missing(purpose, TraceKind::Image, "gallery:assets");
    }
    if diagnostics.preview_missing > 0 {
        trace::record_missing(purpose, TraceKind::Image, "gallery:preview");
    }
    if diagnostics.fallback {
        trace::record_fallback(purpose, TraceKind::Discovery, "gallery:layout");
    }
}

/// Record voice/music archive missing categories and derived fallbacks.
pub fn trace_voice_music_diagnostics(
    purpose: &'static str,
    plan: &voice_music::AudioArchivePlan,
) {
    let voice_supported = plan.voice.diagnostics.task_voice_collection
        || plan.voice.diagnostics.class_voice_collection;
    if voice_supported && plan.voice.diagnostics.missing {
        trace::record_missing(purpose, TraceKind::Image, "voice_music:voice_assets");
    }
    if voice_supported && plan.voice.diagnostics.fallback {
        trace::record_fallback(purpose, TraceKind::Discovery, "voice_music:voice_style");
    }
    let music_supported =
        plan.voice.diagnostics.task_music || plan.voice.diagnostics.class_music;
    if music_supported && plan.music_ui.diagnostics.missing {
        trace::record_missing(purpose, TraceKind::Image, "voice_music:music_assets");
    }
    if music_supported && plan.music_ui.diagnostics.fallback {
        trace::record_fallback(purpose, TraceKind::Discovery, "voice_music:music_style");
    }
    if plan.log_voice.diagnostics.profile_log_voice && plan.log_voice.diagnostics.missing {
        trace::record_missing(purpose, TraceKind::Image, "voice_music:log_voice");
    }
}

/// Record system-menu derived style fallbacks and missing categories.
pub fn trace_system_menu_diagnostics(
    purpose: &'static str,
    diagnostics: &system_menu::SystemMenuDiagnostics,
) {
    if diagnostics.missing {
        trace::record_missing(purpose, TraceKind::Image, "system_menu:assets");
    }
    if diagnostics.fallback || diagnostics.layout == "fallback" {
        trace::record_fallback(purpose, TraceKind::Discovery, "system_menu:style");
    }
}

/// Blend `source` over the canvas at `(x, y)` with an extra alpha multiplier.
pub fn blend_pixel(canvas: &mut Canvas, x: i32, y: i32, source: [u8; 4], alpha: f32) {
    if source[3] == 0 || alpha <= 0.0 {
        return;
    }
    let scaled = (f32::from(source[3]) * alpha).round().clamp(0.0, 255.0) as u8;
    if scaled == 0 {
        return;
    }
    canvas.blend_pixel(x, y, [source[0], source[1], source[2], scaled]);
}

fn sample(image: &Image, x: usize, y: usize) -> [u8; 4] {
    let at = (y * image.width as usize + x) * 4;
    [
        image.pixels[at],
        image.pixels[at + 1],
        image.pixels[at + 2],
        image.pixels[at + 3],
    ]
}

/// Blit an image scaled to a destination rectangle.
#[allow(clippy::too_many_arguments)]
pub fn draw_image(
    canvas: &mut Canvas,
    image: &Image,
    src_x: u32,
    src_y: u32,
    src_width: u32,
    src_height: u32,
    dest_x: i32,
    dest_y: i32,
    dest_width: u32,
    dest_height: u32,
    alpha: f32,
) {
    let width = image.width as usize;
    let height = image.height as usize;
    if width == 0 || height == 0 || image.pixels.len() < width * height * 4 {
        return;
    }
    if src_width == 0 || src_height == 0 || dest_width == 0 || dest_height == 0 {
        return;
    }
    for row in 0..dest_height {
        let sy = src_y + ((u64::from(row) * u64::from(src_height)) / u64::from(dest_height)) as u32;
        if sy as usize >= height {
            continue;
        }
        let ty = dest_y + row as i32;
        if ty < 0 || ty >= canvas.height as i32 {
            continue;
        }
        for column in 0..dest_width {
            let sx = src_x
                + ((u64::from(column) * u64::from(src_width)) / u64::from(dest_width)) as u32;
            if sx as usize >= width {
                continue;
            }
            let tx = dest_x + column as i32;
            if tx < 0 || tx >= canvas.width as i32 {
                continue;
            }
            blend_pixel(canvas, tx, ty, sample(image, sx as usize, sy as usize), alpha);
        }
    }
}

/// Paint a boot logo screen over its plan background, fit inside the frame.
pub fn draw_boot_logo(
    canvas: &mut Canvas,
    image: &Image,
    alpha: f32,
    background: [u8; 4],
) {
    canvas.fill_rect(0, 0, canvas.width, canvas.height, background);
    if image.width == 0 || image.height == 0 {
        return;
    }
    let frame_w = canvas.width as f32;
    let frame_h = canvas.height as f32;
    let scale = (frame_w / image.width as f32)
        .min(frame_h / image.height as f32);
    let draw_width = (image.width as f32 * scale).round() as u32;
    let draw_height = (image.height as f32 * scale).round() as u32;
    let x = ((canvas.width.saturating_sub(draw_width)) / 2) as i32;
    let y = ((canvas.height.saturating_sub(draw_height)) / 2) as i32;
    draw_image(
        canvas,
        image,
        0,
        0,
        image.width,
        image.height,
        x,
        y,
        draw_width,
        draw_height,
        alpha,
    );
}


#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::fixtures::{PakEntry, PakPlan, build_pak, cz0_pixels};

    fn temp_root(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "luca-ui-{}-{}-{tag}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |value| value.as_nanos())
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temp root");
        path
    }

    fn package(root: &Path, relative: &str, entries: &[(&str, Vec<u8>)]) {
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
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent");
        }
        fs::write(path, bytes).expect("package");
    }

    fn fill(width: u16, height: u16, rgba: [u8; 4]) -> Vec<u8> {
        cz0_pixels(width, height, move |_, _| rgba)
    }

    fn horizontal_menu() -> Vec<u8> {
        let mut pixels = vec![[0u8; 4]; 320 * 40];
        for y in 8..20u16 {
            for range in [20..60u16, 130..175u16, 250..292u16] {
                for x in range {
                    pixels[y as usize * 320 + x as usize] = [240, 240, 248, 255];
                }
            }
        }
        cz0_pixels(320, 40, move |x, y| pixels[y as usize * 320 + x as usize])
    }

    fn grid_menu() -> Vec<u8> {
        let mut pixels = vec![[0u8; 4]; 160 * 120];
        for row in 0..4u16 {
            let y0 = 10 + row * 25;
            let y1 = y0 + 10;
            for y in y0..y1 {
                for x in 10..40u16 {
                    pixels[y as usize * 160 + x as usize] = [225, 230, 240, 255];
                }
                for x in 70..140u16 {
                    pixels[y as usize * 160 + x as usize] = [120, 150, 210, 255];
                }
            }
        }
        cz0_pixels(160, 120, move |x, y| pixels[y as usize * 160 + x as usize])
    }

    #[test]
    fn frontend_discovery_follows_asset_names_and_menu_structure() {
        let first = temp_root("horizontal");
        package(
            &first,
            "skin/back.PAK",
            &[
                ("logo0", fill(640, 360, [250, 250, 250, 255])),
                ("title_bg", fill(320, 180, [30, 60, 90, 255])),
                ("title_logo_banner", fill(80, 32, [240, 240, 240, 255])),
                ("title_menu", horizontal_menu()),
                ("title_bar", fill(4, 12, [200, 200, 255, 128])),
            ],
        );
        let index = ResourceIndex::open(&first).expect("first index");
        let pack = UiPack::load(&index, 640, 360, None);
        assert_eq!(pack.boot_logo.entries.len(), 1);
        assert_eq!(pack.boot_logo.timing, BootLogoTiming::default());
        assert!(pack.boot_logo.diagnostics.token_fallback);
        assert_eq!(pack.diagnostics.boot_logos, 1);
        assert_eq!(pack.diagnostics.boot_fallbacks, 3);
        assert!(!pack.diagnostics.missing_title_background);
        assert!(!pack.diagnostics.missing_title_logo);
        assert!(!pack.diagnostics.missing_title_menu);
        assert!(!pack.diagnostics.missing_title_bar);
        assert!(pack.diagnostics.missing_hud);
        assert!(pack.diagnostics.missing_body_font);
        let title = pack.title.as_ref().expect("title screen");
        let background = title.background.as_ref().expect("background");
        assert_eq!(background.image.width, 320);
        assert_eq!(background.scale, 2.0);
        let menu = title.menu.as_ref().expect("horizontal menu");
        assert_eq!(menu.items.len(), 3);
        assert!(menu.selection_box);
        assert!(menu.items.iter().all(|item| item.selected.is_none()));
        assert!(menu.items[0].x < menu.items[1].x);
        assert_eq!(menu.items[1].width, 45 * 2);

        let second = temp_root("grid");
        package(
            &second,
            "nested/story.PAK",
            &[
                ("app_logo", fill(640, 360, [250, 250, 250, 255])),
                ("title_background", fill(320, 180, [15, 45, 70, 255])),
                ("title_logo_art", fill(80, 32, [240, 240, 240, 255])),
                ("title_menu_sheet", grid_menu()),
            ],
        );
        let index = ResourceIndex::open(&second).expect("second index");
        let pack = UiPack::load(&index, 640, 360, None);
        assert_eq!(pack.boot_logo.entries.len(), 1);
        assert!(pack.boot_logo.diagnostics.token_fallback);
        assert_eq!(pack.diagnostics.boot_logos, 1);
        assert!(!pack.diagnostics.missing_title_background);
        assert!(!pack.diagnostics.missing_title_menu);
        assert!(!pack.diagnostics.missing_title_bar);
        assert!(pack.diagnostics.missing_hud);
        let title = pack.title.as_ref().expect("title screen");
        let menu = title.menu.as_ref().expect("grid menu");
        assert_eq!(menu.items.len(), 4);
        assert!(!menu.selection_box);
        assert!(menu.items.iter().all(|item| item.selected.is_some()));
        assert!(menu.items[0].y < menu.items[3].y);
        assert!(title.items.iter().all(|item| item.x > 0 && item.x + item.width < 640));
        let mut canvas = Canvas::new(640, 360).expect("canvas");
        draw_title(&mut canvas, title, 1);
        assert!(canvas.has_visible_pixel(), "title assets paint the frame");

        let _ = fs::remove_dir_all(&first);
        let _ = fs::remove_dir_all(&second);
    }

    fn frame_band(width: u16, height: u16, top: u16, color: [u8; 4]) -> Vec<u8> {
        cz0_pixels(width, height, move |x, y| {
            if x >= 10 && x + 10 < width && y >= top && y < height {
                color
            } else {
                [0, 0, 0, 0]
            }
        })
    }

    fn legacy_sheet() -> Vec<u8> {
        cz0_pixels(960, 240, move |x, y| {
            let column = x / 240;
            let row = y / 60;
            let local_x = x % 240;
            let local_y = y % 60;
            if (8..200).contains(&local_x) && (8..52).contains(&local_y) {
                [80 + (column as u8) * 30, 100 + (row as u8) * 30, 150, 255]
            } else {
                [0, 0, 0, 0]
            }
        })
    }

    fn grid_sheet_5x4() -> Vec<u8> {
        cz0_pixels(320, 256, move |x, y| {
            let column = x / 64;
            let row = y / 64;
            let local_x = x % 64;
            let local_y = y % 64;
            let present = column < 5
                && ((row < 2) || column < 4)
                && (4..60).contains(&local_x)
                && (4..60).contains(&local_y);
            if present {
                [80 + (column as u8) * 20, 70 + (row as u8) * 25, 120, 255]
            } else {
                [0, 0, 0, 0]
            }
        })
    }

    #[test]
    fn in_game_ui_display_matches_reference_layout() {
        use crate::config::GlobalConfig;
        use crate::cz::Image;
        use crate::ui::hud::{HudAction, HudButtonState, HudSkin};
        use crate::ui::message_win::{
            FrameShape, MessageElementState, MESSAGE_ELEMENT_SLOTS, element_alphas,
            discover_with_names as discover_message,
        };
        use crate::ui::system_menu::{
            SystemMenuLayoutKind, SystemMenuState, discover_with_names as discover_menu,
        };

        let root = temp_root("in-game");
        package(
            &root,
            "files/parts.PAK",
            &[
                ("mwin640_0", frame_band(320, 110, 74, [100, 120, 140, 255])),
                ("mwin640_1", frame_band(320, 110, 2, [120, 140, 160, 255])),
                ("MWIN0", fill(320, 120, [50, 60, 70, 255])),
                (
                    "cursor_nl",
                    cz0_pixels(64, 16, |x, _| {
                        let frame = x / 16;
                        [40 + frame as u8 * 40, 80, 120, 255]
                    }),
                ),
                ("SPEAKER_640", fill(32, 16, [220, 220, 240, 255])),
                ("legacy_controls_pt", legacy_sheet()),
                ("INDICATOR_ICON_640", fill(320, 200, [250, 200, 40, 255])),
                ("systemmenu", grid_sheet_5x4()),
            ],
        );
        let index = ResourceIndex::open(&root).expect("index");
        let names = index.named_entries();
        let config = GlobalConfig::with_frame(640, 360);

        let message = discover_message(&index, &names, &config, None);
        assert_eq!(message.frames().len(), 2);
        assert!(!message.is_masked());
        assert_eq!(message.cursor().map(|cursor| cursor.frames), Some(4));
        assert_eq!(message.voice().map(|voice| voice.frames), Some(2));
        let base_layout = message.layout(&config, 0, None);
        assert_eq!(base_layout.frame_index, Some(0));
        let speaker_layout = message.layout(&config, 120, None);
        assert_eq!(speaker_layout.frame_index, Some(1));
        assert!(speaker_layout.visible_rect.height > base_layout.visible_rect.height);
        for layout in [&base_layout, &speaker_layout] {
            assert!(layout.text_rect.y >= layout.visible_rect.y);
            assert!(layout.text_rect.bottom() <= layout.visible_rect.bottom());
            assert!(layout.text_rect.x >= layout.visible_rect.x);
            assert!(layout.text_rect.right() <= layout.visible_rect.right());
            assert!(layout.text_width > 0);
            assert!(layout.speaker_x >= 0 && layout.speaker_y >= layout.visible_rect.y);
            assert!(layout.cursor_x >= layout.visible_rect.x);
            assert!(layout.cursor_y >= layout.visible_rect.y);
            assert!(layout.voice_x >= layout.visible_rect.x);
        }

        let mut elements = [MessageElementState::default(); MESSAGE_ELEMENT_SLOTS];
        elements[1] = MessageElementState {
            state: 1,
            progress: 5,
            duration: 10,
        };
        elements[2] = MessageElementState {
            state: 2,
            progress: 0,
            duration: 0,
        };
        elements[3] = MessageElementState {
            state: 3,
            progress: 4,
            duration: 8,
        };
        elements[4] = MessageElementState {
            state: 1,
            progress: 3,
            duration: 0,
        };
        let alphas = element_alphas(200, &elements);
        assert_eq!(alphas[0], 0);
        assert_eq!(alphas[1], 100);
        assert_eq!(alphas[2], 200);
        assert_eq!(alphas[3], 100);
        assert_eq!(alphas[4], 200);

        let damaged = Image {
            width: 8,
            height: 8,
            pixels: vec![0; 16],
            anchor: [0, 0],
            canvas: None,
        };
        assert_eq!(FrameShape::analyze(&damaged), FrameShape::default());
        let mut damaged_canvas = Canvas::new(640, 360).expect("canvas");
        message.draw_window(&mut damaged_canvas, &base_layout, 1.0);
        message.draw_cursor(&mut damaged_canvas, &base_layout, 1.0, 0);
        message.draw_voice_icon(&mut damaged_canvas, &base_layout, 1.0, 0);
        assert!(damaged_canvas.has_visible_pixel());

        let mut first_frame = Canvas::new(640, 360).expect("canvas");
        let mut second_frame = Canvas::new(640, 360).expect("canvas");
        for canvas in [&mut first_frame, &mut second_frame] {
            message.draw_window(canvas, &speaker_layout, 0.75);
            message.draw_cursor(canvas, &speaker_layout, 0.75, 4_000_000);
            message.draw_voice_icon(canvas, &speaker_layout, 0.9, 4_000_000);
        }
        assert_eq!(first_frame.pixels, second_frame.pixels);
        assert!(first_frame.has_visible_pixel());
        assert_eq!(message.summary(&config), message.summary(&config));

        let hud = crate::ui::hud::discover_with_names(&index, &names, &config, None);
        assert_eq!(hud.skin(), HudSkin::LegacyStrip);
        assert!(hud.display_only());
        assert!(hud.buttons().is_empty());
        assert!(hud.actions().is_empty());
        let window = message.layout(&config, 0, None);
        let hud_layout = hud.layout(&config, Some(&window));
        assert!(hud_layout.visible);
        assert!(!hud_layout.interactive());
        assert!(hud_layout.buttons.is_empty());
        assert_eq!(hud_layout.bar, WindowRect { x: 580, y: 279, width: 60, height: 80 });
        assert_eq!(
            hud_layout.hit(
                f64::from(hud_layout.bar.x + 1),
                f64::from(hud_layout.bar.y + 1)
            ),
            None
        );
        let mut hud_idle = Canvas::new(640, 360).expect("canvas");
        let mut hud_skip = Canvas::new(640, 360).expect("canvas");
        hud.draw(&mut hud_idle, &hud_layout, 1.0, 0, HudButtonState::default());
        hud.draw(
            &mut hud_skip,
            &hud_layout,
            1.0,
            0,
            HudButtonState {
                skip: true,
                panel: Some(HudAction::Auto),
                ..HudButtonState::default()
            },
        );
        assert!(hud_idle.has_visible_pixel());
        assert!(hud_idle.pixels != hud_skip.pixels);
        assert_eq!(hud.summary(&config, Some(&window)), hud.summary(&config, Some(&window)));

        let menu = discover_menu(&index, &names, &config, None);
        assert_eq!(menu.kind, SystemMenuLayoutKind::Grid);
        assert_eq!((menu.columns, menu.groups, menu.items.len()), (5, 2, 9));
        let menu_layout = menu.layout(&config);
        assert_eq!(
            menu_layout.items[0].rect,
            crate::ui::SystemRect { x: 47, y: 47, width: 64, height: 64 }
        );
        assert_eq!(
            menu_layout.items[4].rect,
            crate::ui::SystemRect { x: 303, y: 47, width: 64, height: 64 }
        );
        assert_eq!(
            menu_layout.items[5].rect,
            crate::ui::SystemRect { x: 192, y: 109, width: 64, height: 64 }
        );
        assert_eq!(
            menu_layout.items[8].rect,
            crate::ui::SystemRect { x: 384, y: 109, width: 64, height: 64 }
        );
        for (position, item) in menu_layout.items.iter().enumerate() {
            let (cx, cy) = item.rect.center();
            assert_eq!(
                menu_layout.hit(f64::from(cx), f64::from(cy)),
                Some(position),
                "each grid item owns its center"
            );
        }
        let mut menu_state = SystemMenuState::new();
        let mut menu_a = Canvas::new(640, 360).expect("canvas");
        let mut menu_b = Canvas::new(640, 360).expect("canvas");
        menu.draw(&mut menu_a, &config, &menu_state, None);
        menu.draw(&mut menu_b, &config, &menu_state, None);
        assert_eq!(menu_a.pixels, menu_b.pixels);
        assert!(menu_a.has_visible_pixel());
        let base_hash = crate::scene::capture::frame_hash(&menu_a);
        menu_state.focus = 8;
        let mut menu_focus = Canvas::new(640, 360).expect("canvas");
        menu.draw(&mut menu_focus, &config, &menu_state, None);
        assert_ne!(base_hash, crate::scene::capture::frame_hash(&menu_focus));
        assert_eq!(menu.summary(&config), menu.summary(&config));

        let empty = temp_root("in-game-missing");
        let empty_index = ResourceIndex::open(&empty).expect("empty index");
        let missing = discover_message(&empty_index, &empty_index.named_entries(), &config, None);
        assert!(missing.diagnostics.missing_frame);
        assert_eq!(missing.layout(&config, 0, None).frame_index, None);
        let missing_hud =
            crate::ui::hud::discover_with_names(&empty_index, &empty_index.named_entries(), &config, None);
        assert_eq!(missing_hud.skin(), HudSkin::None);
        assert!(!missing_hud.display_only());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&empty);
    }
}
