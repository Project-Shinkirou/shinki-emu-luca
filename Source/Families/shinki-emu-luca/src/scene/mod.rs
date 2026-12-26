//! Layer model, scene instructions, tweens and CPU compositing.
//!
//! This module owns the layer state and maps the scene instruction subset of
//! `tasks/LUCA-SPEC.md` §4.12 onto it: `INIT`, `IMAGELOAD`, `IMAGEUPDATE`,
//! `DISP`, `PRIORITY` and `BASE`. Operand layouts outside the recorded shapes
//! are reported as [`Decoded::Unrecorded`] so the caller can count them and
//! advance by the record's own length. Timed effects live in [`tween`] and
//! layer compositing lives in [`canvas`].

pub(crate) mod animated;
pub mod canvas;
pub mod capture;
mod effects;
pub mod layer;
pub mod movie;
pub mod motion;
pub(crate) mod frames;
pub mod ambient;
pub(crate) mod presentation;
pub mod transition;
pub mod tween;

use crate::error::LucaError;
use crate::script::OwnedInstruction;
use crate::vm::state::{fixed_body, fixed_words};

pub use canvas::{Canvas, RenderStats, TextureSource, render};
pub use layer::{
    BlendMode, ColorBgState, Layer, LayerId, Scene, SceneSnapshot, TextureRequest,
};
pub use transition::{Transition, TransitionKind};
pub use tween::{Easing, Tween, TweenKind, TweenValue};

/// Numeric opcode aliases from the first recorded mnemonic table.
///
/// Scene dispatch never keys on these numbers: `apply_at_with_info_and_profile`
/// resolves the active profile's semantic slot by mnemonic name, so the second
/// or a renumbered table works without matching these A-table aliases. They
/// remain for documentation and probe compatibility only.
pub const INIT: u8 = 53;
pub const IMAGELOAD: u8 = 55;
pub const IMAGEUPDATE: u8 = 56;
pub const MOVE: u8 = 58;
pub const MOVE_SKIP: u8 = 59;
pub const ROT: u8 = 60;
pub const FADE: u8 = 62;
pub const SCALE: u8 = 63;
pub const SHAKE: u8 = 64;
pub const BASE: u8 = 66;
pub const DISP: u8 = 87;
pub const WIPE: u8 = 75;
pub const DELAY: u8 = 80;
pub const CUSTOMMOVE: u8 = 92;
pub const PRIORITY: u8 = 98;
pub const EVSCROLL: u8 = 100;
pub const QUAKE: u8 = 106;

/// Missing coordinate sentinel read by the engine's optional float operand
/// reader: `-32768.0` (`0x1404091c4` / `0x1407b5c48`).
const SENTINEL_COORD: f32 = -32768.0;
/// `IMAGEUPDATE` image word that falls back to the layer's stored
/// image/default word.
const IMAGE_FALLBACK_WORD: u16 = 0x7fff;
/// `MOVE` channel selector range written to a layer's sub-tween slots in the
/// reference build; the target semantics remain open.
const MOVE_SUBTWEEN_CHANNELS: std::ops::RangeInclusive<u8> = 20..=30;

/// What applying one instruction to the scene did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decoded {
    /// The scene state changed.
    Applied,
    /// The scene state changed, but the operands were outside the recorded
    /// shapes and the instruction degraded (for transitions: to an immediate
    /// switch). The caller counts the diagnostic and advances normally.
    Degraded(&'static str),
    /// A scene instruction whose operand form is outside the recording; the
    /// caller counts it and advances by the record's own length.
    Unrecorded(&'static str),
    /// Not one of the scene opcodes handled here.
    NotHandled,
}

/// Whether an image word names a full sprite base or a partial overlay.
///
/// Production sessions classify images from their container canvas metadata;
/// callers without a resource index (bulk probes, synthetic fixtures) treat
/// every image as a base, matching single-image layer semantics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageRole {
    Base,
    Overlay,
}

/// Classification and composition of a script image word.
///
/// `canvas` is the `[canvas_w, canvas_h, anchor_x, anchor_y]` group of a
/// padded container header. When `layers` is set, the package metadata drives
/// composition: `base` and `second_base` are the two-level base chain and
/// `layers` is the continuous accompanying layer count. Callers without
/// metadata leave `layers` as `None` and keep the role/default-base path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageInfo {
    pub role: ImageRole,
    pub canvas: Option<[u16; 4]>,
    /// Anchor offset from the image placement header when its dimensions
    /// match the decoded image; `None` means keep the layer's previous
    /// anchor (or fall back to `Image::anchor` on first load).
    pub anchor: Option<[i32; 2]>,
    pub default_base: Option<u16>,
    pub base: Option<u16>,
    pub second_base: Option<u16>,
    pub layers: Option<u8>,
}

impl ImageInfo {
    /// Classification without canvas metadata: a full image is a base and an
    /// overlay never supplies a default figure.
    pub fn from_role(role: ImageRole) -> Self {
        Self {
            role,
            canvas: None,
            anchor: None,
            default_base: None,
            base: None,
            second_base: None,
            layers: None,
        }
    }

    /// Metadata-driven composition for one image word.
    pub fn from_metadata(base: Option<u16>, second_base: Option<u16>, layers: u8) -> Self {
        Self {
            role: if base.is_some() {
                ImageRole::Overlay
            } else {
                ImageRole::Base
            },
            canvas: None,
            anchor: None,
            default_base: None,
            base,
            second_base,
            layers: Some(layers),
        }
    }
}

/// Apply one scene instruction to `scene` at host time zero.
pub fn apply(instruction: &OwnedInstruction, scene: &mut Scene) -> Result<Decoded, LucaError> {
    apply_with_profile(instruction, scene, &crate::script::profile::ScriptProfile::default())
}

/// Apply one scene instruction to `scene` at host time zero under `profile`.
pub fn apply_with_profile(
    instruction: &OwnedInstruction,
    scene: &mut Scene,
    profile: &crate::script::profile::ScriptProfile,
) -> Result<Decoded, LucaError> {
    apply_at_with_info_and_profile(
        instruction,
        scene,
        0,
        &|_| ImageInfo::from_role(ImageRole::Base),
        profile,
    )
}

/// Apply one scene instruction to `scene`, starting timed effects at host time
/// `now_micros` (`tasks/LUCA-SPEC.md` §4.12 and §4.13).
pub fn apply_at(
    instruction: &OwnedInstruction,
    scene: &mut Scene,
    now_micros: u64,
) -> Result<Decoded, LucaError> {
    apply_at_with_role(instruction, scene, now_micros, &|_| ImageRole::Base)
}

/// Apply one scene instruction with a caller-supplied classification for the
/// image words it carries. `IMAGELOAD` and `IMAGEUPDATE` replace the base
/// image for full figures and the overlay for partial canvas parts.
pub fn apply_at_with_role(
    instruction: &OwnedInstruction,
    scene: &mut Scene,
    now_micros: u64,
    role: &dyn Fn(u16) -> ImageRole,
) -> Result<Decoded, LucaError> {
    apply_at_with_info_and_profile(
        instruction,
        scene,
        now_micros,
        &|image| ImageInfo::from_role(role(image)),
        &crate::script::profile::ScriptProfile::default(),
    )
}

/// Apply one scene instruction with a caller-supplied image resolver that also
/// reports each image's canvas group and default figure base.
pub fn apply_at_with_info(
    instruction: &OwnedInstruction,
    scene: &mut Scene,
    now_micros: u64,
    info: &dyn Fn(u16) -> ImageInfo,
) -> Result<Decoded, LucaError> {
    apply_at_with_info_and_profile(
        instruction,
        scene,
        now_micros,
        info,
        &crate::script::profile::ScriptProfile::default(),
    )
}

/// Apply one scene instruction with a caller-supplied image resolver and the
/// active engine profile's mnemonic table.
pub fn apply_at_with_info_and_profile(
    instruction: &OwnedInstruction,
    scene: &mut Scene,
    now_micros: u64,
    info: &dyn Fn(u16) -> ImageInfo,
    profile: &crate::script::profile::ScriptProfile,
) -> Result<Decoded, LucaError> {
    use crate::script::opcode::Sem;

    let Some(semantic) = profile.semantic(instruction.opcode) else {
        return Ok(Decoded::NotHandled);
    };
    if !matches!(
        semantic,
            | Sem::Init
            | Sem::Draw
            | Sem::ImageLoad
            | Sem::ImageUpdate
            | Sem::Move
            | Sem::MoveSkip
            | Sem::Rot
            | Sem::Fade
            | Sem::Scale
            | Sem::Shake
            | Sem::Base
            | Sem::Disp
            | Sem::CustomMove
            | Sem::Wipe
            | Sem::Delay
            | Sem::Priority
            | Sem::Bmode
            | Sem::Mask
            | Sem::Nega
            | Sem::Sepia
            | Sem::SepiaColor
            | Sem::Saturation
            | Sem::Contrast
            | Sem::Uvwh
            | Sem::Colorlevel
            | Sem::Swap
            | Sem::Scissor
            | Sem::Tone
            | Sem::Tonecurve
            | Sem::Raster
            | Sem::ColorBgSet
            | Sem::AddColor
            | Sem::SubColor
            | Sem::EvScroll
            | Sem::Quake
    ) {
        return Ok(Decoded::NotHandled);
    }
    if fixed_words(instruction.flag).is_none() {
        return Ok(Decoded::Unrecorded("flag above the recorded range"));
    }
    let body = fixed_body(instruction)?;
    match semantic {
        Sem::Init => apply_init(body, scene),
        Sem::Draw => {
            let result = apply_draw(body, scene);
            if !profile.is_second_recorded_variant() {
                let duration = read_raw_i16(body, 0, 0).max(0) as u16;
                scene.start_transition(Transition::new(
                    TransitionKind::Draw, now_micros, Transition::ticks_to_micros(duration), false,
                ));
                scene.sample(now_micros);
            }
            Ok(result)
        }
        Sem::ImageLoad => apply_imageload(body, scene, info),
        Sem::ImageUpdate => apply_imageupdate(body, scene, info),
        Sem::Move => apply_move(body, scene, now_micros, false),
        Sem::MoveSkip => apply_move(body, scene, now_micros, true),
        Sem::Rot => apply_rot(body, scene, now_micros, profile),
        Sem::Fade => apply_fade(body, scene, now_micros),
        Sem::Scale => apply_scale(body, scene, now_micros, profile),
        Sem::Shake => apply_shake(body, scene, now_micros),
        Sem::Base => apply_base(body, scene),
        Sem::Disp => apply_disp(body, scene),
        Sem::CustomMove => apply_custommove(body, scene, now_micros),
        Sem::Wipe => apply_wipe(body, scene, now_micros),
        Sem::Delay => apply_delay(body, scene),
        Sem::Priority => apply_priority(body, scene),
        Sem::Bmode => apply_bmode(body, scene, profile),
        Sem::Mask => apply_mask(body, scene, profile),
        Sem::Nega => apply_nega(body, scene, profile),
        Sem::Sepia => apply_sepia(body, scene, profile),
        Sem::SepiaColor => {
            let Ok(color) = <[u8;9]>::try_from(body) else {
                return Ok(Decoded::Unrecorded("expected three color triples for SEPIA_COLOR"));
            };
            if color[6..] != [0, 0, 0] {
                return Ok(Decoded::Unrecorded("non-neutral SEPIA_COLOR gamma encoding"));
            }
            scene.sepia_color = Some(color);
            Ok(Decoded::Applied)
        }
        Sem::Saturation => apply_saturation(body, scene, profile),
        Sem::Contrast => apply_contrast(body, scene, profile),
        Sem::Uvwh => apply_uvwh(body, scene, profile),
        Sem::Colorlevel => apply_colorlevel(body, scene, profile),
        Sem::Swap => apply_swap(body, scene, profile),
        Sem::Scissor => apply_scissor(body, scene, profile),
        Sem::Tone => apply_tone(body, scene, profile),
        Sem::Tonecurve => apply_tonecurve(body, scene, profile),
        Sem::Raster => apply_raster(body, scene, profile),
        Sem::ColorBgSet => apply_colorbg_set(body, scene),
        Sem::AddColor if !profile.is_second_recorded_variant() && body.len()==5 => {
            let id = LayerId::from_bytes(body[0],body[1]);
            scene.entry(id).additive = [body[2], body[3], body[4]].map(i16::from);
            Ok(Decoded::Applied)
        }
        Sem::AddColor => apply_color_noop(body, scene, profile),
        Sem::SubColor => apply_color_noop(body, scene, profile),
        Sem::EvScroll => apply_evscroll(body, scene, now_micros),
        Sem::Quake => apply_quake(body, scene, now_micros),
        _ => unreachable!("the match above accepts only scene semantics"),
    }
}

fn read_u16(bytes: &[u8], at: usize) -> Option<u16> {
    let low = *bytes.get(at)?;
    let high = *bytes.get(at + 1)?;
    Some(u16::from_le_bytes([low, high]))
}

fn read_u32(bytes: &[u8], at: usize) -> Option<u32> {
    let slice = bytes.get(at..at + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_f32(bytes: &[u8], at: usize) -> Option<f32> {
    read_u32(bytes, at).map(f32::from_bits)
}

fn take_id(body: &[u8]) -> Option<LayerId> {
    read_u16(body, 0).map(LayerId::new)
}

fn apply_init(body: &[u8], scene: &mut Scene) -> Result<Decoded, LucaError> {
    if body.is_empty() {
        // The second recorded variant carries flag0/empty-body INIT records;
        // they are recorded no-ops, not malformed short-handle records.
        return Ok(Decoded::Applied);
    }
    let Some(id) = take_id(body) else {
        return Ok(Decoded::Unrecorded(
            "INIT body is shorter than the two-byte handle",
        ));
    };
    if body.len() != 2 {
        return Ok(Decoded::Unrecorded(
            "INIT body is longer than the two-byte handle",
        ));
    }
    if id.high() == 0xff {
        // Observed handles `01 ff` and `00 ff`: reset every slot of one layer.
        let low = id.low();
        scene.init_where(|layer| layer.id.low() == low);
    } else {
        scene.init(id);
    }
    Ok(Decoded::Applied)
}

/// `DRAW` selects a window group and records the requested grid draw state.
fn apply_draw(body: &[u8], scene: &mut Scene) -> Decoded {
    let handle = read_raw_u16(body, 0);
    let x = read_raw_u16(body, 2) as i16;
    let y = read_raw_u16(body, 4) as i16;
    let (a, b, tail) = if handle == 0xffff {
        (read_i8(body, 6, -52), read_i8(body, 7, -52), 8)
    } else {
        (-52, -52, 6)
    };
    let z = read_raw_i16(body, tail, -1);
    let w = read_raw_i16(body, tail + 2, -1);
    let ctrl = read_raw_i16(body, tail + 4, 1);
    scene.set_draw(crate::scene::layer::DrawState {
        handle,
        x,
        y,
        a,
        b,
        z,
        w,
        ctrl,
    });
    Decoded::Applied
}

/// Store an image in the slot selected by its role. A new base replaces the
/// previous figure and drops its expression overlay; a partial image replaces
/// the overlay and, when the layer has no figure in the patch's canvas group,
/// restores the group's default base so a scene that opens with a face patch
/// still shows the whole character. Loading always makes the layer visible at
/// full opacity.
fn set_loaded_image(
    layer: &mut crate::scene::layer::Layer,
    image: u16,
    info: &dyn Fn(u16) -> ImageInfo,
    allow_base_fill: bool,
) {
    let class = info(image);
    if class.anchor.is_some() {
        layer.image_anchor = class.anchor;
    }
    if let Some(count) = class.layers {
        let mut images = Vec::with_capacity(8);
        match (class.base, class.second_base) {
            (Some(base), Some(second)) => {
                // Two-level base chain draws the outer base, then the inner
                // base, then the requested image; the layer count is unused.
                images.push(second);
                images.push(base);
                images.push(image);
            }
            (Some(base), None) => {
                images.push(base);
                let main = usize::from(count).clamp(1, 6);
                push_consecutive(&mut images, image, main);
            }
            (None, _) => {
                let main = usize::from(count).clamp(1, 6);
                push_consecutive(&mut images, image, main);
            }
        }
        layer.sub_images = images;
        layer.image = Some(image);
        layer.update_image = None;
    } else {
        layer.sub_images.clear();
        match class.role {
            ImageRole::Base => {
                layer.image = Some(image);
                layer.update_image = None;
            }
            ImageRole::Overlay => {
                if allow_base_fill {
                    let keep_base = match (layer.image, class.canvas) {
                        (None, _) => false,
                        (Some(_), None) => true,
                        (Some(current), Some(canvas)) => match info(current).canvas {
                            Some(current_canvas) => current_canvas == canvas,
                            None => true,
                        },
                    };
                    if !keep_base && let Some(base) = class.default_base {
                        layer.image = Some(base);
                    }
                }
                layer.update_image = Some(image);
            }
        }
    }
    layer.visible = true;
    layer.opacity = 1.0;
    layer.image_default_word = Some(image);
}

/// Resolve one `IMAGELOAD` geometry coordinate. The engine's optional float
/// reader defaults missing operands to [`SENTINEL_COORD`]; a sentinel becomes
/// zero unless the trailing inherit flag is nonzero, in which case the
/// current layer/backdrop coordinate is kept.
fn resolve_imageload_coordinate(raw: f32, inherit: bool, current: f32) -> f32 {
    if raw != SENTINEL_COORD {
        raw
    } else if inherit {
        current
    } else {
        0.0
    }
}

fn push_consecutive(images: &mut Vec<u16>, start: u16, count: usize) {
    for offset in 0..count {
        let Ok(offset) = u16::try_from(offset) else {
            break;
        };
        let Some(value) = start.checked_add(offset) else {
            break;
        };
        images.push(value);
    }
}

/// Restore one active scene layer from a native save record. Image
/// composition comes from the resource metadata, matching an `IMAGELOAD` of
/// the same word; the saved geometry and opacity then replace the defaults.
pub fn restore_layer(
    scene: &mut Scene,
    id: LayerId,
    image: u16,
    position: [f32; 2],
    scale: [f32; 2],
    opacity: f32,
    info: &dyn Fn(u16) -> ImageInfo,
) {
    let layer = scene.entry(id);
    set_loaded_image(layer, image, info, false);
    layer.position = position;
    layer.scale = scale;
    layer.opacity = opacity;
    layer.visible = true;
}

fn apply_imageload(
    body: &[u8],
    scene: &mut Scene,
    info: &dyn Fn(u16) -> ImageInfo,
) -> Result<Decoded, LucaError> {
    let Some(id) = take_id(body) else {
        return Ok(Decoded::Unrecorded(
            "IMAGELOAD body is shorter than the two-byte handle",
        ));
    };
    if matches!(body.len(),4|5|14|16|17)
        && let Some(layer)=scene.layer_mut(id)
    {
        layer.event_scroll=false;
        layer.image_anchor=None;
    }
    if matches!(body.len(),4|5|14|16|17) {scene.cycles.stop(id);}
    match body.len() {
        4 => {
            let Some(image) = read_u16(body, 2) else {
                return Ok(Decoded::Unrecorded("IMAGELOAD image word is missing"));
            };
            let layer = scene.entry(id);
            set_loaded_image(layer, image, info, false);
            layer.image_tag = None;
            layer.image_tail = None;
            layer.image_trailer = None;
            Ok(Decoded::Applied)
        }
        5 => {
            let Some(image) = read_u16(body, 2) else {
                return Ok(Decoded::Unrecorded("IMAGELOAD image word is missing"));
            };
            let trailer = body[4];
            let layer = scene.entry(id);
            set_loaded_image(layer, image, info, false);
            layer.image_tag = None;
            layer.image_tail = None;
            layer.image_trailer = Some(trailer);
            Ok(Decoded::Applied)
        }
        // 14: handle, image, tag, x, y. 16: the same plus a trailing word.
        // 17: the same plus the trailing word and the optional inherit flag
        // byte read by the engine's operand reader after the trailing word.
        14 | 16 | 17 => {
            let (Some(image), Some(tag), Some(raw_x), Some(raw_y)) = (
                read_u16(body, 2),
                read_u16(body, 4),
                read_f32(body, 6),
                read_f32(body, 10),
            ) else {
                return Ok(Decoded::Unrecorded("IMAGELOAD geometry is truncated"));
            };
            let tail = if body.len() >= 16 {
                let Some(tail) = read_u16(body, 14) else {
                    return Ok(Decoded::Unrecorded("IMAGELOAD trailing word is missing"));
                };
                Some(tail)
            } else {
                None
            };
            let inherit = body.len() == 17 && body[16] != 0;
            let current = scene.current_position(id);
            let position = [
                resolve_imageload_coordinate(raw_x, inherit, current[0]),
                resolve_imageload_coordinate(raw_y, inherit, current[1]),
            ];
            if scene.is_backdrop(id) {
                // A signed-negative group byte addresses the backdrop array,
                // which stores only the position (no image composition).
                scene.set_position(id, position);
                return Ok(Decoded::Applied);
            }
            // An explicit position replaces the layer's anchor point, so a
            // move tween still running on the layer must not pull the freshly
            // positioned image back to its old path.
            let retain=scene.retain_background_motion(id,image);
            if !retain {
                scene.cancel_tweens(|tween| {
                    tween.layer == Some(id) && tween.property() == crate::scene::tween::Property::Position
                });
            }
            let layer = scene.entry(id);
            // Only the form carrying a character tail identifies a sprite
            // whose expression patch should bring back the group's default
            // figure; bare geometry patches belong to effects or full layers.
            set_loaded_image(layer, image, info, tail.is_some());
            layer.image_tag = Some(tag);
            layer.image_tail = tail;
            layer.image_trailer = None;
            if !retain {layer.position = position;}
            Ok(Decoded::Applied)
        }
        _ => Ok(Decoded::Unrecorded(
            "IMAGELOAD operand length is not one of 4, 5, 14, 16 (or 17 with inherit flag)",
        )),
    }
}

fn apply_imageupdate(
    body: &[u8],
    scene: &mut Scene,
    info: &dyn Fn(u16) -> ImageInfo,
) -> Result<Decoded, LucaError> {
    let Some(id) = take_id(body) else {
        return Ok(Decoded::Unrecorded(
            "IMAGEUPDATE body is shorter than the two-byte handle",
        ));
    };
    if !matches!(body.len(), 4 | 5) {
        return Ok(Decoded::Unrecorded(
            "IMAGEUPDATE operand length is not 4 or 5",
        ));
    }
    let Some(raw_image) = read_u16(body, 2) else {
        return Ok(Decoded::Unrecorded("IMAGEUPDATE image word is missing"));
    };
    let trailer = if body.len() == 5 { Some(body[4]) } else { None };
    let (default_byte, default_mask) = scene
        .layer(id)
        .map(|layer| (layer.image_default_byte, layer.image_default_mask))
        .unwrap_or((0, 0));
    let image = if raw_image == IMAGE_FALLBACK_WORD {
        let Some(fallback) = scene.layer(id).and_then(|layer| {
            layer
                .image_default_word
                .or(layer.image)
                .or(layer.update_image)
        }) else {
            return Ok(Decoded::Unrecorded(
                "IMAGEUPDATE 0x7fff has no stored image to fall back to",
            ));
        };
        fallback
    } else {
        raw_image
    };
    scene.cycles.stop(id);
    let layer = scene.entry(id);
    // Updating the picture also brings the layer back on stage: scripts reuse
    // a hidden or faded slot with only an IMAGEUPDATE after INIT/FADE.
    set_loaded_image(layer, image, info, false);
    let resolved_byte = trailer.map(|byte| byte as i8).unwrap_or(default_byte);
    layer.image_trailer = if trailer.is_some() || resolved_byte != 0 {
        Some(resolved_byte as u8)
    } else {
        None
    };
    layer.image_update_mask = default_mask & 0x1f;
    Ok(Decoded::Applied)
}

fn apply_priority(body: &[u8], scene: &mut Scene) -> Result<Decoded, LucaError> {
    let Some(id) = take_id(body) else {
        return Ok(Decoded::Unrecorded(
            "PRIORITY body is shorter than the two-byte handle",
        ));
    };
    if body.len() != 4 {
        return Ok(Decoded::Unrecorded("PRIORITY operand length is not 4"));
    }
    let Some(priority) = read_u16(body, 2) else {
        return Ok(Decoded::Unrecorded("PRIORITY word is missing"));
    };
    scene.entry(id).priority = priority;
    Ok(Decoded::Applied)
}

fn apply_disp(body: &[u8], scene: &mut Scene) -> Result<Decoded, LucaError> {
    let Some(id) = take_id(body) else {
        return Ok(Decoded::Unrecorded(
            "DISP body is shorter than the two-byte handle",
        ));
    };
    if body.len() != 4 {
        return Ok(Decoded::Unrecorded("DISP operand length is not 4"));
    }
    let Some(value) = read_u16(body, 2) else {
        return Ok(Decoded::Unrecorded("DISP word is missing"));
    };
    if value != 0 {
        return Ok(Decoded::Unrecorded(
            "DISP argument is not the recorded zero",
        ));
    }
    scene.entry(id).visible = true;
    Ok(Decoded::Applied)
}

/// `BASE` has no record in the reference work. The working hypothesis mirrors
/// `PRIORITY`: handle plus one `u16` kept verbatim in [`Layer::base`]. It is
/// exercised only by synthetic fixtures.
fn apply_base(body: &[u8], scene: &mut Scene) -> Result<Decoded, LucaError> {
    let Some(id) = take_id(body) else {
        return Ok(Decoded::Unrecorded(
            "BASE body is shorter than the two-byte handle",
        ));
    };
    if body.len() != 4 {
        return Ok(Decoded::Unrecorded("BASE operand length is not 4"));
    }
    let Some(base) = read_u16(body, 2) else {
        return Ok(Decoded::Unrecorded("BASE word is missing"));
    };
    scene.entry(id).base = Some(base);
    Ok(Decoded::Applied)
}

fn apply_move(
    body: &[u8],
    scene: &mut Scene,
    now_micros: u64,
    _move_skip: bool,
) -> Result<Decoded, LucaError> {
    let Some(id) = take_id(body) else {
        return Ok(Decoded::Unrecorded(
            "MOVE body is shorter than the two-byte handle",
        ));
    };
    // Two operand generations are recorded: the spaced form carries a zero
    // padding byte before the flags word (15/11 bytes), the compact form puts a
    // channel byte, a flag byte and then the duration word right after the
    // handle (14/10 bytes). The third/fourth bytes are kept separate: in the
    // compact form they are the channel and flag fields the engine reads.
    let (channel, flag, flags, ticks, x, y) = match body.len() {
        11 | 15 => {
            if body.get(2) != Some(&0) {
                return Ok(Decoded::Unrecorded("MOVE byte 2 is not the recorded zero"));
            }
            let Some(flags) = read_u16(body, 3) else {
                return Ok(Decoded::Unrecorded("MOVE flags word is missing"));
            };
            let Some(ticks) = read_u16(body, 5) else {
                return Ok(Decoded::Unrecorded("MOVE duration word is missing"));
            };
            let Some(x) = read_f32(body, 7).filter(|value| value.is_finite()) else {
                return Ok(Decoded::Unrecorded("MOVE x is not a finite float"));
            };
            let y = if body.len() == 15 {
                let Some(y) = read_f32(body, 11).filter(|value| value.is_finite()) else {
                    return Ok(Decoded::Unrecorded("MOVE y is not a finite float"));
                };
                Some(y)
            } else {
                None
            };
            (0, body[3], flags, ticks, x, y)
        }
        10 | 14 => {
            let Some(flags) = read_u16(body, 2) else {
                return Ok(Decoded::Unrecorded("MOVE flags word is missing"));
            };
            let Some(ticks) = read_u16(body, 4) else {
                return Ok(Decoded::Unrecorded("MOVE duration word is missing"));
            };
            let Some(x) = read_f32(body, 6).filter(|value| value.is_finite()) else {
                return Ok(Decoded::Unrecorded("MOVE x is not a finite float"));
            };
            let y = if body.len() == 14 {
                let Some(y) = read_f32(body, 10).filter(|value| value.is_finite()) else {
                    return Ok(Decoded::Unrecorded("MOVE y is not a finite float"));
                };
                Some(y)
            } else {
                None
            };
            (body[2], body[3], flags, ticks, x, y)
        }
        _ => {
            return Ok(Decoded::Unrecorded(
                "MOVE operand length is not one of 10, 11, 14, 15",
            ));
        }
    };
    let from = scene.current_position(id);
    let to = [
        if x == SENTINEL_COORD { from[0] } else { x },
        match y {
            Some(value) if value != SENTINEL_COORD => value,
            _ => from[1],
        },
    ];
    let open_channel = MOVE_SUBTWEEN_CHANNELS.contains(&channel);
    if scene.is_backdrop(id) {
        // Backdrop slots store positions only; sub-tween channel semantics
        // remain open and are reported instead of guessed.
        if open_channel {
            return Ok(Decoded::Degraded(
                "MOVE channel 20..=30 sub-tween target semantics are open",
            ));
        }
        scene.start_tween(Tween::new(
            Some(id),
            TweenKind::Move { from, to },
            now_micros,
            Tween::ticks_to_micros(ticks),
            Easing::Linear,
        ));
        scene.sample(now_micros);
        return Ok(Decoded::Applied);
    }
    let layer = scene.entry(id);
    layer.move_channel = channel;
    layer.move_flag = flag;
    layer.move_flags = flags;
    layer.move_target = Some(to);
    if open_channel {
        return Ok(Decoded::Degraded(
            "MOVE channel 20..=30 sub-tween target semantics are open",
        ));
    }
    scene.start_tween(Tween::new(
        Some(id),
        TweenKind::Move { from, to },
        now_micros,
        Tween::ticks_to_micros(ticks),
        Easing::Linear,
    ));
    scene.sample(now_micros);
    Ok(Decoded::Applied)
}

fn apply_rot(
    body: &[u8],
    scene: &mut Scene,
    now_micros: u64,
    profile: &crate::script::profile::ScriptProfile,
) -> Result<Decoded, LucaError> {
    let Some(id) = take_id(body) else {
        return Ok(Decoded::Unrecorded(
            "ROT body is shorter than the two-byte handle",
        ));
    };
    if body.len() != 10 {
        return Ok(Decoded::Unrecorded("ROT operand length is not 10"));
    }
    if body[2] != 0 || body[3] != 0 {
        return Ok(Decoded::Unrecorded(
            "ROT reserved word is not the recorded zero",
        ));
    }
    let Some(angle) = read_f32(body, 4).filter(|value| value.is_finite()) else {
        return Ok(Decoded::Unrecorded("ROT angle is not a finite float"));
    };
    let Some(ticks) = read_u16(body, 8) else {
        return Ok(Decoded::Unrecorded("ROT duration word is missing"));
    };
    let from = scene.entry(id).rotation;
    // The second recorded variant commits rotation normalized into [0, 360);
    // the first variant's normalization is still open, so its value is kept
    // verbatim.
    let (from, to) = if profile.is_second_recorded_variant() {
        (from.rem_euclid(360.0), angle.rem_euclid(360.0))
    } else {
        (from, angle)
    };
    scene.start_tween(Tween::new(
        Some(id),
        TweenKind::Rotate { from, to },
        now_micros,
        Tween::ticks_to_micros(ticks),
        Easing::Linear,
    ));
    scene.sample(now_micros);
    Ok(Decoded::Applied)
}

fn apply_fade(body: &[u8], scene: &mut Scene, now_micros: u64) -> Result<Decoded, LucaError> {
    let Some(id) = take_id(body) else {
        return Ok(Decoded::Unrecorded(
            "FADE body is shorter than the two-byte handle",
        ));
    };
    let Some(&alpha) = body.get(2) else {
        return Ok(Decoded::Unrecorded("FADE alpha byte is missing"));
    };
    let ticks = match body.len() {
        3 => 0,
        5 | 6 | 9 | 10 => {
            let Some(value) = read_u16(body, 3) else {
                return Ok(Decoded::Unrecorded("FADE duration word is missing"));
            };
            value
        }
        _ => {
            // An unknown operand length is not a reason to drop the alpha
            // change: switch the layer at once and report the degradation.
            scene.entry(id).opacity = f32::from(alpha) / 255.0;
            return Ok(Decoded::Degraded(
                "FADE operand length is not one of 3, 5, 6, 9, 10",
            ));
        }
    };
    let from = if let Some(parent) = scene.backdrop_mut(id) {
        parent.opacity.unwrap_or(1.0)
    } else {scene.entry(id).opacity};
    let to = f32::from(alpha) / 255.0;
    scene.start_tween(Tween::new(
        Some(id),
        TweenKind::Fade { from, to },
        now_micros,
        Tween::ticks_to_micros(ticks),
        Easing::Linear,
    ));
    scene.sample(now_micros);
    Ok(Decoded::Applied)
}

/// `WIPE`: six-byte body read as three little-endian words: style, pattern and
/// duration in 60 Hz ticks. Unknown or shorter bodies switch immediately and
/// report a degradation instead of guessing operand fields.
fn apply_wipe(body: &[u8], scene: &mut Scene, now_micros: u64) -> Result<Decoded, LucaError> {
    if body.len() >= 6
        && let (Some(style), Some(pattern), Some(ticks)) = (
            read_u16(body, 0),
            read_u16(body, 2),
            read_u16(body, 4),
        )
    {
        scene.start_transition(Transition::new(
            TransitionKind::Wipe { style, pattern },
            now_micros,
            Transition::ticks_to_micros(ticks),
            false,
        ));
        scene.sample(now_micros);
        return Ok(Decoded::Applied);
    }
    scene.start_transition(Transition::new(TransitionKind::Instant, now_micros, 0, true));
    scene.sample(now_micros);
    Ok(Decoded::Degraded(
        "WIPE operand body is shorter than style/pattern/duration",
    ))
}

/// `DELAY`: i8 group, i8 slot, i16 value; writes the layer tween-state word.
fn b_layer_mut(scene: &mut Scene, group: i8, slot: i8) -> Option<&mut Layer> {
    if group < 0 || !(0..=9).contains(&slot) {
        return None;
    }
    let id = LayerId::from_bytes(group as u8, slot as u8);
    if scene.layer(id).is_none() {
        scene.insert(Layer::new(id));
    }
    scene.layer_mut(id)
}

fn b_scene_ready(profile: &crate::script::profile::ScriptProfile) -> bool {
    profile.is_second_recorded_variant()
}

fn read_i8(body: &[u8], at: usize, default: i8) -> i8 {
    body.get(at).map_or(default, |byte| *byte as i8)
}

fn read_raw_u16(body: &[u8], at: usize) -> u16 {
    body.get(at..at + 2)
        .map_or(0, |bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn read_raw_i16(body: &[u8], at: usize, default: i16) -> i16 {
    body.get(at..at + 2)
        .map_or(default, |bytes| i16::from_le_bytes([bytes[0], bytes[1]]))
}

fn apply_bmode(
    body: &[u8],
    scene: &mut Scene,
    _profile: &crate::script::profile::ScriptProfile,
) -> Result<Decoded, LucaError> {
    let group = read_i8(body, 0, 0);
    let slot = read_i8(body, 1, 0);
    let raw_mode = read_i8(body, 2, 0);
    if raw_mode < 0 {
        return Ok(Decoded::Applied);
    }
    let mode = raw_mode as u8 & 7;
    let Some(layer) = b_layer_mut(scene, group, slot) else {
        return Ok(Decoded::Applied);
    };
    layer.blend_flags = (layer.blend_flags & 0x1f) | (mode << 5);
    Ok(Decoded::Applied)
}

fn apply_mask(
    body: &[u8],
    scene: &mut Scene,
    profile: &crate::script::profile::ScriptProfile,
) -> Result<Decoded, LucaError> {
    let group = read_i8(body, 0, 0);
    let slot = read_i8(body, 1, 0);
    let mask = read_i8(body, 2, -1) as u8;
    let bit = read_i8(body, 3, 0) as u8;
    let max_group = if b_scene_ready(profile) { 8 } else { 7 };
    if group < 0 || group > max_group || !(0..=9).contains(&slot) {
        return Ok(Decoded::Applied);
    }
    let id = LayerId::from_bytes(group as u8, slot as u8);
    if let Some(layer) = scene.layer_mut(id) {
        layer.mask_id = mask & 0x0f;
        layer.mask_enabled = bit & 1 != 0;
    }
    Ok(Decoded::Applied)
}

fn apply_nega(
    body: &[u8],
    scene: &mut Scene,
    profile: &crate::script::profile::ScriptProfile,
) -> Result<Decoded, LucaError> {
    let group = read_i8(body, 0, 0);
    let slot = read_i8(body, 1, 0);
    let value = read_i8(body, 2, 0);
    if let Some(layer) = b_layer_mut(scene, group, slot) {
        layer.nega = value as i16 as u16;
        layer.nega_enabled = if b_scene_ready(profile) {
            value > 0
        } else {
            value & 1 != 0
        };
    }
    Ok(Decoded::Applied)
}

fn apply_sepia(
    body: &[u8],
    scene: &mut Scene,
    profile: &crate::script::profile::ScriptProfile,
) -> Result<Decoded, LucaError> {
    let group = read_i8(body, 0, 0);
    let slot = read_i8(body, 1, 0);
    let amount = body.get(2).copied().unwrap_or(0);
    if group < 0 {
        if !b_scene_ready(profile) && body.len() == 3
            && let Some(parent) = scene.backdrop_mut(LayerId::from_bytes(body[0], body[1]))
        {
            parent.sepia = amount;
        }
        return Ok(Decoded::Applied);
    }
    if (0..=9).contains(&slot) {
        if let Some(layer) = b_layer_mut(scene, group, slot) {
            layer.sepia = amount;
        }
    } else if slot > 9 {
        let ids: Vec<LayerId> = scene.layers().map(|layer| layer.id).collect();
        for id in ids {
            if !b_scene_ready(profile) && id.low() != group as u8 {
                continue;
            }
            if let Some(layer) = scene.layer_mut(id) {
                layer.sepia = amount;
            }
        }
    }
    Ok(Decoded::Applied)
}

fn apply_saturation(
    body: &[u8],
    scene: &mut Scene,
    _profile: &crate::script::profile::ScriptProfile,
) -> Result<Decoded, LucaError> {
    let group = read_i8(body, 0, 0);
    let slot = read_i8(body, 1, 0);
    let level = read_raw_u16(body, 2);
    if let Some(layer) = b_layer_mut(scene, group, slot) {
        layer.saturation = level;
        layer.saturation_enabled = true;
    }
    Ok(Decoded::Applied)
}

fn apply_contrast(
    body: &[u8],
    scene: &mut Scene,
    _profile: &crate::script::profile::ScriptProfile,
) -> Result<Decoded, LucaError> {
    let group = read_i8(body, 0, 0);
    let slot = read_i8(body, 1, 0);
    let level = read_raw_u16(body, 2);
    if let Some(layer) = b_layer_mut(scene, group, slot) {
        layer.contrast = level;
        layer.contrast_enabled = true;
    }
    Ok(Decoded::Applied)
}

fn apply_uvwh(
    body: &[u8],
    scene: &mut Scene,
    profile: &crate::script::profile::ScriptProfile,
) -> Result<Decoded, LucaError> {
    let group = read_i8(body, 0, 0);
    let slot = read_i8(body, 1, 0);
    if group < 0 || !(0..=9).contains(&slot) {
        return Ok(Decoded::Applied);
    }
    if b_scene_ready(profile) {
        let uvwh = [
            read_raw_u16(body, 2),
            read_raw_u16(body, 4),
            read_raw_u16(body, 6),
            read_raw_u16(body, 8),
        ];
        if let Some(layer) = b_layer_mut(scene, group, slot) {
            layer.uvwh = uvwh;
            layer.uvwh_f32 = None;
        }
    } else {
        let rect = [
            read_f32(body, 2).unwrap_or(0.0),
            read_f32(body, 6).unwrap_or(0.0),
            read_f32(body, 10).unwrap_or(0.0),
            read_f32(body, 14).unwrap_or(0.0),
        ];
        if let Some(layer) = b_layer_mut(scene, group, slot) {
            layer.uvwh_f32 = Some(rect);
        }
    }
    Ok(Decoded::Applied)
}

fn apply_colorlevel(
    body: &[u8],
    scene: &mut Scene,
    _profile: &crate::script::profile::ScriptProfile,
) -> Result<Decoded, LucaError> {
    let group = read_i8(body, 0, 0);
    let slot = read_i8(body, 1, 0);
    let color = [
        body.get(2).copied().unwrap_or(0),
        body.get(3).copied().unwrap_or(0),
        body.get(4).copied().unwrap_or(0),
        body.get(5).copied().unwrap_or(0),
    ];
    if let Some(layer) = b_layer_mut(scene, group, slot) {
        layer.color_level = color;
        layer.color_level_enabled = true;
    }
    Ok(Decoded::Applied)
}

fn apply_scissor(
    body: &[u8],
    scene: &mut Scene,
    profile: &crate::script::profile::ScriptProfile,
) -> Result<Decoded, LucaError> {
    let group = read_i8(body, 0, 0);
    let slot = read_i8(body, 1, 0);
    let rect = [
        read_raw_u16(body, 2),
        read_raw_u16(body, 4),
        read_raw_u16(body, 6),
        read_raw_u16(body, 8),
    ];
    if group < 0 && !b_scene_ready(profile) {
        if body.len() != 10 {
            return Ok(Decoded::Unrecorded("SCISSOR requires a rectangle or a declared triangle list"));
        }
        if let Some(parent) = scene.backdrop_mut(LayerId::from_bytes(body[0], body[1])) {
            parent.rect = rect;
            parent.triangles.clear();
            return Ok(Decoded::Applied);
        }
        return Ok(Decoded::Unrecorded("SCISSOR group outside backdrop slots"));
    }
    if group < 0 || (!b_scene_ready(profile) && (group > 6 || slot < 0)) {
        return Ok(Decoded::Applied);
    }
    if (0..=9).contains(&slot) {
        if let Some(layer) = b_layer_mut(scene, group, slot) {
            layer.scissor = rect;
        }
    } else {
        let ids: Vec<LayerId> = scene.layers().map(|layer| layer.id).collect();
        for id in ids {
            if !b_scene_ready(profile) && id.low() != group as u8 {
                continue;
            }
            if let Some(layer) = scene.layer_mut(id) {
                layer.scissor = rect;
            }
        }
    }
    Ok(Decoded::Applied)
}

fn apply_tone(
    body: &[u8],
    scene: &mut Scene,
    _profile: &crate::script::profile::ScriptProfile,
) -> Result<Decoded, LucaError> {
    let group = read_i8(body, 0, 0);
    let slot = read_i8(body, 1, 0);
    let tone = [
        read_raw_u16(body, 2),
        read_raw_u16(body, 4),
        read_raw_u16(body, 6),
    ];
    if let Some(layer) = b_layer_mut(scene, group, slot) {
        layer.tone = tone;
        layer.tone_enabled = true;
    }
    Ok(Decoded::Applied)
}

fn apply_tonecurve(
    body: &[u8],
    scene: &mut Scene,
    _profile: &crate::script::profile::ScriptProfile,
) -> Result<Decoded, LucaError> {
    let group = read_i8(body, 0, 0);
    let slot = read_i8(body, 1, 0);
    let value = body.get(2).copied().unwrap_or(0);
    if let Some(layer) = b_layer_mut(scene, group, slot) {
        layer.tone_curve = value;
    }
    Ok(Decoded::Applied)
}

fn apply_raster(
    body: &[u8],
    scene: &mut Scene,
    _profile: &crate::script::profile::ScriptProfile,
) -> Result<Decoded, LucaError> {
    let group = read_i8(body, 0, 0);
    let slot = read_i8(body, 1, 0);
    let raster = [
        read_raw_u16(body, 2) as i16,
        read_raw_u16(body, 4) as i16,
        read_raw_u16(body, 6) as i16,
        read_raw_u16(body, 8) as i16,
    ];
    if let Some(layer) = b_layer_mut(scene, group, slot) {
        layer.raster = raster;
    }
    Ok(Decoded::Applied)
}

fn apply_swap(
    body: &[u8],
    scene: &mut Scene,
    _profile: &crate::script::profile::ScriptProfile,
) -> Result<Decoded, LucaError> {
    if body.len() < 4 {
        return Ok(Decoded::Unrecorded("SWAP carries fewer than four bytes"));
    }
    let g1 = body[0] as i8;
    let s1 = body[1] as i8;
    let g2 = body[2] as i8;
    let s2 = body[3] as i8;
    if g1 < 0 || g2 < 0 || !(0..=9).contains(&s1) || !(0..=9).contains(&s2) {
        return Ok(Decoded::Applied);
    }
    let id1 = LayerId::from_bytes(g1 as u8, s1 as u8);
    let id2 = LayerId::from_bytes(g2 as u8, s2 as u8);
    if id1 == id2 {
        return Ok(Decoded::Applied);
    }
    scene.swap_layers(id1,id2);
    Ok(Decoded::Applied)
}

fn apply_color_noop(
    body: &[u8],
    _scene: &mut Scene,
    profile: &crate::script::profile::ScriptProfile,
) -> Result<Decoded, LucaError> {
    if !b_scene_ready(profile) {
        return Ok(Decoded::Unrecorded(
            "A ADDCOLOR/SUBCOLOR operand semantics are open",
        ));
    }
    if body.len() < 5 {
        return Ok(Decoded::Unrecorded(
            "B ADDCOLOR/SUBCOLOR operand body is truncated",
        ));
    }
    Ok(Decoded::Applied)
}

fn apply_colorbg_set(body: &[u8], scene: &mut Scene) -> Result<Decoded, LucaError> {
    if body.len() < 10 {
        return Ok(Decoded::Unrecorded("COLORBG_SET operand layout is open"));
    }
    let id = u16::from_le_bytes([body[0], body[1]]);
    let channels = [body[2], body[3], body[4], body[5]];
    let x = i16::from_le_bytes([body[6], body[7]]);
    let y = i16::from_le_bytes([body[8], body[9]]);
    scene.set_color_bg(ColorBgState { id, channels, x, y });
    Ok(Decoded::Applied)
}

fn apply_delay(body: &[u8], scene: &mut Scene) -> Result<Decoded, LucaError> {
    if body.len() > 4 {
        return Ok(Decoded::Unrecorded(
            "DELAY carries bytes past the layer state word",
        ));
    }
    let group = body.first().copied().unwrap_or(0) as i8;
    let slot = body.get(1).copied().unwrap_or(0) as i8;
    let value = body
        .get(2..4)
        .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
        .unwrap_or(0);
    if group < 0 || slot < 0 {
        return Ok(Decoded::Applied);
    }
    let id = LayerId::from_bytes(group as u8, slot as u8);
    if let Some(layer) = scene.layer_mut(id) {
        layer.delay_state = value;
    } else {
        let mut layer = Layer::new(id);
        layer.delay_state = value;
        scene.insert(layer);
    }
    Ok(Decoded::Applied)
}

fn apply_scale(body: &[u8], scene: &mut Scene, now_micros: u64, profile:&crate::script::profile::ScriptProfile) -> Result<Decoded, LucaError> {
    let Some(id) = take_id(body) else {
        return Ok(Decoded::Unrecorded(
            "SCALE body is shorter than the two-byte handle",
        ));
    };
    let (ticks, target) = match body.len() {
        2 => (0, [1.0_f32, 1.0]),
        4 => {
            let Some(value) = read_u16(body, 2) else {
                return Ok(Decoded::Unrecorded("SCALE short scale word is missing"));
            };
            if profile.is_second_recorded_variant() {
                let scale = f32::from(value) / 1000.0;
                (0, [scale, scale])
            } else {
                // A duration alone resets to unit scale about the current
                // origin, often paired with a MOVE of exactly this duration.
                (value, [1.0,1.0])
            }
        }
        12 | 14 | 16 | 18 | 21 => {
            let Some(ticks) = read_u16(body, 2) else {
                return Ok(Decoded::Unrecorded("SCALE duration word is missing"));
            };
            let Some(sx) = read_f32(body, 4).filter(|value| value.is_finite()) else {
                return Ok(Decoded::Unrecorded("SCALE x scale is not a finite float"));
            };
            let Some(sy) = read_f32(body, 8).filter(|value| value.is_finite()) else {
                return Ok(Decoded::Unrecorded("SCALE y scale is not a finite float"));
            };
            (ticks, [sx, sy])
        }
        _ => {
            return Ok(Decoded::Unrecorded(
                "SCALE operand length is not one of 2, 4, 12, 14, 16, 18, 21",
            ));
        }
    };
    let layer=scene.entry(id);
    let from = layer.scale;
    if !profile.is_second_recorded_variant() {
        match body.len() {
            2 | 12 => layer.scale_origin = [0.0;2],
            18 | 21 => {
                let origin = [read_raw_i16(body,14,0),read_raw_i16(body,16,0)];
                layer.scale_origin=origin.map(|value| if value==0x7ffb {0.0}else{f32::from(value)});
            }
            _ => {}
        }
    }
    scene.start_tween(Tween::new(
        Some(id),
        TweenKind::Scale { from, to: target },
        now_micros,
        Tween::ticks_to_micros(ticks),
        Easing::Linear,
    ));
    scene.sample(now_micros);
    Ok(Decoded::Applied)
}

/// `SHAKE` has no record in the reference work. The fixture form is an open
/// working hypothesis: handle, duration ticks, amplitude.
fn apply_shake(body: &[u8], scene: &mut Scene, now_micros: u64) -> Result<Decoded, LucaError> {
    let Some(id) = take_id(body) else {
        return Ok(Decoded::Unrecorded(
            "SHAKE body is shorter than the two-byte handle",
        ));
    };
    if body.len() != 8 {
        return Ok(Decoded::Unrecorded("SHAKE operand length is not 8"));
    }
    let Some(ticks) = read_u16(body, 2) else {
        return Ok(Decoded::Unrecorded("SHAKE duration word is missing"));
    };
    let Some(amplitude) = read_f32(body, 4).filter(|value| value.is_finite()) else {
        return Ok(Decoded::Unrecorded("SHAKE amplitude is not a finite float"));
    };
    scene.start_tween(Tween::new(
        Some(id),
        TweenKind::Shake { amplitude },
        now_micros,
        Tween::ticks_to_micros(ticks),
        Easing::Linear,
    ));
    scene.sample(now_micros);
    Ok(Decoded::Applied)
}

fn apply_quake(body: &[u8], scene: &mut Scene, now_micros: u64) -> Result<Decoded, LucaError> {
    if take_id(body).is_none() {
        return Ok(Decoded::Unrecorded(
            "QUAKE body is shorter than the two-byte handle",
        ));
    }
    if !matches!(body.len(), 13 | 17) {
        return Ok(Decoded::Unrecorded(
            "QUAKE operand length is not one of 13, 17",
        ));
    }
    if body[2] != 1 || body[4] != 0 || body[body.len() - 1] != 0xff {
        return Ok(Decoded::Unrecorded(
            "QUAKE header or trailer is outside the recorded shape",
        ));
    }
    let ticks = u16::from(body[3]);
    let Some(first) = read_f32(body, 5).filter(|value| value.is_finite()) else {
        return Ok(Decoded::Unrecorded("QUAKE amplitude is not a finite float"));
    };
    let second = if body.len() == 17 {
        let Some(second) = read_f32(body, 12).filter(|value| value.is_finite()) else {
            return Ok(Decoded::Unrecorded("QUAKE second amplitude is not finite"));
        };
        second
    } else {
        first
    };
    scene.start_tween(Tween::new(
        take_id(body),
        TweenKind::Quake {
            amplitude: [first, second],
        },
        now_micros,
        Tween::ticks_to_micros(ticks),
        Easing::Linear,
    ));
    scene.sample(now_micros);
    Ok(Decoded::Applied)
}

fn apply_evscroll(body: &[u8], scene: &mut Scene, now_micros: u64) -> Result<Decoded, LucaError> {
    let Some(id) = take_id(body) else {
        return Ok(Decoded::Unrecorded(
            "EVSCROLL body is shorter than the two-byte handle",
        ));
    };
    if body.len() != 3 {
        return Ok(Decoded::Unrecorded("EVSCROLL operand length is not 3"));
    }
    if body[2] != 0 {
        return Ok(Decoded::Unrecorded(
            "EVSCROLL trailing byte is not the recorded zero",
        ));
    }
    scene.entry(id).event_scroll=true;
    let from = scene.scroll();
    let to = f32::from(body[1]);
    scene.start_tween(Tween::new(
        None,
        TweenKind::Scroll { from, to },
        now_micros,
        0,
        Easing::Linear,
    ));
    scene.sample(now_micros);
    Ok(Decoded::Applied)
}

fn apply_custommove(
    body: &[u8],
    scene: &mut Scene,
    now_micros: u64,
) -> Result<Decoded, LucaError> {
    let Some(id) = take_id(body) else {
        return Ok(Decoded::Unrecorded(
            "CUSTOMMOVE body is shorter than the two-byte handle",
        ));
    };
    if body.len() != 4 {
        return Ok(Decoded::Unrecorded("CUSTOMMOVE operand length is not 4"));
    }
    let Some(preset) = read_u16(body, 2) else {
        return Ok(Decoded::Unrecorded("CUSTOMMOVE preset word is missing"));
    };
    scene.start_tween(Tween::new(
        Some(id),
        TweenKind::CustomMove { id: preset },
        now_micros,
        0,
        Easing::Linear,
    ));
    scene.sample(now_micros);
    Ok(Decoded::Applied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::layer::LayerId;

    fn base_info(_: u16) -> ImageInfo {
        ImageInfo::from_role(ImageRole::Base)
    }

    fn assert_applied(result: Result<Decoded, LucaError>) {
        assert_eq!(result.unwrap(), Decoded::Applied);
    }

    fn short_body(id: LayerId, image: u16, trailer: Option<u8>) -> Vec<u8> {
        let mut body = vec![id.low(), id.high()];
        body.extend_from_slice(&image.to_le_bytes());
        if let Some(trailer) = trailer {
            body.push(trailer);
        }
        body
    }

    fn geometry_body(
        id: LayerId,
        image: u16,
        tag: u16,
        x: f32,
        y: f32,
        tail: Option<u16>,
        flag: Option<u8>,
    ) -> Vec<u8> {
        let mut body = vec![id.low(), id.high()];
        body.extend_from_slice(&image.to_le_bytes());
        body.extend_from_slice(&tag.to_le_bytes());
        body.extend_from_slice(&x.to_le_bytes());
        body.extend_from_slice(&y.to_le_bytes());
        if let Some(tail) = tail {
            body.extend_from_slice(&tail.to_le_bytes());
        }
        if let Some(flag) = flag {
            body.push(flag);
        }
        body
    }

    fn update_body(id: LayerId, image: u16, trailer: Option<u8>) -> Vec<u8> {
        short_body(id, image, trailer)
    }

    fn compact_move_body(
        id: LayerId,
        channel: u8,
        flag: u8,
        ticks: u16,
        x: f32,
        y: Option<f32>,
    ) -> Vec<u8> {
        let mut body = vec![id.low(), id.high(), channel, flag];
        body.extend_from_slice(&ticks.to_le_bytes());
        body.extend_from_slice(&x.to_le_bytes());
        if let Some(y) = y {
            body.extend_from_slice(&y.to_le_bytes());
        }
        body
    }

    fn spaced_move_body(
        id: LayerId,
        flags: u16,
        ticks: u16,
        x: f32,
        y: Option<f32>,
    ) -> Vec<u8> {
        let mut body = vec![id.low(), id.high(), 0];
        body.extend_from_slice(&flags.to_le_bytes());
        body.extend_from_slice(&ticks.to_le_bytes());
        body.extend_from_slice(&x.to_le_bytes());
        if let Some(y) = y {
            body.extend_from_slice(&y.to_le_bytes());
        }
        body
    }

    #[test]
    fn imageload_rejects_unrecorded_form_10() {
        let mut scene = Scene::new();
        let id = LayerId::from_bytes(0x01, 0x02);
        let mut body = vec![id.low(), id.high()];
        body.extend_from_slice(&7u16.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&12.0f32.to_le_bytes());
        assert_eq!(body.len(), 10);
        assert!(matches!(
            apply_imageload(&body, &mut scene, &base_info),
            Ok(Decoded::Unrecorded(_))
        ));
        assert!(scene.layer(id).is_none());
    }

    #[test]
    fn imageload_sentinel_keeps_layer_position_only_with_flag() {
        let mut scene = Scene::new();
        let id = LayerId::from_bytes(0x01, 0x02);
        let finite = geometry_body(id, 100, 0, 120.0, 240.0, None, None);
        assert_applied(apply_imageload(&finite, &mut scene, &base_info));
        assert_eq!(scene.layer(id).unwrap().position, [120.0, 240.0]);

        // Without the trailing inherit flag a sentinel coordinate becomes 0,
        // while a finite coordinate is kept.
        let partial = geometry_body(id, 101, 0, SENTINEL_COORD, 50.0, None, None);
        assert_applied(apply_imageload(&partial, &mut scene, &base_info));
        assert_eq!(scene.layer(id).unwrap().position, [0.0, 50.0]);

        let restore = geometry_body(id, 102, 0, 120.0, 240.0, None, None);
        assert_applied(apply_imageload(&restore, &mut scene, &base_info));
        // The 17-byte extended form carries the engine's trailing inherit
        // flag: sentinel coordinates keep the current layer position.
        let inherit = geometry_body(
            id,
            103,
            0,
            SENTINEL_COORD,
            SENTINEL_COORD,
            Some(5),
            Some(1),
        );
        assert_eq!(inherit.len(), 17);
        assert_applied(apply_imageload(&inherit, &mut scene, &base_info));
        let layer = scene.layer(id).unwrap();
        assert_eq!(layer.image, Some(103));
        assert_eq!(layer.image_tail, Some(5));
        assert_eq!(layer.position, [120.0, 240.0]);
    }

    #[test]
    fn imageload_sentinel_inherits_backdrop_position() {
        let mut scene = Scene::new();
        let id = LayerId::from_bytes(0xff, 0x02);
        let finite = geometry_body(id, 1, 0, 11.0, 22.0, None, None);
        assert_applied(apply_imageload(&finite, &mut scene, &base_info));
        assert_eq!(scene.current_position(id), [11.0, 22.0]);
        assert!(scene.layer(id).is_none());

        let inherit = geometry_body(
            id,
            2,
            0,
            SENTINEL_COORD,
            SENTINEL_COORD,
            Some(7),
            Some(1),
        );
        assert_applied(apply_imageload(&inherit, &mut scene, &base_info));
        assert_eq!(scene.current_position(id), [11.0, 22.0]);
        assert!(scene.layer(id).is_none());
    }

    #[test]
    fn imageupdate_falls_back_to_stored_image_and_applies_layer_defaults() {
        let mut scene = Scene::new();
        let id = LayerId::from_bytes(0x02, 0x03);
        let load = short_body(id, 1234, None);
        assert_applied(apply_imageload(&load, &mut scene, &base_info));
        assert_eq!(scene.layer(id).unwrap().image, Some(1234));

        let fallback = update_body(id, IMAGE_FALLBACK_WORD, None);
        assert_applied(apply_imageupdate(&fallback, &mut scene, &base_info));
        assert_eq!(scene.layer(id).unwrap().image, Some(1234));

        // Layer defaults fill missing optional IMAGEUPDATE bytes; the mask
        // default is truncated to five bits.
        {
            let layer = scene.layer_mut(id).unwrap();
            layer.image_default_byte = 7;
            layer.image_default_mask = 0x2a;
        }
        let update = update_body(id, 4321, None);
        assert_applied(apply_imageupdate(&update, &mut scene, &base_info));
        let layer = scene.layer(id).unwrap();
        assert_eq!(layer.image, Some(4321));
        assert_eq!(layer.image_trailer, Some(7));
        assert_eq!(layer.image_update_mask, 0x0a);

        let explicit = update_body(id, 4322, Some(3));
        assert_applied(apply_imageupdate(&explicit, &mut scene, &base_info));
        let layer = scene.layer(id).unwrap();
        assert_eq!(layer.image_trailer, Some(3));
        assert_eq!(layer.image_update_mask, 0x0a);
    }

    #[test]
    fn imageupdate_fallback_without_stored_word_is_unrecorded() {
        let mut scene = Scene::new();
        let id = LayerId::from_bytes(0x02, 0x03);
        let body = update_body(id, IMAGE_FALLBACK_WORD, None);
        assert!(matches!(
            apply_imageupdate(&body, &mut scene, &base_info),
            Ok(Decoded::Unrecorded(_))
        ));
        assert!(scene.layer(id).is_none());
    }

    #[test]
    fn move_parses_channel_and_flag_separately() {
        let mut scene = Scene::new();
        let id = LayerId::from_bytes(0x03, 0x04);
        let compact = compact_move_body(id, 5, 2, 60, 10.0, Some(20.0));
        assert_applied(apply_move(&compact, &mut scene, 1_000, false));
        {
            let layer = scene.layer(id).unwrap();
            assert_eq!(layer.move_channel, 5);
            assert_eq!(layer.move_flag, 2);
            assert_eq!(layer.move_flags, 0x0205);
            assert_eq!(layer.move_target, Some([10.0, 20.0]));
        }
        assert_eq!(scene.active_tweens(), 1);

        let spaced = spaced_move_body(id, 3, 60, 7.5, Some(8.5));
        assert_applied(apply_move(&spaced, &mut scene, 2_000, false));
        let layer = scene.layer(id).unwrap();
        assert_eq!(layer.move_channel, 0);
        assert_eq!(layer.move_flag, 3);
        assert_eq!(layer.move_flags, 3);
        assert_eq!(layer.move_target, Some([7.5, 8.5]));

        // A 10-byte compact form omits y and keeps the current height.
        let x_only = compact_move_body(id, 0, 0, 30, 42.0, None);
        assert_applied(apply_move(&x_only, &mut scene, 3_000, false));
        assert_eq!(
            scene.layer(id).unwrap().move_target,
            Some([42.0, scene.layer(id).unwrap().position[1]])
        );
    }

    #[test]
    fn init_empty_body_is_recorded_no_op() {
        let mut scene = Scene::new();
        let id = LayerId::from_bytes(0x01, 0x02);
        assert_applied(apply_imageload(
            &short_body(id, 100, None),
            &mut scene,
            &base_info,
        ));
        assert_applied(apply_init(&[], &mut scene));
        assert_eq!(scene.layer(id).unwrap().image, Some(100));
        assert!(scene.layer(id).unwrap().visible);
    }

    #[test]
    fn draw_records_window_grid_request() {
        let mut scene = Scene::new();
        assert_eq!(
            apply_draw(
                &[0x34, 0x12, 0x0a, 0x00, 0x14, 0x00, 0x05, 0x00, 0x06, 0x00, 0x01, 0x00],
                &mut scene
            ),
            Decoded::Applied
        );
        let draw = scene.draw().expect("draw state");
        assert_eq!(draw.handle, 0x1234);
        assert_eq!((draw.x, draw.y), (10, 20));
        assert_eq!((draw.z, draw.w, draw.ctrl), (5, 6, 1));

        assert_eq!(
            apply_draw(&[0xff, 0xff, 0x01, 0x00, 0x02, 0x00, 0x03, 0x04], &mut scene),
            Decoded::Applied
        );
        let draw = scene.draw().expect("draw state");
        assert_eq!((draw.handle, draw.a, draw.b), (0xffff, 3, 4));
        assert_eq!((draw.z, draw.w, draw.ctrl), (-1, -1, 1));

        assert_eq!(
            apply_draw(
                &[
                    0xff, 0xff, 0x01, 0x00, 0x02, 0x00, 0x03, 0x04, 0x05, 0x00, 0x06, 0x00,
                    0x00, 0x00,
                ],
                &mut scene
            ),
            Decoded::Applied
        );
        let draw = scene.draw().expect("draw state");
        assert_eq!((draw.z, draw.w, draw.ctrl), (5, 6, 0));
    }

    #[test]
    fn wipe_accepts_six_byte_body_and_degrades_short_body() {
        let mut scene = Scene::new();
        assert_applied(apply_wipe(&[11, 0, 0, 0, 60, 0], &mut scene, 0));
        assert!(matches!(
            apply_wipe(&[1, 2, 3], &mut scene, 0),
            Ok(Decoded::Degraded(_))
        ));
    }

    #[test]
    fn move_open_channel_range_is_parsed_and_reported_without_tween() {
        let mut scene = Scene::new();
        let id = LayerId::from_bytes(0x03, 0x04);
        let body = compact_move_body(id, 20, 1, 60, 10.0, Some(20.0));
        assert!(matches!(
            apply_move(&body, &mut scene, 1_000, false),
            Ok(Decoded::Degraded(reason)) if reason.contains("20..=30")
        ));
        let layer = scene.layer(id).unwrap();
        assert_eq!(layer.move_channel, 20);
        assert_eq!(layer.move_flag, 1);
        assert_eq!(layer.move_target, Some([10.0, 20.0]));
        assert_eq!(layer.position, [0.0, 0.0]);
        assert_eq!(scene.active_tweens(), 0);
    }

    #[test]
    fn b_scene_state_ops_update_layer_fields() {
        let mut names: Vec<String> = crate::script::opcode::DEFAULT
            .iter()
            .map(|entry| entry.name.to_owned())
            .collect();
        names[44] = "LOG_PAUSE".to_owned();
        names[51] = "FFSTOP".to_owned();
        let second = crate::script::profile::ScriptProfile::from_names(
            &names,
            crate::script::profile::ScriptLayout::MULTILINGUAL,
        )
        .with_behavior(crate::script::profile::ScriptBehavior {
            extended_operands: true,
            ..Default::default()
        });
        let mut scene = Scene::new();
        for result in [
            apply_bmode(&[1, 2, 5], &mut scene, &second),
            apply_mask(&[1, 2, 0x0a, 1], &mut scene, &second),
            apply_nega(&[1, 2, 1], &mut scene, &second),
            apply_sepia(&[1, 2, 77], &mut scene, &second),
            apply_saturation(&[1, 2, 0x00, 0x3c], &mut scene, &second),
            apply_contrast(&[1, 2, 0x00, 0x40], &mut scene, &second),
            apply_uvwh(&[1, 2, 1, 0, 2, 0, 3, 0, 4, 0], &mut scene, &second),
            apply_colorlevel(&[1, 2, 1, 2, 3, 4], &mut scene, &second),
        ] {
            assert_applied(result);
        }
        let id = LayerId::from_bytes(1, 2);
        let layer = scene.layer(id).expect("layer");
        assert_eq!(layer.blend_flags, 0xa0);
        assert_eq!(layer.mask_id, 0x0a);
        assert!(layer.mask_enabled);
        assert_eq!(layer.nega, 1);
        assert!(layer.nega_enabled);
        assert_eq!(layer.sepia, 77);
        assert_eq!(layer.saturation, 0x3c00);
        assert!(layer.saturation_enabled);
        assert_eq!(layer.contrast, 0x4000);
        assert!(layer.contrast_enabled);
        assert_eq!(layer.uvwh, [1, 2, 3, 4]);
        assert_eq!(layer.color_level, [1, 2, 3, 4]);
        assert!(layer.color_level_enabled);

        assert_applied(apply_sepia(&[1, 3, 33], &mut scene, &second));
        assert_applied(apply_swap(&[1, 2, 1, 3], &mut scene, &second));
        assert_eq!(scene.layer(LayerId::from_bytes(1, 2)).unwrap().sepia, 33);
        let moved = scene.layer(LayerId::from_bytes(1, 3)).unwrap();
        assert_eq!(moved.blend_flags, 0xa0);
        assert_eq!(moved.color_level, [1, 2, 3, 4]);

        assert_applied(apply_scissor(&[1, 2, 1, 0, 2, 0, 3, 0, 4, 0], &mut scene, &second));
        assert_applied(apply_tone(&[1, 2, 0x00, 0x3c, 0x00, 0x3c, 0x00, 0x3c], &mut scene, &second));
        assert_applied(apply_tonecurve(&[1, 2, 9], &mut scene, &second));
        assert_applied(apply_raster(&[1, 2, 1, 0, 2, 0, 3, 0, 4, 0], &mut scene, &second));
        let layer = scene.layer(LayerId::from_bytes(1, 2)).unwrap();
        assert_eq!(layer.scissor, [1, 2, 3, 4]);
        assert_eq!(layer.tone, [0x3c00, 0x3c00, 0x3c00]);
        assert_eq!(layer.tone_curve, 9);
        assert_eq!(layer.raster, [1, 2, 3, 4]);

        assert_applied(apply_nega(&[1, 2, 0xff], &mut scene, &second));
        assert!(!scene.layer(id).unwrap().nega_enabled);

        assert_applied(apply_colorbg_set(
            &[0x34, 0x12, 1, 2, 3, 4, 5, 0, 6, 0],
            &mut scene,
        ));
        let color = scene.color_bg().expect("color background");
        assert_eq!(color.id, 0x1234);
        assert_eq!(color.channels, [1, 2, 3, 4]);
        assert_eq!((color.x, color.y), (5, 6));

        let first = crate::script::profile::ScriptProfile::default();
        assert_applied(apply_color_noop(&[1, 2, 3, 4, 5], &mut scene, &second));
        assert!(matches!(
            apply_color_noop(&[1, 2, 3, 4, 5], &mut scene, &first),
            Ok(Decoded::Unrecorded(_))
        ));
        let mut a_scene = Scene::new();
        assert_applied(apply_bmode(&[1, 2, 3], &mut a_scene, &first));
        assert_applied(apply_nega(&[1, 2, 0xff], &mut a_scene, &first));
        let mut uvwh = vec![1, 2];
        for value in [1.0f32, 2.0, 3.0, 4.0] {
            uvwh.extend_from_slice(&value.to_le_bytes());
        }
        assert_applied(apply_uvwh(&uvwh, &mut a_scene, &first));
        let a_layer = a_scene.layer(id).unwrap();
        assert_eq!(a_layer.blend_flags, 0x60);
        assert_eq!(a_layer.nega, 0xffff);
        assert!(a_layer.nega_enabled);
        assert_eq!(a_layer.uvwh_f32, Some([1.0, 2.0, 3.0, 4.0]));

        assert_applied(apply_scissor(
            &[1, 0xff, 1, 0, 2, 0, 3, 0, 4, 0],
            &mut a_scene,
            &first,
        ));
        assert_eq!(a_scene.layer(id).unwrap().scissor, [0; 4]);

        assert_applied(apply_bmode(&[1, 2, 0xff], &mut a_scene, &first));
        assert_eq!(a_scene.layer(id).unwrap().blend_flags, 0x60);

        assert_applied(apply_nega(&[1, 2, 2], &mut a_scene, &first));
        assert!(!a_scene.layer(id).unwrap().nega_enabled);
    }

    #[test]
    fn second_variant_rot_commits_angles_modulo_360() {
        let mut names: Vec<String> = crate::script::opcode::DEFAULT
            .iter()
            .map(|entry| entry.name.to_owned())
            .collect();
        names[44] = "LOG_PAUSE".to_owned();
        names[51] = "FFSTOP".to_owned();
        let second = crate::script::profile::ScriptProfile::from_names(
            &names,
            crate::script::profile::ScriptLayout::MULTILINGUAL,
        )
        .with_behavior(crate::script::profile::ScriptBehavior {
            extended_operands: true,
            ..Default::default()
        });
        let mut scene = Scene::new();
        let id = LayerId::from_bytes(0x01, 0x02);
        let mut body = vec![id.low(), id.high(), 0, 0];
        body.extend_from_slice(&725.0f32.to_le_bytes());
        body.extend_from_slice(&60u16.to_le_bytes());
        assert_applied(apply_rot(&body, &mut scene, 1_000, &second));
        scene.sample(1_000_000_000);
        assert_eq!(scene.layer(id).unwrap().rotation, 5.0);
        // The first variant keeps the recorded operand verbatim.
        let mut a_scene = Scene::new();
        assert_applied(apply_rot(
            &body,
            &mut a_scene,
            1_000,
            &crate::script::profile::ScriptProfile::default(),
        ));
        a_scene.sample(1_000_000_000);
        assert_eq!(a_scene.layer(id).unwrap().rotation, 725.0);
    }

    #[test]
    fn delay_writes_layer_tween_state_word() {
        let mut scene = Scene::new();
        let decoded = apply_delay(&[1, 2, 0x34, 0x12], &mut scene).expect("delay");
        assert_eq!(decoded, Decoded::Applied);
        let id = LayerId::from_bytes(1, 2);
        assert_eq!(scene.layer(id).map(|layer| layer.delay_state), Some(0x1234));
        assert_eq!(scene.active_tweens(), 0);
    }
}



