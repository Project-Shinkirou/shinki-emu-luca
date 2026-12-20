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
            | Sem::CloseWindow
            | Sem::LogBegin
            | Sem::LogBreak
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
        Sem::Message => decode_message(body, layout),
        Sem::MessageClear => {
            if !body.is_empty() {
                return Ok(Decoded::Unrecorded(
                    "MESSAGE_CLEAR carries bytes after the fixed words",
                ));
            }
            Ok(Decoded::Event(EventKind::Clear))
        }
        Sem::MessageArSet => decode_message_ar_set(body),
        Sem::FadeWindow => decode_fade_window(body),
        Sem::Select => decode_select(body, layout),
        Sem::CloseWindow => Ok(decode_close_window(body)),
        Sem::LogBegin => decode_log_begin(body, layout),
        Sem::LogBreak => {
            if !body.is_empty() {
                return Ok(Decoded::Unrecorded(
                    "LOG_BREAK layout is not recorded with an operand",
                ));
            }
            Ok(Decoded::Event(EventKind::LogBreak))
        }
        Sem::LogEnd => decode_log_end(body, layout),
        _ => unreachable!("the match above accepts only message-family semantics"),
    }
}

fn decode_message(body: &[u8], layout: ScriptLayout) -> Result<Decoded, LucaError> {
    let (voice_id, rest) = take_u16(body, "MESSAGE voice id")?;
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
    })))
}

fn decode_select(body: &[u8], layout: ScriptLayout) -> Result<Decoded, LucaError> {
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
        variable,
        texts,
        choices,
    })))
}

fn decode_message_ar_set(body: &[u8]) -> Result<Decoded, LucaError> {
    if !body.len().is_multiple_of(2) {
        return Ok(Decoded::Unrecorded(
            "MESSAGE_AR_SET operand length is not an even word count",
        ));
    }
    let Some((head, extra)) = body.split_at_checked(2) else {
        return Ok(Decoded::Event(EventKind::MessageArSet(MessageArSet {
            value: None,
            extra: Vec::new(),
        })));
    };
    Ok(Decoded::Event(EventKind::MessageArSet(MessageArSet {
        value: Some(u16::from_le_bytes([head[0], head[1]])),
        extra: extra.to_vec(),
    })))
}

fn decode_fade_window(body: &[u8]) -> Result<Decoded, LucaError> {
    if !body.len().is_multiple_of(2) {
        return Ok(Decoded::Unrecorded(
            "FADE_WINDOW operand length is not an even word count",
        ));
    }
    let value = |bytes: &[u8]| u16::from_le_bytes([bytes[0], bytes[1]]);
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

fn decode_log_begin(body: &[u8], layout: ScriptLayout) -> Result<Decoded, LucaError> {
    let (header_word, rest) = take_u16(body, "LOG_BEGIN header word")?;
    let Some((&header_byte, mut rest)) = rest.split_first() else {
        return Err(LucaError::Invalid(
            "LOG_BEGIN header byte is missing".to_string(),
        ));
    };
    let mut texts: [String; TEXT_SLOTS] = Default::default();
    let slots = usize::from(layout.text_slots);
    for text in texts.iter_mut().take(slots) {
        let Some((value, tail)) = take_text16(rest)? else {
            return Ok(Decoded::Unrecorded(
                "LOG_BEGIN text slot is not a length-prefixed UTF-16 field",
            ));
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

fn decode_log_end(body: &[u8], layout: ScriptLayout) -> Result<Decoded, LucaError> {
    let (code, arguments) = take_u16(body, "LOG_END code")?;
    let recorded = if layout.is_single() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{Instr, script as encode_script};

    fn push_text16(out: &mut Vec<u8>, text: &str) {
        let units: Vec<u16> = text.encode_utf16().collect();
        out.extend_from_slice(&u16::try_from(units.len()).expect("short").to_le_bytes());
        for unit in units {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        if !text.is_empty() {
            out.extend_from_slice(&0u16.to_le_bytes());
        }
    }

    fn instruction(opcode: u8, flag: u8, body: &[u8]) -> OwnedInstruction {
        let mut params = vec![0u8; usize::from(flag) * 2];
        params.extend_from_slice(body);
        let raw = encode_script(&[Instr::new(opcode, flag, params)]);
        let decoded = crate::script::decode(&raw).expect("fixture decodes");
        decoded.instructions()[0].clone()
    }

    /// The multilingual and single-slot layouts must both decode their own
    /// recorded message family and keep the single-slot tail verbatim.
    #[test]
    fn text_slot_layout_comes_from_the_profile() {
        let mut multi_body = 7u16.to_le_bytes().to_vec();
        push_text16(&mut multi_body, "あいう");
        push_text16(&mut multi_body, "");
        push_text16(&mut multi_body, "甲乙");
        multi_body.push(0x0b);
        let mut params = vec![0u8; 4];
        params.extend_from_slice(&multi_body);
        let raw = encode_script(&[Instr::new(36, 3, params)]);
        let decoded = crate::script::decode(&raw).expect("fixture decodes");
        let multi = decoded.instructions()[0].clone();
        let multi_profile = ScriptProfile::default();
        let Decoded::Event(EventKind::Message(message)) =
            decode_with(&multi, &multi_profile).expect("multilingual decodes")
        else {
            panic!("multilingual MESSAGE must decode");
        };
        assert_eq!(message.texts, ["あいう".to_string(), String::new(), "甲乙".to_string()]);

        let mut single_body = 7u16.to_le_bytes().to_vec();
        push_text16(&mut single_body, "あ");
        single_body.extend_from_slice(&[0x0b, 0x0a, 0, 0, 0]);
        let mut params = vec![0u8; 4];
        params.extend_from_slice(&single_body);
        let raw = encode_script(&[Instr::new(36, 3, params)]);
        let decoded = crate::script::decode(&raw).expect("fixture decodes");
        let single = decoded.instructions()[0].clone();
        let single_profile =
            ScriptProfile::new(crate::script::opcode::Table::default(), ScriptLayout::SINGLE);
        let Decoded::Event(EventKind::Message(message)) =
            decode_with(&single, &single_profile).expect("single slot decodes")
        else {
            panic!("single-slot MESSAGE must decode");
        };
        assert_eq!(message.texts[0], "あ");
        assert_eq!(message.trailer, [0x0b, 0x0a, 0, 0, 0]);
        assert!(matches!(
            decode_with(&single, &multi_profile).expect("multilingual lookup"),
            Decoded::Unrecorded(_)
        ));

        // LOG_END forms are tied to the same layout variant.
        let log_end = instruction(45, 0, &[1, 0]);
        assert!(matches!(
            decode_with(&log_end, &single_profile).expect("single LOG_END"),
            Decoded::Event(EventKind::LogEnd(_))
        ));
        assert!(matches!(
            decode_with(&log_end, &multi_profile).expect("multi LOG_END"),
            Decoded::Unrecorded(_)
        ));
    }

    #[test]
    fn ar_set_and_fade_window_bodies_keep_optional_words_and_report_odd_forms() {
        let profile = ScriptProfile::default();
        let decode_body = |opcode: u8, body: &[u8]| {
            let instr = instruction(opcode, 0, body);
            decode_with(&instr, &profile).expect("lookup")
        };
        assert_eq!(
            decode_body(39, &[]),
            Decoded::Event(EventKind::MessageArSet(MessageArSet {
                value: None,
                extra: Vec::new(),
            }))
        );
        assert_eq!(
            decode_body(39, &[2, 0, 9, 0]),
            Decoded::Event(EventKind::MessageArSet(MessageArSet {
                value: Some(2),
                extra: vec![9, 0],
            }))
        );
        assert!(matches!(
            decode_body(39, &[1]),
            Decoded::Unrecorded("MESSAGE_AR_SET operand length is not an even word count")
        ));
        assert_eq!(
            decode_body(42, &[]),
            Decoded::Event(EventKind::FadeWindow(FadeWindow {
                target: None,
                ticks: None,
                extra: Vec::new(),
            }))
        );
        assert_eq!(
            decode_body(42, &[0, 0, 10, 0]),
            Decoded::Event(EventKind::FadeWindow(FadeWindow {
                target: Some(0),
                ticks: Some(10),
                extra: Vec::new(),
            }))
        );
        assert_eq!(
            decode_body(42, &[1, 0, 10, 0, 7, 0]),
            Decoded::Event(EventKind::FadeWindow(FadeWindow {
                target: Some(1),
                ticks: Some(10),
                extra: vec![7, 0],
            }))
        );
        assert!(matches!(
            decode_body(42, &[1]),
            Decoded::Unrecorded("FADE_WINDOW operand length is not an even word count")
        ));
    }
}
