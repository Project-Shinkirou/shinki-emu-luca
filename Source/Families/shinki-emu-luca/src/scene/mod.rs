//! Layer model, scene instructions, tweens and CPU compositing.
//!
//! This module owns the layer state and maps the scene instruction subset of
//! `tasks/LUCA-SPEC.md` §4.12 onto it: `INIT`, `IMAGELOAD`, `IMAGEUPDATE`,
//! `DISP`, `PRIORITY` and `BASE`. Operand layouts outside the recorded shapes
//! are reported as [`Decoded::Unrecorded`] so the caller can count them and
//! advance by the record's own length. Timed effects live in [`tween`] and
//! layer compositing lives in [`canvas`].

pub mod canvas;
pub mod capture;
pub mod layer;
pub mod movie;
pub mod transition;
pub mod tween;

use crate::error::LucaError;
use crate::script::OwnedInstruction;
use crate::vm::state::{fixed_body, fixed_words};

pub use canvas::{Canvas, RenderStats, TextureSource, render};
pub use layer::{BlendMode, Layer, LayerId, Scene, SceneSnapshot, TextureRequest};
pub use transition::{Transition, TransitionKind};
pub use tween::{Easing, Tween, TweenKind, TweenValue};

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

/// `WIPE` style words observed in the reference work.
const WIPE_STYLES: [u16; 4] = [11, 12, 14, 15];
/// `WIPE` duration words observed in the reference work, in 60 Hz ticks.
const WIPE_DURATIONS: [u16; 5] = [15, 30, 60, 90, 120];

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
        Sem::Init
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
        Sem::ImageLoad => apply_imageload(body, scene, info),
        Sem::ImageUpdate => apply_imageupdate(body, scene, info),
        Sem::Move => apply_move(body, scene, now_micros, false),
        Sem::MoveSkip => apply_move(body, scene, now_micros, true),
        Sem::Rot => apply_rot(body, scene, now_micros),
        Sem::Fade => apply_fade(body, scene, now_micros),
        Sem::Scale => apply_scale(body, scene, now_micros),
        Sem::Shake => apply_shake(body, scene, now_micros),
        Sem::Base => apply_base(body, scene),
        Sem::Disp => apply_disp(body, scene),
        Sem::CustomMove => apply_custommove(body, scene, now_micros),
        Sem::Wipe => apply_wipe(body, scene, now_micros),
        Sem::Delay => apply_delay(body, scene, now_micros),
        Sem::Priority => apply_priority(body, scene),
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
        10 => {
            let (Some(image), Some(tag), Some(x)) = (
                read_u16(body, 2),
                read_u16(body, 4),
                read_f32(body, 6).filter(|value| value.is_finite()),
            ) else {
                return Ok(Decoded::Unrecorded("IMAGELOAD short geometry is truncated"));
            };
            scene.cancel_tweens(|tween| {
                tween.layer == Some(id) && tween.property() == crate::scene::tween::Property::Position
            });
            let y = scene.entry(id).position[1];
            let layer = scene.entry(id);
            set_loaded_image(layer, image, info, false);
            layer.image_tag = Some(tag);
            layer.image_tail = None;
            layer.image_trailer = None;
            layer.position = [x, y];
            Ok(Decoded::Applied)
        }
        14 | 16 => {
            let (Some(image), Some(tag), Some(x), Some(y)) = (
                read_u16(body, 2),
                read_u16(body, 4),
                read_f32(body, 6),
                read_f32(body, 10),
            ) else {
                return Ok(Decoded::Unrecorded("IMAGELOAD geometry is truncated"));
            };
            let tail = if body.len() == 16 {
                let Some(tail) = read_u16(body, 14) else {
                    return Ok(Decoded::Unrecorded("IMAGELOAD trailing word is missing"));
                };
                Some(tail)
            } else {
                None
            };
            // An explicit position replaces the layer's anchor point, so a
            // move tween still running on the layer must not pull the freshly
            // positioned image back to its old path.
            scene.cancel_tweens(|tween| {
                tween.layer == Some(id) && tween.property() == crate::scene::tween::Property::Position
            });
            let layer = scene.entry(id);
            // Only the form carrying a character tail identifies a sprite
            // whose expression patch should bring back the group's default
            // figure; bare geometry patches belong to effects or full layers.
            set_loaded_image(layer, image, info, tail.is_some());
            layer.image_tag = Some(tag);
            layer.image_tail = tail;
            layer.image_trailer = None;
            layer.position = [x, y];
            Ok(Decoded::Applied)
        }
        _ => Ok(Decoded::Unrecorded(
            "IMAGELOAD operand length is not one of 4, 5, 10, 14, 16",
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
    let Some(image) = read_u16(body, 2) else {
        return Ok(Decoded::Unrecorded("IMAGEUPDATE image word is missing"));
    };
    let trailer = if body.len() == 5 { Some(body[4]) } else { None };
    let layer = scene.entry(id);
    // Updating the picture also brings the layer back on stage: scripts reuse
    // a hidden or faded slot with only an IMAGEUPDATE after INIT/FADE.
    set_loaded_image(layer, image, info, false);
    layer.image_trailer = trailer;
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
    // padding byte before the flags word (15/11 bytes), the compact form places
    // the flags word right after the handle (14/10 bytes).
    let (ticks, x, y) = match body.len() {
        11 | 15 => {
            if body.get(2) != Some(&0) {
                return Ok(Decoded::Unrecorded("MOVE byte 2 is not the recorded zero"));
            }
            let Some(_flags) = read_u16(body, 3) else {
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
            (ticks, x, y)
        }
        10 | 14 => {
            let Some(_flags) = read_u16(body, 2) else {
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
            (ticks, x, y)
        }
        _ => {
            return Ok(Decoded::Unrecorded(
                "MOVE operand length is not one of 10, 11, 14, 15",
            ));
        }
    };
    let from = scene.entry(id).position;
    let to = [x, y.unwrap_or(from[1])];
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

fn apply_rot(body: &[u8], scene: &mut Scene, now_micros: u64) -> Result<Decoded, LucaError> {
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
    scene.start_tween(Tween::new(
        Some(id),
        TweenKind::Rotate {
            from,
            to: angle,
        },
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
    let from = scene.entry(id).opacity;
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

/// `WIPE` (75): the reference work has 147 records, all with a six-byte body
/// read as three little-endian words: style, pattern, duration in 60 Hz ticks.
/// Style and duration must be in the observed common sets; anything else
/// degrades to an immediate switch with a diagnostic.
fn apply_wipe(
    body: &[u8],
    scene: &mut Scene,
    now_micros: u64,
) -> Result<Decoded, LucaError> {
    if body.len() == 6
        && let (Some(style), Some(pattern), Some(ticks)) = (
            read_u16(body, 0),
            read_u16(body, 2),
            read_u16(body, 4),
        )
    {
        let kind = TransitionKind::Wipe { style, pattern };
        if WIPE_STYLES.contains(&style) && WIPE_DURATIONS.contains(&ticks) {
            scene.start_transition(Transition::new(
                kind,
                now_micros,
                Transition::ticks_to_micros(ticks),
                false,
            ));
            scene.sample(now_micros);
            return Ok(Decoded::Applied);
        }
        scene.start_transition(Transition::new(kind, now_micros, 0, true));
        scene.sample(now_micros);
        return Ok(Decoded::Degraded(
            "WIPE style or duration is outside the recorded common values",
        ));
    }
    scene.start_transition(Transition::new(TransitionKind::Instant, now_micros, 0, true));
    scene.sample(now_micros);
    Ok(Decoded::Degraded(
        "WIPE operand body is not the recorded six-byte form",
    ))
}

/// `DELAY` (80): no records in the reference work. The synthetic working
/// hypothesis mirrors `WAIT`: an empty body holds one tick and a two-byte body
/// holds a `u16` tick count. Other lengths degrade to an immediate switch.
fn apply_delay(
    body: &[u8],
    scene: &mut Scene,
    now_micros: u64,
) -> Result<Decoded, LucaError> {
    let (ticks, kind, degraded) = match body {
        [] => (1, TransitionKind::Delay, false),
        [low, high] => (
            u16::from_le_bytes([*low, *high]),
            TransitionKind::Delay,
            false,
        ),
        _ => (0, TransitionKind::Instant, true),
    };
    scene.start_transition(Transition::new(
        kind,
        now_micros,
        Transition::ticks_to_micros(ticks),
        degraded,
    ));
    scene.sample(now_micros);
    if degraded {
        Ok(Decoded::Degraded(
            "DELAY operand body is not the synthetic two-byte form",
        ))
    } else {
        Ok(Decoded::Applied)
    }
}

fn apply_scale(body: &[u8], scene: &mut Scene, now_micros: u64) -> Result<Decoded, LucaError> {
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
            let scale = f32::from(value) / 1000.0;
            (0, [scale, scale])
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
    let from = scene.entry(id).scale;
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
        None,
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
    if take_id(body).is_none() {
        return Ok(Decoded::Unrecorded(
            "EVSCROLL body is shorter than the two-byte handle",
        ));
    }
    if body.len() != 3 {
        return Ok(Decoded::Unrecorded("EVSCROLL operand length is not 3"));
    }
    if body[2] != 0 {
        return Ok(Decoded::Unrecorded(
            "EVSCROLL trailing byte is not the recorded zero",
        ));
    }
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
    use crate::fixtures::{Instr, script as encode_script};
    use crate::script;
    use crate::vm::exec::{RunOutcome, Vm};

    fn words(values: &[u16]) -> Vec<u8> {
        values.iter().flat_map(|value| value.to_le_bytes()).collect()
    }

    /// Build an instruction with flag 0 (no fixed words).
    fn instr(opcode: u8, body: &[u8]) -> OwnedInstruction {
        let bytes = encode_script(&[Instr::new(opcode, 0, body.to_vec())]);
        let script = script::decode(&bytes).expect("fixture script decodes");
        script.instructions().first().cloned().expect("one record")
    }

    fn apply_one(scene: &mut Scene, opcode: u8, body: &[u8]) -> Decoded {
        apply(&instr(opcode, body), scene).expect("scene instruction applies")
    }

    fn imageload_long(id: u16, image: u16, tag: u16, x: f32, y: f32, tail: Option<u16>) -> Vec<u8> {
        let mut body = words(&[id, image, tag]);
        body.extend_from_slice(&x.to_le_bytes());
        body.extend_from_slice(&y.to_le_bytes());
        if let Some(tail) = tail {
            body.extend_from_slice(&tail.to_le_bytes());
        }
        body
    }

    /// Layer order follows `PRIORITY` and visibility, and `INIT` removes the
    /// addressed layer or all slots of its low byte.
    #[test]
    fn layer_order_and_visibility() {
        let mut scene = Scene::new();
        let a = LayerId::from_bytes(1, 0);
        let b = LayerId::from_bytes(1, 1);
        let bg = LayerId::from_bytes(0, 0);

        // Long IMAGELOAD sets image, tag, position and optional tail.
        assert_eq!(
            apply_one(&mut scene, IMAGELOAD, &imageload_long(0x0001, 12368, 0, 960.0, 270.0, Some(101))),
            Decoded::Applied
        );
        assert_eq!(
            apply_one(&mut scene, IMAGELOAD, &imageload_long(0x0101, 10011, 5, 1320.0, 270.0, None)),
            Decoded::Applied
        );
        // Short IMAGELOAD: image only, position keeps its default.
        assert_eq!(apply_one(&mut scene, IMAGELOAD, &words(&[0x0000, 184])), Decoded::Applied);

        // IMAGEUPDATE replaces the image word; 5-byte form keeps the trailer.
        assert_eq!(
            apply_one(&mut scene, IMAGEUPDATE, &[0x01, 0x00, 0x59, 0x30]),
            Decoded::Applied
        );
        assert_eq!(
            apply_one(&mut scene, IMAGEUPDATE, &[0x01, 0x01, 0x6d, 0x2f, 3]),
            Decoded::Applied
        );

        // PRIORITY orders layers; same priority falls back to handle order.
        assert_eq!(apply_one(&mut scene, PRIORITY, &words(&[0x0001, 50])), Decoded::Applied);
        assert_eq!(apply_one(&mut scene, PRIORITY, &words(&[0x0000, 10])), Decoded::Applied);
        assert_eq!(apply_one(&mut scene, PRIORITY, &words(&[0x0101, 50])), Decoded::Applied);

        // All layers start visible; render order is priority then handle.
        let order: Vec<LayerId> = scene.render_order().iter().map(|layer| layer.id).collect();
        assert_eq!(order, vec![bg, a, b]);

        let layer_a = scene.layer(a).expect("layer a");
        assert_eq!(layer_a.image, Some(12377));
        assert_eq!(layer_a.image_tag, Some(0));
        assert_eq!(layer_a.image_tail, Some(101));
        assert_eq!(layer_a.position, [960.0, 270.0]);
        assert_eq!(layer_a.priority, 50);
        assert_eq!(layer_a.scale, [1.0, 1.0]);
        assert_eq!(layer_a.opacity, 1.0);
        assert_eq!(layer_a.blend, BlendMode::Normal);

        let layer_b = scene.layer(b).expect("layer b");
        assert_eq!(layer_b.image, Some(0x2f6d));
        assert_eq!(layer_b.image_trailer, Some(3));
        assert_eq!(layer_b.position, [1320.0, 270.0]);

        let layer_bg = scene.layer(bg).expect("background layer");
        assert_eq!(layer_bg.image, Some(184));
        assert_eq!(layer_bg.position, [0.0, 0.0]);
        assert_eq!(layer_bg.priority, 10);

        // Hidden layers drop out of draw order and can be shown again.
        assert!(scene.set_visible(a, false));
        let order: Vec<LayerId> = scene.render_order().iter().map(|layer| layer.id).collect();
        assert_eq!(order, vec![bg, b]);
        // DISP with the recorded zero marks the layer visible again.
        assert_eq!(apply_one(&mut scene, DISP, &words(&[0x0001, 0])), Decoded::Applied);
        let order: Vec<LayerId> = scene.render_order().iter().map(|layer| layer.id).collect();
        assert_eq!(order, vec![bg, a, b]);

        // INIT resets one handle: hidden, overlay dropped, base retained so a
        // following patch load can re-show the same figure. INIT with high
        // byte 0xff resets every slot of its group.
        assert_eq!(apply_one(&mut scene, INIT, &[0x01, 0x00]), Decoded::Applied);
        let layer_a = scene.layer(a).expect("layer a survives INIT");
        assert!(!layer_a.visible);
        assert_eq!(layer_a.image, Some(12377));
        assert_eq!(layer_a.update_image, None);
        assert!(scene.layer(b).expect("layer b").visible);
        assert_eq!(apply_one(&mut scene, INIT, &[0x01, 0xff]), Decoded::Applied);
        assert!(!scene.layer(b).expect("layer b survives group INIT").visible);
        assert!(scene.layer(bg).expect("background layer").visible);

        // BASE is a synthetic working hypothesis: handle plus one word.
        assert_eq!(apply_one(&mut scene, BASE, &words(&[0x0000, 7])), Decoded::Applied);
        assert_eq!(scene.layer(bg).expect("background layer").base, Some(7));
        assert_eq!(scene.len(), 3);
    }

    /// A face patch loaded on a layer that still shows another character's
    /// figure (or has no figure) brings back the default base of its own
    /// canvas group; once a base of that group is present, later patches keep
    /// it.
    #[test]
    fn overlay_restores_default_base_when_layer_holds_a_foreign_figure() {
        let id = LayerId::from_bytes(1, 0);
        let canvas_a = Some([798, 1100, 394, 110]);
        let canvas_b = Some([767, 1235, 509, 270]);
        let info = |image: u16| match image {
            100 => ImageInfo {
                role: ImageRole::Base,
                canvas: canvas_b,
                default_base: None,
                base: None,
                second_base: None,
                layers: None,
            },
            200 => ImageInfo {
                role: ImageRole::Base,
                canvas: canvas_a,
                default_base: None,
                base: None,
                second_base: None,
                layers: None,
            },
            555 | 777 => ImageInfo {
                role: ImageRole::Overlay,
                canvas: canvas_a,
                default_base: Some(200),
                base: None,
                second_base: None,
                layers: None,
            },
            _ => ImageInfo::from_role(ImageRole::Base),
        };
        let mut scene = Scene::new();
        apply_at_with_info(
            &instr(
                IMAGELOAD,
                &imageload_long(id.raw(), 100, 0, 960.0, 270.0, Some(129)),
            ),
            &mut scene,
            0,
            &info,
        )
        .expect("foreign base loads");
        assert_eq!(scene.layer(id).expect("layer").image, Some(100));

        apply_at_with_info(
            &instr(
                IMAGELOAD,
                &imageload_long(id.raw(), 555, 0, 960.0, 270.0, Some(145)),
            ),
            &mut scene,
            0,
            &info,
        )
        .expect("overlay loads");
        let layer = scene.layer(id).expect("layer");
        assert_eq!(layer.image, Some(200), "default base replaces the foreign figure");
        assert_eq!(layer.update_image, Some(555));

        apply_at_with_info(
            &instr(IMAGEUPDATE, &words(&[id.raw(), 777])),
            &mut scene,
            0,
            &info,
        )
        .expect("overlay updates");
        let layer = scene.layer(id).expect("layer");
        assert_eq!(layer.image, Some(200), "compatible base is kept across patches");
        assert_eq!(layer.update_image, Some(777));
    }

    /// With a resource-backed role classifier, full-body images replace the
    /// layer base while partial face patches update the overlay; INIT keeps
    /// the base so a later patch load restores the visible figure at full
    /// opacity.
    #[test]
    fn base_and_overlay_survive_init_and_restore_visibility() {
        let mut vm = Vm::with_seed(1);
        vm.set_image_role(|image| image == 100);
        let id = LayerId::from_bytes(1, 0);
        let patch = 555u16;
        let script_bytes = encode_script(&[
            Instr::new(IMAGELOAD, 0, imageload_long(id.raw(), 100, 0, 960.0, 270.0, Some(129))),
            Instr::new(IMAGEUPDATE, 0, words(&[id.raw(), patch])),
            Instr::new(FADE, 0, [1, 0, 0, 15, 0]),
            Instr::new(52, 0, vec![0]),
            Instr::new(INIT, 0, id.raw().to_le_bytes().to_vec()),
            Instr::new(IMAGELOAD, 0, imageload_long(id.raw(), patch, 0, 960.0, 270.0, Some(129))),
            Instr::new(INIT, 0, id.raw().to_le_bytes().to_vec()),
            Instr::new(IMAGEUPDATE, 0, words(&[id.raw(), 777])),
            Instr::new(25, 0, Vec::new()),
        ]);
        let decoded = script::decode(&script_bytes).expect("fixture script decodes");
        let mut no_loader = |_: &str| Err(LucaError::NotFound);
        assert!(matches!(
            vm.run("main", decoded, &mut no_loader).expect("script runs"),
            RunOutcome::Ended
        ));
        let layer = vm.scene().layer(id).expect("character layer exists");
        assert!(layer.visible);
        assert_eq!(layer.image, Some(100), "base body retained across INIT");
        assert_eq!(
            layer.update_image,
            Some(777),
            "IMAGEUPDATE replaces the overlay and restores the hidden layer"
        );
        assert_eq!(layer.opacity, 1.0, "IMAGEUPDATE restores full opacity");
    }

    /// Operand forms outside the recording are reported, and they leave the
    /// scene untouched.
    #[test]
    fn unrecorded_forms_do_not_mutate_layers() {
        let mut scene = Scene::new();
        let id = LayerId::from_bytes(1, 0);
        assert_eq!(
            apply_one(&mut scene, IMAGELOAD, &imageload_long(0x0001, 12368, 0, 960.0, 270.0, Some(101))),
            Decoded::Applied
        );
        let before = scene.layer(id).cloned();

        assert!(matches!(
            apply_one(&mut scene, IMAGELOAD, &[1, 2, 3]),
            Decoded::Unrecorded(_)
        ));
        assert!(matches!(
            apply_one(&mut scene, IMAGEUPDATE, &[1, 0, 2, 3, 4, 5]),
            Decoded::Unrecorded(_)
        ));
        assert!(matches!(
            apply_one(&mut scene, DISP, &words(&[0x0001, 1])),
            Decoded::Unrecorded(_)
        ));
        assert!(matches!(
            apply_one(&mut scene, PRIORITY, &[1, 0, 2, 3, 4]),
            Decoded::Unrecorded(_)
        ));
        assert!(matches!(
            apply_one(&mut scene, BASE, &[1, 0]),
            Decoded::Unrecorded(_)
        ));
        assert!(matches!(
            apply_one(&mut scene, INIT, &[1, 0, 0]),
            Decoded::Unrecorded(_)
        ));

        assert_eq!(scene.layer(id).cloned(), before);
    }

    /// Unknown opcodes and flag values outside the recorded range are not
    /// handled by this module.
    #[test]
    fn foreign_opcode_is_not_handled() {
        let mut scene = Scene::new();
        let body = words(&[0x0001, 0]);
        assert_eq!(
            apply(&instr(74, &body), &mut scene).expect("foreign opcode"),
            Decoded::NotHandled
        );
        let bytes = encode_script(&[Instr::new(PRIORITY, 9, body.clone())]);
        let script = script::decode(&bytes).expect("fixture script decodes");
        let instruction = script.instructions().first().expect("one record");
        assert_eq!(
            apply(instruction, &mut scene).expect("high flag"),
            Decoded::Unrecorded("flag above the recorded range")
        );
        assert!(scene.is_empty());
    }

    /// A recorded six-byte `WIPE` lasts its tick count converted at 60 Hz and
    /// progresses linearly from the host timestamp.
    #[test]
    fn wipe_transition_matches_recorded_duration() {
        let mut scene = Scene::new();
        let instruction = instr(WIPE, &words(&[14, 25238, 90]));
        assert_eq!(
            apply_at(&instruction, &mut scene, 1_000).expect("wipe applies"),
            Decoded::Applied
        );
        let transition = scene.transition().expect("transition active");
        assert_eq!(
            transition.kind,
            TransitionKind::Wipe {
                style: 14,
                pattern: 25238
            }
        );
        assert_eq!(transition.start_micros, 1_000);
        assert_eq!(transition.duration_micros, 1_500_000);
        assert!(!transition.degraded);

        scene.sample(751_000);
        let progress = scene
            .transition()
            .expect("still active")
            .progress(751_000);
        assert!((progress - 0.5).abs() < 1e-6);

        scene.sample(1_501_000);
        assert!(scene.transition().is_none());
    }

    /// Unknown transition operands do not panic or guess a duration: they
    /// switch immediately and report a diagnostic.
    #[test]
    fn unknown_wipe_params_degrade() {
        let mut scene = Scene::new();
        assert!(matches!(
            apply_one(&mut scene, WIPE, &[0, 0, 0, 0]),
            Decoded::Degraded(_)
        ));
        assert!(scene.transition().is_none());

        // Unknown style and unknown duration degrade to an immediate switch.
        assert!(matches!(
            apply_one(&mut scene, WIPE, &words(&[99, 25238, 90])),
            Decoded::Degraded(_)
        ));
        assert!(scene.transition().is_none());
        assert!(matches!(
            apply_one(&mut scene, WIPE, &words(&[14, 25238, 7])),
            Decoded::Degraded(_)
        ));
        assert!(scene.transition().is_none());

        // FADE with an unknown length still applies the alpha immediately.
        let id = LayerId::from_bytes(1, 0);
        assert!(matches!(
            apply_one(&mut scene, FADE, &[1, 0, 128, 9]),
            Decoded::Degraded(_)
        ));
        assert_eq!(scene.layer(id).expect("layer created").opacity, 128.0 / 255.0);

        // Unknown DELAY operands degrade too.
        assert!(matches!(
            apply_one(&mut scene, DELAY, &[1, 2, 3, 4, 5]),
            Decoded::Degraded(_)
        ));
        assert!(scene.transition().is_none());
    }

    #[test]
    fn delay_uses_synthetic_ticks() {
        let mut scene = Scene::new();
        let instruction = instr(DELAY, &words(&[60]));
        assert_eq!(
            apply_at(&instruction, &mut scene, 500).expect("delay applies"),
            Decoded::Applied
        );
        let transition = scene.transition().expect("delay active");
        assert_eq!(transition.kind, TransitionKind::Delay);
        assert_eq!(transition.duration_micros, 1_000_000);
        assert_eq!(transition.start_micros, 500);
    }

    fn move_body(id: u16, ticks: u16, x: f32, y: f32) -> Vec<u8> {
        let mut body = vec![id as u8, (id >> 8) as u8, 0, 1, 0];
        body.extend_from_slice(&ticks.to_le_bytes());
        body.extend_from_slice(&x.to_le_bytes());
        body.extend_from_slice(&y.to_le_bytes());
        body
    }

    /// A position written by a long `IMAGELOAD` replaces a running move tween,
    /// and removing the layer drops its tweens so a reused handle is not
    /// dragged along the old path.
    #[test]
    fn explicit_position_and_removal_cancel_tweens() {
        let mut scene = Scene::new();
        let id = LayerId::from_bytes(1, 0);
        assert_eq!(
            apply_at(&instr(MOVE, &move_body(id.raw(), 60, 200.0, 100.0)), &mut scene, 0)
                .expect("move applies"),
            Decoded::Applied
        );
        assert_eq!(scene.active_tweens(), 1);

        let load = imageload_long(id.raw(), 5, 0, 100.0, 50.0, None);
        assert_eq!(
            apply_at(&instr(IMAGELOAD, &load), &mut scene, 0).expect("imageload applies"),
            Decoded::Applied
        );
        scene.sample(500_000);
        let layer = scene.layer(id).expect("layer exists");
        assert_eq!(layer.position, [100.0, 50.0]);
        assert_eq!(scene.active_tweens(), 0);

        // A tween running on a layer must disappear together with the layer.
        assert_eq!(
            apply_at(&instr(MOVE, &move_body(id.raw(), 60, 300.0, 150.0)), &mut scene, 0)
                .expect("move applies"),
            Decoded::Applied
        );
        scene.remove(id);
        assert_eq!(scene.active_tweens(), 0);
        let replaced = Layer::new(id);
        scene.insert(replaced);
        scene.sample(500_000);
        let layer = scene.layer(id).expect("layer exists");
        assert_eq!(layer.position, [0.0, 0.0], "no stale tween touches a new layer");
    }

    fn compact_move_body(id: u16, ticks: u16, x: f32, y: Option<f32>) -> Vec<u8> {
        let mut body = id.to_le_bytes().to_vec();
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&ticks.to_le_bytes());
        body.extend_from_slice(&x.to_le_bytes());
        if let Some(y) = y {
            body.extend_from_slice(&y.to_le_bytes());
        }
        body
    }

    /// The compact tween generation omits the padding byte and places the
    /// flags word right after the handle; both lengths must resolve to the same
    /// destination as the spaced form.
    #[test]
    fn compact_move_shares_the_tween_destination() {
        let id = LayerId::from_bytes(1, 0);
        let mut compact_scene = Scene::new();
        let compact = compact_move_body(id.raw(), 60, 200.0, Some(100.0));
        assert_eq!(compact.len(), 14);
        assert_eq!(
            apply_at(&instr(MOVE, &compact), &mut compact_scene, 0)
                .expect("compact move applies"),
            Decoded::Applied
        );
        compact_scene.sample(500_000);
        assert_eq!(compact_scene.layer(id).expect("layer").position, [100.0, 50.0]);
        compact_scene.sample(1_000_000);
        assert_eq!(compact_scene.layer(id).expect("layer").position, [200.0, 100.0]);

        // The ten-byte form carries only x and keeps the current y.
        let mut short_scene = Scene::new();
        short_scene.entry(id).position = [0.0, 33.0];
        let short = compact_move_body(id.raw(), 0, 150.0, None);
        assert_eq!(short.len(), 10);
        assert_eq!(
            apply_at(&instr(MOVE, &short), &mut short_scene, 0)
                .expect("short compact move applies"),
            Decoded::Applied
        );
        short_scene.sample(1);
        assert_eq!(short_scene.layer(id).expect("layer").position, [150.0, 33.0]);
    }

    /// A ten-byte long `IMAGELOAD` sets the horizontal anchor point and keeps
    /// the current vertical one, matching the larger form that carries both.
    #[test]
    fn short_imageload_keeps_the_vertical_position() {
        let mut scene = Scene::new();
        let id = LayerId::from_bytes(1, 0);
        let long = imageload_long(id.raw(), 5, 0, 960.0, 270.0, Some(129));
        assert_eq!(
            apply_at(&instr(IMAGELOAD, &long), &mut scene, 0).expect("long load applies"),
            Decoded::Applied
        );
        let mut short = id.raw().to_le_bytes().to_vec();
        short.extend_from_slice(&6u16.to_le_bytes());
        short.extend_from_slice(&0u16.to_le_bytes());
        short.extend_from_slice(&100.0f32.to_le_bytes());
        assert_eq!(short.len(), 10);
        assert_eq!(
            apply_at(&instr(IMAGELOAD, &short), &mut scene, 0).expect("short load applies"),
            Decoded::Applied
        );
        let layer = scene.layer(id).expect("layer exists");
        assert_eq!(layer.position, [100.0, 270.0]);
        assert_eq!(layer.image, Some(6));
    }

    /// The sixteen-byte `SCALE` form shares the recorded duration and two-axis
    /// factors with the neighbouring sizes.
    #[test]
    fn sixteen_byte_scale_applies_both_axes() {
        let mut scene = Scene::new();
        let id = LayerId::from_bytes(5, 1);
        let mut body = id.raw().to_le_bytes().to_vec();
        body.extend_from_slice(&30u16.to_le_bytes());
        body.extend_from_slice(&1.7f32.to_le_bytes());
        body.extend_from_slice(&1.7f32.to_le_bytes());
        body.extend_from_slice(&[0, 0, 0x80, 0x07]);
        assert_eq!(body.len(), 16);
        assert_eq!(
            apply_at(&instr(SCALE, &body), &mut scene, 0).expect("scale applies"),
            Decoded::Applied
        );
        scene.sample(500_000);
        let scale = scene.layer(id).expect("layer").scale;
        assert!((scale[0] - 1.7).abs() < 1e-5 && (scale[1] - 1.7).abs() < 1e-5);
    }
}
