//! Instruction decoding, the opcode table and re-encoding.
//!
//! A script entry is a chain of `u16 len` records: `len` counts the four-byte
//! header, an odd `len` carries one padding byte, and the next record starts at
//! `(pos + len + 1) & !1`. The last record may end exactly on the entry end
//! without padding. Jump operands are byte offsets inside the same entry.

pub mod opcode;
pub mod profile;
pub mod report;
pub mod stats;

use std::fmt;

/// The four bytes of an instruction header.
const HEADER_LEN: usize = 4;

/// One decoded record. `params` borrows the script body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instruction<'a> {
    /// Offset of the record inside the script entry.
    pub pos: usize,
    /// Total record length including the header, without the padding byte.
    pub len: u16,
    pub opcode: u8,
    pub flag: u8,
    pub params: &'a [u8],
}

impl Instruction<'_> {
    /// Offset of the next record. A record that ends exactly at the entry end
    /// is the last one and needs no padding.
    pub fn next_pos(&self, end: usize) -> usize {
        next_pos(self.pos, self.len, end)
    }
}

/// A record that cannot be read as recorded.
///
/// Every variant names the offset it was found at, so a probe can report the
/// exact byte that broke the chain instead of failing anonymously.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisassemblyError {
    /// Fewer than four bytes remain where a header must start.
    TruncatedHeader { pos: usize, remaining: usize },
    /// `len` is smaller than the four-byte header it claims to cover.
    LengthBelowHeader { pos: usize, len: u16 },
    /// The record extends past the end of the entry.
    LengthOverruns { pos: usize, len: u16, end: usize },
    /// Padding the odd `len` requires would pass the end of the entry.
    PaddingOverruns { pos: usize, next: usize, end: usize },
}

impl DisassemblyError {
    /// Offset the failure was detected at.
    pub fn pos(&self) -> usize {
        match self {
            Self::TruncatedHeader { pos, .. }
            | Self::LengthBelowHeader { pos, .. }
            | Self::LengthOverruns { pos, .. }
            | Self::PaddingOverruns { pos, .. } => *pos,
        }
    }
}

impl fmt::Display for DisassemblyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TruncatedHeader { pos, remaining } => write!(
                f,
                "instruction header at offset {pos} needs {HEADER_LEN} bytes, {remaining} remain"
            ),
            Self::LengthBelowHeader { pos, len } => write!(
                f,
                "instruction at offset {pos} has len {len}, below the {HEADER_LEN}-byte header"
            ),
            Self::LengthOverruns { pos, len, end } => write!(
                f,
                "instruction at offset {pos} has len {len} but the entry ends at {end}"
            ),
            Self::PaddingOverruns { pos, next, end } => write!(
                f,
                "instruction at offset {pos} pads to {next}, past the entry end {end}"
            ),
        }
    }
}

impl std::error::Error for DisassemblyError {}

impl From<DisassemblyError> for crate::error::LucaError {
    fn from(error: DisassemblyError) -> Self {
        Self::Invalid(error.to_string())
    }
}

/// Decode the record starting at `pos`.
pub fn next_instruction(body: &[u8], pos: usize) -> Result<Instruction<'_>, DisassemblyError> {
    let end = body.len();
    let remaining = end.saturating_sub(pos);
    if remaining < HEADER_LEN {
        return Err(DisassemblyError::TruncatedHeader { pos, remaining });
    }

    let len = u16::from_le_bytes([body[pos], body[pos + 1]]);
    if usize::from(len) < HEADER_LEN {
        return Err(DisassemblyError::LengthBelowHeader { pos, len });
    }
    let record_end = pos + usize::from(len);
    if record_end > end {
        return Err(DisassemblyError::LengthOverruns { pos, len, end });
    }

    let next = (record_end + 1) & !1;
    if record_end < end && next > end {
        return Err(DisassemblyError::PaddingOverruns { pos, next, end });
    }

    Ok(Instruction {
        pos,
        len,
        opcode: body[pos + 2],
        flag: body[pos + 3],
        params: &body[pos + HEADER_LEN..record_end],
    })
}

/// Offset of the record following the one at `pos` with length `len`.
pub fn next_pos(pos: usize, len: u16, end: usize) -> usize {
    let record_end = pos + usize::from(len);
    if record_end >= end {
        record_end
    } else {
        (record_end + 1) & !1
    }
}

/// Decode every record of an entry, stopping at the first illegal length.
pub fn disassemble(body: &[u8]) -> Result<Vec<Instruction<'_>>, DisassemblyError> {
    let mut instructions = Vec::new();
    let mut pos = 0usize;
    while pos < body.len() {
        let instruction = next_instruction(body, pos)?;
        pos = instruction.next_pos(body.len());
        instructions.push(instruction);
    }
    Ok(instructions)
}

/// A decoded record that owns its operand bytes and its padding.
///
/// `pad` keeps the byte between an odd record and the next one verbatim: the
/// format stores it as literal data, so re-encoding has to reproduce it even
/// when it is not zero.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedInstruction {
    /// Offset of the record inside the script entry.
    pub pos: usize,
    /// Total record length including the header, as stored.
    pub len: u16,
    pub opcode: u8,
    pub flag: u8,
    pub params: Vec<u8>,
    /// Byte after the record when `len` is odd and the entry continues;
    /// `None` after an even record and at the very end of the entry.
    pub pad: Option<u8>,
}

impl OwnedInstruction {
    /// Offset one past this record, including its padding byte.
    pub fn next_pos(&self) -> usize {
        self.pos + usize::from(self.len) + usize::from(self.pad.is_some())
    }
}

/// One entry's complete instruction chain, anchored at byte offset zero.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Script {
    instructions: Vec<OwnedInstruction>,
    len: usize,
}

impl Script {
    pub fn instructions(&self) -> &[OwnedInstruction] {
        &self.instructions
    }

    /// Byte length the script occupies inside its entry.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.instructions.is_empty()
    }

    /// Index of the record starting at `offset`, if any.
    pub fn instruction_at(&self, offset: usize) -> Option<usize> {
        self.instructions
            .binary_search_by_key(&offset, |instruction| instruction.pos)
            .ok()
    }
}

/// Decode a whole entry into an owned script.
///
/// The chain must close exactly at the entry end, matching the classifier, so
/// an entry that reaches this function re-encodes to the same bytes.
pub fn decode(body: &[u8]) -> Result<Script, crate::error::LucaError> {
    let mut instructions = Vec::new();
    let mut pos = 0usize;
    while pos < body.len() {
        let instruction = next_instruction(body, pos)?;
        let record_end = pos + usize::from(instruction.len);
        let pad = if instruction.len % 2 == 1 && record_end < body.len() {
            Some(body[record_end])
        } else {
            None
        };
        instructions.push(OwnedInstruction {
            pos,
            len: instruction.len,
            opcode: instruction.opcode,
            flag: instruction.flag,
            params: instruction.params.to_vec(),
            pad,
        });
        pos = instruction.next_pos(body.len());
    }
    Ok(Script {
        instructions,
        len: body.len(),
    })
}

/// Re-encode a decoded script. Byte-identical to the entry it was decoded from.
pub fn encode(script: &Script) -> Vec<u8> {
    let mut out = Vec::with_capacity(script.len);
    for instruction in &script.instructions {
        out.extend_from_slice(&instruction.len.to_le_bytes());
        out.push(instruction.opcode);
        out.push(instruction.flag);
        out.extend_from_slice(&instruction.params);
        if let Some(pad) = instruction.pad {
            out.push(pad);
        }
    }
    debug_assert_eq!(
        out.len(),
        script.len,
        "decoded scripts must re-encode to their original length"
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{Instr, script};

    #[test]
    fn disassembler_reports_illegal_length() {
        let short = [3u8, 0, 36, 1, 0, 0, 0, 0];
        assert_eq!(
            next_instruction(&short, 0),
            Err(DisassemblyError::LengthBelowHeader { pos: 0, len: 3 })
        );

        let overrun = [8u8, 0, 36, 1, 0, 0];
        assert_eq!(
            next_instruction(&overrun, 0),
            Err(DisassemblyError::LengthOverruns {
                pos: 0,
                len: 8,
                end: 6
            })
        );

        let truncated = [7u8, 0, 36];
        assert_eq!(
            next_instruction(&truncated, 0),
            Err(DisassemblyError::TruncatedHeader {
                pos: 0,
                remaining: 3
            })
        );

        // Two bytes cannot start a second record, so the error carries the
        // offset of the leftover bytes rather than of the first record.
        let trailing = [4u8, 0, 36, 1, 0, 0];
        assert_eq!(
            next_instruction(&trailing, 4),
            Err(DisassemblyError::TruncatedHeader {
                pos: 4,
                remaining: 2
            })
        );

        assert_eq!(
            disassemble(&short).expect_err("illegal length must fail"),
            DisassemblyError::LengthBelowHeader { pos: 0, len: 3 }
        );
        assert_eq!(
            DisassemblyError::LengthBelowHeader { pos: 12, len: 2 }.pos(),
            12
        );
    }

    #[test]
    fn disassembler_reads_aligned_records() {
        let body = script(&[
            Instr::new(36, 1, vec![0x34, 0x12, 0x99]),
            Instr::new(0, 0, vec![0x00, 0x00, 0x01, 0x00]),
        ]);

        let instructions = disassemble(&body).expect("fixture script decodes");
        assert_eq!(instructions.len(), 2);

        let first = &instructions[0];
        assert_eq!(first.pos, 0);
        assert_eq!(first.len, 7);
        assert_eq!((first.opcode, first.flag), (36, 1));
        assert_eq!(first.params, &[0x34, 0x12, 0x99]);
        assert_eq!(first.next_pos(body.len()), 8, "odd len is padded");

        let second = &instructions[1];
        assert_eq!(second.pos, 8);
        assert_eq!(second.len, 8);
        assert_eq!((second.opcode, second.flag), (0, 0));
        assert_eq!(second.params, &[0x00, 0x00, 0x01, 0x00]);
        assert_eq!(second.next_pos(body.len()), body.len());
        assert_eq!(opcode::name(second.opcode), Some("EQU"));
    }

    #[test]
    fn last_odd_record_needs_no_padding() {
        // A lone five-byte record: the entry ends on the unpadded record end.
        let body = [5u8, 0, 36, 1, 7];
        let instructions = disassemble(&body).expect("final odd record is complete");
        assert_eq!(instructions.len(), 1);
        assert_eq!(instructions[0].params, &[7]);
        assert_eq!(instructions[0].next_pos(body.len()), body.len());
    }

    #[test]
    fn roundtrip_is_byte_identical() {
        let body = script(&[
            Instr::new(36, 1, vec![0x34, 0x12, 0x99]),
            Instr::new(0, 0, vec![0x00, 0x00, 0x01, 0x00]),
            Instr::new(74, 0, Vec::new()),
            Instr::new(107, 1, vec![7, 0, 9]),
        ]);

        let decoded = decode(&body).expect("fixture script decodes");
        assert_eq!(decoded.len(), body.len());
        assert_eq!(decoded.instructions().len(), 4);
        assert_eq!(encode(&decoded), body, "encode must reproduce every byte");

        // The last record is odd and the fixture padded it, so the decode keeps
        // that trailing byte instead of treating it as a new header.
        let last = decoded.instructions().last().expect("four records");
        assert_eq!(last.pos, 20);
        assert_eq!(last.pad, Some(0));
        assert_eq!(last.next_pos(), body.len());
    }

    #[test]
    fn odd_length_alignment_preserved() {
        // Two odd records with non-zero padding between them, then an even
        // record that ends the entry. Zeroing or dropping a pad byte would make
        // the roundtrip differ here.
        let body = [
            5u8, 0, 36, 1, 7, 0xab, //
            9, 0, 0, 0, 0, 0, 1, 2, 3, 0x7f, //
            4, 0, 0, 0,
        ];

        let decoded = decode(&body).expect("chain closes at the entry end");
        let instructions = decoded.instructions();
        assert_eq!(instructions.len(), 3);

        assert_eq!((instructions[0].pos, instructions[0].len), (0, 5));
        assert_eq!(instructions[0].params, &[7]);
        assert_eq!(instructions[0].pad, Some(0xab));
        assert_eq!(instructions[0].next_pos(), 6);

        assert_eq!((instructions[1].pos, instructions[1].len), (6, 9));
        assert_eq!(instructions[1].params, &[0, 0, 1, 2, 3]);
        assert_eq!(instructions[1].pad, Some(0x7f));
        assert_eq!(instructions[1].next_pos(), 16);

        assert_eq!((instructions[2].pos, instructions[2].len), (16, 4));
        assert_eq!(instructions[2].pad, None);
        assert_eq!(instructions[2].next_pos(), body.len());

        assert_eq!(decoded.instruction_at(6), Some(1));
        assert_eq!(decoded.instruction_at(7), None);
        assert_eq!(encode(&decoded), body);
    }

    #[test]
    fn decode_reports_the_breaking_offset() {
        let broken = [4u8, 0, 36, 1, 3, 0, 0, 0];
        let error = decode(&broken).expect_err("a broken chain must not decode");
        assert!(
            matches!(error, crate::error::LucaError::Invalid(ref reason) if reason.contains("offset 4")),
            "the error must name the record that broke the chain: {error}"
        );

        let empty = decode(&[]).expect("an empty entry is a valid empty script");
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);
        assert!(encode(&empty).is_empty());
    }
}
