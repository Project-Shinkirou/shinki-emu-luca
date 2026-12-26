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
use crate::script::opcode::Sem;
use crate::script::profile::{ScriptLayout, ScriptProfile};
use crate::vm::audio::AudioCommand;
use crate::vm::flag::ControlEvent;
use crate::vm::movie::MovieCommand;
use crate::vm::state::{TEXT_SLOTS, decode_utf16, fixed_body, fixed_words, split_expression, split_text};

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
    /// Second message body in the seven-field second-variant layout.
    pub secondary: Option<String>,
}

/// One decoded `SELECT` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Select {
    /// First result returned to the script. Selector indices and dialog
    /// button numbers have different origins.
    pub result_base: u16,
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
    /// Second trailing byte in the four-byte second-variant form.
    pub second_flag: Option<u8>,
}

/// One decoded `MESSAGE_AR_SET` record. The reference scripts contain no
/// samples; recorded even-length bodies keep their first optional word and any
/// trailing bytes verbatim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageArSet {
    /// Optional first operand; absent for an empty body.
    pub value: Option<u16>,
    /// Bytes after the first word, read without interpretation.
    pub extra: Vec<u8>,
}

/// One decoded `FADE_WINDOW` record. The reference scripts contain no
/// samples; even-length bodies carry an optional target word and an optional
/// duration word in 60 Hz ticks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FadeWindow {
    /// Optional visibility target: zero hides, non-zero shows.
    pub target: Option<u16>,
    /// Optional duration in host clock ticks.
    pub ticks: Option<u16>,
    /// Bytes after the two words, read without interpretation.
    pub extra: Vec<u8>,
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
    /// Second-variant task index when the record carries one.
    pub task: Option<u16>,
    /// Second-variant trailing signed word.
    pub tail: Option<i16>,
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
    MessageWait,
    MessageArSet(MessageArSet),
    FadeWindow(FadeWindow),
    Select(Select),
    CloseWindow(CloseWindow),
    LogBegin(LogBegin),
    LogBreak,
    LogPause,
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
    /// Stable package slot, or zero when no package resolver was supplied.
    pub script_slot: u32,
    /// A validated reference into the owner's declaration table.
    pub flag_tag: Option<u16>,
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

/// Decode one message-family instruction with the default profile.
///
/// `MESSAGE_WAIT` belongs to the wait family and is handled by the execution
/// loop before this function is consulted.
pub fn decode(instruction: &OwnedInstruction) -> Result<Decoded, LucaError> {
    decode_with(instruction, &ScriptProfile::default())
}

/// Decode one message-family instruction under the active engine profile.
///
/// The mnemonic comes from the profile's opcode table and the slot count from
/// its operand layout, so a single-slot engine record is parsed by the same
/// path as a multilingual one.
pub fn decode_with(
    instruction: &OwnedInstruction,
    profile: &ScriptProfile,
) -> Result<Decoded, LucaError> {
    let Some(semantic) = profile.semantic(instruction.opcode) else {
        return Ok(Decoded::NotHandled);
    };
    if !matches!(
        semantic,
        Sem::Message
            | Sem::MessageClear
            | Sem::MessageArSet
            | Sem::FadeWindow
            | Sem::Select
            | Sem::Dialog
            | Sem::CloseWindow
            | Sem::LogBegin
            | Sem::LogBreak
            | Sem::LogPause
            | Sem::LogEnd
    ) {
        return Ok(Decoded::NotHandled);
    }
    if fixed_words(instruction.flag).is_none() {
        return Ok(Decoded::Unrecorded("flag above the recorded range"));
    }
    let body = fixed_body(instruction)?;
    let layout = profile.layout();

    match semantic {
        Sem::Message => decode_message(body, layout, profile.is_second_recorded_variant()),
        Sem::MessageClear => {
            if !body.is_empty() {
                return Ok(Decoded::Unrecorded(
                    "MESSAGE_CLEAR carries bytes after the fixed words",
                ));
            }
            Ok(Decoded::Event(EventKind::Clear))
        }
        Sem::MessageArSet => decode_message_ar_set(body),
        Sem::FadeWindow => decode_fade_window(body, profile.is_second_recorded_variant()),
        Sem::Select => decode_select(body, layout),
        Sem::Dialog if !profile.is_second_recorded_variant() => decode_dialog(body),
        Sem::Dialog => Ok(Decoded::NotHandled),
        Sem::CloseWindow => Ok(decode_close_window(
            body,
            profile.is_second_recorded_variant(),
        )),
        Sem::LogBegin => decode_log_begin(body, layout, profile.is_second_recorded_variant()),
        Sem::LogBreak => {
            if !body.is_empty() {
                return Ok(Decoded::Unrecorded(
                    "LOG_BREAK layout is not recorded with an operand",
                ));
            }
            Ok(Decoded::Event(EventKind::LogBreak))
        }
        Sem::LogPause => {
            if !body.is_empty() {
                return Ok(Decoded::Unrecorded(
                    "LOG_PAUSE layout is not recorded with an operand",
                ));
            }
            Ok(Decoded::Event(EventKind::LogPause))
        }
        Sem::LogEnd => decode_log_end(body, layout, profile.is_second_recorded_variant()),
        _ => unreachable!("the match above accepts only message-family semantics"),
    }
}

fn decode_message(
    body: &[u8],
    layout: ScriptLayout,
    second_variant: bool,
) -> Result<Decoded, LucaError> {
    let (voice_id, rest) = take_u16(body, "MESSAGE voice id")?;
    if second_variant {
        let Some((first, rest)) = take_text16(rest)? else {
            return Ok(Decoded::Unrecorded(
                "MESSAGE first body is not a length-prefixed UTF-16 field",
            ));
        };
        let trailer = rest.to_vec();
        let (_, rest) = take_u16(rest, "MESSAGE header word")?;
        let (_, rest) = take_u16(rest, "MESSAGE header high word")?;
        let (_, rest) = take_u16(rest, "MESSAGE header low word")?;
        let (_, rest) = take_u16(rest, "MESSAGE selector word")?;
        let Some((second, rest)) = take_text16(rest)? else {
            return Ok(Decoded::Unrecorded(
                "MESSAGE second body is not a length-prefixed UTF-16 field",
            ));
        };
        let (_, rest) = take_u16(rest, "MESSAGE trailing word")?;
        if !rest.is_empty() {
            return Ok(Decoded::Unrecorded(
                "MESSAGE carries bytes after the trailing word",
            ));
        }
        return Ok(Decoded::Event(EventKind::Message(Message {
            voice_id,
            texts: [first, String::new(), String::new()],
            trailer,
            secondary: Some(second),
        })));
    }
    if layout.is_single() {
        let Some((jp, rest)) = take_text16(rest)? else {
            return Ok(Decoded::Unrecorded(
                "MESSAGE Japanese text is not a length-prefixed UTF-16 field",
            ));
        };
        return Ok(Decoded::Event(EventKind::Message(Message {
            voice_id,
            texts: [jp, String::new(), String::new()],
            trailer: rest.to_vec(),
            secondary: None,
        })));
    }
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
        secondary: None,
    })))
}

fn decode_dialog(body:&[u8]) -> Result<Decoded,LucaError> {
    let Some(([a,b,8,0],rest)) = body.split_at_checked(4) else {
        return Ok(Decoded::Unrecorded("DIALOG has no recognized button layout"));
    };
    let Some((text, [])) = take_text16(rest)? else {
        return Ok(Decoded::Unrecorded("DIALOG labels must occupy one UTF-16 field"));
    };
    let labels:Vec<_>=text.lines().collect();
    if labels.is_empty() || labels.iter().any(|v|v.is_empty()){
        return Ok(Decoded::Unrecorded("DIALOG contains an empty label"));
    }
    let choices=u16::try_from(labels.len()).map_err(|_|LucaError::Invalid("too many dialog choices".into()))?;
    Ok(Decoded::Event(EventKind::Select(Select{
        result_base: 1,
        variable:u16::from_le_bytes([*a,*b]),
        texts:[labels.join("$d"), String::new(), String::new()],
        choices,
    })))
}

fn decode_select(body: &[u8], layout: ScriptLayout) -> Result<Decoded, LucaError> {
    if let Some((header, mut rest)) = body.split_at_checked(8) {
        let variable = u16::from_le_bytes([header[0], header[1]]);
        let count = u16::from_le_bytes([header[6], header[7]]);
        // In the multilingual layout this word is a tag in group 1.
        // A counted form must fit at least one length word per choice.
        if count > 0 && usize::from(count) <= rest.len().saturating_sub(4) / 2 {
            let mut labels = Vec::with_capacity(usize::from(count));
            let mut valid = true;
            for _ in 0..count {
                match take_text16(rest) {
                    Ok(Some((label, tail))) => {
                        labels.push(label);
                        rest = tail;
                    }
                    _ => {
                        valid = false;
                        break;
                    }
                }
            }
            if valid && rest.len() == 4 {
                return Ok(Decoded::Event(EventKind::Select(Select {
                    result_base: 0,
                    variable,
                    texts: [labels.join("$d"), String::new(), String::new()],
                    choices: count,
                })));
            }
        }
    }
    let Some((header, mut rest)) = body.split_at_checked(8) else {
        return Err(LucaError::Invalid(
            "SELECT header needs four words".to_string(),
        ));
    };
    let variable = u16::from_le_bytes([header[0], header[1]]);
    let mut texts: [String; TEXT_SLOTS] = Default::default();
    let slots = usize::from(layout.text_slots);
    for text in texts.iter_mut().take(slots) {
        let Some((value, tail)) = take_text16(rest)? else {
            return Ok(Decoded::Unrecorded(
                "SELECT text slot is not a length-prefixed UTF-16 field",
            ));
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
        result_base: 0,
        variable,
        texts,
        choices,
    })))
}

fn decode_message_ar_set(body: &[u8]) -> Result<Decoded, LucaError> {
    if !body.is_empty() {
        return Ok(Decoded::Unrecorded(
            "MESSAGE_AR_SET carries bytes after the fixed words",
        ));
    }
    Ok(Decoded::Event(EventKind::MessageArSet(MessageArSet {
        value: None,
        extra: Vec::new(),
    })))
}

fn decode_fade_window(body: &[u8], second_variant: bool) -> Result<Decoded, LucaError> {
    if !body.len().is_multiple_of(2) {
        return Ok(Decoded::Unrecorded(
            "FADE_WINDOW operand length is not an even word count",
        ));
    }
    let value = |bytes: &[u8]| u16::from_le_bytes([bytes[0], bytes[1]]);
    if second_variant {
        if body.len() != 4 {
            return Ok(Decoded::Unrecorded(
                "FADE_WINDOW requires exactly two i16 operands",
            ));
        }
        return Ok(Decoded::Event(EventKind::FadeWindow(FadeWindow {
            target: Some(value(&body[..2])),
            ticks: Some(value(&body[2..4])),
            extra: Vec::new(),
        })));
    }
    match body.len() {
        0 => Ok(Decoded::Event(EventKind::FadeWindow(FadeWindow {
            target: None,
            ticks: None,
            extra: Vec::new(),
        }))),
        2 => Ok(Decoded::Event(EventKind::FadeWindow(FadeWindow {
            target: Some(value(body)),
            ticks: None,
            extra: Vec::new(),
        }))),
        _ => Ok(Decoded::Event(EventKind::FadeWindow(FadeWindow {
            target: Some(value(&body[..2])),
            ticks: Some(value(&body[2..4])),
            extra: body[4..].to_vec(),
        }))),
    }
}

fn decode_close_window(body: &[u8], second_variant: bool) -> Decoded {
    match body {
        [] => Decoded::Event(EventKind::CloseWindow(CloseWindow {
            value: None,
            flag: None,
            second_flag: None,
        })),
        [low, high] => Decoded::Event(EventKind::CloseWindow(CloseWindow {
            value: Some(u16::from_le_bytes([*low, *high])),
            flag: None,
            second_flag: None,
        })),
        [low, high, flag] => Decoded::Event(EventKind::CloseWindow(CloseWindow {
            value: Some(u16::from_le_bytes([*low, *high])),
            flag: Some(*flag),
            second_flag: None,
        })),
        [low, high, flag, second] if second_variant => {
            Decoded::Event(EventKind::CloseWindow(CloseWindow {
                value: Some(u16::from_le_bytes([*low, *high])),
                flag: Some(*flag),
                second_flag: Some(*second),
            }))
        }
        _ => Decoded::Unrecorded("CLOSE_WINDOW operand length is not recorded"),
    }
}

fn decode_log_begin(
    body: &[u8],
    layout: ScriptLayout,
    second_variant: bool,
) -> Result<Decoded, LucaError> {
    if second_variant {
        let Some((&header_byte, rest)) = body.split_first() else {
            return Ok(Decoded::Unrecorded("LOG_BEGIN header byte is missing"));
        };
        let (header_word, rest) = take_u16(rest, "LOG_BEGIN header word")?;
        let mut texts: [String; TEXT_SLOTS] = Default::default();
        let Some((value, rest)) = take_text16(rest)? else {
            return Ok(Decoded::Unrecorded(
                "LOG_BEGIN text slot is not a length-prefixed UTF-16 field",
            ));
        };
        if !rest.is_empty() {
            return Ok(Decoded::Unrecorded(
                "LOG_BEGIN carries bytes after the direct operands",
            ));
        }
        texts[0] = value;
        return Ok(Decoded::Event(EventKind::LogBegin(LogBegin {
            header_word,
            header_byte,
            texts,
            trailer: 0,
            task: None,
            tail: None,
        })));
    }
    let Some((&header_byte, rest)) = body.split_first() else {
        return Err(LucaError::Invalid(
            "LOG_BEGIN header byte is missing".to_string(),
        ));
    };
    let (header_word, mut rest) = take_u16(rest, "LOG_BEGIN header word")?;
    let mut texts: [String; TEXT_SLOTS] = Default::default();
    let slots = usize::from(layout.text_slots);
    let mut filled = 0usize;
    while filled < slots && !rest.is_empty() {
        match take_text16(rest) {
            Ok(Some((value, tail))) => {
                texts[filled] = value;
                filled += 1;
                rest = tail;
            }
            Ok(None) => break,
            Err(error) => return Err(error),
        }
    }
    let trailer = match rest {
        [] => 0,
        [trailer] => *trailer,
        _ => {
            return Ok(Decoded::Unrecorded(
                "LOG_BEGIN trailer is not the recorded single byte",
            ));
        }
    };
    Ok(Decoded::Event(EventKind::LogBegin(LogBegin {
        header_word,
        header_byte,
        texts,
        trailer,
        task: None,
        tail: None,
    })))
}

fn decode_log_end(
    body: &[u8],
    layout: ScriptLayout,
    second_variant: bool,
) -> Result<Decoded, LucaError> {
    let (code, arguments) = take_u16(body, "LOG_END code")?;
    let recorded = if second_variant {
        // T22 B: LOG_END reads four signed i16 operands (8 bytes total).
        arguments.len() == 6
    } else if layout.is_single() {
        matches!((code, arguments.len()), (0, 0) | (0, 2) | (1, 0))
    } else {
        matches!(
            (code, arguments.len()),
            (0, 0) | (0xffff, 0) | (1, 2) | (1, 6)
        )
    };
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



