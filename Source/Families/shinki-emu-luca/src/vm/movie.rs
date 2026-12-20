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
use crate::vm::state::{fixed_body, fixed_words, split_expression};

/// Recorded default opcode number used by the fixture tests.
#[cfg(test)]
const MOVIE: u8 = 119;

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
        _ => {
            return Ok(Decoded::Unrecorded(
                "MOVIE tail length is not the recorded 4 or 1",
            ));
        }
    };
    Ok(Decoded::Command(MovieCommand {
        name,
        image,
        tail: tail.to_vec(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{Instr, script as encode_script};
    use crate::script;

    fn instruction(params: Vec<u8>, flag: u8) -> OwnedInstruction {
        let bytes = encode_script(&[Instr::new(MOVIE, flag, params)]);
        let script = script::decode(&bytes).expect("fixture script decodes");
        script.instructions()[0].clone()
    }

    fn body(name: &str, tail: &[u8]) -> Vec<u8> {
        let mut params = vec![0u8; 4];
        let length = i16::try_from(name.len()).expect("fixture name fits");
        params.extend_from_slice(&(-length).to_le_bytes());
        params.extend_from_slice(name.as_bytes());
        params.push(0);
        params.extend_from_slice(tail);
        params
    }

    #[test]
    fn movie_name_and_surface_are_extracted() {
        let params = body("clip_00", &[0x00, 0x03, 0xe8, 0xfd]);
        let decoded = decode(&instruction(params, 3)).expect("decode succeeds");
        let Decoded::Command(command) = decoded else {
            panic!("expected a command, got {decoded:?}");
        };
        assert_eq!(command.name, "clip_00");
        assert_eq!(command.image, Some(0xfde8));
        assert_eq!(command.tail, vec![0x00, 0x03, 0xe8, 0xfd]);
    }

    #[test]
    fn single_byte_tail_has_no_surface() {
        let params = body("clip_01", &[0x01]);
        let decoded = decode(&instruction(params, 3)).expect("decode succeeds");
        let Decoded::Command(command) = decoded else {
            panic!("expected a command, got {decoded:?}");
        };
        assert_eq!(command.name, "clip_01");
        assert_eq!(command.image, None);
        assert_eq!(command.tail, vec![0x01]);
    }

    #[test]
    fn unknown_tail_length_is_unrecorded() {
        let params = body("clip_02", &[0x00, 0x01, 0x02]);
        assert!(matches!(
            decode(&instruction(params, 3)).expect("decode succeeds"),
            Decoded::Unrecorded(_)
        ));
    }
}
