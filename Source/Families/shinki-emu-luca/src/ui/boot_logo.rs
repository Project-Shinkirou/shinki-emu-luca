//! Data-driven boot-logo sequence.
//!
//! Asset candidates come from the resource index: full-frame, fully opaque
//! images whose base name carries the logo noun derived from the engine's
//! registered boot task (`Boot` + noun). The executable's own code carries the
//! selected image words as 32-bit immediates; their first occurrence decides
//! the display order and the wait immediate stored just before a selection
//! decides the per-logo dwell. Static data doubles are a secondary dwell
//! source. Missing profile facts fall back deterministically and are counted
//! in [`BootLogoDiagnostics`], never assumed silently.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::cz::Image;
use crate::exe::EngineProfile;
use crate::profile::ResourceIndex;

/// Engine tick rate used by boot-screen waits (host grid).
pub const TICKS_PER_SECOND: u32 = 60;
/// Engine defaults when neither code nor static data provides a dwell.
pub const DEFAULT_HOLD_TICKS: u32 = 120;
/// Cross-fade length of one screen transition in engine ticks.
pub const DEFAULT_FADE_TICKS: u32 = 60;
/// Shortened fade used when the viewer skips the current logo.
pub const DEFAULT_SKIP_FADE_TICKS: u32 = 8;
/// Opaque background painted behind boot logos.
pub const BOOT_BACKGROUND: [u8; 4] = [0, 0, 0, 255];
/// Fallback noun when the executable registers no boot-logo task.
const FALLBACK_TOKEN: &str = "logo";
/// Name fragments that mark title-screen or decorative logos rather than boot
/// screens; full-frame opaque artwork still has to match the logo noun.
const NON_BOOT_TOKENS: [&str; 10] = [
    "title",
    "tm_",
    "menu",
    "button",
    "icon",
    "cursor",
    "date",
    "eye",
    "staffroll",
    "frame",
];
/// How the boot screen may be skipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootSkipRule {
    /// Confirm input or a primary pointer click ends the current logo.
    ConfirmOrPrimaryClick,
}

impl BootSkipRule {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ConfirmOrPrimaryClick => "confirm_or_primary_click",
        }
    }
}

/// Dwell and fade durations of one boot-logo plan, in 60 Hz engine ticks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootLogoTiming {
    pub hold_ticks: u32,
    pub fade_ticks: u32,
    pub skip_fade_ticks: u32,
}

impl Default for BootLogoTiming {
    fn default() -> Self {
        Self {
            hold_ticks: DEFAULT_HOLD_TICKS,
            fade_ticks: DEFAULT_FADE_TICKS,
            skip_fade_ticks: DEFAULT_SKIP_FADE_TICKS,
        }
    }
}

impl BootLogoTiming {
    pub fn with_hold(mut self, hold_ticks: u32) -> Self {
        self.hold_ticks = hold_ticks;
        self
    }

    pub fn with_fade(mut self, fade_ticks: u32) -> Self {
        self.fade_ticks = fade_ticks;
        self
    }

    pub fn with_skip_fade(mut self, skip_fade_ticks: u32) -> Self {
        self.skip_fade_ticks = skip_fade_ticks;
        self
    }

    pub fn hold_micros(&self) -> u64 {
        ticks_to_micros(self.hold_ticks)
    }

    pub fn fade_micros(&self) -> u64 {
        ticks_to_micros(self.fade_ticks)
    }

    pub fn skip_fade_micros(&self) -> u64 {
        ticks_to_micros(self.skip_fade_ticks)
    }
}

/// Convert engine ticks to host microseconds on the shared 60 Hz grid.
pub fn ticks_to_micros(ticks: u32) -> u64 {
    u64::from(ticks) * 1_000_000 / u64::from(TICKS_PER_SECOND)
}

/// One full-frame boot logo in display order.
#[derive(Clone)]
pub struct BootLogoEntry {
    pub image_id: u16,
    pub name: String,
    pub image: Arc<Image>,
}

/// Counters describing how the boot-logo plan was derived.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BootLogoDiagnostics {
    pub token_from_profile: bool,
    pub token_fallback: bool,
    pub order_from_code: bool,
    pub order_fallback: bool,
    pub hold_from_code: bool,
    pub hold_from_data: bool,
    pub timing_fallback: bool,
    pub full_frame_candidates: usize,
    pub non_opaque_candidates: usize,
    pub unmatched_candidates: usize,
    pub missing_logo: bool,
}

impl BootLogoDiagnostics {
    /// Number of fallback choices counted instead of failing silently.
    pub fn fallback_count(&self) -> usize {
        [
            self.token_fallback,
            self.order_fallback,
            self.timing_fallback,
        ]
        .into_iter()
        .filter(|set| *set)
        .count()
    }
}

/// Discovered boot-logo screens and their timing.
#[derive(Clone)]
pub struct BootLogoPlan {
    pub entries: Vec<BootLogoEntry>,
    pub timing: BootLogoTiming,
    pub background: [u8; 4],
    pub skip: BootSkipRule,
    pub diagnostics: BootLogoDiagnostics,
}

impl BootLogoPlan {
    /// Empty plan used when no boot assets exist in the resources.
    pub fn empty() -> Self {
        Self {
            entries: Vec::new(),
            timing: BootLogoTiming::default(),
            background: BOOT_BACKGROUND,
            skip: BootSkipRule::ConfirmOrPrimaryClick,
            diagnostics: BootLogoDiagnostics {
                missing_logo: true,
                ..BootLogoDiagnostics::default()
            },
        }
    }
}

fn base_name(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

fn is_full_frame_opaque(image: &Image, frame_width: u32, frame_height: u32) -> bool {
    if image.width != frame_width || image.height != frame_height {
        return false;
    }
    let expected = (image.width as usize)
        .checked_mul(image.height as usize)
        .and_then(|pixels| pixels.checked_mul(4));
    let Some(expected) = expected else {
        return false;
    };
    if image.pixels.len() != expected {
        return false;
    }
    let (pixels, _) = image.pixels.as_chunks::<4>();
    pixels.iter().all(|pixel| pixel[3] == 255)
}

fn is_logo_name(name: &str, token: &str) -> bool {
    let lower = base_name(name).to_ascii_lowercase();
    if !lower.contains(token) {
        return false;
    }
    !NON_BOOT_TOKENS
        .iter()
        .any(|marker| lower.contains(marker))
}

/// Discover the boot-logo plan from resources and the executable profile.
pub fn discover(
    index: &ResourceIndex,
    profile: Option<&EngineProfile>,
    frame_width: u32,
    frame_height: u32,
) -> BootLogoPlan {
    let names = index.named_entries();
    discover_with_names(index, &names, profile, frame_width, frame_height)
}

/// Discover the boot-logo plan from an already filtered entry-name set.
pub fn discover_with_names(
    index: &ResourceIndex,
    names: &[String],
    profile: Option<&EngineProfile>,
    frame_width: u32,
    frame_height: u32,
) -> BootLogoPlan {
    let mut diagnostics = BootLogoDiagnostics::default();
    let token = match profile.and_then(EngineProfile::boot_logo_token) {
        Some(token) => {
            diagnostics.token_from_profile = true;
            token
        }
        None => {
            diagnostics.token_fallback = true;
            FALLBACK_TOKEN.to_owned()
        }
    };

    let mut candidates: Vec<BootLogoEntry> = Vec::new();
    for name in names {
        let name = name.clone();
        if !is_logo_name(&name, &token) {
            continue;
        }
        let Some((width, height)) = index.image_size(&name) else {
            continue;
        };
        if width != frame_width || height != frame_height {
            continue;
        }
        let Some(image_id) = index.image_word_of(&name) else {
            continue;
        };
        let Ok(image) = index.image(&name) else {
            continue;
        };
        if !is_full_frame_opaque(&image, frame_width, frame_height) {
            diagnostics.non_opaque_candidates += 1;
            continue;
        }
        diagnostics.full_frame_candidates += 1;
        candidates.push(BootLogoEntry {
            image_id,
            name,
            image,
        });
    }

    let mut timing = BootLogoTiming::default();
    let mut facts_refs: BTreeMap<u16, (u32, Option<u32>)> = BTreeMap::new();
    if let Some(profile) = profile {
        for reference in &profile.boot_logo_facts().code_refs {
            let entry = facts_refs
                .entry(reference.id)
                .or_insert((reference.rva, None));
            if reference.rva < entry.0 {
                entry.0 = reference.rva;
            }
            if entry.1.is_none() && reference.nearby_ticks.is_some() {
                entry.1 = reference.nearby_ticks;
            }
        }
    }

    let mut ordered: Vec<BootLogoEntry> = Vec::new();
    if !facts_refs.is_empty() {
        let mut referenced: Vec<(u32, BootLogoEntry)> = Vec::new();
        for candidate in candidates.drain(..) {
            if let Some((rva, _)) = facts_refs.get(&candidate.image_id) {
                referenced.push((*rva, candidate));
            } else {
                diagnostics.unmatched_candidates += 1;
            }
        }
        if !referenced.is_empty() {
            referenced.sort_by(|left, right| {
                left.0
                    .cmp(&right.0)
                    .then_with(|| left.1.image_id.cmp(&right.1.image_id))
            });
            ordered = referenced.into_iter().map(|(_, entry)| entry).collect();
            diagnostics.order_from_code = true;
        } else {
            // No candidate matched an executable immediate: keep resource
            // order deterministic instead of showing nothing silently.
            candidates.sort_by_key(|entry| entry.image_id);
            ordered.append(&mut candidates);
            diagnostics.order_fallback = true;
        }
    } else {
        candidates.sort_by_key(|entry| entry.image_id);
        ordered.append(&mut candidates);
        diagnostics.order_fallback = true;
    }

    let mut hold_from_code = None;
    let mut hold_from_data = None;
    if let Some(profile) = profile {
        for entry in &ordered {
            if let Some((_, nearby)) = facts_refs.get(&entry.image_id)
                && nearby.is_some()
            {
                hold_from_code = *nearby;
                break;
            }
        }
        if hold_from_code.is_none() {
            hold_from_data = profile.boot_logo_facts().data_hold_ticks;
        }
    }
    if let Some(ticks) = hold_from_code {
        timing.hold_ticks = ticks;
        diagnostics.hold_from_code = true;
    } else if let Some(ticks) = hold_from_data {
        timing.hold_ticks = ticks;
        diagnostics.hold_from_data = true;
    } else if !ordered.is_empty() {
        diagnostics.timing_fallback = true;
    }
    diagnostics.missing_logo = ordered.is_empty();

    BootLogoPlan {
        entries: ordered,
        timing,
        background: BOOT_BACKGROUND,
        skip: BootSkipRule::ConfirmOrPrimaryClick,
        diagnostics,
    }
}

/// Outcome of one host-clock advance of the boot-logo player.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootStepOutcome {
    /// Still showing the current logo.
    Showing,
    /// Advanced to the next logo (or finished the sequence).
    Advanced,
    /// All logos finished; the title screen may take over.
    Finished,
}

/// Clock-driven state machine over a [`BootLogoPlan`].
#[derive(Clone, Debug)]
pub struct BootLogoPlayer {
    timing: BootLogoTiming,
    count: usize,
    index: usize,
    started: Option<u64>,
    leaving: Option<u64>,
    finished: bool,
}

impl BootLogoPlayer {
    pub fn new(plan: &BootLogoPlan) -> Self {
        Self {
            timing: plan.timing,
            count: plan.entries.len(),
            index: 0,
            started: None,
            leaving: None,
            finished: plan.entries.is_empty(),
        }
    }

    pub fn index(&self) -> usize {
        self.index
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    pub fn timing(&self) -> BootLogoTiming {
        self.timing
    }

    pub fn reset(&mut self, count: usize, timing: BootLogoTiming) {
        self.timing = timing;
        self.count = count;
        self.index = 0;
        self.started = None;
        self.leaving = None;
        self.finished = count == 0;
    }

    /// Advance one frame at host time `now_micros`, ending at most one screen.
    pub fn advance(&mut self, now_micros: u64, skip: bool) -> BootStepOutcome {
        if self.finished {
            return BootStepOutcome::Finished;
        }
        let started = *self.started.get_or_insert(now_micros);
        if skip && self.leaving.is_none() {
            self.leaving = Some(now_micros);
        }
        let elapsed = now_micros.saturating_sub(started);
        let done = match self.leaving {
            Some(leaving_at) => {
                now_micros.saturating_sub(leaving_at) >= self.timing.skip_fade_micros()
            }
            None => elapsed >= self.timing.hold_micros(),
        };
        if !done {
            return BootStepOutcome::Showing;
        }
        self.index += 1;
        self.started = Some(now_micros);
        self.leaving = None;
        if self.index >= self.count {
            self.finished = true;
            BootStepOutcome::Finished
        } else {
            BootStepOutcome::Advanced
        }
    }

    /// Opacity of the current logo at `now_micros` (0..=1).
    pub fn alpha(&self, now_micros: u64) -> f32 {
        if self.finished {
            return 0.0;
        }
        let Some(started) = self.started else {
            return 0.0;
        };
        if let Some(leaving_at) = self.leaving {
            let fade = self.timing.skip_fade_micros().max(1);
            let elapsed = now_micros.saturating_sub(leaving_at);
            let base = self.normal_alpha(leaving_at.saturating_sub(started));
            return (base * (1.0 - elapsed as f32 / fade as f32)).clamp(0.0, 1.0);
        }
        self.normal_alpha(now_micros.saturating_sub(started))
    }

    fn normal_alpha(&self, elapsed: u64) -> f32 {
        let hold = self.timing.hold_micros();
        let fade = self.timing.fade_micros();
        if hold == 0 {
            return 1.0;
        }
        if fade > 0 && elapsed < fade {
            return (elapsed as f32 / fade as f32).clamp(0.0, 1.0);
        }
        if hold > elapsed && hold - elapsed < fade.max(1) {
            return ((hold - elapsed) as f32 / fade.max(1) as f32).clamp(0.0, 1.0);
        }
        1.0
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::exe::ExeImage;
    use crate::fixtures::{PakEntry, PakPlan, PePlan, build_pak, build_pe_with_text, cz0_pixels};

    fn temp_root(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "luca-boot-{}-{}-{tag}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |value| value.as_nanos())
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temp root");
        path
    }

    fn solid(width: u32, height: u32, rgba: [u8; 4], alpha: u8) -> Vec<u8> {
        let pixel = [rgba[0], rgba[1], rgba[2], alpha];
        cz0_pixels(width as u16, height as u16, move |_, _| pixel)
    }

    fn package(root: &Path, relative: &str, id_start: u32, entries: &[(&str, Vec<u8>)]) {
        let bytes = build_pak(&PakPlan {
            flags: 0x0103_0603,
            block_size: 256,
            id_start,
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

    fn mov_edx(id: u16) -> Vec<u8> {
        let mut bytes = vec![0xBA];
        bytes.extend_from_slice(&u32::from(id).to_le_bytes());
        bytes
    }

    fn wait_then_id(ticks: u32, id: u16) -> Vec<u8> {
        let mut bytes = vec![0xC7, 0x44, 0x24, 0x20];
        bytes.extend_from_slice(&ticks.to_le_bytes());
        bytes.extend(mov_edx(id));
        bytes
    }

    fn profile_with(text: &[u8], rdata: &[u8]) -> EngineProfile {
        let mut rdata = rdata.to_vec();
        rdata.extend_from_slice(b"task::BootLogo\0");
        let image = ExeImage::parse(build_pe_with_text(
            &PePlan {
                pe32_plus: true,
                machine: 0x8664,
                image_base: 0x0000_0001_4000_0000,
                rdata,
                resources: Vec::new(),
            },
            text,
        ))
        .expect("fixture image");
        EngineProfile::from_exe(&image).expect("profile")
    }

    #[test]
    fn boot_logo_count_and_timing_come_from_profile() {
        let root = temp_root("counts");
        let frame = (160u32, 90u32);
        let logo_a = solid(frame.0, frame.1, [240, 10, 10, 255], 255);
        let logo_b = solid(frame.0, frame.1, [10, 240, 10, 255], 255);
        let logo_c = solid(frame.0, frame.1, [10, 10, 240, 255], 255);

        // Zero full-frame opaque logos: only decorative and transparent
        // entries satisfy the name token.
        package(
            &root,
            "image/one.PAK",
            500,
            &[
                ("logo_title_small", solid(80, 45, [1, 2, 3, 255], 255)),
                ("logo_transparent", solid(frame.0, frame.1, [1, 2, 3, 10], 10)),
            ],
        );
        let index = ResourceIndex::open(&root).expect("index");
        let empty = discover(&index, None, frame.0, frame.1);
        assert!(empty.entries.is_empty());
        assert!(empty.diagnostics.missing_logo);
        assert!(empty.diagnostics.token_fallback);
        assert!(empty.diagnostics.order_fallback);

        // Two logos with a custom code order and dwell; the transparent
        // full-frame candidate stays out.
        let two_root = temp_root("two");
        package(
            &two_root,
            "image/one.PAK",
            700,
            &[
                ("logo_a", logo_a.clone()),
                ("logo_b", logo_b.clone()),
                ("logo_ghost", solid(frame.0, frame.1, [9, 9, 9, 0], 0)),
            ],
        );
        let mut text = wait_then_id(45, 701);
        text.extend(mov_edx(700));
        let profile = profile_with(&text, &[]);
        let index = ResourceIndex::open(&two_root).expect("index");
        let two = discover(&index, Some(&profile), frame.0, frame.1);
        assert_eq!(two.entries.len(), 2);
        assert_eq!(
            two.entries.iter().map(|entry| entry.image_id).collect::<Vec<_>>(),
            vec![701, 700]
        );
        assert_eq!(two.timing.hold_ticks, 45);
        assert!(two.diagnostics.token_from_profile);
        assert!(two.diagnostics.order_from_code);
        assert!(two.diagnostics.hold_from_code);
        assert_eq!(two.diagnostics.non_opaque_candidates, 1);
        assert_eq!(two.diagnostics.fallback_count(), 0);

        // Three logos: code order and a static-data dwell fallback.
        let three_root = temp_root("three");
        package(
            &three_root,
            "image/one.PAK",
            900,
            &[
                ("logo_a", logo_a),
                ("logo_b", logo_b),
                ("logo_c", logo_c),
            ],
        );
        let mut text = mov_edx(902);
        text.extend(mov_edx(900));
        text.extend(mov_edx(901));
        let mut rdata = vec![0u8; 8];
        rdata.extend_from_slice(&(-240.0f64).to_le_bytes());
        rdata.extend_from_slice(&(-15.0f64).to_le_bytes());
        let profile = profile_with(&text, &rdata);
        let index = ResourceIndex::open(&three_root).expect("index");
        let three = discover(&index, Some(&profile), frame.0, frame.1);
        assert_eq!(
            three.entries.iter().map(|entry| entry.image_id).collect::<Vec<_>>(),
            vec![902, 900, 901]
        );
        assert_eq!(three.timing.hold_ticks, 240);
        assert!(three.diagnostics.hold_from_data);
        assert!(!three.diagnostics.hold_from_code);

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&two_root);
        let _ = fs::remove_dir_all(&three_root);
    }

    #[test]
    fn boot_logo_player_advances_by_plan_timing_and_skip() {
        let root = temp_root("player");
        package(
            &root,
            "image/one.PAK",
            400,
            &[
                ("logo_a", solid(160, 90, [200, 0, 0, 255], 255)),
                ("logo_b", solid(160, 90, [0, 200, 0, 255], 255)),
                ("logo_c", solid(160, 90, [0, 0, 200, 255], 255)),
            ],
        );
        let mut text = wait_then_id(30, 400);
        text.extend(mov_edx(401));
        text.extend(mov_edx(402));
        let profile = profile_with(&text, &[]);
        let index = ResourceIndex::open(&root).expect("index");
        let mut plan = discover(&index, Some(&profile), 160, 90);
        assert_eq!(plan.entries.len(), 3);
        assert_eq!(plan.timing.hold_ticks, 30);

        let mut player = BootLogoPlayer::new(&plan);
        assert_eq!(player.advance(0, false), BootStepOutcome::Showing);
        let hold = ticks_to_micros(30);
        assert_eq!(
            player.advance(hold - 1, false),
            BootStepOutcome::Showing,
            "the first logo does not end before its dwell"
        );
        assert_eq!(player.advance(hold, false), BootStepOutcome::Advanced);
        assert_eq!(player.index(), 1);

        // A different dwell changes the advance moment without code changes.
        let shorter = BootLogoTiming::default().with_hold(10);
        player.reset(plan.entries.len(), shorter);
        let short_hold = ticks_to_micros(10);
        assert_eq!(player.advance(0, false), BootStepOutcome::Showing);
        assert_eq!(
            player.advance(short_hold, false),
            BootStepOutcome::Advanced
        );

        // Skip leaves through the short skip fade and advances one screen.
        plan.timing = plan.timing.with_skip_fade(8);
        let mut skipped = BootLogoPlayer::new(&plan);
        assert_eq!(skipped.advance(0, false), BootStepOutcome::Showing);
        assert_eq!(skipped.advance(100, true), BootStepOutcome::Showing);
        assert!(skipped.alpha(100) <= 1.0);
        let skip_fade = ticks_to_micros(8);
        assert_eq!(
            skipped.advance(100 + skip_fade, true),
            BootStepOutcome::Advanced
        );
        assert_eq!(skipped.index(), 1);

        let mut empty = BootLogoPlan::empty();
        empty.timing = shorter;
        let mut finished = BootLogoPlayer::new(&empty);
        assert_eq!(finished.advance(0, false), BootStepOutcome::Finished);
        assert!(finished.is_finished());
        let _ = fs::remove_dir_all(&root);
    }
}
