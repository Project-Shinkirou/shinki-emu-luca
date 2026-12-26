//! Flag and initialization instructions.
//!
//! These records follow `tasks/LUCA-SPEC.md` §4.11. `SETCGFLAG`,
//! `ARFLAGSET` and `SETBGMFLAG` write the flag containers owned by
//! [`State`]; `INIT` deliberately leaves those containers untouched, because
//! the flags describe persistent progress rather than one script run.

use crate::error::LucaError;
use crate::script::OwnedInstruction;
use crate::script::opcode::Sem;
use crate::script::profile::ScriptProfile;
use crate::vm::state::{State, fixed_body, fixed_words};

/// A control marker recorded by one of the lifecycle opcodes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlEvent {
    /// `INIT` with its two recorded bytes; meaning is not established yet.
    Init { first: u8, second: u8 },
    /// `STOP` with its recorded word; meaning is not established yet.
    Stop { value: u16 },
    SkipScopeBegin,
    SkipScopeEnd,
}

/// Result of looking at one instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decoded {
    /// The instruction updated the flag containers.
    Applied,
    /// The instruction is a lifecycle marker to publish to the host.
    Control(ControlEvent),
    /// A known record whose operand form is outside the recording; the caller
    /// counts it and advances by the record's own length.
    Unrecorded(&'static str),
    /// Not one of the opcodes handled here.
    NotHandled,
}

/// Apply one flag or lifecycle instruction with the default profile.
pub fn apply(instruction: &OwnedInstruction, state: &mut State) -> Result<Decoded, LucaError> {
    apply_with(instruction, state, &ScriptProfile::default())
}

/// Apply one flag or lifecycle instruction under the active engine profile.
pub fn apply_with(
    instruction: &OwnedInstruction,
    state: &mut State,
    profile: &ScriptProfile,
) -> Result<Decoded, LucaError> {
    let Some(semantic) = profile.semantic(instruction.opcode) else {
        return Ok(Decoded::NotHandled);
    };
    if !matches!(
        semantic,
        Sem::Arflagset
            | Sem::Init
            | Sem::Stop
            | Sem::SkipScopeBegin
            | Sem::SkipScopeEnd
            | Sem::Setcgflag
            | Sem::Setbgmflag
    ) {
        return Ok(Decoded::NotHandled);
    }
    if fixed_words(instruction.flag).is_none() {
        return Ok(Decoded::Unrecorded("flag above the recorded range"));
    }
    let body = fixed_body(instruction)?;
    match semantic {
        Sem::Arflagset => apply_arflagset(body, state),
        Sem::Init => match body {
            [first, second] => Ok(Decoded::Control(ControlEvent::Init {
                first: *first,
                second: *second,
            })),
            _ => Ok(Decoded::Unrecorded("INIT operand length is not recorded")),
        },
        Sem::Stop => match body {
            [low, high] => Ok(Decoded::Control(ControlEvent::Stop {
                value: u16::from_le_bytes([*low, *high]),
            })),
            _ => Ok(Decoded::Unrecorded("STOP operand length is not recorded")),
        },
        Sem::SkipScopeBegin => marker(body, ControlEvent::SkipScopeBegin),
        Sem::SkipScopeEnd => marker(body, ControlEvent::SkipScopeEnd),
        Sem::Setcgflag => {
            let (id, recorded) = match body {
                [low, high] => (u16::from_le_bytes([*low, *high]), true),
                [low, high, 0] => (u16::from_le_bytes([*low, *high]), true),
                _ => (0, false),
            };
            if !recorded {
                return Ok(Decoded::Unrecorded(
                    "SETCGFLAG operand form is not recorded",
                ));
            }
            if body.len() == 3 && !profile.is_second_recorded_variant() {
                state.clear_cg_flag(id);
            } else {
                state.set_cg_flag(id);
            }
            Ok(Decoded::Applied)
        }
        Sem::Setbgmflag => {
            let (id, recorded) = match body {
                [a, b, c, d] => (u32::from_le_bytes([*a, *b, *c, *d]), true),
                [a, b, c, d, 0] => (u32::from_le_bytes([*a, *b, *c, *d]), true),
                _ => (0, false),
            };
            if !recorded {
                return Ok(Decoded::Unrecorded(
                    "SETBGMFLAG operand form is not recorded",
                ));
            }
            if body.len() == 5 && !profile.is_second_recorded_variant() {
                state.clear_bgm_flag(id);
            } else {
                state.set_bgm_flag(id);
            }
            Ok(Decoded::Applied)
        }
        _ => unreachable!("the match above accepts only flag and lifecycle semantics"),
    }
}

fn apply_arflagset(body: &[u8], state: &mut State) -> Result<Decoded, LucaError> {
    let (words, remainder) = body.as_chunks::<2>();
    if !remainder.is_empty() || !matches!(words.len(), 2 | 5) {
        return Ok(Decoded::Unrecorded(
            "ARFLAGSET operand length is not recorded",
        ));
    }
    let id = u16::from_le_bytes(words[0]);
    if let [[0,0], [enabled @ 0..=1,0]] = words {
        state.read_override = Some(*enabled!=0);
    }
    let values = words[1..]
        .iter()
        .map(|word| u16::from_le_bytes(*word))
        .collect();
    state.set_ar_flag(id, values);
    Ok(Decoded::Applied)
}

fn marker(body: &[u8], event: ControlEvent) -> Result<Decoded, LucaError> {
    if body.is_empty() {
        Ok(Decoded::Control(event))
    } else {
        Ok(Decoded::Unrecorded(
            "scope marker carries bytes after the fixed words",
        ))
    }
}
