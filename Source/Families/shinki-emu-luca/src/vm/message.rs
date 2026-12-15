//! Message, log and selection instruction operands.
//!
//! The layouts below follow `tasks/LUCA-SPEC.md` §4.9. A record's parameter
//! block starts with the `flag`-dependent fixed words (§4.7.1); what remains is
//! the body parsed here.
//!
//! `MESSAGE` carries a `u16` voice identifier followed by three text slots
//! (UTF-16 Japanese, UTF-8 expression English, UTF-16 Chinese) and an opaque
//! trailer whose purpose is not established yet. `SELECT` and `LOG_BEGIN` also
//! carry three UTF-16 slots. The event objects are owned so they can leave the
//! VM without borrowing its script buffers.

use crate::error::LucaError;
use crate::script::OwnedInstruction;
use crate::vm::audio::AudioCommand;
use crate::vm::flag::ControlEvent;
use crate::vm::movie::MovieCommand;
use crate::vm::state::{TEXT_SLOTS, decode_utf16, fixed_body, fixed_words, split_expression, split_text};

const MESSAGE: u8 = 36;
const MESSAGE_CLEAR: u8 = 37;
const SELECT: u8 = 40;
const CLOSE_WINDOW: u8 = 41;
const LOG_BEGIN: u8 = 43;
const LOG_BREAK: u8 = 44;
const LOG_END: u8 = 45;

/// One decoded `MESSAGE` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    /// Voice identifier; zero means the line has no voice.
    pub voice_id: u16,
    /// Japanese, English and Chinese text slots.
    pub texts: [String; TEXT_SLOTS],
    /// Bytes after the third text slot. Observed as one or five bytes in the
    /// reference scripts; kept verbatim because its meaning is still open.
    pub trailer: Vec<u8>,
}

/// One decoded `SELECT` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Select {
    /// Destination variable for the chosen index.
    pub variable: u16,
    /// Japanese, English and Chinese text slots; `$d` separates choices.
    pub texts: [String; TEXT_SLOTS],
    /// Number of `$d` separated choices, matching the trailer count.
    pub choices: u16,
}

/// One decoded `CLOSE_WINDOW` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloseWindow {
    /// Optional leading `u16`; absent when the body is empty.
    pub value: Option<u16>,
    /// Optional trailing byte, observed as `1` when present. Meaning is open.
    pub flag: Option<u8>,
}

/// One decoded `LOG_BEGIN` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogBegin {
    /// Leading `u16` whose meaning is not established yet.
    pub header_word: u16,
    /// Leading byte whose meaning is not established yet.
    pub header_byte: u8,
    /// Japanese, English and Chinese text slots.
    pub texts: [String; TEXT_SLOTS],
    /// Trailing byte, observed as `0x10` or `0x11`; meaning is open.
    pub trailer: u8,
}

/// One decoded `LOG_END` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEnd {
    /// Leading `u16`: `0` or `0xFFFF` with no arguments, or `1` with an
    /// uninterpreted argument block.
    pub code: u16,
    /// Argument bytes following `code`; layout is not mapped yet.
    pub arguments: Vec<u8>,
}

/// What a message, selection, log or audio record did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventKind {
    Message(Message),
    Clear,
    Select(Select),
    CloseWindow(CloseWindow),
    LogBegin(LogBegin),
    LogBreak,
    LogEnd(LogEnd),
    Audio(AudioCommand),
    Control(ControlEvent),
    Movie(MovieCommand),
}

/// A message-family instruction that executed, with its script identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    /// Identity of the script the instruction belongs to.
    pub script: u32,
    /// Byte offset of the record inside the script entry.
    pub pos: usize,
    pub kind: EventKind,
}

/// Result of looking at one instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decoded {
    /// A recorded message-family record.
    Event(EventKind),
    /// A known record whose operand form is outside the recording; the caller
    /// counts it and advances by the record's own length.
    Unrecorded(&'static str),
    /// Not one of the opcodes handled here.
    NotHandled,
}

/// Decode one message-family instruction.
///
/// `MESSAGE_WAIT` belongs to the wait family and is handled by the execution
/// loop before this function is consulted.
pub fn decode(instruction: &OwnedInstruction) -> Result<Decoded, LucaError> {
    let opcode = instruction.opcode;
    if !matches!(
        opcode,
        MESSAGE | MESSAGE_CLEAR | SELECT | CLOSE_WINDOW | LOG_BEGIN | LOG_BREAK | LOG_END
    ) {
        return Ok(Decoded::NotHandled);
    }
    if fixed_words(instruction.flag).is_none() {
        return Ok(Decoded::Unrecorded("flag above the recorded range"));
    }
    let body = fixed_body(instruction)?;

    match opcode {
        MESSAGE => decode_message(body),
        MESSAGE_CLEAR => {
            if !body.is_empty() {
                return Ok(Decoded::Unrecorded(
                    "MESSAGE_CLEAR carries bytes after the fixed words",
                ));
            }
            Ok(Decoded::Event(EventKind::Clear))
        }
        SELECT => decode_select(body),
        CLOSE_WINDOW => Ok(decode_close_window(body)),
        LOG_BEGIN => decode_log_begin(body),
        LOG_BREAK => {
            if !body.is_empty() {
                return Ok(Decoded::Unrecorded(
                    "LOG_BREAK layout is not recorded with an operand",
                ));
            }
            Ok(Decoded::Event(EventKind::LogBreak))
        }
        LOG_END => decode_log_end(body),
        _ => unreachable!("the match above accepts only message-family opcodes"),
    }
}

fn decode_message(body: &[u8]) -> Result<Decoded, LucaError> {
    let (voice_id, rest) = take_u16(body, "MESSAGE voice id")?;
    let Some((jp, rest)) = take_text16(rest)? else {
        return Ok(Decoded::Unrecorded(
            "MESSAGE Japanese text is not a length-prefixed UTF-16 field",
        ));
    };
    let Some((en, rest)) = take_mixed_text(rest)? else {
        return Ok(Decoded::Unrecorded(
            "MESSAGE English text is not an empty slot or a negative-length UTF-8 field",
        ));
    };
    let Some((cn, rest)) = take_text16(rest)? else {
        return Ok(Decoded::Unrecorded(
            "MESSAGE Chinese text is not a length-prefixed UTF-16 field",
        ));
    };
    Ok(Decoded::Event(EventKind::Message(Message {
        voice_id,
        texts: [jp, en, cn],
        trailer: rest.to_vec(),
    })))
}

fn decode_select(body: &[u8]) -> Result<Decoded, LucaError> {
    let Some((header, mut rest)) = body.split_at_checked(8) else {
        return Err(LucaError::Invalid(
            "SELECT header needs four words".to_string(),
        ));
    };
    let variable = u16::from_le_bytes([header[0], header[1]]);
    let mut texts: [String; TEXT_SLOTS] = Default::default();
    for (slot, text) in texts.iter_mut().enumerate() {
        let Some((value, tail)) = take_text16(rest)? else {
            return Ok(Decoded::Unrecorded(match slot {
                0 => "SELECT Japanese text is not a length-prefixed UTF-16 field",
                1 => "SELECT English text is not a length-prefixed UTF-16 field",
                _ => "SELECT Chinese text is not a length-prefixed UTF-16 field",
            }));
        };
        *text = value;
        rest = tail;
    }
    let Some((trailer, extra)) = rest.split_at_checked(4) else {
        return Ok(Decoded::Unrecorded(
            "SELECT trailer is not the recorded four bytes",
        ));
    };
    if !extra.is_empty() {
        return Ok(Decoded::Unrecorded(
            "SELECT carries bytes past the recorded trailer",
        ));
    }
    let zero = u16::from_le_bytes([trailer[0], trailer[1]]);
    if zero != 0 {
        return Ok(Decoded::Unrecorded(
            "SELECT trailer does not start with the recorded zero word",
        ));
    }
    let choices = u16::from_le_bytes([trailer[2], trailer[3]]);
    Ok(Decoded::Event(EventKind::Select(Select {
        variable,
        texts,
        choices,
    })))
}

fn decode_close_window(body: &[u8]) -> Decoded {
    match body {
        [] => Decoded::Event(EventKind::CloseWindow(CloseWindow {
            value: None,
            flag: None,
        })),
        [low, high] => Decoded::Event(EventKind::CloseWindow(CloseWindow {
            value: Some(u16::from_le_bytes([*low, *high])),
            flag: None,
        })),
        [low, high, flag] => Decoded::Event(EventKind::CloseWindow(CloseWindow {
            value: Some(u16::from_le_bytes([*low, *high])),
            flag: Some(*flag),
        })),
        _ => Decoded::Unrecorded("CLOSE_WINDOW operand length is not recorded"),
    }
}

fn decode_log_begin(body: &[u8]) -> Result<Decoded, LucaError> {
    let (header_word, rest) = take_u16(body, "LOG_BEGIN header word")?;
    let Some((&header_byte, mut rest)) = rest.split_first() else {
        return Err(LucaError::Invalid(
            "LOG_BEGIN header byte is missing".to_string(),
        ));
    };
    let mut texts: [String; TEXT_SLOTS] = Default::default();
    for (slot, text) in texts.iter_mut().enumerate() {
        let Some((value, tail)) = take_text16(rest)? else {
            return Ok(Decoded::Unrecorded(match slot {
                0 => "LOG_BEGIN Japanese text is not a length-prefixed UTF-16 field",
                1 => "LOG_BEGIN English text is not a length-prefixed UTF-16 field",
                _ => "LOG_BEGIN Chinese text is not a length-prefixed UTF-16 field",
            }));
        };
        *text = value;
        rest = tail;
    }
    let [trailer] = rest else {
        return Ok(Decoded::Unrecorded(
            "LOG_BEGIN trailer is not the recorded single byte",
        ));
    };
    Ok(Decoded::Event(EventKind::LogBegin(LogBegin {
        header_word,
        header_byte,
        texts,
        trailer: *trailer,
    })))
}

fn decode_log_end(body: &[u8]) -> Result<Decoded, LucaError> {
    let (code, arguments) = take_u16(body, "LOG_END code")?;
    let recorded = matches!(
        (code, arguments.len()),
        (0, 0) | (0xffff, 0) | (1, 2) | (1, 6)
    );
    if !recorded {
        return Ok(Decoded::Unrecorded("LOG_END operand form is not recorded"));
    }
    Ok(Decoded::Event(EventKind::LogEnd(LogEnd {
        code,
        arguments: arguments.to_vec(),
    })))
}

fn take_u16<'a>(bytes: &'a [u8], what: &str) -> Result<(u16, &'a [u8]), LucaError> {
    let Some((head, tail)) = bytes.split_at_checked(2) else {
        return Err(LucaError::Invalid(format!("{what} is shorter than one word")));
    };
    Ok((u16::from_le_bytes([head[0], head[1]]), tail))
}

fn take_text16(bytes: &[u8]) -> Result<Option<(String, &[u8])>, LucaError> {
    let Some((raw, tail)) = split_text(bytes)? else {
        return Ok(None);
    };
    Ok(Some((decode_utf16(raw)?, tail)))
}

/// Read the language slot that may be an empty zero word or a negative-length
/// UTF-8 expression field, as `MESSAGE` uses for its English text.
fn take_mixed_text(bytes: &[u8]) -> Result<Option<(String, &[u8])>, LucaError> {
    let Some((head, tail)) = bytes.split_at_checked(2) else {
        return Err(LucaError::Invalid(
            "MESSAGE English slot is shorter than its length word".to_string(),
        ));
    };
    if head == [0, 0] {
        return Ok(Some((String::new(), tail)));
    }
    let Some((raw, tail)) = split_expression(bytes)? else {
        return Ok(None);
    };
    let text = std::str::from_utf8(raw).map_err(|error| {
        LucaError::Invalid(format!("MESSAGE English text is not UTF-8: {error}"))
    })?;
    Ok(Some((text.to_owned(), tail)))
}
