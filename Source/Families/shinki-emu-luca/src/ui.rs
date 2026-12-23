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
pub mod snow;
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
    pub snow: Option<Arc<Image>>,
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
        let names = config.select_ui_names(index);
        let frame_width = config.screen.base_width;
        let frame_height = config.screen.base_height;
        let mut diagnostics = UiDiagnostics::default();
        let boot_logo =
            boot_logo::discover_with_names(index, &names, profile, frame_width, frame_height);
        diagnostics.boot_logos = boot_logo.entries.len();
        diagnostics.boot_fallbacks = boot_logo.diagnostics.fallback_count();
        let title_discovery = title::discover_with_names_layout(
            index,
            &names,
            frame_width,
            frame_height,
            profile,
            &config.layout,
        );
        let title = title_discovery.screen;

        let title_diagnostics = title_discovery.diagnostics;
        let message_window = message_win::discover_with_names(index, &names, config, profile);
        let hud = hud::discover_with_names(index, &names, config, profile);
        let select = select::discover_with_names(index, &names, config, profile);
        let backlog = backlog::discover_with_names(index, &names, config, profile);
        let options = options::discover_with_names(index, &names, config, profile);
        let save_load = save_load::discover_with_names(index, &names, config, profile);
        let gallery = gallery::discover_with_names(index, &names, config, profile);
        let audio_archive = voice_music::discover_with_names(index, &names, config, profile);
        let system_menu = system_menu::discover_with_names(index, &names, config, profile);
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
        let body_font = config.body_font(index);
        diagnostics.missing_body_font = body_font.is_none();
        let snow = index.image("snow").ok();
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
            snow,
        }
    }

    /// Take the discovered body font out of the pack for the text layer.
    pub fn take_body_font(&mut self) -> Option<FontFace> {
        self.body_font.take()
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




