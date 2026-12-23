//! `MOVIE` instruction operands.
//!
//! The recorded layout (`tasks/LUCA-SPEC.md` §4.20) is the `flag`-dependent
//! fixed words followed by a name expression. The reference work carries two
//! tails after the name: a four-byte form whose last word is the image surface
//! the frames belong to (65000/65001, the sentinel values also used by
//! `IMAGELOAD`), and a single-byte form with no surface word. The tail is kept
//! verbatim because its remaining bytes are not established yet.

use crate::error::LucaError;
use crate::script::OwnedInstruction;
use crate::script::opcode::Sem;
use crate::script::profile::ScriptProfile;
use crate::vm::state::{decode_utf16, fixed_body, fixed_words, split_expression, split_text};

/// One decoded `MOVIE` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MovieCommand {
    /// Movie name carried by the expression field, e.g. a loose `movie/` stem.
    pub name: String,
    /// Image surface word from the recorded four-byte tail.
    pub image: Option<u16>,
    /// Bytes after the name expression, kept verbatim.
    pub tail: Vec<u8>,
}

/// Result of looking at one instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decoded {
    /// A `MOVIE` record with a recorded operand shape.
    Command(MovieCommand),
    /// A known record whose operand form is outside the recording; the caller
    /// counts it and advances by the record's own length.
    Unrecorded(&'static str),
    /// Not the `MOVIE` opcode.
    NotHandled,
}

/// Decode one `MOVIE` instruction with the default profile.
pub fn decode(instruction: &OwnedInstruction) -> Result<Decoded, LucaError> {
    decode_with(instruction, &ScriptProfile::default())
}

/// Decode one `MOVIE` instruction under the active engine profile.
pub fn decode_with(
    instruction: &OwnedInstruction,
    profile: &ScriptProfile,
) -> Result<Decoded, LucaError> {
    if profile.semantic(instruction.opcode) != Some(Sem::Movie) {
        return Ok(Decoded::NotHandled);
    }
    if fixed_words(instruction.flag).is_none() {
        return Ok(Decoded::Unrecorded("flag above the recorded range"));
    }
    let body = fixed_body(instruction)?;
    if profile.is_second_recorded_variant() {
        let Some((fixed, rest)) = body.split_at_checked(18) else {
            return Ok(Decoded::Unrecorded(
                "MOVIE is shorter than its eighteen-byte fixed header",
            ));
        };
        let Some((name_bytes, rest)) = split_text(rest)? else {
            return Ok(Decoded::Unrecorded(
                "MOVIE name is not a length-prefixed UTF-16 field",
            ));
        };
        if !rest.is_empty() {
            return Ok(Decoded::Unrecorded(
                "MOVIE carries bytes after the name field",
            ));
        }
        let name = decode_utf16(name_bytes)?;
        return Ok(Decoded::Command(MovieCommand {
            name,
            image: None,
            tail: fixed.to_vec(),
        }));
    }
    let Some((name_bytes, tail)) = split_expression(body)? else {
        return Ok(Decoded::Unrecorded(
            "MOVIE name is not a negative-length UTF-8 field",
        ));
    };
    let name = std::str::from_utf8(name_bytes)
        .map(str::to_owned)
        .map_err(|error| LucaError::Invalid(format!("movie name is not UTF-8: {error}")))?;
    let image = match tail.len() {
        4 => Some(u16::from_le_bytes([tail[2], tail[3]])),
        1 => None,
        0 => None,
        _ => {
            return Ok(Decoded::Unrecorded(
                "MOVIE tail length is not the recorded 4, 1 or 0",
            ));
        }
    };
    Ok(Decoded::Command(MovieCommand {
        name,
        image,
        tail: tail.to_vec(),
    }))
}



