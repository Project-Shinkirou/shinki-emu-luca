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
        Sem::Draw => Ok(apply_draw(body)),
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
        Sem::Wipe => apply_wipe(body, scene, now_micros, profile),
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

/// `DRAW` selects a window group and invokes the engine's window-grid draw
/// path (`tasks/LUCA-FLOW-DOSSIER.md` §2.2). The core `Scene` models image
/// layers only, so keep an explicit diagnostic instead of counting this known
/// opcode as an unknown unimplemented instruction.
fn apply_draw(_body: &[u8]) -> Decoded {
    Decoded::Unrecorded("DRAW window-grid operation is not represented in the scene layer")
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
            layer.position = position;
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
    let to = [x, y.unwrap_or(from[1])];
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
/// Where the active profile has a recorded observed set, style and duration
/// must belong to it; anything outside degrades to an immediate switch with a
/// diagnostic. A profile without a recorded set (the second variant) accepts
/// the recorded six-byte form without applying the first variant's set.
fn apply_wipe(
    body: &[u8],
    scene: &mut Scene,
    now_micros: u64,
    profile: &crate::script::profile::ScriptProfile,
) -> Result<Decoded, LucaError> {
    if body.len() == 6
        && let (Some(style), Some(pattern), Some(ticks)) = (
            read_u16(body, 0),
            read_u16(body, 2),
            read_u16(body, 4),
        )
    {
        let kind = TransitionKind::Wipe { style, pattern };
        let observed = match profile.wipe_observations() {
            Some(observations) => {
                observations.styles.contains(&style)
                    && observations.durations.contains(&ticks)
            }
            // No A-only observed set is inherited when the active profile is
            // the second recorded variant; the six-byte form remains recorded.
            None => true,
        };
        if observed {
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
    fn draw_is_an_explicit_supported_profile_diagnostic() {
        use crate::fixtures::{Instr, script};
        let bytes = script(&[Instr::new(74, 0, vec![0, 0])]);
        let decoded = crate::script::decode(&bytes).expect("fixture decodes");
        let instruction = &decoded.instructions()[0];
        let mut scene = Scene::new();
        assert!(matches!(
            apply_with_profile(
                instruction,
                &mut scene,
                &crate::script::profile::ScriptProfile::default()
            ),
            Ok(Decoded::Unrecorded(reason)) if reason.contains("DRAW")
        ));
    }

    #[test]
    fn wipe_observed_set_is_profile_scoped() {
        let mut scene = Scene::new();
        let observed = [11, 0, 0, 0, 60, 0];
        assert_applied(apply_wipe(
            &observed,
            &mut scene,
            0,
            &crate::script::profile::ScriptProfile::default(),
        ));

        let outside_a = [10, 0, 0, 0, 60, 0];
        assert!(matches!(
            apply_wipe(
                &outside_a,
                &mut scene,
                0,
                &crate::script::profile::ScriptProfile::default()
            ),
            Ok(Decoded::Degraded(_))
        ));

        let mut names: Vec<String> = crate::script::opcode::DEFAULT
            .iter()
            .map(|entry| entry.name.to_owned())
            .collect();
        names[44] = "LOG_PAUSE".to_owned();
        names[51] = "FFSTOP".to_owned();
        let second = crate::script::profile::ScriptProfile::from_names(
            &names,
            crate::script::profile::ScriptLayout::MULTILINGUAL,
        );
        assert!(second.wipe_observations().is_none());
        assert_applied(apply_wipe(&outside_a, &mut scene, 0, &second));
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
}



