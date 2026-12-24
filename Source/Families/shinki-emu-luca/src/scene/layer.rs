//! Scene layer state and the scene container.
//!
//! Every scene instruction in the reference scripts starts its operand body
//! with a two-byte layer handle (`tasks/LUCA-SPEC.md` §4.12). The handle is
//! kept here as the raw little-endian word; the low byte and the high byte are
//! both preserved so a probe can reconstruct the original pair.
//!
//! The reference layout facts for the instructions that change a layer live in
//! §4.12. Semantics are recorded where the samples support them: `PRIORITY`
//! supplies a layer's draw priority (26 distinct values), `IMAGELOAD` and
//! `IMAGEUPDATE` supply the referenced image word (the same numeric range for
//! the same handles), and `IMAGELOAD` long forms supply a floating-point
//! position. The position is the layer anchor point, which coincides with the
//! image's top-left corner unless the image header carries placement fields
//! (`tasks/LUCA-SPEC.md` §3.1). `DISP` carries zero in all six recorded
//! samples; it is treated as "make the layer visible" and any other argument
//! is left unrecorded. `BASE` has no record in the reference work, so its
//! synthetic layout mirrors `PRIORITY` as a working hypothesis and is not used
//! to parse reference scripts.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::scene::transition::Transition;
use crate::scene::tween::{Tween, TweenValue};

/// Two-byte layer handle.
///
/// The constructor takes the two bytes in file order; the value is their
/// little-endian word so `LayerId::from_bytes(a, b)` and `LayerId::new(a | b << 8)`
/// compare equal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct LayerId(u16);

impl LayerId {
    pub fn new(raw: u16) -> Self {
        Self(raw)
    }

    pub fn from_bytes(low: u8, high: u8) -> Self {
        Self(u16::from_le_bytes([low, high]))
    }

    pub fn raw(self) -> u16 {
        self.0
    }

    pub fn low(self) -> u8 {
        self.0 as u8
    }

    pub fn high(self) -> u8 {
        (self.0 >> 8) as u8
    }
}

/// Compositing mode of a layer.
///
/// Only the normal mode is established for this task; the `BMODE` instruction
/// is mapped in a later stage and will extend this enum.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlendMode {
    #[default]
    Normal,
}

/// One image texture the scene needs from the resource layer.
///
/// The reference word is the `u16` operand of `IMAGELOAD` or `IMAGEUPDATE`.
/// Translating that word into a package entry is not established yet, so the
/// scene only states the request and leaves resolution to [`crate::scene::canvas`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureRequest {
    pub layer: LayerId,
    pub image: u16,
}

/// One drawable layer of the scene.
///
/// Fields that no scene instruction in this task sets keep their neutral
/// defaults: unit scale, zero rotation, full opacity, normal blending and no
/// mask. The fields are owned values, not borrows, so a frame can be described
/// by layer identity instead of a lifetime.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Layer {
    pub id: LayerId,
    pub visible: bool,
    /// Draw priority from `PRIORITY`; higher values draw later.
    pub priority: u16,
    /// Base image reference word from `IMAGELOAD` or a full-body `IMAGEUPDATE`.
    pub image: Option<u16>,
    /// Anchor offset retained from the last image that carried a placement
    /// header, so a later headerless frame keeps the same canvas anchor.
    #[serde(default)]
    pub image_anchor: Option<[i32; 2]>,
    /// Expression/overlay image drawn over the base image (face patches and
    /// other partial-canvas parts).
    #[serde(default)]
    pub update_image: Option<u16>,
    /// Ordered image words that compose this layer, base first and overlays
    /// after. Empty keeps the legacy `image`/`update_image` pair.
    #[serde(default)]
    pub sub_images: Vec<u16>,
    /// Additional `IMAGELOAD` word at body offset 4; meaning is open.
    pub image_tag: Option<u16>,
    /// Optional `u16` trailing `IMAGELOAD` (16-byte form); meaning is open.
    pub image_tail: Option<u16>,
    /// Optional trailing byte of the 5-byte `IMAGELOAD`/`IMAGEUPDATE` forms.
    pub image_trailer: Option<u8>,
    /// Stored image/default word used by the `IMAGEUPDATE` `0x7fff`
    /// fallback. Also refreshed on every successful image load.
    #[serde(default)]
    pub image_default_word: Option<u16>,
    /// First optional `IMAGEUPDATE` byte default (layer `+0x6b` in the
    /// reference layout; `+0x87` in the other build). Zero when unset.
    #[serde(default)]
    pub image_default_byte: i8,
    /// Second optional `IMAGEUPDATE` byte default (`+0x76 & 0x1f` in the
    /// reference layout; `+0x96 & 0x1f` in the other build). Zero when unset.
    #[serde(default)]
    pub image_default_mask: u8,
    /// Resolved second optional `IMAGEUPDATE` byte (masked with `0x1f`).
    #[serde(default)]
    pub image_update_mask: u8,
    /// `MOVE` third byte: a channel/parameter selector. Values 20..=30 are
    /// the reference sub-tween slot range; their target semantics are open.
    #[serde(default)]
    pub move_channel: u8,
    /// `MOVE` fourth byte (compact form) or low byte of the flags word
    /// (spaced form), kept separately from the channel selector.
    #[serde(default)]
    pub move_flag: u8,
    /// Raw `MOVE` flags word from the operand block.
    #[serde(default)]
    pub move_flags: u16,
    /// Last requested `MOVE` target position (kept even when the channel
    /// mapping is not interpreted).
    #[serde(default)]
    pub move_target: Option<[f32; 2]>,
    /// `DELAY` layer state word (`+0x48` in the B build, `+0x50` in A).
    #[serde(default)]
    pub delay_state: u16,
    /// `BMODE` high blend bits (`+0x76` upper three bits).
    #[serde(default)]
    pub blend_flags: u8,
    /// `MASK` mask id (`+0x77` low nibble).
    #[serde(default)]
    pub mask_id: u8,
    /// `MASK` bit-3 flag (`+0x78` bit 3).
    #[serde(default)]
    pub mask_enabled: bool,
    /// `NEGA` word (`+0x98`; bit 0 also stored in `+0x78`).
    #[serde(default)]
    pub nega: u16,
    /// Whether NEGA is active for the active variant (`A` v&1, `B` v>0).
    #[serde(default)]
    pub nega_enabled: bool,
    /// `SEPIA` amount (`+0x6D` / `+0x96`).
    #[serde(default)]
    pub sepia: u8,
    /// `SATURATION` raw f16 level (`+0x66`).
    #[serde(default)]
    pub saturation: u16,
    /// Whether a SATURATION instruction configured the layer.
    #[serde(default)]
    pub saturation_enabled: bool,
    /// `CONTRAST` raw f16 level (`+0x68`).
    #[serde(default)]
    pub contrast: u16,
    /// Whether a CONTRAST instruction configured the layer.
    #[serde(default)]
    pub contrast_enabled: bool,
    /// `UVWH` raw [u, v, w, h] words (`+0x52/+0x54` hold w/h).
    #[serde(default)]
    pub uvwh: [u16; 4],
    /// `UVWH` floating-point rectangle used by the first recorded variant.
    #[serde(default)]
    pub uvwh_f32: Option<[f32; 4]>,
    /// `COLORLEVEL` [a, b, c, d] bytes (`+0x40..+0x43`).
    #[serde(default)]
    pub color_level: [u8; 4],
    /// Whether a COLORLEVEL instruction configured the layer.
    #[serde(default)]
    pub color_level_enabled: bool,
    /// `SCISSOR` four words (`+0x6E..+0x74`).
    #[serde(default)]
    pub scissor: [u16; 4],
    /// `TONE` raw f16 RGB levels (`+0x60..+0x64`).
    #[serde(default)]
    pub tone: [u16; 3],
    /// Whether a TONE instruction configured the layer LUT.
    #[serde(default)]
    pub tone_enabled: bool,
    /// `TONECURVE` byte (`+0x79`).
    #[serde(default)]
    pub tone_curve: u8,
    /// `RASTER` four raw signed words.
    #[serde(default)]
    pub raster: [i16; 4],
    /// `BASE` operand kept by the working hypothesis; not seen in the
    /// reference scripts.
    pub base: Option<u16>,
    /// Screen position of the layer's anchor point. The image's own
    /// [`crate::cz::Image::anchor`] decides which image pixel lands here: a
    /// plain header puts the top-left corner at the position, a padded header
    /// with placement fields puts its canvas anchor there.
    pub position: [f32; 2],
    pub scale: [f32; 2],
    pub rotation: f32,
    pub opacity: f32,
    pub blend: BlendMode,
    pub mask: Option<LayerId>,
}

impl Layer {
    pub fn new(id: LayerId) -> Self {
        Self {
            id,
            visible: true,
            priority: 0,
            image: None,
            image_anchor: None,
            update_image: None,
            sub_images: Vec::new(),
            image_tag: None,
            image_tail: None,
            image_trailer: None,
            image_default_word: None,
            image_default_byte: 0,
            image_default_mask: 0,
            image_update_mask: 0,
            move_channel: 0,
            move_flag: 0,
            move_flags: 0,
            move_target: None,
            delay_state: 0,
            blend_flags: 0,
            mask_id: 0,
            mask_enabled: false,
            nega: 0,
            nega_enabled: false,
            sepia: 0,
            saturation: 0,
            saturation_enabled: false,
            contrast: 0,
            contrast_enabled: false,
        uvwh: [0; 4],
        uvwh_f32: None,
        color_level: [0; 4],
        color_level_enabled: false,
        scissor: [0; 4],
            tone: [0; 3],
            tone_enabled: false,
            tone_curve: 0,
            raster: [0; 4],
            base: None,
            position: [0.0, 0.0],
            scale: [1.0, 1.0],
            rotation: 0.0,
            opacity: 1.0,
            blend: BlendMode::Normal,
            mask: None,
        }
    }
}

/// Persistent scene state: layers plus the values a scroll or shake tween left
/// on the scene. Active tweens and transitions are transient effects and are
/// not part of a save.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SceneSnapshot {
    pub layers: Vec<Layer>,
    pub scroll: f32,
    pub displacement: [f32; 2],
}

/// Persistent position of one backdrop slot.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct BackdropSlot {
    position: [f32; 2],
}

/// Backdrop slots selected by a signed-negative handle group byte (`+0xae0`
/// with 32 entries in the reference build; `+0xb28` / `0x74` stride in the
/// other).
const BACKDROP_SLOTS: usize = 32;

fn backdrop_index(id: LayerId) -> Option<usize> {
    if (id.low() as i8) < 0 {
        let slot = usize::from(id.high());
        if slot < BACKDROP_SLOTS {
            return Some(slot);
        }
    }
    None
}

/// Last `COLORBG_SET` request recorded by the script VM.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ColorBgState {
    pub id: u16,
    pub channels: [u8; 4],
    pub x: i16,
    pub y: i16,
}

/// Last `DRAW` window-grid request recorded by the script VM.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DrawState {
    pub handle: u16,
    pub x: i16,
    pub y: i16,
    pub a: i8,
    pub b: i8,
    pub z: i16,
    pub w: i16,
    pub ctrl: i16,
}

/// Scene layers keyed by handle.
///
/// Layers are stored by identity so lookup and removal never depend on
/// insertion order; draw order is derived from `priority` on request.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Scene {
    layers: BTreeMap<LayerId, Layer>,
    backdrops: [BackdropSlot; BACKDROP_SLOTS],
    tweens: Vec<Tween>,
    transition: Option<Transition>,
    draw: Option<DrawState>,
    color_bg: Option<ColorBgState>,
    scroll: f32,
    displacement: [f32; 2],
}

impl Scene {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.layers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.layers.is_empty()
    }

    pub fn layer(&self, id: LayerId) -> Option<&Layer> {
        self.layers.get(&id)
    }

    pub fn layer_mut(&mut self, id: LayerId) -> Option<&mut Layer> {
        self.layers.get_mut(&id)
    }

    /// Add or replace a layer, returning the previous one if any.
    pub fn insert(&mut self, layer: Layer) -> Option<Layer> {
        self.layers.insert(layer.id, layer)
    }

    pub fn remove(&mut self, id: LayerId) -> Option<Layer> {
        self.tweens.retain(|tween| tween.layer != Some(id));
        self.layers.remove(&id)
    }

    pub fn clear(&mut self) {
        self.tweens.retain(|tween| tween.layer.is_none());
        self.layers.clear();
        self.backdrops = [BackdropSlot::default(); BACKDROP_SLOTS];
        self.draw = None;
        self.color_bg = None;
    }

    pub fn draw(&self) -> Option<DrawState> {
        self.draw
    }

    pub(crate) fn set_draw(&mut self, draw: DrawState) {
        self.draw = Some(draw);
    }

    pub fn color_bg(&self) -> Option<ColorBgState> {
        self.color_bg
    }

    pub(crate) fn set_color_bg(&mut self, color_bg: ColorBgState) {
        self.color_bg = Some(color_bg);
    }

    /// Whether `id` addresses a signed-negative backdrop slot.
    pub(crate) fn is_backdrop(&self, id: LayerId) -> bool {
        backdrop_index(id).is_some()
    }

    /// Current position of a layer or backdrop slot; unknown slots are at
    /// the origin, matching the zeroed reference arrays.
    pub(crate) fn current_position(&self, id: LayerId) -> [f32; 2] {
        if let Some(index) = backdrop_index(id) {
            return self.backdrops[index].position;
        }
        self.layers
            .get(&id)
            .map(|layer| layer.position)
            .unwrap_or([0.0, 0.0])
    }

    /// Set the position of a layer or backdrop slot without creating a
    /// render layer for backdrop handles.
    pub(crate) fn set_position(&mut self, id: LayerId, position: [f32; 2]) {
        if let Some(index) = backdrop_index(id) {
            self.backdrops[index].position = position;
        } else {
            self.entry(id).position = position;
        }
    }

    /// Snapshot the persistent layer state for a save file.
    pub fn snapshot(&self) -> SceneSnapshot {
        SceneSnapshot {
            layers: self.layers.values().cloned().collect(),
            scroll: self.scroll,
            displacement: self.displacement,
        }
    }

    /// Rebuild a scene from a snapshot; transient tweens and transitions start
    /// empty.
    pub fn from_snapshot(snapshot: SceneSnapshot) -> Self {
        Self {
            layers: snapshot
                .layers
                .into_iter()
                .map(|layer| (layer.id, layer))
                .collect(),
            backdrops: [BackdropSlot::default(); BACKDROP_SLOTS],
            tweens: Vec::new(),
            transition: None,
            draw: None,
            color_bg: None,
            scroll: snapshot.scroll,
            displacement: snapshot.displacement,
        }
    }

    /// Layers in handle order.
    pub fn layers(&self) -> impl Iterator<Item = &Layer> + '_ {
        self.layers.values()
    }

    /// Visible layers in draw order: ascending priority, then handle so the
    /// order is deterministic when two layers share a priority.
    pub fn render_order(&self) -> Vec<&Layer> {
        let mut ordered: Vec<&Layer> = self.layers.values().filter(|layer| layer.visible).collect();
        ordered.sort_by_key(|layer| (layer.priority, layer.id));
        ordered
    }

    /// Each layer contributes its ordered sub-images, or the legacy base image
    /// and then its overlay when no metadata composition was recorded.
    pub fn texture_requests(&self) -> Vec<TextureRequest> {
        self.render_order()
            .into_iter()
            .flat_map(|layer| {
                let references: Vec<u16> = if layer.sub_images.is_empty() {
                    [layer.image, layer.update_image]
                        .into_iter()
                        .flatten()
                        .collect()
                } else {
                    layer.sub_images.clone()
                };
                references
                    .into_iter()
                    .map(|image| TextureRequest {
                        layer: layer.id,
                        image,
                    })
            })
            .collect()
    }

    /// Layer for `id`, creating a neutral one when absent.
    pub(crate) fn entry(&mut self, id: LayerId) -> &mut Layer {
        self.layers.entry(id).or_insert_with(|| Layer::new(id))
    }

    /// Reset one layer the way `INIT` does: hide it, drop its overlay and
    /// cancel its active tweens while keeping the base image for reuse.
    pub(crate) fn init(&mut self, id: LayerId) {
        if let Some(layer) = self.layers.get_mut(&id) {
            layer.visible = false;
            layer.update_image = None;
            layer.sub_images.clear();
            layer.opacity = 1.0;
        }
        self.tweens.retain(|tween| tween.layer != Some(id));
    }

    /// Reset every layer matching `predicate` (an `INIT` with the wildcard
    /// high byte).
    pub(crate) fn init_where(&mut self, predicate: impl Fn(&Layer) -> bool) {
        let mut affected = Vec::new();
        for layer in self.layers.values_mut() {
            if predicate(layer) {
                layer.visible = false;
                layer.update_image = None;
                layer.sub_images.clear();
                layer.opacity = 1.0;
                affected.push(layer.id);
            }
        }
        self.tweens
            .retain(|tween| tween.layer.is_none_or(|id| !affected.contains(&id)));
    }

    /// Show or hide the layer with `id`; returns whether it was present.
    pub fn set_visible(&mut self, id: LayerId, visible: bool) -> bool {
        match self.layers.get_mut(&id) {
            Some(layer) => {
                layer.visible = visible;
                true
            }
            None => false,
        }
    }

    /// Drop active tweens matching `predicate`.
    pub(crate) fn cancel_tweens(&mut self, predicate: impl Fn(&Tween) -> bool) {
        self.tweens.retain(|tween| !predicate(tween));
    }

    /// Active timed effects, in the order they were started.
    pub fn tweens(&self) -> &[Tween] {
        &self.tweens
    }

    /// Number of tweens still waiting for time to pass.
    pub fn active_tweens(&self) -> usize {
        self.tweens.len()
    }

    /// Current event-scroll offset last produced by a scroll tween.
    pub fn scroll(&self) -> f32 {
        self.scroll
    }

    /// Current scene-wide displacement from active shake and quake tweens.
    pub fn displacement(&self) -> [f32; 2] {
        self.displacement
    }

    /// Active screen transition, if any. A transition is cleared once sampled
    /// at or after its end, and an immediate switch is cleared as soon as it is
    /// applied.
    pub fn transition(&self) -> Option<Transition> {
        self.transition
    }

    /// Replace the active screen transition.
    pub(crate) fn start_transition(&mut self, transition: Transition) {
        self.transition = Some(transition);
    }

    /// Start `tween`, replacing an active tween of the same property on the
    /// same target.
    pub(crate) fn start_tween(&mut self, tween: Tween) {
        let property = tween.property();
        self.tweens
            .retain(|existing| !(existing.layer == tween.layer && existing.property() == property));
        self.tweens.push(tween);
    }

    /// Sample every active tween at the host timestamp `now_micros`, apply the
    /// values to the addressed layers and drop tweens whose end was reached.
    pub fn sample(&mut self, now_micros: u64) {
        let mut displacement = [0.0f32; 2];
        let mut scroll = self.scroll;
        let mut index = 0usize;
        while index < self.tweens.len() {
            let tween = self.tweens[index];
            let value = tween.sample(now_micros);
            self.apply_tween_value(tween.layer, value, &mut displacement, &mut scroll);
            if tween.finished(now_micros) {
                self.tweens.swap_remove(index);
            } else {
                index += 1;
            }
        }
        if self
            .transition
            .is_some_and(|transition| transition.finished(now_micros))
        {
            self.transition = None;
        }
        self.displacement = displacement;
        self.scroll = scroll;
    }

    /// Jump every active tween straight to its final value and clear the
    /// active list and any screen transition, as required when the script hits
    /// `FFSTOP`.
    pub fn finish_tweens(&mut self) {
        let tweens = std::mem::take(&mut self.tweens);
        let mut displacement = [0.0f32; 2];
        let mut scroll = self.scroll;
        for tween in &tweens {
            let value = tween.sample(tween.end_micros());
            self.apply_tween_value(tween.layer, value, &mut displacement, &mut scroll);
        }
        self.displacement = displacement;
        self.scroll = scroll;
        self.transition = None;
    }

    fn apply_tween_value(
        &mut self,
        layer_id: Option<LayerId>,
        value: TweenValue,
        displacement: &mut [f32; 2],
        scroll: &mut f32,
    ) {
        match value {
            TweenValue::Position(position) => {
                if let Some(id) = layer_id {
                    if let Some(index) = backdrop_index(id) {
                        self.backdrops[index].position = position;
                    } else if let Some(layer) = self.layers.get_mut(&id) {
                        layer.position = position;
                    }
                }
            }
            TweenValue::Opacity(opacity) => {
                if let Some(layer) = layer_id.and_then(|id| self.layers.get_mut(&id)) {
                    layer.opacity = opacity;
                }
            }
            TweenValue::Scale(scale) => {
                if let Some(layer) = layer_id.and_then(|id| self.layers.get_mut(&id)) {
                    layer.scale = scale;
                }
            }
            TweenValue::Rotation(rotation) => {
                if let Some(layer) = layer_id.and_then(|id| self.layers.get_mut(&id)) {
                    layer.rotation = rotation;
                }
            }
            TweenValue::Displacement(offset) => {
                displacement[0] += offset[0];
                displacement[1] += offset[1];
            }
            TweenValue::Scroll(offset) => {
                *scroll = offset;
            }
            TweenValue::CustomMove(_) => {}
        }
    }
}
