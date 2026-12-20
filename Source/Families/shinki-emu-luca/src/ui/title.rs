//! Data-driven title screen selection and layout.
//!
//! Image words come from the executable's `TitleMenu` task code path
//! ([`crate::exe::TitleFacts`]): an asset is only eligible when its image word
//! is referenced there. Role labels are assigned from the engine's resource
//! naming conventions and the placement/scaling of selected assets is derived
//! from their own dimensions and anchors. Assets matching a role by name but
//! absent from the executable's references are counted and ignored, so pixel
//! area or colour statistics never pick a background.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::config::UiLayout;
use crate::cz::Image;
use crate::exe::{EngineProfile, TitleTaskClassFacts};
use crate::profile::{AudioWord, AudioWordKind, ResourceIndex};

use super::{DestRect, MenuItem, MenuStrip, PlacedImage, SourceRect, TitleScreen};

/// Semantic category of a title asset selected from the executable's title
/// task references.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TitleRole {
    Background,
    MenuBackground,
    Logo,
    LogoGlow,
    Menu,
    MenuGlow,
    Arrow,
    Bar,
    Copyright,
    Effect,
}

impl TitleRole {
    pub fn label(self) -> &'static str {
        match self {
            Self::Background => "background",
            Self::MenuBackground => "menu_background",
            Self::Logo => "logo",
            Self::LogoGlow => "logo_glow",
            Self::Menu => "menu",
            Self::MenuGlow => "menu_glow",
            Self::Arrow => "arrow",
            Self::Bar => "bar",
            Self::Copyright => "copyright",
            Self::Effect => "effect",
        }
    }
}

/// An effect or movie layer the title task references but this layer does not
/// draw yet (movie decoding and animation belong to the later T7.x tasks).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TitleLayerRef {
    pub role: TitleRole,
    pub image_id: u16,
    pub name: String,
    pub reference_rva: u32,
}

/// An optional title movie entry referenced by the title task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TitleMovieLayer {
    pub image_id: u16,
    pub name: String,
    pub reference_rva: u32,
}

/// One title-menu action resolved from the title task's entry references.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TitleMenuAction {
    /// Entering the game scenario.
    Start,
    /// A later system task entry point named by the title task data.
    Task(String),
    /// No task entry was present in the executable profile.
    Unmapped,
}

impl TitleMenuAction {
    pub fn label(&self) -> String {
        match self {
            Self::Start => "start".to_string(),
            Self::Task(name) => name.clone(),
            Self::Unmapped => "unmapped".to_string(),
        }
    }
}

/// Clock-driven title animation sources derived from the title task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TitleAnimationPlan {
    /// Referenced effect frames in task code order.
    pub frames: Vec<TitleLayerRef>,
    /// Primary referenced MVT title movie, when the executable has one.
    pub movie: Option<TitleMovieLayer>,
    /// Frame interval for image sequences in 60 Hz ticks.
    pub frame_ticks: u32,
    /// Whether the interval fell back to the engine default.
    pub timing_fallback: bool,
}

/// Title background/effect audio selected from title task audio references.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TitleAudioPlan {
    pub bgm: Option<AudioWord>,
    pub se: Option<AudioWord>,
    pub references: usize,
    pub missing: usize,
}

/// How the title asset set was derived and which categories are missing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TitleDiagnostics {
    pub profile_references: usize,
    pub matched_references: usize,
    pub profile_fallback: bool,
    pub unreferenced_role_assets: usize,
    pub backgrounds: usize,
    pub copyrights: usize,
    pub movies: usize,
    pub effects: usize,
    pub missing_background: bool,
    pub missing_logo: bool,
    pub missing_menu: bool,
    pub missing_menu_background: bool,
    pub missing_glow: bool,
    pub missing_arrow: bool,
    pub missing_bar: bool,
    pub missing_copyright: bool,
    pub menu_tasks: usize,
    pub unrouted_menu_items: usize,
    pub audio_references: usize,
    pub audio_resolved: usize,
    pub audio_missing: usize,
    pub animation_frames: usize,
    pub animation_timing_fallback: bool,
}

impl TitleDiagnostics {
    /// Number of optional title categories that could not be selected.
    pub fn missing_count(&self) -> usize {
        [
            self.missing_background,
            self.missing_logo,
            self.missing_menu,
            self.missing_menu_background,
            self.missing_glow,
            self.missing_arrow,
            self.missing_bar,
            self.missing_copyright,
        ]
        .into_iter()
        .filter(|missing| *missing)
        .count()
    }
}

/// Result of title asset discovery.
pub struct Discovery {
    pub screen: Option<TitleScreen>,
    pub diagnostics: TitleDiagnostics,
}

fn base_name(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

fn tokens(lower: &str) -> impl Iterator<Item = &str> {
    lower
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
}

fn has_token_prefix(lower: &str, prefixes: &[&str]) -> bool {
    tokens(lower).any(|token| prefixes.iter().any(|prefix| token.starts_with(prefix)))
}

fn has_token(lower: &str, words: &[&str]) -> bool {
    tokens(lower).any(|token| words.contains(&token))
}

/// Classify one resource base name into a title role using the engine's
/// naming vocabulary. Specific categories win over the generic `bg`/`menu`
/// words so `menubg`, `menu_glow` and `logo_glow` never become a plain sheet.
fn role_for_name(base_lower: &str) -> Option<TitleRole> {
    if base_lower.contains("copyright") {
        return Some(TitleRole::Copyright);
    }
    if base_lower.contains("arrow") {
        return Some(TitleRole::Arrow);
    }
    let logo_token = tokens(base_lower).any(|token| token.contains("logo"));
    let menu_token = has_token_prefix(base_lower, &["menu"]);
    let bg_token = has_token_prefix(base_lower, &["bg", "back", "background"]);
    let title_marker = has_token(base_lower, &["title", "tm"]) || base_lower.contains("title");
    let glow = base_lower.contains("glow");
    if glow && logo_token {
        return Some(TitleRole::LogoGlow);
    }
    if glow && menu_token {
        return Some(TitleRole::MenuGlow);
    }
    if (menu_token && bg_token) || base_lower.contains("menubg") {
        return Some(TitleRole::MenuBackground);
    }
    if has_token(base_lower, &["bar"]) && !menu_token && !bg_token {
        return Some(TitleRole::Bar);
    }
    if title_marker && bg_token {
        return Some(TitleRole::Background);
    }
    if logo_token {
        return Some(TitleRole::Logo);
    }
    if menu_token {
        return Some(TitleRole::Menu);
    }
    if has_token_prefix(base_lower, &["effect", "anime", "ef_"])
        || base_lower.starts_with("ef_")
    {
        return Some(TitleRole::Effect);
    }
    None
}

#[derive(Clone)]
struct Candidate {
    role: TitleRole,
    id: u16,
    name: String,
    rva: u32,
    width: u32,
    height: u32,
}

fn visible_luminance(image: &crate::cz::Image) -> f64 {
    let mut sum = 0.0f64;
    let mut alpha_sum = 0.0f64;
    for pixel in image.pixels.as_chunks::<4>().0 {
        let alpha = f64::from(pixel[3]);
        if alpha < 16.0 {
            continue;
        }
        let luma = 0.2126 * f64::from(pixel[0])
            + 0.7152 * f64::from(pixel[1])
            + 0.0722 * f64::from(pixel[2]);
        sum += luma * alpha;
        alpha_sum += alpha;
    }
    if alpha_sum > 0.0 { sum / alpha_sum } else { 0.0 }
}

fn visible_alpha_energy(image: &crate::cz::Image) -> u64 {
    image
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .map(|pixel| u64::from(pixel[3]))
        .sum()
}

fn companion_key(name: &str) -> String {
    let lower = base_name(name).to_ascii_lowercase();
    let mut out = String::new();
    for token in tokens(&lower) {
        let mut token = token.to_string();
        for generic in [
            "title",
            "logo",
            "menu",
            "background",
            "back",
            "bg",
            "tm",
            "sys",
            "image",
        ] {
            token = token.replace(generic, "");
        }
        out.push_str(&token);
    }
    out
}

fn companion_score(candidate: &str, references: &[&str]) -> usize {
    let key = companion_key(candidate);
    if key.is_empty() {
        return 0;
    }
    let chars: BTreeSet<char> = key.chars().filter(|ch| ch.is_ascii_alphanumeric()).collect();
    if chars.is_empty() {
        return 0;
    }
    references
        .iter()
        .map(|reference| {
            let reference_key = companion_key(reference);
            chars
                .iter()
                .filter(|ch| reference_key.contains(**ch))
                .count()
        })
        .sum()
}

fn paired_stem(name: &str) -> String {
    let lower = base_name(name).to_ascii_lowercase();
    let bytes = lower.as_bytes();
    if bytes.len() >= 2
        && bytes[bytes.len() - 1].is_ascii_alphabetic()
        && bytes[bytes.len() - 2].is_ascii_digit()
    {
        lower[..lower.len() - 1].to_string()
    } else {
        lower
    }
}

fn menu_is_grid(image: &crate::cz::Image) -> bool {
    let width = image.width as usize;
    let height = image.height as usize;
    if width == 0 || height == 0 || image.pixels.len() < width * height * 4 {
        return false;
    }
    let mut row_energy = vec![0u32; height];
    for y in 0..height {
        for x in 0..width {
            if image.pixels[(y * width + x) * 4 + 3] > 32 {
                row_energy[y] += 1;
            }
        }
    }
    let row_bands = alpha_bands(&row_energy, 0);
    if row_bands.len() < 3 {
        return false;
    }
    let first = row_bands[0];
    row_column_groups(image, first.0, first.1).len() == 2
}

/// Discover title assets and build the layout for one frame size using the
/// default layout configuration.
pub fn discover(
    index: &ResourceIndex,
    frame_width: u32,
    frame_height: u32,
    profile: Option<&EngineProfile>,
) -> Discovery {
    discover_with_layout(index, frame_width, frame_height, profile, &UiLayout::default())
}

/// Discover title assets with an explicit layout configuration.
pub fn discover_with_layout(
    index: &ResourceIndex,
    frame_width: u32,
    frame_height: u32,
    profile: Option<&EngineProfile>,
    layout: &UiLayout,
) -> Discovery {
    let names = index.named_entries();
    discover_with_names_layout(index, &names, frame_width, frame_height, profile, layout)
}

/// Discover title assets from an already filtered entry-name set using the
/// default layout configuration.
pub fn discover_with_names(
    index: &ResourceIndex,
    names: &[String],
    frame_width: u32,
    frame_height: u32,
    profile: Option<&EngineProfile>,
) -> Discovery {
    discover_with_names_layout(
        index,
        names,
        frame_width,
        frame_height,
        profile,
        &UiLayout::default(),
    )
}

/// Discover title assets from an already filtered entry-name set and layout
/// configuration.
pub fn discover_with_names_layout(
    index: &ResourceIndex,
    names: &[String],
    frame_width: u32,
    frame_height: u32,
    profile: Option<&EngineProfile>,
    layout: &UiLayout,
) -> Discovery {
    let mut diagnostics = TitleDiagnostics::default();
    let facts = profile.map(EngineProfile::title_facts);

    let mut candidates: Vec<Candidate> = Vec::new();
    for name in names {
        let name = name.clone();
        let lower = base_name(&name).to_ascii_lowercase();
        let Some(role) = role_for_name(&lower) else {
            continue;
        };
        let Some(id) = index.image_word_of(&name) else {
            continue;
        };
        let Some((width, height)) = index.image_size(&name) else {
            continue;
        };
        if width == 0 || height == 0 {
            continue;
        }
        if role == TitleRole::Logo
            && width.saturating_mul(10) >= frame_width.saturating_mul(9)
            && height.saturating_mul(10) >= frame_height.saturating_mul(9)
        {
            // A full-frame logo is a boot plate, not the title mark.
            continue;
        }
        candidates.push(Candidate {
            role,
            id,
            name,
            rva: 0,
            width,
            height,
        });
    }

    let mut refs: BTreeMap<u16, u32> = BTreeMap::new();
    let mut task_refs_map: BTreeMap<String, u32> = BTreeMap::new();
    let mut audio_refs_map: BTreeMap<u32, u32> = BTreeMap::new();
    if let Some(facts) = facts {
        if !facts.task_classes.is_empty() {
            let trusted: Vec<&TitleTaskClassFacts> = facts
                .task_classes
                .iter()
                .filter(|class| {
                    class.image_refs.iter().any(|reference| {
                        candidates.iter().any(|candidate| {
                            candidate.id == reference.id
                                && !matches!(candidate.role, TitleRole::Effect)
                        })
                    })
                })
                .collect();
            let classes: Vec<&TitleTaskClassFacts> = if trusted.is_empty() {
                facts.task_classes.iter().collect()
            } else {
                trusted
            };
            for class in classes {
                for reference in &class.image_refs {
                    refs.entry(reference.id)
                        .and_modify(|rva| *rva = (*rva).min(reference.rva))
                        .or_insert(reference.rva);
                }
                for reference in &class.audio_refs {
                    audio_refs_map
                        .entry(reference.id)
                        .and_modify(|rva| *rva = (*rva).min(reference.rva))
                        .or_insert(reference.rva);
                }
                for reference in &class.task_refs {
                    task_refs_map
                        .entry(reference.name.clone())
                        .and_modify(|rva| *rva = (*rva).min(reference.rva))
                        .or_insert(reference.rva);
                }
            }
        } else {
            for reference in &facts.image_refs {
                refs.entry(reference.id)
                    .and_modify(|rva| *rva = (*rva).min(reference.rva))
                    .or_insert(reference.rva);
            }
        }
    }
    diagnostics.profile_references = refs.len();
    let fallback = refs.is_empty();
    diagnostics.profile_fallback = fallback;

    let mut selected: Vec<Candidate> = Vec::new();
    for mut candidate in candidates {
        let reference = match refs.get(&candidate.id) {
            Some(rva) => *rva,
            None if fallback => 0,
            None => {
                diagnostics.unreferenced_role_assets += 1;
                continue;
            }
        };
        candidate.rva = reference;
        selected.push(candidate);
    }
    diagnostics.matched_references = if fallback { 0 } else { selected.len() };

    let mut by_role: BTreeMap<TitleRole, Vec<Candidate>> = BTreeMap::new();
    for candidate in selected {
        by_role.entry(candidate.role).or_default().push(candidate);
    }
    for list in by_role.values_mut() {
        list.sort_by(|left, right| {
            left.rva
                .cmp(&right.rva)
                .then_with(|| left.id.cmp(&right.id))
                .then_with(|| left.name.cmp(&right.name))
        });
    }
    if let Some(list) = by_role.get_mut(&TitleRole::Logo) {
        list.sort_by(|left, right| {
            right
                .width
                .saturating_mul(right.height)
                .cmp(&left.width.saturating_mul(left.height))
                .then_with(|| left.rva.cmp(&right.rva))
                .then_with(|| left.id.cmp(&right.id))
                .then_with(|| left.name.cmp(&right.name))
        });
    }
    let logo_reference_name = by_role
        .get(&TitleRole::Logo)
        .and_then(|list| list.first())
        .map(|candidate| candidate.name.clone());
    if let Some(list) = by_role.get_mut(&TitleRole::Background) {
        let max_width = list.iter().map(|candidate| candidate.width).max().unwrap_or(0);
        let max_height = list
            .iter()
            .map(|candidate| candidate.height)
            .max()
            .unwrap_or(0);
        if max_width > 0 && max_height > 0 {
            list.retain(|candidate| {
                candidate.width.saturating_mul(10) >= max_width.saturating_mul(4)
                    && candidate.height.saturating_mul(10) >= max_height.saturating_mul(4)
            });
        }
        if let Some(logo_name) = logo_reference_name.as_deref() {
            list.sort_by(|left, right| {
                companion_score(&right.name, &[logo_name])
                    .cmp(&companion_score(&left.name, &[logo_name]))
                    .then_with(|| companion_key(&left.name).len().cmp(&companion_key(&right.name).len()))
                    .then_with(|| left.rva.cmp(&right.rva))
                    .then_with(|| left.id.cmp(&right.id))
                    .then_with(|| left.name.cmp(&right.name))
            });
        }
    }
    audio_refs_map.retain(|id, _| index.is_audio_word_domain(*id));
    let decode = |candidate: &Candidate| -> Option<Arc<Image>> { index.image(&candidate.name).ok() };
    let first = |role: TitleRole| -> Option<&Candidate> { by_role.get(&role)?.first() };

    diagnostics.backgrounds = by_role
        .get(&TitleRole::Background)
        .map_or(0, Vec::len);
    diagnostics.copyrights = by_role
        .get(&TitleRole::Copyright)
        .map_or(0, Vec::len);

    // Background defines the design scale used to scale the remaining
    // placement fields and typography layers.
    let background = first(TitleRole::Background).and_then(|candidate| {
        let image = decode(candidate)?;
        let scale_x = frame_width as f32 / image.width.max(1) as f32;
        let scale_y = frame_height as f32 / image.height.max(1) as f32;
        let scale = scale_x.max(scale_y);
        let dest_w = (image.width as f32 * scale).round() as i32;
        let dest_h = (image.height as f32 * scale).round() as i32;
        Some(PlacedImage {
            image,
            x: (frame_width as i32 - dest_w) / 2,
            y: (frame_height as i32 - dest_h) / 2,
            scale,
        })
    });
    let design_scale = background
        .as_ref()
        .map(|placed| frame_width as f32 / placed.image.width.max(1) as f32)
        .unwrap_or(1.0);
    let background_id = first(TitleRole::Background).map(|candidate| candidate.id);
    let background_name = first(TitleRole::Background).map(|candidate| candidate.name.clone());

    let band_y = (frame_height as f32 * layout.title_menu_band_top).round() as i32;

    let logo_candidate = by_role.get(&TitleRole::Logo).and_then(|list| {
        list.iter()
            .find_map(|candidate| decode(candidate).map(|image| (candidate, image)))
    });
    let logo = logo_candidate.as_ref().map(|(_, image)| {
        let width = (image.width as f32 * design_scale).round() as i32;
        PlacedImage {
            x: (frame_width as i32 - width) / 2,
            y: (frame_height as f32 * layout.title_logo_top).round() as i32,
            scale: design_scale,
            image: Arc::clone(image),
        }
    });
    let logo_glow = {
        let mut glow_candidates: Vec<&Candidate> = Vec::new();
        if let Some(list) = by_role.get(&TitleRole::LogoGlow) {
            glow_candidates.extend(list.iter());
        }
        if let (Some((main, _)), Some(list)) =
            (logo_candidate.as_ref(), by_role.get(&TitleRole::Logo))
        {
            let main_stem = paired_stem(&main.name);
            for candidate in list {
                if (candidate.id != main.id || candidate.name != main.name)
                    && paired_stem(&candidate.name) == main_stem
                {
                    glow_candidates.push(candidate);
                }
            }
        }
        glow_candidates
            .into_iter()
            .min_by_key(|candidate| {
                let distance = logo_candidate.as_ref().map_or(0, |(main, _)| {
                    candidate
                        .width
                        .abs_diff(main.width)
                        .saturating_add(candidate.height.abs_diff(main.height))
                });
                (distance, candidate.rva, candidate.id)
            })
            .and_then(|chosen| {
                let image = decode(chosen)?;
                let width = (image.width as f32 * design_scale).round() as i32;
                let height = (image.height as f32 * design_scale).round() as i32;
                let (center_x, center_y) = match &logo {
                    Some(logo) => (
                        logo.x + (logo.image.width as f32 * logo.scale).round() as i32 / 2,
                        logo.y + (logo.image.height as f32 * logo.scale).round() as i32 / 2,
                    ),
                    None => (frame_width as i32 / 2, frame_height as i32 / 2),
                };
                Some(PlacedImage {
                    x: center_x - width / 2,
                    y: center_y - height / 2,
                    scale: design_scale,
                    image,
                })
            })
    };
    let menu_background = first(TitleRole::MenuBackground).and_then(|candidate| {
        let image = decode(candidate)?;
        let scale_x = frame_width as f32 / image.width.max(1) as f32;
        let scale_y = frame_height as f32 / image.height.max(1) as f32;
        let scale = scale_x.max(scale_y);
        Some(PlacedImage {
            x: (frame_width as i32 - (image.width as f32 * scale).round() as i32) / 2,
            y: (frame_height as i32 - (image.height as f32 * scale).round() as i32) / 2,
            scale,
            image,
        })
    });
    let menu_variants: Vec<(Candidate, Arc<Image>)> = by_role
        .get(&TitleRole::Menu)
        .map(|list| {
            list.iter()
                .filter_map(|candidate| decode(candidate).map(|image| (candidate.clone(), image)))
                .collect()
        })
        .unwrap_or_default();
    let (menu_base, menu_selected) = if menu_variants.len() >= 2 {
        let grid: Vec<&(Candidate, Arc<Image>)> = menu_variants
            .iter()
            .filter(|(_, image)| menu_is_grid(image))
            .collect();
        if !grid.is_empty() {
            let mut references: Vec<&str> = Vec::new();
            if let Some((candidate, _)) = logo_candidate.as_ref() {
                references.push(candidate.name.as_str());
            }
            if let Some(name) = background_name.as_deref() {
                references.push(name);
            }
            let chosen = grid
                .into_iter()
                .max_by(|left, right| {
                    companion_score(&left.0.name, &references)
                        .cmp(&companion_score(&right.0.name, &references))
                        .then_with(|| {
                            companion_key(&right.0.name)
                                .len()
                                .cmp(&companion_key(&left.0.name).len())
                        })
                        .then_with(|| right.0.rva.cmp(&left.0.rva))
                        .then_with(|| right.0.id.cmp(&left.0.id))
                })
                .expect("grid menu candidates");
            (Some(chosen.clone()), None)
        } else {
            let stem = paired_stem(&menu_variants[0].0.name);
            let paired = menu_variants
                .iter()
                .all(|(candidate, _)| paired_stem(&candidate.name) == stem);
            if paired {
                let mut ordered: Vec<&(Candidate, Arc<Image>)> = menu_variants.iter().collect();
                ordered.sort_by(|left, right| {
                    visible_luminance(&left.1)
                        .total_cmp(&visible_luminance(&right.1))
                        .then_with(|| left.0.rva.cmp(&right.0.rva))
                        .then_with(|| left.0.id.cmp(&right.0.id))
                });
                let base = ordered[0];
                let highlight = ordered[ordered.len() - 1];
                if base.1.width == highlight.1.width
                    && base.1.height == highlight.1.height
                    && (visible_luminance(&highlight.1) - visible_luminance(&base.1)).abs() > 0.5
                {
                    (Some(base.clone()), Some(Arc::clone(&highlight.1)))
                } else {
                    (Some(base.clone()), None)
                }
            } else {
                (menu_variants.first().cloned(), None)
            }
        }
    } else {
        (menu_variants.first().cloned(), None)
    };
    let menu = menu_base.as_ref().and_then(|(_, image)| {
        let mut strip =
            build_menu_strip(Arc::clone(image), frame_width, frame_height, design_scale, layout)?;
        if menu_selected.is_some() {
            strip.selection_box = false;
        }
        Some(strip)
    });
    let menu_glow = by_role
        .get(&TitleRole::MenuGlow)
        .and_then(|list| {
            list.iter()
                .filter_map(|candidate| decode(candidate).map(|image| (candidate, image)))
                .filter(|(_, image)| {
                    menu.as_ref().is_none_or(|strip| {
                        image.width == strip.image.width && image.height == strip.image.height
                    })
                })
                .max_by_key(|(candidate, image)| {
                    (visible_alpha_energy(image), std::cmp::Reverse(candidate.rva))
                })
                .map(|(_, image)| image)
        });
    let arrow = first(TitleRole::Arrow).and_then(|candidate| {
        let image = decode(candidate)?;
        Some(super::ArrowSheet {
            scale: design_scale,
            image,
        })
    });
    let bar = first(TitleRole::Bar).and_then(|candidate| {
        let image = decode(candidate)?;
        Some(PlacedImage {
            x: 0,
            y: band_y,
            scale: design_scale,
            image,
        })
    });
    let copyright: Vec<PlacedImage> = by_role
        .get(&TitleRole::Copyright)
        .map(|list| {
            list.iter()
                .filter_map(|candidate| {
                    let image = decode(candidate)?;
                    let width = (image.width as f32 * design_scale).round() as i32;
                    let height = (image.height as f32 * design_scale).round() as i32;
                    Some(PlacedImage {
                        x: (frame_width as i32 - width) / 2,
                        y: frame_height as i32 - height,
                        scale: design_scale,
                        image,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let effects: Vec<TitleLayerRef> = by_role
        .get(&TitleRole::Effect)
        .map(|list| {
            list.iter()
                .map(|candidate| TitleLayerRef {
                    role: TitleRole::Effect,
                    image_id: candidate.id,
                    name: candidate.name.clone(),
                    reference_rva: candidate.rva,
                })
                .collect()
        })
        .unwrap_or_default();
    let mut movies: Vec<TitleMovieLayer> = Vec::new();
    if !fallback {
        let image_ids: std::collections::BTreeSet<u16> = by_role
            .values()
            .flatten()
            .map(|candidate| candidate.id)
            .collect();
        for (id, rva) in &refs {
            if image_ids.contains(id) {
                continue;
            }
            let Some(name) = index.qualified_name_of_word(*id) else {
                continue;
            };
            let lower = base_name(&name).to_ascii_lowercase();
            if !lower.contains("title") && !lower.contains("movie") && !lower.contains("film") {
                continue;
            }
            if index.image_size(&name).is_some() {
                continue;
            }
            movies.push(TitleMovieLayer {
                image_id: *id,
                name,
                reference_rva: *rva,
            });
        }
        movies.sort_by(|left, right| {
            left.reference_rva
                .cmp(&right.reference_rva)
                .then_with(|| left.image_id.cmp(&right.image_id))
        });
    }
    diagnostics.movies = movies.len();
    diagnostics.effects = effects.len();
    diagnostics.animation_frames = effects.len();
    let animation_ticks = facts
        .and_then(|facts| facts.animation_ticks)
        .unwrap_or(layout.title_animation_ticks);
    let timing_fallback = !effects.is_empty()
        && movies.is_empty()
        && facts.and_then(|facts| facts.animation_ticks).is_none();
    diagnostics.animation_timing_fallback = timing_fallback;
    let animation = TitleAnimationPlan {
        frames: effects.clone(),
        movie: movies.first().cloned(),
        frame_ticks: animation_ticks.max(1),
        timing_fallback,
    };

    let mut audio_list: Vec<(u32, u32)> = audio_refs_map
        .iter()
        .map(|(id, rva)| (*rva, *id))
        .collect();
    audio_list.sort_unstable();
    let audio_reference_count = audio_list.len();
    let mut audio = TitleAudioPlan {
        references: audio_reference_count,
        ..TitleAudioPlan::default()
    };
    for (_, id) in audio_list {
        match index.audio_word_of(id) {
            Some(word) => {
                diagnostics.audio_resolved += 1;
                match word.kind {
                    AudioWordKind::Music if audio.bgm.is_none() => audio.bgm = Some(word),
                    AudioWordKind::Se if audio.se.is_none() => audio.se = Some(word),
                    _ => {}
                }
            }
            None => diagnostics.audio_missing += 1,
        }
    }
    audio.references = audio_reference_count;
    diagnostics.audio_references = audio.references;
    audio.missing = diagnostics.audio_missing;

    let items = menu
        .as_ref()
        .map(|strip| strip.items.clone())
        .unwrap_or_default();
    let mut menu_tasks: Vec<(u32, String)> = task_refs_map
        .into_iter()
        .filter(|(name, _)| !name.to_ascii_lowercase().contains("debug"))
        .map(|(name, rva)| (rva, name))
        .collect();
    menu_tasks.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.cmp(&right.1))
    });
    let mut menu_task_names: Vec<String> = Vec::new();
    for (_, name) in menu_tasks {
        if !menu_task_names.contains(&name) {
            menu_task_names.push(name);
        }
    }
    diagnostics.menu_tasks = menu_task_names.len();
    let mut menu_routes: Vec<TitleMenuAction> = Vec::with_capacity(items.len());
    for index in 0..items.len() {
        if index == 0 {
            menu_routes.push(TitleMenuAction::Start);
        } else if let Some(task) = menu_task_names.get(index - 1) {
            menu_routes.push(TitleMenuAction::Task(task.clone()));
        } else {
            diagnostics.unrouted_menu_items += 1;
            menu_routes.push(TitleMenuAction::Unmapped);
        }
    }

    diagnostics.missing_background = background.is_none();
    diagnostics.missing_logo = logo.is_none();
    diagnostics.missing_menu = menu.is_none();
    let expects_menu_background = by_role
        .get(&TitleRole::MenuBackground)
        .is_some_and(|list| !list.is_empty());
    diagnostics.missing_menu_background = expects_menu_background && menu_background.is_none();
    let expects_glow = by_role
        .get(&TitleRole::LogoGlow)
        .is_some_and(|list| !list.is_empty())
        || by_role
            .get(&TitleRole::MenuGlow)
            .is_some_and(|list| !list.is_empty());
    diagnostics.missing_glow = expects_glow && logo_glow.is_none() && menu_glow.is_none();
    diagnostics.missing_arrow = by_role
        .get(&TitleRole::Arrow)
        .is_some_and(|list| !list.is_empty())
        && arrow.is_none();
    diagnostics.missing_bar = by_role
        .get(&TitleRole::Bar)
        .is_some_and(|list| !list.is_empty())
        && bar.is_none();
    diagnostics.missing_copyright = by_role
        .get(&TitleRole::Copyright)
        .is_some_and(|list| !list.is_empty())
        && copyright.is_empty();

    let transition_ticks = facts
        .and_then(|facts| facts.transition_ticks)
        .unwrap_or(layout.title_transition_ticks)
        .max(1);
    let has_any = background.is_some()
        || logo.is_some()
        || menu.is_some()
        || !copyright.is_empty();
    let screen = has_any.then_some(TitleScreen {
        background,
        background_id,
        background_name,
        logo,
        logo_glow,
        bar,
        bar_alpha: layout.title_bar_alpha,
        menu_background,
        menu,
        menu_selected,
        menu_glow,
        arrow,
        copyright,
        effects,
        movies,
        animation,
        audio,
        menu_routes,
        transition_ticks,
        items,
        design_scale,
        band_y,
    });
    Discovery { screen, diagnostics }
}
fn alpha_bands(samples: &[u32], threshold: u32) -> Vec<(usize, usize)> {
    let mut bands = Vec::new();
    let mut start: Option<usize> = None;
    for (index, value) in samples.iter().enumerate() {
        if *value > threshold {
            if start.is_none() {
                start = Some(index);
            }
        } else if let Some(from) = start.take() {
            bands.push((from, index - 1));
        }
    }
    if let Some(from) = start {
        bands.push((from, samples.len() - 1));
    }
    bands
}

fn row_column_groups(image: &Image, y0: usize, y1: usize) -> Vec<(usize, usize)> {
    let width = image.width as usize;
    let height = image.height as usize;
    if width == 0 || height == 0 || y1 >= height || image.pixels.len() < width * height * 4 {
        return Vec::new();
    }
    let mut energy = vec![0u32; width];
    for y in y0..=y1 {
        for x in 0..width {
            if image.pixels[(y * width + x) * 4 + 3] > 32 {
                energy[x] += 1;
            }
        }
    }
    let gap = (width / 32).max(2);
    let mut groups: Vec<(usize, usize)> = Vec::new();
    for band in alpha_bands(&energy, 0) {
        if let Some(last) = groups.last_mut()
            && band.0.saturating_sub(last.1) < gap
        {
            last.1 = band.1;
        } else {
            groups.push(band);
        }
    }
    groups
}

/// Build the menu strip geometry from the resource's own pixel cell layout.
/// A grid of several row bands and two state columns is a vertical menu;
/// otherwise the first row band is a horizontal label strip.
fn build_menu_strip(
    image: Arc<Image>,
    frame_width: u32,
    frame_height: u32,
    scale: f32,
    layout: &UiLayout,
) -> Option<MenuStrip> {
    let width = image.width as usize;
    let height = image.height as usize;
    if width == 0 || height == 0 || image.pixels.len() < width * height * 4 {
        return None;
    }
    let mut row_energy = vec![0u32; height];
    for y in 0..height {
        let mut sum = 0u32;
        for x in 0..width {
            if image.pixels[(y * width + x) * 4 + 3] > 32 {
                sum += 1;
            }
        }
        row_energy[y] = sum;
    }
    let row_bands = alpha_bands(&row_energy, 0);
    let first_row = *row_bands.first()?;
    let first_groups = row_column_groups(&image, first_row.0, first_row.1);
    if first_groups.is_empty() {
        return None;
    }

    if row_bands.len() >= 3 && first_groups.len() == 2 {
        let anchor_x = (frame_width / 2) as i32;
        let top_base = frame_height as i32 - (image.height as f32 * scale).round() as i32;
        let mut items = Vec::new();
        for (y0, y1) in row_bands {
            let groups = row_column_groups(&image, y0, y1);
            if groups.len() < 2 {
                continue;
            }
            let left = groups[0];
            let right = groups[groups.len() - 1];
            let row_height = (y1 - y0 + 1) as u32;
            let normal = SourceRect {
                x: left.0 as u32,
                y: y0 as u32,
                width: (left.1 - left.0 + 1) as u32,
                height: row_height,
            };
            let selected = SourceRect {
                x: right.0 as u32,
                y: y0 as u32,
                width: (right.1 - right.0 + 1) as u32,
                height: row_height,
            };
            let dest_y = top_base + (y0 as f32 * scale).round() as i32;
            let normal_width = (normal.width as f32 * scale).round().max(1.0) as u32;
            let normal_height = (normal.height as f32 * scale).round().max(1.0) as u32;
            let selected_width = (selected.width as f32 * scale).round().max(1.0) as u32;
            let selected_height = (selected.height as f32 * scale).round().max(1.0) as u32;
            let normal_dest = DestRect {
                x: anchor_x - normal_width as i32 / 2,
                y: dest_y,
                width: normal_width,
                height: normal_height,
            };
            let selected_dest = DestRect {
                x: anchor_x - selected_width as i32 / 2,
                y: dest_y + (normal_height as i32 - selected_height as i32) / 2,
                width: selected_width,
                height: selected_height,
            };
            let left_edge = normal_dest.x.min(selected_dest.x);
            let right_edge = (normal_dest.x + normal_dest.width as i32)
                .max(selected_dest.x + selected_dest.width as i32);
            let top_edge = normal_dest.y.min(selected_dest.y);
            let bottom_edge = (normal_dest.y + normal_dest.height as i32)
                .max(selected_dest.y + selected_dest.height as i32);
            items.push(MenuItem {
                x: left_edge,
                y: top_edge,
                width: (right_edge - left_edge).max(1),
                height: (bottom_edge - top_edge).max(1),
                normal,
                selected: Some(selected),
                normal_dest,
                selected_dest: Some(selected_dest),
            });
        }
        if items.is_empty() {
            return None;
        }
        return Some(MenuStrip {
            image,
            scale,
            items,
            selection_box: false,
        });
    }

    let src_y = first_row.0 as u32;
    let src_height = (first_row.1 - first_row.0 + 1) as u32;
    let band_y = (frame_height as f32 * layout.title_menu_band_top).round() as i32;
    let dest_y = band_y + (src_y as f32 * scale).round() as i32;
    let items = first_groups
        .iter()
        .map(|(from, to)| {
            let source = SourceRect {
                x: *from as u32,
                y: src_y,
                width: (to - from + 1) as u32,
                height: src_height,
            };
            let x = (source.x as f32 * scale).round() as i32;
            let width = (source.width as f32 * scale).round().max(1.0) as u32;
            let height = (source.height as f32 * scale).round().max(1.0) as u32;
            let dest = DestRect {
                x,
                y: dest_y,
                width,
                height,
            };
            MenuItem {
                x,
                y: dest_y,
                width: width as i32,
                height: height as i32,
                normal: source,
                selected: None,
                normal_dest: dest,
                selected_dest: None,
            }
        })
        .collect();
    Some(MenuStrip {
        image,
        scale,
        items,
        selection_box: true,
    })
}

/// Paint the title screen selected from the engine profile and highlight the
/// current menu selection.
pub fn draw_title(canvas: &mut super::Canvas, title: &TitleScreen, selection: usize) {
    draw_title_animated(canvas, title, selection, None, 0.0);
}

/// Add a decoded movie frame onto the canvas with additive blending so dark
/// frames leave the title artwork intact instead of replacing it.
fn draw_image_additive(
    canvas: &mut super::Canvas,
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
    if !alpha.is_finite() || alpha <= 0.0 {
        return;
    }
    let src_width = image.width as usize;
    let src_height = image.height as usize;
    if image.pixels.len() < src_width * src_height * 4 {
        return;
    }
    for row in 0..dest_height {
        let sy = ((u64::from(row) * src_height as u64) / u64::from(dest_height)) as usize;
        let ty = dest_y.saturating_add(row as i32);
        if ty < 0 || ty >= canvas.height as i32 {
            continue;
        }
        for column in 0..dest_width {
            let sx = ((u64::from(column) * src_width as u64) / u64::from(dest_width)) as usize;
            let tx = dest_x.saturating_add(column as i32);
            if tx < 0 || tx >= canvas.width as i32 {
                continue;
            }
            let at = (sy * src_width + sx) * 4;
            let source_alpha = f32::from(image.pixels[at + 3]) / 255.0 * alpha;
            if source_alpha <= 0.0 {
                continue;
            }
            let index = ((ty as u32 * canvas.width + tx as u32) * 4) as usize;
            if index + 3 >= canvas.pixels.len() {
                continue;
            }
            for channel in 0..3 {
                let add = f32::from(image.pixels[at + channel]) * source_alpha;
                let current = f32::from(canvas.pixels[index + channel]);
                canvas.pixels[index + channel] = (current + add).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// Paint the title screen with an optional clock-sampled animation frame and a
/// black transition overlay.
pub fn draw_title_animated(
    canvas: &mut super::Canvas,
    title: &TitleScreen,
    selection: usize,
    animation_frame: Option<&Arc<Image>>,
    blackout: f32,
) {
    use super::{Canvas, draw_image};

    fn paint_placed(canvas: &mut Canvas, placed: &PlacedImage, alpha: f32) {
        let width = (placed.image.width as f32 * placed.scale).round().max(1.0) as u32;
        let height = (placed.image.height as f32 * placed.scale).round().max(1.0) as u32;
        draw_image(
            canvas,
            &placed.image,
            0,
            0,
            placed.image.width,
            placed.image.height,
            placed.x,
            placed.y,
            width,
            height,
            alpha,
        );
    }
    if let Some(background) = &title.background {
        let width = (background.image.width as f32 * background.scale).round() as u32;
        let height = (background.image.height as f32 * background.scale).round() as u32;
        draw_image(
            canvas,
            &background.image,
            0,
            0,
            background.image.width,
            background.image.height,
            background.x,
            background.y,
            width,
            height,
            1.0,
        );
    } else {
        canvas.fill_rect(0, 0, canvas.width, canvas.height, [12, 40, 92, 255]);
    }
    if let Some(frame) = animation_frame {
        draw_image_additive(
            canvas,
            frame,
            0,
            0,
            canvas.width,
            canvas.height,
            1.0,
        );
    }
    if let Some(placed) = &title.menu_background {
        paint_placed(canvas, placed, 1.0);
    }
    if let Some(bar) = &title.bar {
        let height = (bar.image.height as f32 * bar.scale).round().max(1.0) as u32;
        let strip_width = (bar.image.width as f32 * bar.scale).round().max(1.0) as u32;
        if bar.image.width >= bar.image.height || strip_width >= canvas.width / 2 {
            draw_image(
                canvas,
                &bar.image,
                0,
                0,
                bar.image.width,
                bar.image.height,
                0,
                bar.y,
                canvas.width,
                height,
                title.bar_alpha,
            );
        } else {
            let mut x = bar.x;
            while x < canvas.width as i32 {
                let chunk = strip_width.min((canvas.width as i32 - x) as u32);
                draw_image(
                    canvas,
                    &bar.image,
                    0,
                    0,
                    chunk,
                    bar.image.height,
                    x,
                    bar.y,
                    chunk,
                    height,
                    title.bar_alpha,
                );
                x += strip_width as i32;
            }
        }
    }
    if let Some(menu) = &title.menu {
        for (index, item) in menu.items.iter().enumerate() {
            let selected = index == selection;
            let (source, dest) = match (selected, item.selected, item.selected_dest) {
                (true, Some(source), Some(dest)) => (source, dest),
                _ => (item.normal, item.normal_dest),
            };
            if selected
                && let Some(glow) = &title.menu_glow
                && glow.width == menu.image.width
                && glow.height == menu.image.height
            {
                let pad = (source.height.max(8)) as i32;
                let sx0 = (source.x as i32 - pad).clamp(0, glow.width as i32);
                let sy0 = (source.y as i32 - pad).clamp(0, glow.height as i32);
                let sx1 = ((source.x + source.width) as i32 + pad).clamp(sx0, glow.width as i32);
                let sy1 = ((source.y + source.height) as i32 + pad).clamp(sy0, glow.height as i32);
                if sx1 > sx0 && sy1 > sy0 {
                    let scale_x = dest.width as f32 / source.width.max(1) as f32;
                    let scale_y = dest.height as f32 / source.height.max(1) as f32;
                    let left_pad = ((source.x as i32 - sx0) as f32 * scale_x).round() as i32;
                    let top_pad = ((source.y as i32 - sy0) as f32 * scale_y).round() as i32;
                    draw_image(
                        canvas,
                        glow,
                        sx0 as u32,
                        sy0 as u32,
                        (sx1 - sx0) as u32,
                        (sy1 - sy0) as u32,
                        dest.x - left_pad,
                        dest.y - top_pad,
                        ((sx1 - sx0) as f32 * scale_x).round().max(1.0) as u32,
                        ((sy1 - sy0) as f32 * scale_y).round().max(1.0) as u32,
                        1.0,
                    );
                }
            }
            if selected
                && let Some(highlight) = &title.menu_selected
                && highlight.width == menu.image.width
                && highlight.height == menu.image.height
            {
                draw_image(
                    canvas,
                    highlight,
                    source.x,
                    source.y,
                    source.width,
                    source.height,
                    dest.x,
                    dest.y,
                    dest.width,
                    dest.height,
                    1.0,
                );
                continue;
            }
            draw_image(
                canvas,
                &menu.image,
                source.x,
                source.y,
                source.width,
                source.height,
                dest.x,
                dest.y,
                dest.width,
                dest.height,
                1.0,
            );
        }
        if menu.selection_box
            && title.menu_selected.is_none()
            && let Some(item) = title.items.get(selection)
        {
            let pad = (item.height / 4).max(4);
            canvas.fill_rect(
                item.x - pad,
                item.y - pad,
                (item.width + pad * 2) as u32,
                (item.height + pad * 2) as u32,
                [255, 255, 255, 38],
            );
        }
        if let Some(arrow) = &title.arrow
            && let Some(item) = title.items.get(selection)
        {
            let cell_w = (arrow.image.width / 2).max(1);
            let cell_h = (arrow.image.height / 2).max(1);
            let width = (cell_w as f32 * arrow.scale).round().max(1.0) as u32;
            let height = (cell_h as f32 * arrow.scale).round().max(1.0) as u32;
            let gap = (width as i32 / 3).max(4);
            let y = item.y + (item.height - height as i32) / 2;
            let left_x = (item.x - gap - width as i32).max(0);
            let right_x = (item.x + item.width + gap).min(canvas.width as i32 - width as i32);
            draw_image(
                canvas,
                &arrow.image,
                0,
                cell_h,
                cell_w,
                cell_h,
                left_x,
                y,
                width,
                height,
                1.0,
            );
            draw_image(
                canvas,
                &arrow.image,
                cell_w,
                cell_h,
                cell_w,
                cell_h,
                right_x,
                y,
                width,
                height,
                1.0,
            );
        }
    }
    for placed in &title.copyright {
        paint_placed(canvas, placed, 1.0);
    }
    if let Some(glow) = &title.logo_glow {
        paint_placed(canvas, glow, 1.0);
    }
    if let Some(logo) = &title.logo {
        let width = (logo.image.width as f32 * logo.scale).round().max(1.0) as u32;
        let height = (logo.image.height as f32 * logo.scale).round().max(1.0) as u32;
        draw_image(
            canvas,
            &logo.image,
            0,
            0,
            logo.image.width,
            logo.image.height,
            logo.x,
            logo.y,
            width,
            height,
            1.0,
        );
    }
    let alpha = blackout.clamp(0.0, 1.0);
    if alpha > 0.0 {
        let level = (alpha * 255.0).round() as u8;
        canvas.fill_rect(0, 0, canvas.width, canvas.height, [0, 0, 0, level]);
    }
}

/// Hit test over the title menu items for pointer input.
pub fn hit_test(title: &TitleScreen, x: f64, y: f64) -> Option<usize> {
    for (index, item) in title.items.iter().enumerate() {
        let pad = (item.height / 3).max(6);
        let left = f64::from(item.x - pad);
        let right = f64::from(item.x + item.width + pad);
        let top = f64::from(item.y - pad);
        let bottom = f64::from(item.y + item.height + pad);
        if x >= left && x <= right && y >= top && y <= bottom {
            return Some(index);
        }
    }
    None
}

/// Compact deterministic summary of a discovered title screen, used by
/// probes and regression baselines. It carries counts and the layout hash
/// rather than entry names.
pub fn summary(screen: Option<&TitleScreen>, diagnostics: &TitleDiagnostics) -> String {
    let hash = screen.map(layout_hash).unwrap_or(0);
    format!(
        "backgrounds={} logo={} logo_glow={} menu_items={} menu_background={} menu_glow={} arrow={} bar={} copyrights={} effects={} movies={} missing={} fallback={} layout_hash={hash:016x}",
        diagnostics.backgrounds,
        usize::from(screen.is_some_and(|screen| screen.logo.is_some())),
        usize::from(screen.is_some_and(|screen| screen.logo_glow.is_some())),
        screen.map_or(0, |screen| screen.items.len()),
        usize::from(
            screen.is_some_and(|screen| screen.menu_background.is_some())
        ),
        usize::from(screen.is_some_and(|screen| screen.menu_glow.is_some())),
        usize::from(screen.is_some_and(|screen| screen.arrow.is_some())),
        usize::from(screen.is_some_and(|screen| screen.bar.is_some())),
        screen.map_or(0, |screen| screen.copyright.len()),
        diagnostics.effects,
        diagnostics.movies,
        diagnostics.missing_count(),
        diagnostics.profile_fallback,
    )
}

/// FNV-1a hash over the selected assets, their placement and the menu cells;
/// it changes when profile references or resource geometry change.
pub fn layout_hash(title: &TitleScreen) -> u64 {
    fn feed(hash: &mut u64, bytes: &[u8]) {
        for byte in bytes {
            *hash ^= u64::from(*byte);
            *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    fn feed_placed(hash: &mut u64, role: &str, placed: &PlacedImage) {
        feed(hash, role.as_bytes());
        feed(hash, &placed.image.width.to_le_bytes());
        feed(hash, &placed.image.height.to_le_bytes());
        feed(hash, &placed.x.to_le_bytes());
        feed(hash, &placed.y.to_le_bytes());
        feed(hash, &(placed.scale * 1000.0).round().to_le_bytes());
    }
    fn feed_image(hash: &mut u64, image: &Image) {
        feed(hash, &image.width.to_le_bytes());
        feed(hash, &image.height.to_le_bytes());
        let mut pixels = 0xcbf2_9ce4_8422_2325u64;
        for byte in &image.pixels {
            pixels ^= u64::from(*byte);
            pixels = pixels.wrapping_mul(0x0000_0100_0000_01b3);
        }
        feed(hash, &pixels.to_le_bytes());
    }
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    if let (Some(id), Some(name)) = (title.background_id, &title.background_name) {
        feed(&mut hash, &id.to_le_bytes());
        feed(&mut hash, name.as_bytes());
    }
    if let Some(placed) = &title.background {
        feed_placed(&mut hash, "background", placed);
    }
    if let Some(placed) = &title.logo {
        feed_placed(&mut hash, "logo", placed);
    }
    if let Some(placed) = &title.logo_glow {
        feed_placed(&mut hash, "logo_glow", placed);
    }
    if let Some(placed) = &title.bar {
        feed_placed(&mut hash, "bar", placed);
    }
    if let Some(placed) = &title.menu_background {
        feed_placed(&mut hash, "menu_background", placed);
    }
    for placed in &title.copyright {
        feed_placed(&mut hash, "copyright", placed);
    }
    if let Some(menu) = &title.menu {
        feed(&mut hash, b"menu");
        feed_image(&mut hash, &menu.image);
        for item in &menu.items {
            feed(&mut hash, &item.x.to_le_bytes());
            feed(&mut hash, &item.y.to_le_bytes());
            feed(&mut hash, &item.width.to_le_bytes());
            feed(&mut hash, &item.height.to_le_bytes());
            feed(&mut hash, &item.normal.x.to_le_bytes());
            feed(&mut hash, &item.normal.y.to_le_bytes());
            feed(&mut hash, &item.normal.width.to_le_bytes());
            feed(&mut hash, &item.normal.height.to_le_bytes());
        }
    }
    if let Some(selected) = &title.menu_selected {
        feed(&mut hash, b"menu_selected");
        feed_image(&mut hash, selected);
    }
    if let Some(menu_glow) = &title.menu_glow {
        feed(&mut hash, b"menu_glow");
        feed_image(&mut hash, menu_glow);
    }
    if let Some(arrow) = &title.arrow {
        feed(&mut hash, b"arrow");
        feed(&mut hash, &arrow.image.width.to_le_bytes());
        feed(&mut hash, &arrow.image.height.to_le_bytes());
        feed(&mut hash, &(arrow.scale * 1000.0).round().to_le_bytes());
    }
    for layer in &title.effects {
        feed(&mut hash, layer.role.label().as_bytes());
        feed(&mut hash, &layer.image_id.to_le_bytes());
        feed(&mut hash, layer.name.as_bytes());
    }
    for movie in &title.movies {
        feed(&mut hash, &movie.image_id.to_le_bytes());
        feed(&mut hash, movie.name.as_bytes());
    }
    for route in &title.menu_routes {
        feed(&mut hash, route.label().as_bytes());
    }
    feed(&mut hash, &title.animation.frame_ticks.to_le_bytes());
    if let Some(word) = &title.audio.bgm {
        feed(&mut hash, b"bgm");
        feed(&mut hash, &word.word.to_le_bytes());
    }
    if let Some(word) = &title.audio.se {
        feed(&mut hash, b"se");
        feed(&mut hash, &word.word.to_le_bytes());
    }
    hash
}

/// Compact deterministic summary of the title animation, routing and audio
/// derivation, used by probes, gated captures and SPEC records.
pub fn animation_summary(screen: Option<&TitleScreen>, diagnostics: &TitleDiagnostics) -> String {
    format!(
        "frames={} movie={} menu_tasks={} unrouted={} audio_refs={} audio_resolved={} audio_missing={} frame_ticks={} timing_fallback={} transition_ticks={}",
        diagnostics.animation_frames,
        usize::from(screen.is_some_and(|screen| screen.animation.movie.is_some())),
        diagnostics.menu_tasks,
        diagnostics.unrouted_menu_items,
        diagnostics.audio_references,
        diagnostics.audio_resolved,
        diagnostics.audio_missing,
        screen.map_or(0, |screen| screen.animation.frame_ticks),
        diagnostics.animation_timing_fallback,
        screen.map_or(0, |screen| screen.transition_ticks),
    )
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::exe::EngineProfile;
    use crate::fixtures::{PakEntry, PakPlan, build_pak, cz0_pixels};

    fn temp_root(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "luca-title-{}-{}-{tag}",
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

    fn horizontal_menu() -> Vec<u8> {
        let mut pixels = vec![[0u8; 4]; 320 * 40];
        for y in 8..20u16 {
            for range in [20..60u16, 130..175u16, 250..292u16] {
                for x in range {
                    pixels[y as usize * 320 + x as usize] = [240, 240, 248, 255];
                }
            }
        }
        cz0_pixels(320, 40, move |x, y| {
            pixels[y as usize * 320 + x as usize]
        })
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
        cz0_pixels(160, 120, move |x, y| {
            pixels[y as usize * 160 + x as usize]
        })
    }

    fn package(root: &Path, entries: &[(&str, Vec<u8>)]) {
        let bytes = build_pak(&PakPlan {
            flags: 0x0103_0603,
            block_size: 256,
            id_start: 60001,
            subdir: None,
            entries: entries
                .iter()
                .map(|(name, data)| PakEntry::new(*name, data.clone()))
                .collect(),
        });
        let path = root.join("image/skin.PAK");
        fs::create_dir_all(path.parent().expect("parent")).expect("parent");
        fs::write(path, bytes).expect("package");
    }

    #[test]
    fn title_background_selected_by_profile_not_area_heuristic() {
        let first = temp_root("horizontal");
        package(
            &first,
            &[
                ("title_bg_huge", solid(640, 360, [10, 20, 30, 255])),
                ("title_bg01", solid(320, 180, [30, 60, 90, 255])),
                ("title_logo01", solid(80, 32, [220, 220, 220, 255])),
                ("title_menu1", horizontal_menu()),
            ],
        );
        let index = ResourceIndex::open(&first).expect("index");
        // The huge background is deliberately left out of the profile refs.
        let profile = EngineProfile::fixture_title_profile(&[60002, 60003, 60004]);
        let discovery = discover(&index, 640, 360, Some(&profile));
        let screen = discovery.screen.as_ref().expect("title screen");
        assert_eq!(screen.background_id, Some(60002));
        assert_eq!(
            screen.background.as_ref().expect("background").image.width,
            320
        );
        assert!(!discovery.diagnostics.profile_fallback);
        assert_eq!(discovery.diagnostics.unreferenced_role_assets, 1);
        assert!(!discovery.diagnostics.missing_background);
        assert!(!discovery.diagnostics.missing_logo);
        assert!(!discovery.diagnostics.missing_menu);
        let menu = screen.menu.as_ref().expect("menu strip");
        assert_eq!(menu.items.len(), 3);
        assert!(menu.selection_box);
        for (index, item) in menu.items.iter().enumerate() {
            let hit = hit_test(
                screen,
                f64::from(item.x) + f64::from(item.width) / 2.0,
                f64::from(item.y) + f64::from(item.height) / 2.0,
            );
            assert_eq!(hit, Some(index));
        }

        let second = temp_root("grid");
        package(
            &second,
            &[
                ("title_bg_huge", solid(640, 360, [10, 20, 30, 255])),
                ("title_bg02", solid(320, 180, [70, 40, 30, 255])),
                ("title_logo02", solid(90, 36, [230, 230, 230, 255])),
                ("title_menu2", grid_menu()),
            ],
        );
        let index = ResourceIndex::open(&second).expect("index");
        let profile = EngineProfile::fixture_title_profile(&[60002, 60003, 60004]);
        let discovery = discover(&index, 640, 360, Some(&profile));
        let screen = discovery.screen.as_ref().expect("title screen");
        assert_eq!(screen.background_id, Some(60002));
        let menu = screen.menu.as_ref().expect("grid menu");
        assert_eq!(menu.items.len(), 4);
        assert!(!menu.selection_box);
        for (index, item) in menu.items.iter().enumerate() {
            let hit = hit_test(
                screen,
                f64::from(item.x) + f64::from(item.width) / 2.0,
                f64::from(item.y) + f64::from(item.height) / 2.0,
            );
            assert_eq!(hit, Some(index), "grid row {index} hit");
        }

        let first_hash = layout_hash(
            discover(&index, 640, 360, Some(&EngineProfile::fixture_title_profile(&[60002, 60003, 60004])))
                .screen
                .as_ref()
                .expect("screen"),
        );
        let other_hash = layout_hash(
            discover(&index, 640, 360, Some(&EngineProfile::fixture_title_profile(&[60001, 60003, 60004])))
                .screen
                .as_ref()
                .expect("screen"),
        );
        assert_ne!(first_hash, other_hash, "profile references choose the background");

        // A role asset absent from the profile leaves the category missing
        // even though a large image with that name exists in the index.
        let missing = discover(
            &index,
            640,
            360,
            Some(&EngineProfile::fixture_title_profile(&[60003, 60004])),
        );
        assert!(missing.diagnostics.missing_background);
        assert_eq!(missing.screen.as_ref().expect("screen").background_id, None);

        let _ = fs::remove_dir_all(&first);
        let _ = fs::remove_dir_all(&second);
    }

    #[test]
    fn title_missing_categories_and_fallback_are_counted() {
        let root = temp_root("missing");
        package(
            &root,
            &[
                ("title_bg01", solid(320, 180, [30, 60, 90, 255])),
                ("title_logo01", solid(80, 32, [220, 220, 220, 255])),
            ],
        );
        let index = ResourceIndex::open(&root).expect("index");
        let profile = EngineProfile::fixture_title_profile(&[60001]);
        let discovery = discover(&index, 640, 360, Some(&profile));
        assert!(discovery.diagnostics.missing_logo);
        assert!(discovery.diagnostics.missing_menu);
        assert!(!discovery.diagnostics.missing_arrow);
        assert!(!discovery.diagnostics.missing_bar);
        assert!(!discovery.diagnostics.missing_menu_background);
        assert!(!discovery.diagnostics.missing_copyright);
        assert!(!discovery.diagnostics.missing_background);
        let summary = summary(discovery.screen.as_ref(), &discovery.diagnostics);
        assert!(summary.contains("backgrounds=1"));
        assert!(summary.contains("missing="));
        assert!(summary.contains("fallback=false"));

        let fallback = discover(&index, 640, 360, None);
        assert!(fallback.diagnostics.profile_fallback);
        let screen = fallback.screen.as_ref().expect("fallback title screen");
        assert!(screen.logo.is_some());
        assert!(screen.menu.is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn title_menu_routes_and_audio_follow_profile_facts() {
        let root = temp_root("routes");
        package(
            &root,
            &[
                ("title_bg01", solid(320, 180, [30, 60, 90, 255])),
                ("title_logo01", solid(80, 32, [220, 220, 220, 255])),
                ("title_menu1", horizontal_menu()),
            ],
        );
        let audio_pak = build_pak(&PakPlan {
            flags: 0x0103_0603,
            block_size: 256,
            id_start: 100001,
            subdir: None,
            entries: vec![PakEntry::new("bgm", b"OggS\0\0\0\0\0\0".to_vec())],
        });
        let music_path = root.join("music/MUSIC.PAK");
        fs::create_dir_all(music_path.parent().expect("parent")).expect("parent");
        fs::write(music_path, audio_pak).expect("audio package");
        let index = ResourceIndex::open(&root).expect("index");
        let profile =
            EngineProfile::fixture_title_profile_extended(&[60001, 60002, 60003], &[100001], &["SaveLoad"], Some(9));
        let discovery = discover(&index, 640, 360, Some(&profile));
        let screen = discovery.screen.as_ref().expect("screen");
        assert_eq!(screen.items.len(), 3);
        assert_eq!(
            screen.menu_routes,
            vec![
                TitleMenuAction::Start,
                TitleMenuAction::Task("SaveLoad".to_string()),
                TitleMenuAction::Unmapped,
            ]
        );
        assert_eq!(discovery.diagnostics.menu_tasks, 1);
        assert_eq!(discovery.diagnostics.unrouted_menu_items, 1);
        assert_eq!(discovery.diagnostics.audio_references, 1);
        assert_eq!(discovery.diagnostics.audio_resolved, 1);
        assert_eq!(discovery.diagnostics.audio_missing, 0);
        let bgm = screen.audio.bgm.as_ref().expect("music word resolves");
        assert_eq!(bgm.word, 100001);
        assert_eq!(bgm.kind, AudioWordKind::Music);
        assert_eq!(screen.animation.frame_ticks, 9);
        assert_eq!(screen.transition_ticks, 9);
        let _ = fs::remove_dir_all(&root);
    }

    fn colored_horizontal_menu(rgba: [u8; 4]) -> Vec<u8> {
        let mut pixels = vec![[0u8; 4]; 320 * 40];
        for y in 8..20u16 {
            for range in [20..60u16, 130..175u16, 250..292u16] {
                for x in range {
                    pixels[y as usize * 320 + x as usize] = rgba;
                }
            }
        }
        cz0_pixels(320, 40, move |x, y| {
            pixels[y as usize * 320 + x as usize]
        })
    }

    #[test]
    fn title_variants_follow_reference_order_and_menu_glow_energy() {
        let root = temp_root("variants");
        package(
            &root,
            &[
                ("title_bg_zebra", solid(640, 360, [10, 20, 30, 255])),
                ("title_bg_alpha", solid(640, 360, [90, 80, 70, 255])),
                ("logo_tiny", solid(80, 32, [200, 200, 200, 255])),
                ("demo_logo1a", solid(240, 64, [220, 220, 220, 255])),
                ("demo_logo1b", solid(236, 62, [250, 250, 250, 255])),
                (
                    "title_menu_01",
                    colored_horizontal_menu([240, 240, 248, 255]),
                ),
                (
                    "title_menu_01b",
                    colored_horizontal_menu([40, 70, 130, 255]),
                ),
                (
                    "title_menu_01_glow",
                    cz0_pixels(320, 40, |_, _| [255, 255, 255, 0]),
                ),
                (
                    "title_menu_01b_glow",
                    colored_horizontal_menu([255, 255, 255, 90]),
                ),
            ],
        );
        let index = ResourceIndex::open(&root).expect("index");
        let profile = EngineProfile::fixture_title_profile(&[
            60001, 60002, 60003, 60004, 60005, 60006, 60007, 60008, 60009,
        ]);
        let discovery = discover(&index, 640, 360, Some(&profile));
        let screen = discovery.screen.as_ref().expect("screen");
        assert_eq!(screen.background_id, Some(60001));
        assert_eq!(screen.logo.as_ref().expect("logo").image.width, 240);
        assert_eq!(
            screen.logo_glow.as_ref().expect("logo glow").image.width,
            236
        );
        let menu = screen.menu.as_ref().expect("menu");
        let selected = screen.menu_selected.as_ref().expect("selected menu");
        assert!(!menu.selection_box);
        assert!(
            visible_luminance(&menu.image) < visible_luminance(selected),
            "darker sheet is the normal state and brighter sheet the selection"
        );
        let glow = screen.menu_glow.as_ref().expect("menu glow");
        assert!(visible_alpha_energy(glow) > 0);
        assert_eq!(discovery.diagnostics.missing_count(), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn title_movie_frames_blend_additively_over_background() {
        let root = temp_root("additive");
        package(
            &root,
            &[
                ("title_bg", solid(640, 360, [10, 20, 30, 255])),
                ("title_logo", solid(80, 32, [220, 220, 220, 255])),
            ],
        );
        let index = ResourceIndex::open(&root).expect("index");
        let discovery = discover(&index, 640, 360, None);
        let title = discovery.screen.as_ref().expect("screen");
        let frame = Arc::new(Image {
            width: 640,
            height: 360,
            pixels: vec![0u8; 640 * 360 * 4],
            anchor: [0, 0],
            canvas: None,
        });
        let mut canvas = super::super::Canvas::new(640, 360).expect("canvas");
        draw_title_animated(&mut canvas, title, 0, Some(&frame), 0.0);
        let pixel = canvas.pixel(320, 200).expect("pixel");
        assert_eq!(&pixel[..4], &[10, 20, 30, 255]);
        let bright = Arc::new(Image {
            width: 640,
            height: 360,
            pixels: [100u8, 0, 0, 255]
                .repeat(640 * 360),
            anchor: [0, 0],
            canvas: None,
        });
        draw_title_animated(&mut canvas, title, 0, Some(&bright), 0.0);
        let added = canvas.pixel(320, 200).expect("pixel");
        assert_eq!(&added[..4], &[110, 20, 30, 255]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn title_layout_and_timing_follow_configuration() {
        let root = temp_root("config-layout");
        package(
            &root,
            &[
                ("title_bg01", solid(320, 180, [30, 60, 90, 255])),
                ("title_logo01", solid(80, 32, [220, 220, 220, 255])),
                ("title_menu1", horizontal_menu()),
                ("title_bar01", solid(4, 12, [200, 200, 255, 128])),
            ],
        );
        let index = ResourceIndex::open(&root).expect("index");
        let profile = EngineProfile::fixture_title_profile(&[60001, 60002, 60003, 60004]);
        let mut layout = UiLayout::default();
        let baseline = discover_with_layout(&index, 640, 360, Some(&profile), &layout);
        let baseline_screen = baseline.screen.as_ref().expect("screen");

        layout.title_logo_top = 0.1;
        layout.title_menu_band_top = 0.5;
        layout.title_bar_alpha = 0.8;
        layout.title_animation_ticks = 12;
        layout.title_transition_ticks = 24;
        let changed = discover_with_layout(&index, 640, 360, Some(&profile), &layout);
        let screen = changed.screen.as_ref().expect("screen");
        assert_eq!(screen.logo.as_ref().expect("logo").y, 36);
        assert_eq!(screen.band_y, 180);
        assert!((screen.bar_alpha - 0.8).abs() < 1e-6);
        assert_eq!(screen.animation.frame_ticks, 12);
        assert_eq!(screen.transition_ticks, 24);
        assert_ne!(
            layout_hash(baseline_screen),
            layout_hash(screen),
            "layout configuration changes the computed title geometry"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
