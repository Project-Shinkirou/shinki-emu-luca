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

/// Engine tick rate used by the recorded wait/audio durations.
pub const ENGINE_TICK_HZ: u64 = 60;
/// Mixer/sample rate of every recorded audio stream, in Hz.
pub const MIXER_SAMPLE_RATE_HZ: u64 = 48_000;
/// Number of addressable SE objects in the engine (`channel < 0x18`).
pub const SE_CHANNEL_SLOTS: u8 = 24;
/// Number of SE channels in the engine's batch-volume table.
pub const SE_VOLUME_CHANNELS: u8 = 16;
/// Number of VOICE streams polled by the engine.
pub const VOICE_STREAM_COUNT: usize = 4;
/// Multiplier applied to the VOICE duration operand (`0xea60`).
pub const VOICE_DURATION_MS_PER_TICK: u64 = 0xea60;

/// Convert a 60 Hz tick count to whole milliseconds using the engine's
/// integer `trunc(ticks*1000/60)` rule (`0x88888889`, `sar 5`).
pub fn ticks_to_millis(ticks: u64) -> u64 {
    ticks.saturating_mul(1_000) / ENGINE_TICK_HZ
}

/// Convert whole milliseconds to 48 kHz sample frames.
pub fn millis_to_frames(milliseconds: u64) -> u64 {
    milliseconds.saturating_mul(MIXER_SAMPLE_RATE_HZ / 1_000)
}

/// Convert engine ticks to 48 kHz frames through the recorded integer
/// millisecond truncation.
pub fn ticks_to_frames(ticks: u64) -> u64 {
    millis_to_frames(ticks_to_millis(ticks))
}

/// Convert a VOICE duration operand to milliseconds (engine `imul 0xea60`).
pub fn voice_duration_millis(operand: u16) -> u64 {
    u64::from(operand).saturating_mul(VOICE_DURATION_MS_PER_TICK)
}

/// Payload of a `BGM` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bgm {
    /// Leading `i32` operand (`op0`); `Some(0)` is the control branch.
    pub op0: Option<i32>,
    /// Track identifier; `None` when the record carries no operand at all or
    /// when the first operand is the `op0 == 0` control form.
    pub id: Option<u32>,
    /// Recorded trailing `u16`; observed values look like frame counts.
    pub duration: Option<u16>,
    /// Final byte of the 7-byte form; observed as 0 or 1.
    pub flag: Option<u8>,
    /// Uninterpreted trailing bytes of the longer recorded form; empty for
    /// the short forms.
    pub tail: Vec<u8>,
}

/// Structured BGM operands before conversion to the legacy [`Bgm`] shape.
///
/// The engine reads an `i32` first operand (`op0`) followed by an optional
/// `u16`/`i32` identifier. `op0 == 0` selects a control path rather than a
/// track word; negative values select the engine's negated lookup path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BgmOperands {
    /// First `i32` operand (`op0`); `None` when the body is empty.
    pub op0: Option<i32>,
    /// Track identifier for play records (`op0 > 0`); `None` for control,
    /// negative, and operand-less forms.
    pub id: Option<u32>,
    /// Trailing `u16` operand (control value / recorded duration candidate).
    pub duration: Option<u16>,
    /// Final byte of the 7-byte form.
    pub flag: Option<u8>,
    /// Uninterpreted trailing bytes of the 12-byte form.
    pub tail: Vec<u8>,
    /// `op0 == 0`: engine control path, not a track identifier.
    pub control: bool,
}

impl Bgm {
    /// Whether this record selects the `op0 == 0` control branch.
    pub fn is_control(&self) -> bool {
        self.op0 == Some(0)
    }
}

impl BgmOperands {
    /// Whether the first operand selects the control path (`op0 == 0`).
    pub fn is_control(&self) -> bool {
        self.control
    }

    /// Track identifier for play records, never zero for the control form.
    pub fn track_id(&self) -> Option<u32> {
        self.id
    }

    /// Magnitude of a negative `op0` lookup operand, if present.
    pub fn negative_lookup(&self) -> Option<u32> {
        self.op0
            .filter(|value| *value < 0)
            .map(i32::unsigned_abs)
    }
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

/// Signed interpretation of an `SE` channel operand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeChannel {
    /// Explicit channel in `0..24`.
    Fixed(u8),
    /// Negative/0xFF channel: engine auto-allocation path.
    Auto,
    /// Non-negative value outside the 24-slot engine range.
    Invalid(u8),
}

impl Se {
    /// Signed channel byte (`0xFF` decodes to `-1`).
    pub fn signed_channel(&self) -> Option<i8> {
        self.channel.map(|channel| channel as i8)
    }

    /// Classify the leading channel byte against the 24-slot engine range.
    pub fn channel_kind(&self) -> Option<SeChannel> {
        self.channel.map(decode_se_channel)
    }
}

/// Classify a raw SE channel byte: negative values (including `0xFF`) are the
/// auto-allocation path, `0..24` are explicit slots, and larger non-negative
/// values are out of range.
pub fn decode_se_channel(raw: u8) -> SeChannel {
    let signed = raw as i8;
    if signed < 0 {
        SeChannel::Auto
    } else if (signed as u8) < SE_CHANNEL_SLOTS {
        SeChannel::Fixed(signed as u8)
    } else {
        SeChannel::Invalid(raw)
    }
}

/// Bit representing an explicit SE channel in the VM auto-allocation mask.
pub fn se_channel_bit(channel: u8) -> Option<u32> {
    match decode_se_channel(channel) {
        SeChannel::Fixed(channel) => Some(1u32 << channel),
        SeChannel::Auto | SeChannel::Invalid(_) => None,
    }
}

/// First free explicit SE slot (0..24) for an auto-allocated channel.
pub fn allocate_se_channel(used_mask: u32) -> Option<u8> {
    (0..u32::from(SE_CHANNEL_SLOTS))
        .find(|channel| used_mask & (1u32 << channel) == 0)
        .map(|channel| channel as u8)
}

/// Operands of an `SE_STOP` record (`i16 chOrId`, `i16 id`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeStop {
    /// First `i16` operand: channel when `<1000`, otherwise a sound id, and
    /// negative values (engine default `-1`) select the wildcard scan.
    pub channel_or_id: Option<i16>,
    /// Second `i16` operand (engine default `0`).
    pub id: Option<i16>,
}

/// Decode `SE_STOP` operands: empty (both defaults), one word, or two words.
pub fn decode_se_stop(body: &[u8]) -> Result<SeStop, &'static str> {
    match body.len() {
        0 => Ok(SeStop {
            channel_or_id: None,
            id: None,
        }),
        2 => Ok(SeStop {
            channel_or_id: Some(word16(body, 0) as i16),
            id: None,
        }),
        4 => Ok(SeStop {
            channel_or_id: Some(word16(body, 0) as i16),
            id: Some(word16(body, 2) as i16),
        }),
        _ => Err("SE_STOP operand length is not 0, 2, or 4"),
    }
}

impl SeStop {
    /// First operand with the engine reader default (`-1`).
    pub fn channel_or_id_or_default(&self) -> i16 {
        self.channel_or_id.unwrap_or(-1)
    }

    /// Second operand with the engine reader default (`0`).
    pub fn id_or_default(&self) -> i16 {
        self.id.unwrap_or(0)
    }

    /// Whether the first operand addresses a fixed SE channel (`<1000`).
    pub fn stops_channel(&self) -> bool {
        (0..1000).contains(&self.channel_or_id_or_default())
    }
}

/// Structured `VOICE` operands. `op0 == 0` reads a `u16` duration operand;
/// a nonzero `op0` carries the remaining bytes verbatim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceOperand {
    /// Leading `u16` operand; `None` when absent (engine default 0).
    pub op0: Option<u16>,
    /// Duration operand present only for the `op0 == 0` branch when the body
    /// has four bytes.
    pub duration: Option<u16>,
    /// Uninterpreted bytes after `op0` for the nonzero branch.
    pub tail: Vec<u8>,
}

/// Decode the pure `VOICE` operand layout used by the engine handler.
pub fn decode_voice_operand(body: &[u8]) -> Result<VoiceOperand, &'static str> {
    match body.len() {
        0 => Ok(VoiceOperand {
            op0: None,
            duration: None,
            tail: Vec::new(),
        }),
        2 => Ok(VoiceOperand {
            op0: Some(word16(body, 0)),
            duration: None,
            tail: Vec::new(),
        }),
        4 => {
            let op0 = word16(body, 0);
            if op0 == 0 {
                Ok(VoiceOperand {
                    op0: Some(0),
                    duration: Some(word16(body, 2)),
                    tail: Vec::new(),
                })
            } else {
                Ok(VoiceOperand {
                    op0: Some(op0),
                    duration: None,
                    tail: body[2..].to_vec(),
                })
            }
        }
        _ if body.len() > 4 => {
            let op0 = word16(body, 0);
            if op0 == 0 {
                Err("VOICE op0 == 0 form carries bytes past the duration word")
            } else {
                Ok(VoiceOperand {
                    op0: Some(op0),
                    duration: None,
                    tail: body[2..].to_vec(),
                })
            }
        }
        _ => Err("VOICE operand length is not recorded"),
    }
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
    /// Second fade word when the recorded 8-byte form carries two of them.
    pub fade2: Option<u16>,
}

/// Channel scope selected by a `VOLUME` record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VolumeScope {
    /// Target byte 0: BGM.
    Bgm,
    /// Target byte 1 with explicit SE channel in `0..16`.
    SeSingle(u8),
    /// Target byte 1 with negative/0xFF channel: the 16 batch channels.
    SeAll,
    /// Unrecorded target or out-of-range channel.
    Invalid,
}

/// Resolve the channel scope of a `VOLUME` record.
pub fn decode_volume_scope(target: u8, channel: u8) -> VolumeScope {
    match target {
        0 => VolumeScope::Bgm,
        1 => match decode_se_channel(channel) {
            SeChannel::Auto => VolumeScope::SeAll,
            SeChannel::Fixed(channel) if channel < SE_VOLUME_CHANNELS => {
                VolumeScope::SeSingle(channel)
            }
            SeChannel::Fixed(_) | SeChannel::Invalid(_) => VolumeScope::Invalid,
        },
        _ => VolumeScope::Invalid,
    }
}

/// One audio operation requested by the script.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioCommand {
    Bgm(Bgm),
    Se(Se),
    /// Plays the voice id carried by the most recent `MESSAGE` (§4.10.1).
    Voice {
        voice_id: u16,
        /// Leading operand word; kept for both recorded forms.
        operand: Option<u16>,
        /// `op0 == 0` duration operand in engine ticks.
        duration: Option<u16>,
        /// `duration * 0xea60` milliseconds (recorded multiplier).
        duration_millis: Option<u64>,
        /// Raw bytes after `op0` for nonzero-`op0` forms whose layout is open.
        tail: Vec<u8>,
    },
    VoiceStop,
    Volume(Volume),
    /// Legacy wildcard/default `SE_STOP`.
    SeStop,
    /// Decoded `SE_STOP` channel/id operands.
    SeStopAt(SeStop),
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
        Sem::Voice => match decode_voice_operand(body) {
            Ok(operand) => Ok(Decoded::Command(AudioCommand::Voice {
                voice_id: last_voice_id,
                operand: operand.op0,
                duration: operand.duration,
                duration_millis: operand.duration.map(voice_duration_millis),
                tail: operand.tail,
            })),
            Err(reason) => Ok(Decoded::Unrecorded(reason)),
        },
        Sem::VoiceStop => Ok(empty_command(body, AudioCommand::VoiceStop)),
        Sem::Bgm => Ok(decode_bgm(body)),
        Sem::BgmPush => Ok(empty_command(body, AudioCommand::BgmPush)),
        Sem::BgmPop => Ok(empty_command(body, AudioCommand::BgmPop)),
        Sem::BgmAsyncFadeStop => Ok(empty_command(body, AudioCommand::BgmAsyncFadeStop)),
        Sem::Se => Ok(decode_se(body)),
        Sem::SeStop => {
            if body.is_empty() {
                Ok(Decoded::Command(AudioCommand::SeStop))
            } else {
                match decode_se_stop(body) {
                    Ok(stop) => Ok(Decoded::Command(AudioCommand::SeStopAt(stop))),
                    Err(reason) => Ok(Decoded::Unrecorded(reason)),
                }
            }
        }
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

/// Decode the structured `BGM` operands (`op0`, track id, control flag and
/// trailing fields) without the legacy [`Bgm`] projection.
pub fn decode_bgm_operands(body: &[u8]) -> Result<BgmOperands, &'static str> {
    let (op0, duration, flag, tail) = match body.len() {
        0 => {
            return Ok(BgmOperands {
                op0: None,
                id: None,
                duration: None,
                flag: None,
                tail: Vec::new(),
                control: false,
            });
        }
        4 => (word32_le(body, 0) as i32, None, None, Vec::new()),
        6 => (
            word32_le(body, 0) as i32,
            Some(word16(body, 4)),
            None,
            Vec::new(),
        ),
        7 => (
            word32_le(body, 0) as i32,
            Some(word16(body, 4)),
            Some(body[6]),
            Vec::new(),
        ),
        9 => (
            word32_le(body, 0) as i32,
            Some(word16(body, 4)),
            Some(body[6]),
            body[7..].to_vec(),
        ),
        12 => (
            word32_le(body, 0) as i32,
            None,
            None,
            body[4..].to_vec(),
        ),
        _ => return Err("BGM operand length is not recorded"),
    };
    let control = op0 == 0;
    let id = if op0 > 0 {
        Some(op0 as u32)
    } else {
        None
    };
    Ok(BgmOperands {
        op0: Some(op0),
        id,
        duration,
        flag,
        tail,
        control,
    })
}

fn decode_bgm(body: &[u8]) -> Decoded {
    match decode_bgm_operands(body) {
        Ok(operands) => Decoded::Command(AudioCommand::Bgm(Bgm {
            op0: operands.op0,
            id: operands.id,
            duration: operands.duration,
            flag: operands.flag,
            tail: operands.tail,
        })),
        Err(reason) => Decoded::Unrecorded(reason),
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
        3 => Decoded::Command(AudioCommand::Se(Se {
            channel: Some(body[0]),
            id: None,
            tail: body[1..].to_vec(),
        })),
        5..=19 => Decoded::Command(AudioCommand::Se(Se {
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
            fade2: None,
        })),
        [target, channel, low, high, dlow, dhigh] => Decoded::Command(AudioCommand::Volume(
            Volume {
                target: *target,
                channel: *channel,
                level: u16::from_le_bytes([*low, *high]),
                duration: Some(u16::from_le_bytes([*dlow, *dhigh])),
                fade2: None,
            },
        )),
        [target, channel, low, high, dlow, dhigh, f2low, f2high] => {
            Decoded::Command(AudioCommand::Volume(Volume {
                target: *target,
                channel: *channel,
                level: u16::from_le_bytes([*low, *high]),
                duration: Some(u16::from_le_bytes([*dlow, *dhigh])),
                fade2: Some(u16::from_le_bytes([*f2low, *f2high])),
            }))
        }
        _ => Decoded::Unrecorded("VOLUME operand length is not recorded"),
    }
}

fn word16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn word32_at(bytes: &[u8], at: usize) -> u32 {
    word32_le(bytes, at)
}

fn word32_le(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([
        bytes[at],
        bytes[at + 1],
        bytes[at + 2],
        bytes[at + 3],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_u16(body: &mut Vec<u8>, value: u16) {
        body.extend_from_slice(&value.to_le_bytes());
    }

    fn push_u32(body: &mut Vec<u8>, value: u32) {
        body.extend_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn se_decodes_short_and_full_recorded_forms() {
        for length in [0usize, 1, 3, 5, 9, 11, 19] {
            let mut body = vec![0u8; length];
            if length > 0 {
                body[0] = 2;
            }
            assert!(matches!(decode_se(&body), Decoded::Command(AudioCommand::Se(_))));
        }
        assert!(matches!(
            decode_se(&[0u8; 20]),
            Decoded::Unrecorded("SE operand length is not recorded")
        ));
    }

    #[test]
    fn volume_decodes_eight_byte_two_fade_form() {
        let body = [0u8, 3, 0x00, 0x3c, 0x0c, 0x00, 0x18, 0x00];
        match decode_volume(&body) {
            Decoded::Command(AudioCommand::Volume(volume)) => {
                assert_eq!(volume.target, 0);
                assert_eq!(volume.channel, 3);
                assert_eq!(volume.level, 0x3c00);
                assert_eq!(volume.duration, Some(12));
                assert_eq!(volume.fade2, Some(24));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn engine_tick_rate_helpers_match_recorded_truncation() {
        assert_eq!(ticks_to_millis(0), 0);
        assert_eq!(ticks_to_millis(1), 16);
        assert_eq!(ticks_to_millis(7), 116);
        assert_eq!(ticks_to_millis(60), 1_000);
        assert_eq!(ticks_to_millis(300), 5_000);
        assert_eq!(millis_to_frames(1_000), 48_000);
        assert_eq!(millis_to_frames(16), 768);
        assert_eq!(ticks_to_frames(60), 48_000);
        assert_eq!(ticks_to_frames(1), 768);
        assert_eq!(ticks_to_frames(7), 5_568);
        assert_eq!(voice_duration_millis(0), 0);
        assert_eq!(voice_duration_millis(2), 120_000);
    }

    #[test]
    fn bgm_separates_op0_id_and_control_records() {
        let mut body = Vec::new();
        push_u32(&mut body, 100_001);
        let operands = decode_bgm_operands(&body).unwrap();
        assert_eq!(operands.op0, Some(100_001));
        assert_eq!(operands.id, Some(100_001));
        assert_eq!(operands.track_id(), Some(100_001));
        assert!(!operands.is_control());
        assert!(matches!(
            decode_bgm(&body),
            Decoded::Command(AudioCommand::Bgm(bgm))
                if bgm.op0 == Some(100_001)
                    && bgm.id == Some(100_001)
                    && bgm.duration.is_none()
                    && bgm.flag.is_none()
                    && !bgm.is_control()
        ));

        // Seven-byte control form (op0 == 0): never projected as track id 0.
        let mut control = Vec::new();
        push_u32(&mut control, 0);
        push_u16(&mut control, 60);
        control.push(1);
        let operands = decode_bgm_operands(&control).unwrap();
        assert_eq!(operands.op0, Some(0));
        assert_eq!(operands.id, None);
        assert_eq!(operands.track_id(), None);
        assert_eq!(operands.duration, Some(60));
        assert_eq!(operands.flag, Some(1));
        assert!(operands.is_control());
        assert!(matches!(
            decode_bgm(&control),
            Decoded::Command(AudioCommand::Bgm(bgm))
                if bgm.op0 == Some(0)
                    && bgm.is_control()
                    && bgm.id.is_none()
                    && bgm.duration == Some(60)
                    && bgm.flag == Some(1)
        ));

        // Seven-byte play form with a nonzero track id stays a play record.
        let mut play7 = Vec::new();
        push_u32(&mut play7, 100_076);
        push_u16(&mut play7, 30);
        play7.push(0);
        let operands = decode_bgm_operands(&play7).unwrap();
        assert_eq!(operands.op0, Some(100_076));
        assert_eq!(operands.id, Some(100_076));
        assert!(!operands.is_control());

        // Six-byte form: op0 plus trailing u16.
        let mut six = Vec::new();
        push_u32(&mut six, 100_002);
        push_u16(&mut six, 12);
        let operands = decode_bgm_operands(&six).unwrap();
        assert_eq!(operands.id, Some(100_002));
        assert_eq!(operands.duration, Some(12));

        // Twelve-byte form keeps the eight trailing bytes verbatim.
        let mut twelve = Vec::new();
        push_u32(&mut twelve, 100_050);
        twelve.extend_from_slice(&[0, 0, 0, 0x38, 0x40, 1, 2, 3]);
        let operands = decode_bgm_operands(&twelve).unwrap();
        assert_eq!(operands.id, Some(100_050));
        assert_eq!(operands.tail, vec![0, 0, 0, 0x38, 0x40, 1, 2, 3]);

        // Negative op0 is the engine lookup path, not a track word.
        let negative = (-123i32).to_le_bytes();
        let operands = decode_bgm_operands(&negative).unwrap();
        assert_eq!(operands.op0, Some(-123));
        assert_eq!(operands.id, None);
        assert!(!operands.is_control());
        assert_eq!(operands.negative_lookup(), Some(123));

        assert!(matches!(
            decode_bgm(&[0u8; 5]),
            Decoded::Unrecorded("BGM operand length is not recorded")
        ));
    }

    #[test]
    fn se_channel_signed_auto_and_bounds() {
        assert_eq!(decode_se_channel(0x00), SeChannel::Fixed(0));
        assert_eq!(decode_se_channel(23), SeChannel::Fixed(23));
        assert_eq!(decode_se_channel(24), SeChannel::Invalid(24));
        assert_eq!(decode_se_channel(127), SeChannel::Invalid(127));
        assert_eq!(decode_se_channel(0x80), SeChannel::Auto);
        assert_eq!(decode_se_channel(0xff), SeChannel::Auto);

        assert_eq!(allocate_se_channel(0), Some(0));
        assert_eq!(allocate_se_channel(0b111), Some(3));
        assert_eq!(allocate_se_channel((1u32 << 24) - 1), None);
        assert_eq!(se_channel_bit(23), Some(1u32 << 23));
        assert_eq!(se_channel_bit(24), None);
        assert_eq!(se_channel_bit(0xff), None);

        assert!(matches!(
            decode_se(&[]),
            Decoded::Command(AudioCommand::Se(se))
                if se.channel.is_none() && se.id.is_none() && se.tail.is_empty()
        ));

        let one = [0xffu8];
        match decode_se(&one) {
            Decoded::Command(AudioCommand::Se(se)) => {
                assert_eq!(se.channel, Some(0xff));
                assert_eq!(se.signed_channel(), Some(-1));
                assert_eq!(se.channel_kind(), Some(SeChannel::Auto));
            }
            other => panic!("unexpected {other:?}"),
        }

        let mut five = Vec::new();
        five.push(5);
        push_u32(&mut five, 200_001);
        match decode_se(&five) {
            Decoded::Command(AudioCommand::Se(se)) => {
                assert_eq!(se.channel, Some(5));
                assert_eq!(se.signed_channel(), Some(5));
                assert_eq!(se.channel_kind(), Some(SeChannel::Fixed(5)));
                assert_eq!(se.id, Some(200_001));
                assert!(se.tail.is_empty());
            }
            other => panic!("unexpected {other:?}"),
        }

        let mut eight = Vec::new();
        eight.push(0xff);
        push_u32(&mut eight, 0);
        push_u16(&mut eight, 6);
        eight.push(1);
        match decode_se(&eight) {
            Decoded::Command(AudioCommand::Se(se)) => {
                assert_eq!(se.channel_kind(), Some(SeChannel::Auto));
                assert_eq!(se.id, Some(0));
                assert_eq!(se.tail, vec![6, 0, 1]);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(
            decode_se(&[0u8, 0]),
            Decoded::Unrecorded("SE operand length is not recorded")
        ));
    }

    #[test]
    fn se_stop_decodes_ch_or_id_and_id_operands() {
        let empty = decode_se_stop(&[]).unwrap();
        assert_eq!(empty.channel_or_id, None);
        assert_eq!(empty.id, None);
        assert_eq!(empty.channel_or_id_or_default(), -1);
        assert_eq!(empty.id_or_default(), 0);
        assert!(!empty.stops_channel());

        let mut two = Vec::new();
        push_u16(&mut two, 0xffff);
        let wildcard = decode_se_stop(&two).unwrap();
        assert_eq!(wildcard.channel_or_id, Some(-1));
        assert_eq!(wildcard.id, None);
        assert!(!wildcard.stops_channel());

        let mut channel = Vec::new();
        push_u16(&mut channel, 7);
        let channel_only = decode_se_stop(&channel).unwrap();
        assert_eq!(channel_only.channel_or_id, Some(7));
        assert!(channel_only.stops_channel());

        let mut four = Vec::new();
        push_u16(&mut four, 1005);
        push_u16(&mut four, 42);
        let by_id = decode_se_stop(&four).unwrap();
        assert_eq!(by_id.channel_or_id, Some(1005));
        assert_eq!(by_id.id, Some(42));
        assert!(!by_id.stops_channel());

        assert_eq!(decode_se_stop(&[0]), Err("SE_STOP operand length is not 0, 2, or 4"));
        assert_eq!(
            decode_se_stop(&[0, 0, 0]),
            Err("SE_STOP operand length is not 0, 2, or 4")
        );
    }

    #[test]
    fn voice_operand_branches_and_duration_multiplier() {
        let empty = decode_voice_operand(&[]).unwrap();
        assert_eq!(empty.op0, None);
        assert_eq!(empty.duration, None);
        assert!(empty.tail.is_empty());

        let zero = [0u8, 0];
        let zero_form = decode_voice_operand(&zero).unwrap();
        assert_eq!(zero_form.op0, Some(0));
        assert_eq!(zero_form.duration, None);

        let mut four = Vec::new();
        push_u16(&mut four, 0);
        push_u16(&mut four, 2);
        let with_duration = decode_voice_operand(&four).unwrap();
        assert_eq!(with_duration.op0, Some(0));
        assert_eq!(with_duration.duration, Some(2));
        assert_eq!(voice_duration_millis(2), 120_000);

        let mut non_zero = Vec::new();
        push_u16(&mut non_zero, 5);
        push_u16(&mut non_zero, 0x1234);
        let custom = decode_voice_operand(&non_zero).unwrap();
        assert_eq!(custom.op0, Some(5));
        assert_eq!(custom.duration, None);
        assert_eq!(custom.tail, vec![0x34, 0x12]);

        let mut zero_extra = Vec::new();
        push_u16(&mut zero_extra, 0);
        push_u16(&mut zero_extra, 2);
        push_u16(&mut zero_extra, 9);
        assert!(decode_voice_operand(&zero_extra).is_err());
        assert!(decode_voice_operand(&[0]).is_err());
    }

    fn decode_audio_opcode(name: &str, body: Vec<u8>) -> Decoded {
        use crate::fixtures::{Instr, script};
        use crate::script::opcode::DEFAULT;
        let opcode = DEFAULT
            .iter()
            .find(|entry| entry.name == name)
            .expect("recorded opcode")
            .opcode;
        let bytes = script(&[Instr::new(opcode, 0, body)]);
        let decoded = crate::script::decode(&bytes).expect("fixture decodes");
        decode_with(
            &decoded.instructions()[0],
            1234,
            &ScriptProfile::default(),
        )
        .expect("audio decode")
    }

    #[test]
    fn decode_with_exposes_bgm_control_se_stop_and_voice_duration() {
        let mut bgm_control = Vec::new();
        push_u32(&mut bgm_control, 0);
        push_u16(&mut bgm_control, 60);
        bgm_control.push(1);
        assert!(matches!(
            decode_audio_opcode("BGM", bgm_control),
            Decoded::Command(AudioCommand::Bgm(bgm))
                if bgm.op0 == Some(0) && bgm.is_control() && bgm.duration == Some(60)
        ));

        let mut se_stop = Vec::new();
        push_u16(&mut se_stop, 7);
        push_u16(&mut se_stop, 0);
        assert!(matches!(
            decode_audio_opcode("SE_STOP", se_stop),
            Decoded::Command(AudioCommand::SeStopAt(stop))
                if stop.channel_or_id == Some(7) && stop.stops_channel()
        ));

        let mut voice = Vec::new();
        push_u16(&mut voice, 0);
        push_u16(&mut voice, 3);
        assert!(matches!(
            decode_audio_opcode("VOICE", voice),
            Decoded::Command(AudioCommand::Voice {
                voice_id: 1234,
                operand: Some(0),
                duration: Some(3),
                duration_millis: Some(180_000),
                tail,
            }) if tail.is_empty()
        ));
    }

    #[test]
    fn volume_scope_handles_bgm_se_single_all_and_invalid() {
        assert_eq!(decode_volume_scope(0, 7), VolumeScope::Bgm);
        assert_eq!(decode_volume_scope(1, 0), VolumeScope::SeSingle(0));
        assert_eq!(decode_volume_scope(1, 15), VolumeScope::SeSingle(15));
        assert_eq!(decode_volume_scope(1, 16), VolumeScope::Invalid);
        assert_eq!(decode_volume_scope(1, 23), VolumeScope::Invalid);
        assert_eq!(decode_volume_scope(1, 0xff), VolumeScope::SeAll);
        assert_eq!(decode_volume_scope(1, 0x80), VolumeScope::SeAll);
        assert_eq!(decode_volume_scope(2, 0), VolumeScope::Invalid);

        let mut body = vec![1, 5];
        push_u16(&mut body, 0x3c00);
        match decode_volume(&body) {
            Decoded::Command(AudioCommand::Volume(volume)) => {
                assert_eq!(volume.target, 1);
                assert_eq!(volume.channel, 5);
                assert_eq!(volume.level, 0x3c00);
                assert_eq!(volume.duration, None);
                assert_eq!(decode_volume_scope(volume.target, volume.channel), VolumeScope::SeSingle(5));
            }
            other => panic!("unexpected {other:?}"),
        }

        push_u16(&mut body, 12);
        match decode_volume(&body) {
            Decoded::Command(AudioCommand::Volume(volume)) => {
                assert_eq!(volume.duration, Some(12));
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(
            decode_volume(&[1, 2, 3, 4, 5]),
            Decoded::Unrecorded(_)
        ));
    }
}
