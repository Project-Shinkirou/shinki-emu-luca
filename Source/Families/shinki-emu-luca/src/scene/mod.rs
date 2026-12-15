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

/// Apply one scene instruction to `scene` at host time zero.
pub fn apply(instruction: &OwnedInstruction, scene: &mut Scene) -> Result<Decoded, LucaError> {
    apply_at(instruction, scene, 0)
}

/// Apply one scene instruction to `scene`, starting timed effects at host time
/// `now_micros` (`tasks/LUCA-SPEC.md` §4.12 and §4.13).
pub fn apply_at(
    instruction: &OwnedInstruction,
    scene: &mut Scene,
    now_micros: u64,
) -> Result<Decoded, LucaError> {
    let opcode = instruction.opcode;
    if !matches!(
        opcode,
        INIT | IMAGELOAD
            | IMAGEUPDATE
            | MOVE
            | MOVE_SKIP
            | ROT
            | FADE
            | SCALE
            | SHAKE
            | BASE
            | DISP
            | CUSTOMMOVE
            | WIPE
            | DELAY
            | PRIORITY
            | EVSCROLL
            | QUAKE
    ) {
        return Ok(Decoded::NotHandled);
    }
    if fixed_words(instruction.flag).is_none() {
        return Ok(Decoded::Unrecorded("flag above the recorded range"));
    }
    let body = fixed_body(instruction)?;
    match opcode {
        INIT => apply_init(body, scene),
        IMAGELOAD => apply_imageload(body, scene),
        IMAGEUPDATE => apply_imageupdate(body, scene),
        MOVE => apply_move(body, scene, now_micros, false),
        MOVE_SKIP => apply_move(body, scene, now_micros, true),
        ROT => apply_rot(body, scene, now_micros),
        FADE => apply_fade(body, scene, now_micros),
        SCALE => apply_scale(body, scene, now_micros),
        SHAKE => apply_shake(body, scene, now_micros),
        BASE => apply_base(body, scene),
        DISP => apply_disp(body, scene),
        CUSTOMMOVE => apply_custommove(body, scene, now_micros),
        WIPE => apply_wipe(body, scene, now_micros),
        DELAY => apply_delay(body, scene, now_micros),
        PRIORITY => apply_priority(body, scene),
        EVSCROLL => apply_evscroll(body, scene, now_micros),
        QUAKE => apply_quake(body, scene, now_micros),
        _ => unreachable!("the match above accepts only scene opcodes"),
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
        scene.remove_where(|layer| layer.id.low() == low);
    } else {
        scene.remove(id);
    }
    Ok(Decoded::Applied)
}

fn apply_imageload(body: &[u8], scene: &mut Scene) -> Result<Decoded, LucaError> {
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
            layer.image = Some(image);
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
            layer.image = Some(image);
            layer.image_tag = None;
            layer.image_tail = None;
            layer.image_trailer = Some(trailer);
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
            let layer = scene.entry(id);
            layer.image = Some(image);
            layer.image_tag = Some(tag);
            layer.image_tail = tail;
            layer.image_trailer = None;
            layer.position = [x, y];
            Ok(Decoded::Applied)
        }
        _ => Ok(Decoded::Unrecorded(
            "IMAGELOAD operand length is not one of 4, 5, 14, 16",
        )),
    }
}

fn apply_imageupdate(body: &[u8], scene: &mut Scene) -> Result<Decoded, LucaError> {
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
    layer.image = Some(image);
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
    if !matches!(body.len(), 11 | 15) {
        return Ok(Decoded::Unrecorded(
            "MOVE operand length is not one of 11, 15",
        ));
    }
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
    let from = scene.entry(id).position;
    let to = if body.len() == 15 {
        let Some(y) = read_f32(body, 11).filter(|value| value.is_finite()) else {
            return Ok(Decoded::Unrecorded("MOVE y is not a finite float"));
        };
        [x, y]
    } else {
        [x, from[1]]
    };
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
        12 | 14 | 18 | 21 => {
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
                "SCALE operand length is not one of 2, 4, 12, 14, 18, 21",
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

        // INIT removes one handle; INIT with high byte 0xff clears its group.
        assert_eq!(apply_one(&mut scene, INIT, &[0x01, 0x00]), Decoded::Applied);
        assert!(scene.layer(a).is_none());
        assert!(scene.layer(b).is_some());
        assert_eq!(apply_one(&mut scene, INIT, &[0x01, 0xff]), Decoded::Applied);
        assert!(scene.layer(b).is_none());
        assert!(scene.layer(bg).is_some());

        // BASE is a synthetic working hypothesis: handle plus one word.
        assert_eq!(apply_one(&mut scene, BASE, &words(&[0x0000, 7])), Decoded::Applied);
        assert_eq!(scene.layer(bg).expect("background layer").base, Some(7));
        assert_eq!(scene.len(), 1);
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
}
