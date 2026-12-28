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
pub mod date_eye_catch;
pub mod boot_logo;
pub mod gallery;
pub mod hud;
pub mod input;
pub mod message_win;
pub mod options;
pub mod prologue_dialog;
pub mod save_load;
pub(crate) mod scenario_map;
pub(crate) mod calendar;
pub(crate) mod manual;
pub(crate) mod display;
pub(crate) mod records;
pub(crate) mod modal;
pub(crate) mod shop;
pub(crate) mod stage;
pub(crate) mod panel;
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
pub use date_eye_catch::DateEyeCatchState;
pub use prologue_dialog::PrologueDialogState;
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
    pub scale_y: f32,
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
    pub(crate) alternate: Option<title::pages::Flip>,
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

fn blend_pixel_over(destination: &mut [u8], pixel: &[u8], alpha: f32) {
    if pixel[3] == 0 || alpha <= 0.0 {
        return;
    }
    if pixel[3] == 255 && alpha >= 0.999 {
        destination.copy_from_slice(&pixel[..4]);
        return;
    }
    let scaled_alpha = (f32::from(pixel[3]) * alpha).round().clamp(0.0, 255.0) as u8;
    if scaled_alpha == 0 {
        return;
    }
    if destination[3] == u8::MAX {
        crate::scene::canvas::over_opaque(destination,pixel,scaled_alpha);
        return;
    }
    let source_alpha = f32::from(scaled_alpha) / 255.0;
    let destination_alpha = f32::from(destination[3]) / 255.0;
    let out_alpha = source_alpha + destination_alpha * (1.0 - source_alpha);
    if out_alpha <= 0.0 {
        destination.fill(0);
        return;
    }
    for channel in 0..3 {
        let source_value = f32::from(pixel[channel]) / 255.0;
        let destination_value = f32::from(destination[channel]) / 255.0;
        let out = (source_value * source_alpha
            + destination_value * destination_alpha * (1.0 - source_alpha))
            / out_alpha;
        destination[channel] = (out.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    }
    destination[3] = (out_alpha.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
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
    draw_image_blended(canvas,image,[src_x,src_y,src_width,src_height],[dest_x,dest_y],
        [dest_width,dest_height],alpha,0);
}

pub(crate) fn draw_image_blended(
    canvas:&mut Canvas,image:&Image,[src_x,src_y,src_width,src_height]:[u32;4],
    [dest_x,dest_y]:[i32;2],[dest_width,dest_height]:[u32;2],alpha:f32,mode:u8
) {
    let width = image.width as usize;
    let height = image.height as usize;
    if width == 0 || height == 0 || image.pixels.len() < width * height * 4 {
        return;
    }
    if src_width == 0 || src_height == 0 || dest_width == 0 || dest_height == 0 {
        return;
    }
    if mode==0 && alpha >= 0.999
        && src_width == dest_width
        && src_height == dest_height
        && src_x.saturating_add(src_width) <= image.width
        && src_y.saturating_add(src_height) <= image.height
    {
        let src_stride = width * 4;
        let dst_stride = canvas.width as usize * 4;
        for row in 0..dest_height {
            let ty = dest_y + row as i32;
            if ty < 0 || ty >= canvas.height as i32 {
                continue;
            }
            let sy = (src_y + row) as usize;
            let src_start = sy * src_stride + src_x as usize * 4;
            let src_end = src_start + src_width as usize * 4;
            let Some(src_row) = image.pixels.get(src_start..src_end) else {
                continue;
            };
            let dst_start = ty as usize * dst_stride;
            let dest_x0 = dest_x.max(0) as usize;
            let dest_x1 = (dest_x + dest_width as i32).min(canvas.width as i32).max(0) as usize;
            if dest_x1 <= dest_x0 {
                continue;
            }
            let opaque = src_row.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 255);
            let start_column = dest_x0 as i32 - dest_x;
            let start = start_column as usize * 4;
            let length = (dest_x1 - dest_x0) * 4;
            if opaque {
                let dst_start = dst_start + dest_x0 * 4;
                if let Some(dst_row) =
                    canvas.pixels.get_mut(dst_start..dst_start + length)
                {
                    dst_row.copy_from_slice(&src_row[start..start + length]);
                }
            } else {
                let destination_start = dst_start + dest_x0 * 4;
                let destination_row =
                    &mut canvas.pixels[destination_start..destination_start + length];
                for column in dest_x0..dest_x1 {
                    let column_index = column - dest_x0;
                    let source_at = start + column_index * 4;
                    let destination_at = column_index * 4;
                    blend_pixel_over(
                        &mut destination_row[destination_at..destination_at + 4],
                        &src_row[source_at..source_at + 4],
                        1.0,
                    );
                }
            }
        }
        return;
    }
    if alpha <= 0.0 {
        return;
    }
    let identity_x = mode==0 && src_x==0 && dest_x==0 && src_width==image.width && src_width==dest_width;
    let source_offsets: Vec<usize> = (0..dest_width)
        .map(|column| {
            let sx = src_x
                + ((u64::from(column) * u64::from(src_width)) / u64::from(dest_width)) as u32;
            if sx < image.width {
                sx as usize * 4
            } else {
                usize::MAX
            }
        })
        .collect();
    let column_start = (-dest_x).max(0).min(dest_width as i32) as usize;
    let column_end = ((canvas.width as i32 - dest_x).max(0).min(dest_width as i32)) as usize;
    if column_start >= column_end {
        return;
    }
    let canvas_width = canvas.width as usize;
    let canvas_height = canvas.height as usize;
    let src_stride = width * 4;
    for row in 0..dest_height {
        let sy = src_y + ((u64::from(row) * u64::from(src_height)) / u64::from(dest_height)) as u32;
        if sy as usize >= height {
            continue;
        }
        let ty = dest_y + row as i32;
        if ty < 0 || ty >= canvas_height as i32 {
            continue;
        }
        let source_row = sy as usize * src_stride;
        let destination_row = ty as usize * canvas_width * 4;
        if identity_x && alpha >= 0.999 && column_start == 0 && column_end == dest_width as usize {
            let row_bytes = src_stride;
            let source_slice = &image.pixels[source_row..source_row + row_bytes];
            if source_slice
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel[3] == 255)
            {
                canvas.pixels[destination_row..destination_row + row_bytes]
                    .copy_from_slice(source_slice);
                continue;
            }
        }
        for (column, &source_offset) in source_offsets
            .iter()
            .enumerate()
            .take(column_end)
            .skip(column_start)
        {
            if source_offset == usize::MAX {
                continue;
            }
            let source = source_row + source_offset;
            let pixel = &image.pixels[source..source + 4];
            let tx = (dest_x + column as i32) as usize;
            let destination = destination_row + tx * 4;
            let destination_pixel = &mut canvas.pixels[destination..destination + 4];
            if mode==0 {
                blend_pixel_over(destination_pixel, pixel, alpha);
            } else if pixel[3]!=0 {
                crate::scene::canvas::blend_layer(destination_pixel,pixel,
                    alpha.clamp(0.,1.)*f32::from(pixel[3])/255.,mode);
            }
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
    // Native-size logos fade over black. Fuse the clear and blend, keeping
    // the exact integer rounding of blend_pixel_over and over_opaque.
    if background == boot_logo::BOOT_BACKGROUND
        && (image.width, image.height) == (canvas.width, canvas.height)
        && image.pixels.len() == canvas.pixels.len()
        && alpha > 0.0 && alpha < 0.999
    {
        let weights: [u32; 256] = std::array::from_fn(|a| (a as f32 * alpha).round() as u32);
        let output = canvas.pixels.as_chunks_mut::<4>().0;
        for (dst, src) in output.iter_mut().zip(image.pixels.as_chunks::<4>().0) {
            let weight = weights[src[3] as usize];
            let fade = |value: u8| ((u32::from(value) * weight + 127) / 255) as u8;
            *dst = [fade(src[0]), fade(src[1]), fade(src[2]), 255];
        }
        return;
    }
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
    use super::*;
    use crate::cz::Image;

    #[test]
    fn held_picture_logo_fade_matches_reference_for_all_bytes() {
        let mut image = Image {
            width: 256, height: 256, pixels: Vec::new(), anchor: [0, 0], canvas: None,
        };
        for a in 0..=255u8 {
            for c in 0..=255u8 {
                image.pixels.extend_from_slice(&[c, 255 - c, a, a]);
            }
        }
        let mut canvas = Canvas::new(256, 256).unwrap();
        for alpha in [0.0, 0.001, 0.1, 0.5, 0.9989, 0.999, 1.0] {
            draw_boot_logo(&mut canvas, &image, alpha, [0, 0, 0, 255]);
            for (dst, src) in canvas.pixels.chunks_exact(4).zip(image.pixels.chunks_exact(4)) {
                let mut expected = [0, 0, 0, 255];
                blend_pixel_over(&mut expected, src, if alpha >= 0.999 { 1.0 } else { alpha });
                assert_eq!(dst, expected);
            }
        }
    }

    #[test]
    fn nonopaque_unscaled_blit_honours_destination_x() {
        let mut canvas = Canvas::new(8, 4).expect("canvas");
        let image = Image {
            width: 1,
            height: 1,
            pixels: vec![255, 0, 0, 128],
            anchor: [0, 0],
            canvas: None,
        };
        draw_image(&mut canvas, &image, 0, 0, 1, 1, 5, 1, 1, 1, 1.0);
        assert_eq!(canvas.pixels[0..4], [0, 0, 0, 0]);
        let at = (8 + 5) * 4;
        assert!(canvas.pixels[at + 3] > 0);
        assert_eq!(canvas.pixels[at..at + 3], [255, 0, 0]);
    }
}
