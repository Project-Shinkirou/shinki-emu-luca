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

use std::collections::{BTreeMap, BTreeSet};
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
    /// Per-step dwell from executable immediates, when recorded.
    pub hold_ticks: Option<u32>,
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

    let logo_ids: BTreeSet<u16> = names
        .iter()
        .filter(|name| is_logo_name(name, &token))
        .filter_map(|name| index.image_word_of(name))
        .collect();
    let mut candidates: Vec<BootLogoEntry> = Vec::new();
    for name in names {
        // Check names and directory metadata before seeking to a header.
        // A voice-heavy archive can expose tens of thousands of named rows.
        let Some(image_id) = index.image_word_of(name) else {
            continue;
        };
        let referenced_with_timing = facts_refs
            .get(&image_id)
            .is_some_and(|(_, ticks)| ticks.is_some());
        let near_logo = logo_ids
            .iter()
            .any(|logo_id| logo_id.abs_diff(image_id) <= 256);
        if !(referenced_with_timing && near_logo) && !is_logo_name(name, &token) {
            continue;
        }
        if index.image_size(name) != Some((frame_width, frame_height)) {
            continue;
        }
        let Ok(image) = index.image(name) else {
            continue;
        };
        if !is_full_frame_opaque(&image, frame_width, frame_height) {
            diagnostics.non_opaque_candidates += 1;
            continue;
        }
        diagnostics.full_frame_candidates += 1;
        let hold_ticks = facts_refs.get(&image_id).and_then(|(_, ticks)| *ticks);
        candidates.push(BootLogoEntry {
            image_id,
            name: name.clone(),
            image,
            hold_ticks,
        });
    }

    let mut timing = BootLogoTiming::default();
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
    holds: Vec<u32>,
    count: usize,
    index: usize,
    started: Option<u64>,
    leaving: Option<u64>,
    finished: bool,
}

impl BootLogoPlayer {
    pub fn new(plan: &BootLogoPlan) -> Self {
        let holds = plan
            .entries
            .iter()
            .map(|entry| entry.hold_ticks.unwrap_or(plan.timing.hold_ticks))
            .collect();
        Self {
            timing: plan.timing,
            holds,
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
        self.holds = vec![timing.hold_ticks; count];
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
            None => elapsed >= ticks_to_micros(self.current_hold_ticks()),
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

    fn current_hold_ticks(&self) -> u32 {
        self.holds
            .get(self.index)
            .copied()
            .unwrap_or(self.timing.hold_ticks)
    }

    fn normal_alpha(&self, elapsed: u64) -> f32 {
        let hold = ticks_to_micros(self.current_hold_ticks());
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



