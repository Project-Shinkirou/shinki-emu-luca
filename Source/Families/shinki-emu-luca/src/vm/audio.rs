//! Audio instruction operands mapped to playback commands.
//!
//! The VM does not decode or mix audio; it records what the script asked for so
//! the session layer can drive playback. The recorded shapes follow
//! `tasks/LUCA-SPEC.md` §4.10. Fields whose role is not established stay raw
//! (the `SE` tail, the `VOLUME` level bits and the `u16` durations).

use crate::error::LucaError;
use crate::script::OwnedInstruction;
use crate::script::opcode::Sem;
use crate::script::profile::ScriptProfile;
use crate::vm::state::{fixed_body, fixed_words};

/// Payload of a `BGM` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bgm {
    /// Track identifier; `None` when the record carries no operand at all.
    pub id: Option<u32>,
    /// Recorded trailing `u16`; observed values look like frame counts.
    pub duration: Option<u16>,
    /// Final byte of the 7-byte form; observed as 0 or 1.
    pub flag: Option<u8>,
    /// Uninterpreted trailing bytes of the longer recorded form; empty for
    /// the short forms.
    pub tail: Vec<u8>,
}

/// Payload of an `SE` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Se {
    /// Leading byte; observed 0..15 or 0xFF in the id-less form.
    pub channel: Option<u8>,
    /// Sound identifier when the record carries one.
    pub id: Option<u32>,
    /// Remaining bytes after the channel and id, kept verbatim.
    pub tail: Vec<u8>,
}

/// Payload of a `VOLUME` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Volume {
    /// Leading byte; observed as 0 or 1.
    pub target: u8,
    /// Second byte; observed 0..15.
    pub channel: u8,
    /// Raw little-endian level word; observed bits match IEEE-754 half floats.
    pub level: u16,
    /// Optional trailing `u16`, observed 6..480.
    pub duration: Option<u16>,
}

/// One audio operation requested by the script.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioCommand {
    Bgm(Bgm),
    Se(Se),
    /// Plays the voice id carried by the most recent `MESSAGE` (§4.10.1).
    Voice {
        voice_id: u16,
        /// Reserved operand carried by the two-byte form, kept verbatim.
        operand: Option<u16>,
    },
    VoiceStop,
    Volume(Volume),
    SeStop,
    BgmPush,
    BgmPop,
    BgmAsyncFadeStop,
}

/// Result of looking at one instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decoded {
    /// A recorded audio record mapped to a command.
    Command(AudioCommand),
    /// A known record whose operand form is outside the recording; the caller
    /// counts it and advances by the record's own length.
    Unrecorded(&'static str),
    /// Not one of the opcodes handled here.
    NotHandled,
}

/// Decode one audio instruction with the default profile.
///
/// `last_voice_id` is the voice id of the most recent `MESSAGE` record. The
/// `VOICE` opcode carries no operand of its own, so its command resolves to
/// that id.
pub fn decode(instruction: &OwnedInstruction, last_voice_id: u16) -> Result<Decoded, LucaError> {
    decode_with(instruction, last_voice_id, &ScriptProfile::default())
}

/// Decode one audio instruction under the active engine profile.
pub fn decode_with(
    instruction: &OwnedInstruction,
    last_voice_id: u16,
    profile: &ScriptProfile,
) -> Result<Decoded, LucaError> {
    let Some(semantic) = profile.semantic(instruction.opcode) else {
        return Ok(Decoded::NotHandled);
    };
    if !matches!(
        semantic,
        Sem::Voice
            | Sem::VoiceStop
            | Sem::Bgm
            | Sem::BgmPush
            | Sem::BgmPop
            | Sem::BgmAsyncFadeStop
            | Sem::Se
            | Sem::SeStop
            | Sem::Volume
    ) {
        return Ok(Decoded::NotHandled);
    }
    if fixed_words(instruction.flag).is_none() {
        return Ok(Decoded::Unrecorded("flag above the recorded range"));
    }
    let body = fixed_body(instruction)?;
    match semantic {
        Sem::Voice => match body {
            [] => Ok(Decoded::Command(AudioCommand::Voice {
                voice_id: last_voice_id,
                operand: None,
            })),
            [low, high] => Ok(Decoded::Command(AudioCommand::Voice {
                voice_id: last_voice_id,
                operand: Some(u16::from_le_bytes([*low, *high])),
            })),
            _ => Ok(Decoded::Unrecorded(
                "VOICE operand length is not the recorded empty or two-byte form",
            )),
        },
        Sem::VoiceStop => Ok(empty_command(body, AudioCommand::VoiceStop)),
        Sem::Bgm => Ok(decode_bgm(body)),
        Sem::BgmPush => Ok(empty_command(body, AudioCommand::BgmPush)),
        Sem::BgmPop => Ok(empty_command(body, AudioCommand::BgmPop)),
        Sem::BgmAsyncFadeStop => Ok(empty_command(body, AudioCommand::BgmAsyncFadeStop)),
        Sem::Se => Ok(decode_se(body)),
        Sem::SeStop => Ok(empty_command(body, AudioCommand::SeStop)),
        Sem::Volume => Ok(decode_volume(body)),
        _ => unreachable!("the match above accepts only audio semantics"),
    }
}

fn empty_command(body: &[u8], command: AudioCommand) -> Decoded {
    if body.is_empty() {
        Decoded::Command(command)
    } else {
        Decoded::Unrecorded("audio instruction carries bytes after the fixed words")
    }
}

fn decode_bgm(body: &[u8]) -> Decoded {
    let parsed = match body.len() {
        0 => Some((None, None, None, Vec::new())),
        4 => Some((Some(word32(body)), None, None, Vec::new())),
        6 => Some((
            Some(word32(body)),
            Some(word16(body, 4)),
            None,
            Vec::new(),
        )),
        7 => Some((
            Some(word32(body)),
            Some(word16(body, 4)),
            Some(body[6]),
            Vec::new(),
        )),
        12 => Some((Some(word32(body)), None, None, body[4..].to_vec())),
        _ => None,
    };
    match parsed {
        Some((id, duration, flag, tail)) => {
            Decoded::Command(AudioCommand::Bgm(Bgm { id, duration, flag, tail }))
        }
        None => Decoded::Unrecorded("BGM operand length is not recorded"),
    }
}

fn decode_se(body: &[u8]) -> Decoded {
    match body.len() {
        0 => Decoded::Command(AudioCommand::Se(Se {
            channel: None,
            id: None,
            tail: Vec::new(),
        })),
        1 => Decoded::Command(AudioCommand::Se(Se {
            channel: Some(body[0]),
            id: None,
            tail: Vec::new(),
        })),
        5 | 6 | 7 | 8 | 11 => Decoded::Command(AudioCommand::Se(Se {
            channel: Some(body[0]),
            id: Some(word32_at(body, 1)),
            tail: body[5..].to_vec(),
        })),
        _ => Decoded::Unrecorded("SE operand length is not recorded"),
    }
}

fn decode_volume(body: &[u8]) -> Decoded {
    match body {
        [target, channel, low, high] => Decoded::Command(AudioCommand::Volume(Volume {
            target: *target,
            channel: *channel,
            level: u16::from_le_bytes([*low, *high]),
            duration: None,
        })),
        [target, channel, low, high, dlow, dhigh] => Decoded::Command(AudioCommand::Volume(
            Volume {
                target: *target,
                channel: *channel,
                level: u16::from_le_bytes([*low, *high]),
                duration: Some(u16::from_le_bytes([*dlow, *dhigh])),
            },
        )),
        _ => Decoded::Unrecorded("VOLUME operand length is not recorded"),
    }
}

fn word16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn word32(bytes: &[u8]) -> u32 {
    word32_at(bytes, 0)
}

fn word32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([
        bytes[at],
        bytes[at + 1],
        bytes[at + 2],
        bytes[at + 3],
    ])
}
