//! Variable state and the arithmetic and string instruction family.
//!
//! The parameter block of every record is `flag`-dependent fixed words followed
//! by the operands (`tasks/LUCA-SPEC.md` §4.7.1). Those fixed words are the
//! instruction counter the compiler wrote; they carry no runtime value, so this
//! module skips them instead of reading them as data.
//!
//! A string operand is a length-prefixed field. In the expression encoding the
//! length word is negative and counts UTF-8 bytes, and the text ends with one
//! zero byte; in the text encoding the length word is positive and counts
//! UTF-16 code units, and the text ends with one zero unit. A zero length word
//! is the empty string and has no terminator. Both forms are recorded in
//! §4.7.2 and were checked against every reference record of these opcodes.
//!
//! [`State::apply`] handles one instruction and reports whether it belonged to
//! this family. Operand forms outside the recording are reported as
//! [`Applied::Unrecorded`] so the caller can count them and advance by the
//! record's own length, as the opcode policy requires.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::error::LucaError;
use crate::script::OwnedInstruction;

/// Number of text variants one string variable keeps: Japanese, English and
/// Chinese. `VARSTR_SET` always carries three and the reference texts differ by
/// language, so the slots are not interchangeable.
pub const TEXT_SLOTS: usize = 3;

/// The operand word that introduces a 16-bit constant instead of an inline
/// expression (`tasks/LUCA-SPEC.md` §4.7.3).
const CONSTANT_MARKER: u16 = 0x7ffe;

/// Seed used when the caller does not supply one. A fixed default keeps
/// replays deterministic.
const DEFAULT_SEED: u64 = 0x9e37_79b9_7f4a_7c15;

/// What applying one instruction to the state did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applied {
    /// The instruction changed the state.
    Handled,
    /// The opcode is not part of the variable family.
    NotHandled,
    /// A known variable instruction whose operand form is not recorded; the
    /// caller must count it and continue after the record.
    Unrecorded(&'static str),
}

/// One string variable: three text variants and the capacity `VARSTR_ALLOC`
/// gave each of them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StringVar {
    texts: [String; TEXT_SLOTS],
    capacities: [Option<u16>; TEXT_SLOTS],
}

impl StringVar {
    pub fn text(&self, slot: usize) -> Option<&str> {
        self.texts.get(slot).map(String::as_str)
    }

    pub fn capacity(&self, slot: usize) -> Option<u16> {
        self.capacities.get(slot).copied().flatten()
    }
}

/// Serializable form of one [`StringVar`], used by the save format.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StringVarSnapshot {
    pub texts: [String; TEXT_SLOTS],
    pub capacities: [Option<u16>; TEXT_SLOTS],
}

/// Serializable form of every mutable variable container in [`State`].
///
/// Collections are ordered so two snapshots of the same state serialize to the
/// same JSON bytes; the random generator word is kept verbatim so a restored
/// state continues the same sequence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateSnapshot {
    pub ints: BTreeMap<u16, i32>,
    pub texts: BTreeMap<u16, StringVarSnapshot>,
    pub flags: BTreeSet<u16>,
    pub cg_flags: BTreeSet<u16>,
    pub ar_flags: BTreeMap<u16, Vec<u16>>,
    pub bgm_flags: BTreeSet<u32>,
    pub rng: u64,
}

/// Integer variables, string variables, flags and the random source.
///
/// Variables are created on first use because scripts reference numbers that
/// never appear in an assignment in the same entry; the engine's own variable
/// table is not required to run them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    ints: HashMap<u16, i32>,
    texts: HashMap<u16, StringVar>,
    flags: HashSet<u16>,
    cg_flags: HashSet<u16>,
    ar_flags: HashMap<u16, Vec<u16>>,
    bgm_flags: HashSet<u32>,
    rng: u64,
}

impl Default for State {
    fn default() -> Self {
        Self::with_seed(DEFAULT_SEED)
    }
}

impl State {
    /// Fresh state with the default seed.
    pub fn new() -> Self {
        Self::default()
    }

    /// Fresh state whose random sequence is reproducible from `seed`.
    pub fn with_seed(seed: u64) -> Self {
        Self {
            ints: HashMap::new(),
            texts: HashMap::new(),
            flags: HashSet::new(),
            cg_flags: HashSet::new(),
            ar_flags: HashMap::new(),
            bgm_flags: HashSet::new(),
            rng: seed | 1,
        }
    }

    /// Collect every mutable container into a serializable snapshot.
    pub fn snapshot(&self) -> StateSnapshot {
        StateSnapshot {
            ints: self.ints.iter().map(|(id, value)| (*id, *value)).collect(),
            texts: self
                .texts
                .iter()
                .map(|(id, var)| {
                    (
                        *id,
                        StringVarSnapshot {
                            texts: var.texts.clone(),
                            capacities: var.capacities,
                        },
                    )
                })
                .collect(),
            flags: self.flags.iter().copied().collect(),
            cg_flags: self.cg_flags.iter().copied().collect(),
            ar_flags: self
                .ar_flags
                .iter()
                .map(|(id, values)| (*id, values.clone()))
                .collect(),
            bgm_flags: self.bgm_flags.iter().copied().collect(),
            rng: self.rng,
        }
    }

    /// Rebuild a state from a snapshot, keeping the captured random word.
    pub fn from_snapshot(snapshot: StateSnapshot) -> Self {
        Self {
            ints: snapshot.ints.into_iter().collect(),
            texts: snapshot
                .texts
                .into_iter()
                .map(|(id, var)| {
                    (
                        id,
                        StringVar {
                            texts: var.texts,
                            capacities: var.capacities,
                        },
                    )
                })
                .collect(),
            flags: snapshot.flags.into_iter().collect(),
            cg_flags: snapshot.cg_flags.into_iter().collect(),
            ar_flags: snapshot.ar_flags.into_iter().collect(),
            bgm_flags: snapshot.bgm_flags.into_iter().collect(),
            rng: snapshot.rng,
        }
    }

    /// Integer value of `id`; an unset variable reads as zero.
    pub fn int(&self, id: u16) -> i32 {
        self.ints.get(&id).copied().unwrap_or(0)
    }

    /// Set an integer variable.
    pub fn set_int(&mut self, id: u16, value: i32) {
        self.ints.insert(id, value);
    }

    /// Every integer variable that has been assigned.
    pub fn ints(&self) -> impl Iterator<Item = (u16, i32)> + '_ {
        self.ints.iter().map(|(id, value)| (*id, *value))
    }

    /// A string variable, if `VARSTR_ALLOC` or a text assignment created it.
    pub fn string(&self, id: u16) -> Option<&StringVar> {
        self.texts.get(&id)
    }

    /// Text of one slot of a string variable.
    pub fn text(&self, id: u16, slot: usize) -> Option<&str> {
        self.texts.get(&id).and_then(|var| var.text(slot))
    }

    /// Give a string variable three capacities in characters. Re-allocating
    /// replaces the capacities and keeps the current texts, matching the way
    /// `_varstr` allocates before the script assigns any text.
    pub fn allocate(&mut self, id: u16, capacities: [u16; TEXT_SLOTS]) {
        let var = self.texts.entry(id).or_default();
        var.capacities = capacities.map(Some);
    }

    /// Replace all three texts of a string variable, honouring its capacities.
    pub fn set_text(&mut self, id: u16, texts: [String; TEXT_SLOTS]) -> Result<(), LucaError> {
        for (slot, text) in texts.iter().enumerate() {
            self.check_capacity(id, slot, text)?;
        }
        let var = self.texts.entry(id).or_default();
        var.texts = texts;
        Ok(())
    }

    /// Append to one slot of a string variable, honouring its capacity.
    pub fn append_text(&mut self, id: u16, slot: usize, text: &str) -> Result<(), LucaError> {
        if slot >= TEXT_SLOTS {
            return Err(LucaError::Invalid(format!(
                "text slot {slot} is outside the {TEXT_SLOTS} recorded variants"
            )));
        }
        let current = self
            .texts
            .get(&id)
            .map(|var| var.texts[slot].clone())
            .unwrap_or_default();
        let mut combined = current;
        combined.push_str(text);
        self.check_capacity(id, slot, &combined)?;
        self.texts.entry(id).or_default().texts[slot] = combined;
        Ok(())
    }

    fn check_capacity(&self, id: u16, slot: usize, text: &str) -> Result<(), LucaError> {
        let Some(capacity) = self.texts.get(&id).and_then(|var| var.capacity(slot)) else {
            return Ok(());
        };
        let length = text.chars().count();
        if length > usize::from(capacity) {
            return Err(LucaError::Invalid(format!(
                "string variable {id} slot {slot} holds {length} characters, capacity is {capacity}"
            )));
        }
        Ok(())
    }

    pub fn flag(&self, id: u16) -> bool {
        self.flags.contains(&id)
    }

    pub fn set_flag(&mut self, id: u16) {
        self.flags.insert(id);
    }


    /// Whether `SETCGFLAG` recorded `id`. These flags persist across scripts.
    pub fn cg_flag(&self, id: u16) -> bool {
        self.cg_flags.contains(&id)
    }

    pub fn set_cg_flag(&mut self, id: u16) {
        self.cg_flags.insert(id);
    }

    /// Whether `ARFLAGSET` recorded `id`.
    pub fn ar_flag(&self, id: u16) -> bool {
        self.ar_flags.contains_key(&id)
    }

    /// The uninterpreted words stored with an AR flag.
    pub fn ar_flag_values(&self, id: u16) -> Option<&[u16]> {
        self.ar_flags.get(&id).map(Vec::as_slice)
    }

    pub fn set_ar_flag(&mut self, id: u16, values: Vec<u16>) {
        self.ar_flags.insert(id, values);
    }

    /// Whether `SETBGMFLAG` recorded the music-track id.
    pub fn bgm_flag(&self, id: u32) -> bool {
        self.bgm_flags.contains(&id)
    }

    pub fn set_bgm_flag(&mut self, id: u32) {
        self.bgm_flags.insert(id);
    }
    pub fn clear_flag(&mut self, id: u16) {
        self.flags.remove(&id);
    }

    /// A random value in `lower..=upper`. The sequence depends only on the
    /// seed, so a replay observes the same draws.
    pub fn random(&mut self, lower: i32, upper: i32) -> Result<i32, LucaError> {
        if lower > upper {
            return Err(LucaError::Invalid(format!(
                "random range {lower}..={upper} is empty"
            )));
        }
        let span = i64::from(upper) - i64::from(lower) + 1;
        let draw = i64::try_from(self.next_u64() % (span as u64)).unwrap_or(0);
        Ok(lower + i32::try_from(draw).unwrap_or(0))
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// Apply one instruction of the variable family.
    ///
    /// Returns [`Applied::NotHandled`] for every other opcode, so the caller can
    /// hand the record to the next layer without this module knowing about it.
    pub fn apply(&mut self, instruction: &OwnedInstruction) -> Result<Applied, LucaError> {
        self.apply_with(instruction, &crate::script::profile::ScriptProfile::default())
    }

    /// Apply one instruction using the active engine profile's mnemonic table.
    pub fn apply_with(
        &mut self,
        instruction: &OwnedInstruction,
        profile: &crate::script::profile::ScriptProfile,
    ) -> Result<Applied, LucaError> {
        use crate::script::opcode::Sem;

        let opcode = instruction.opcode;
        let Some(semantic) = profile.semantic(opcode) else {
            return Ok(Applied::NotHandled);
        };
        if !matches!(
            semantic,
            Sem::Eq
                | Sem::Equn
                | Sem::Equv
                | Sem::Add
                | Sem::Sub
                | Sem::Mul
                | Sem::Div
                | Sem::Mod
                | Sem::And
                | Sem::Or
                | Sem::Random
                | Sem::VarStr
                | Sem::VarStrSet
                | Sem::VarStrAlloc
        ) {
            return Ok(Applied::NotHandled);
        }

        let Some(fixed) = fixed_words(instruction.flag) else {
            return Ok(Applied::Unrecorded("flag above the recorded range"));
        };
        let fixed_bytes = fixed * 2;
        if instruction.params.len() < fixed_bytes {
            return Err(LucaError::Invalid(format!(
                "opcode {opcode} flag {} claims {fixed} fixed words but carries {} bytes",
                instruction.flag,
                instruction.params.len()
            )));
        }
        let body = &instruction.params[fixed_bytes..];

        match semantic {
            // EQU and EQUV read the same operand shape; for EQUV the shape is
            // assumed by name, not observed in the reference (§4.7.5).
            Sem::Eq | Sem::Equv => self.assign(body, Assignment::Set),
            Sem::Equn => self.equal_number(body),
            Sem::Add => self.assign(body, Assignment::Add),
            Sem::Sub => self.assign(body, Assignment::Sub),
            Sem::Mul => self.assign(body, Assignment::Mul),
            Sem::Div => self.assign(body, Assignment::Div),
            Sem::Mod => self.assign(body, Assignment::Mod),
            Sem::And => self.assign(body, Assignment::And),
            Sem::Or => self.assign(body, Assignment::Or),
            Sem::Random => self.random_instruction(body),
            Sem::VarStr => self.varstr(body),
            Sem::VarStrSet => self.varstr_set(body),
            Sem::VarStrAlloc => self.varstr_alloc(body),
            _ => Ok(Applied::NotHandled),
        }
    }

    fn assign(&mut self, body: &[u8], assignment: Assignment) -> Result<Applied, LucaError> {
        let Some((id, rest)) = split_word(body) else {
            return Err(LucaError::Invalid(
                "assignment carries no variable word".to_string(),
            ));
        };
        let Some(operand) = decode_operand(rest)? else {
            return Ok(Applied::Unrecorded("operand word is neither a length nor the constant marker"));
        };
        let Some(value) = self.value(operand)? else {
            return Ok(Applied::Unrecorded(
                "expression calls an engine function this layer does not own",
            ));
        };
        let current = self.int(id);
        let next = assignment.combine(current, value)?;
        self.set_int(id, next);
        Ok(Applied::Handled)
    }

    /// `EQUN` stores a number. The reference also carries a longer form whose
    /// first word is neither a variable in `_varname` nor an instruction
    /// offset; that destination is not recorded (§4.7.4), so it is counted
    /// rather than written to a guessed variable.
    fn equal_number(&mut self, body: &[u8]) -> Result<Applied, LucaError> {
        if body.len() == 4 {
            let id = u16::from_le_bytes([body[0], body[1]]);
            let value = u16::from_le_bytes([body[2], body[3]]);
            self.set_int(id, i32::from(value));
            return Ok(Applied::Handled);
        }
        if body.len() >= 6 {
            // Validate the recorded shape so a truncated record still fails.
            let _ = decode_operand(&body[2..])?;
            return Ok(Applied::Unrecorded(
                "EQUN with an inline expression has an unrecorded destination",
            ));
        }
        Err(LucaError::Invalid(
            "EQUN record is shorter than two words".to_string(),
        ))
    }

    fn random_instruction(&mut self, body: &[u8]) -> Result<Applied, LucaError> {
        let Some((id, rest)) = split_word(body) else {
            return Err(LucaError::Invalid("RANDOM carries no variable word".to_string()));
        };
        let Some((lower, rest)) = split_expression(rest)? else {
            return Ok(Applied::Unrecorded("RANDOM lower bound is not an inline expression"));
        };
        let Some((upper, rest)) = split_expression(rest)? else {
            return Ok(Applied::Unrecorded("RANDOM upper bound is not an inline expression"));
        };
        if !rest.is_empty() {
            return Ok(Applied::Unrecorded("RANDOM carries bytes past the upper bound"));
        }
        let (Some(lower), Some(upper)) = (self.evaluate(lower)?, self.evaluate(upper)?) else {
            return Ok(Applied::Unrecorded("RANDOM bound is not a closed arithmetic expression"));
        };
        let value = self.random(lower, upper)?;
        self.set_int(id, value);
        Ok(Applied::Handled)
    }

    /// `VARSTR` stores literal text: variable, count, then three zero-terminated
    /// UTF-16 texts (§4.7.5). The reference only uses `count == 1`; any other
    /// count is reported instead of guessed.
    fn varstr(&mut self, body: &[u8]) -> Result<Applied, LucaError> {
        let Some((id, rest)) = split_word(body) else {
            return Err(LucaError::Invalid("VARSTR carries no variable word".to_string()));
        };
        let Some((count, mut rest)) = split_word(rest) else {
            return Err(LucaError::Invalid("VARSTR carries no count word".to_string()));
        };
        if count != 1 {
            return Ok(Applied::Unrecorded("VARSTR count other than one is not recorded"));
        }
        let mut texts: [String; TEXT_SLOTS] = Default::default();
        for text in &mut texts {
            let Some((bytes, tail)) = split_zero_terminated(rest) else {
                return Ok(Applied::Unrecorded("VARSTR text is not zero terminated"));
            };
            *text = decode_utf16(bytes)?;
            rest = tail;
        }
        if !rest.is_empty() {
            return Ok(Applied::Unrecorded("VARSTR carries bytes past the recorded texts"));
        }
        self.set_text(id, texts)?;
        Ok(Applied::Handled)
    }

    /// `VARSTR_SET` stores a scenario label, a variable id and three
    /// length-prefixed UTF-16 texts (§4.7.6).
    fn varstr_set(&mut self, body: &[u8]) -> Result<Applied, LucaError> {
        let Some((_label, rest)) = split_expression(body)? else {
            return Ok(Applied::Unrecorded("VARSTR_SET label is not an inline expression"));
        };
        let Some((id, mut rest)) = split_word(rest) else {
            return Err(LucaError::Invalid("VARSTR_SET carries no variable word".to_string()));
        };
        let mut texts: [String; TEXT_SLOTS] = Default::default();
        for text in &mut texts {
            let Some((bytes, tail)) = split_text(rest)? else {
                return Ok(Applied::Unrecorded("VARSTR_SET text is not length prefixed"));
            };
            *text = decode_utf16(bytes)?;
            rest = tail;
        }
        if !rest.is_empty() {
            return Ok(Applied::Unrecorded("VARSTR_SET carries bytes past the recorded texts"));
        }
        self.set_text(id, texts)?;
        Ok(Applied::Handled)
    }

    fn varstr_alloc(&mut self, body: &[u8]) -> Result<Applied, LucaError> {
        if body.len() != 8 {
            return Ok(Applied::Unrecorded("VARSTR_ALLOC carries more than three capacities"));
        }
        let id = u16::from_le_bytes([body[0], body[1]]);
        let capacities = [
            u16::from_le_bytes([body[2], body[3]]),
            u16::from_le_bytes([body[4], body[5]]),
            u16::from_le_bytes([body[6], body[7]]),
        ];
        self.allocate(id, capacities);
        Ok(Applied::Handled)
    }

    fn value(&self, operand: Operand<'_>) -> Result<Option<i32>, LucaError> {
        match operand {
            Operand::Constant(value) => Ok(Some(i32::from(value))),
            Operand::Expression(text) => self.evaluate(text),
        }
    }

    /// Evaluate an inline expression. `None` means the expression calls into the
    /// engine, which this layer does not own; the caller counts it instead of
    /// guessing a value.
    pub fn evaluate(&self, text: &[u8]) -> Result<Option<i32>, LucaError> {
        let text = std::str::from_utf8(text)
            .map_err(|error| LucaError::Invalid(format!("expression is not UTF-8: {error}")))?;
        let mut parser = Expr::new(text, self);
        match parser.parse() {
            Ok(value) => Ok(Some(value)),
            Err(ExprError::Unresolved) => Ok(None),
            Err(ExprError::Message(message)) => Err(LucaError::Invalid(format!(
                "expression {text:?}: {message}"
            ))),
        }
    }
}

/// The arithmetic operations that share the `variable, operand` shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Assignment {
    Set,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    And,
    Or,
}

impl Assignment {
    fn combine(self, current: i32, value: i32) -> Result<i32, LucaError> {
        let overflow = || LucaError::Invalid("arithmetic leaves the 32-bit range".to_string());
        match self {
            Self::Set => Ok(value),
            Self::Add => current.checked_add(value).ok_or_else(overflow),
            Self::Sub => current.checked_sub(value).ok_or_else(overflow),
            Self::Mul => current.checked_mul(value).ok_or_else(overflow),
            Self::Div => {
                if value == 0 {
                    return Err(LucaError::Invalid("division by zero".to_string()));
                }
                current.checked_div(value).ok_or_else(overflow)
            }
            Self::Mod => {
                if value == 0 {
                    return Err(LucaError::Invalid("modulo by zero".to_string()));
                }
                current.checked_rem(value).ok_or_else(overflow)
            }
            Self::And => Ok(current & value),
            Self::Or => Ok(current | value),
        }
    }
}

/// The two recorded operand forms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operand<'a> {
    /// A 16-bit constant introduced by [`CONSTANT_MARKER`].
    Constant(u16),
    /// An inline expression string without its terminator.
    Expression(&'a [u8]),
}

/// Number of fixed words the compiler wrote for a `flag` value.
pub(crate) fn fixed_words(flag: u8) -> Option<usize> {
    match flag {
        0 => Some(0),
        1 => Some(1),
        2 | 3 => Some(2),
        _ => None,
    }
}

/// The operand bytes after the `flag`-dependent fixed words.
///
/// An unknown `flag` is rejected by the caller before this is called; a record
/// shorter than its fixed words is an error rather than a silent truncation.
pub(crate) fn fixed_body(instruction: &OwnedInstruction) -> Result<&[u8], LucaError> {
    let Some(words) = fixed_words(instruction.flag) else {
        return Err(LucaError::Invalid(format!(
            "opcode {} flag {} is outside the recorded range",
            instruction.opcode, instruction.flag
        )));
    };
    let bytes = words * 2;
    instruction.params.get(bytes..).ok_or_else(|| {
        LucaError::Invalid(format!(
            "opcode {} flag {} needs {bytes} fixed bytes, {} present",
            instruction.opcode,
            instruction.flag,
            instruction.params.len()
        ))
    })
}

fn split_word(bytes: &[u8]) -> Option<(u16, &[u8])> {
    let (head, tail) = bytes.split_at_checked(2)?;
    Some((u16::from_le_bytes([head[0], head[1]]), tail))
}

/// Decode the recorded operand form (§4.7.3). `None` means the bytes are not a
/// recorded form; a truncated record is an error instead.
fn decode_operand(bytes: &[u8]) -> Result<Option<Operand<'_>>, LucaError> {
    let Some((word, rest)) = split_word(bytes) else {
        return Err(LucaError::Invalid(
            "operand is shorter than one word".to_string(),
        ));
    };
    if word == CONSTANT_MARKER {
        if rest.len() != 2 {
            return Ok(None);
        }
        return Ok(Some(Operand::Constant(u16::from_le_bytes([rest[0], rest[1]]))));
    }
    let length = word.cast_signed();
    if length >= 0 {
        return Ok(None);
    }
    let length = usize::from(length.unsigned_abs());
    if rest.len() < length + 1 {
        return Err(LucaError::Invalid(format!(
            "expression claims {length} bytes but {} follow",
            rest.len()
        )));
    }
    if rest[length] != 0 || rest.len() != length + 1 {
        return Ok(None);
    }
    Ok(Some(Operand::Expression(&rest[..length])))
}

/// A field split into its payload and the bytes that follow.
pub(crate) type Field<'a> = Option<(&'a [u8], &'a [u8])>;

/// Split one UTF-8 expression field: negative byte length, text, one zero byte.
pub(crate) fn split_expression(bytes: &[u8]) -> Result<Field<'_>, LucaError> {
    let Some((word, rest)) = split_word(bytes) else {
        return Ok(None);
    };
    let length = word.cast_signed();
    if length >= 0 {
        return Ok(None);
    }
    let length = usize::from(length.unsigned_abs());
    let Some((text, tail)) = rest.split_at_checked(length + 1) else {
        return Err(LucaError::Invalid(format!(
            "expression claims {length} bytes but {} follow",
            rest.len()
        )));
    };
    if text[length] != 0 {
        return Ok(None);
    }
    Ok(Some((&text[..length], tail)))
}

/// Split one UTF-16 text field: positive code-unit length, text, one zero unit.
/// A zero length carries no terminator, matching the empty `VARSTR_SET` slots.
pub(crate) fn split_text(bytes: &[u8]) -> Result<Field<'_>, LucaError> {
    let Some((length, rest)) = split_word(bytes) else {
        return Ok(None);
    };
    let length = usize::from(length);
    if length == 0 {
        return Ok(Some((&[], rest)));
    }
    let bytes_needed = length * 2 + 2;
    let Some((field, tail)) = rest.split_at_checked(bytes_needed) else {
        return Err(LucaError::Invalid(format!(
            "text claims {length} units but {} bytes follow",
            rest.len()
        )));
    };
    if field[length * 2..] != [0, 0] {
        return Ok(None);
    }
    Ok(Some((&field[..length * 2], tail)))
}

/// Split one zero-terminated UTF-16 text, used by `VARSTR` where the field has
/// no length word.
fn split_zero_terminated(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut end = 0;
    while end + 1 < bytes.len() {
        if bytes[end] == 0 && bytes[end + 1] == 0 {
            return Some((&bytes[..end], &bytes[end + 2..]));
        }
        end += 2;
    }
    None
}

pub(crate) fn decode_utf16(bytes: &[u8]) -> Result<String, LucaError> {
    let (pairs, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(LucaError::Invalid(
            "UTF-16 text has an odd byte count".to_string(),
        ));
    }
    let units: Vec<u16> = pairs
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    String::from_utf16(&units)
        .map_err(|error| LucaError::Invalid(format!("text is not valid UTF-16: {error}")))
}

/// Errors of the expression parser.
enum ExprError {
    /// The expression reads a construct whose value this layer does not
    /// determine: an engine call, an indexed variable or a string comparison.
    Unresolved,
    /// The expression is not a closed arithmetic expression.
    Message(&'static str),
}

/// A recursive-descent parser for the recorded expression grammar: decimal
/// literals, `#`-prefixed variable numbers, parentheses, unary minus, the
/// arithmetic, bitwise, logical and comparison operators. Function calls
/// such as `@math.rand(...)`, indexed variables and string comparisons are
/// parsed but report [`ExprError::Unresolved`].
struct Expr<'a> {
    bytes: &'a [u8],
    pos: usize,
    state: &'a State,
    unresolved: bool,
}

impl<'a> Expr<'a> {
    fn new(text: &'a str, state: &'a State) -> Self {
        Self {
            bytes: text.as_bytes(),
            pos: 0,
            state,
            unresolved: false,
        }
    }

    fn parse(&mut self) -> Result<i32, ExprError> {
        let value = self.logical_or()?;
        self.skip_space();
        if self.pos != self.bytes.len() {
            return Err(ExprError::Message("trailing characters"));
        }
        if self.unresolved {
            return Err(ExprError::Unresolved);
        }
        Ok(value)
    }

    fn skip_space(&mut self) {
        while self.bytes.get(self.pos) == Some(&b' ') || self.bytes.get(self.pos) == Some(&b'\t') {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn take(&mut self, text: &[u8]) -> bool {
        if self.bytes[self.pos..].starts_with(text) {
            self.pos += text.len();
            true
        } else {
            false
        }
    }

    /// Lowest precedence: logical or, returning 1 or 0.
    fn logical_or(&mut self) -> Result<i32, ExprError> {
        let mut value = self.logical_and()?;
        loop {
            self.skip_space();
            if self.take(b"||") {
                let right = self.logical_and()?;
                value = i32::from(value != 0 || right != 0);
            } else {
                return Ok(value);
            }
        }
    }

    /// Logical and, returning 1 or 0. Binds tighter than `||` and looser than
    /// the bitwise operators.
    fn logical_and(&mut self) -> Result<i32, ExprError> {
        let mut value = self.bit_or()?;
        loop {
            self.skip_space();
            if self.take(b"&&") {
                let right = self.bit_or()?;
                value = i32::from(value != 0 && right != 0);
            } else {
                return Ok(value);
            }
        }
    }

    fn bit_or(&mut self) -> Result<i32, ExprError> {
        let mut value = self.bit_and()?;
        loop {
            self.skip_space();
            if self.peek() == Some(b'|') && self.bytes.get(self.pos + 1) != Some(&b'|') {
                self.pos += 1;
                value |= self.bit_and()?;
            } else {
                return Ok(value);
            }
        }
    }

    fn bit_and(&mut self) -> Result<i32, ExprError> {
        let mut value = self.comparison()?;
        loop {
            self.skip_space();
            if self.peek() == Some(b'&') && self.bytes.get(self.pos + 1) != Some(&b'&') {
                self.pos += 1;
                value &= self.comparison()?;
            } else {
                return Ok(value);
            }
        }
    }

    fn comparison(&mut self) -> Result<i32, ExprError> {
        let mut value = self.term()?;
        loop {
            self.skip_space();
            let operator = if self.take(b"==") {
                0u8
            } else if self.take(b"!=") {
                1
            } else if self.take(b"<=") {
                2
            } else if self.take(b">=") {
                3
            } else if self.take(b"<") {
                4
            } else if self.take(b">") {
                5
            } else {
                return Ok(value);
            };
            let right = self.term()?;
            value = i32::from(match operator {
                0 => value == right,
                1 => value != right,
                2 => value <= right,
                3 => value >= right,
                4 => value < right,
                _ => value > right,
            });
        }
    }

    fn term(&mut self) -> Result<i32, ExprError> {
        let mut value = self.factor()?;
        loop {
            self.skip_space();
            if self.take(b"+") {
                value = value.checked_add(self.factor()?).ok_or(ExprError::Message("overflow"))?;
            } else if self.take(b"-") {
                value = value.checked_sub(self.factor()?).ok_or(ExprError::Message("overflow"))?;
            } else {
                return Ok(value);
            }
        }
    }

    fn factor(&mut self) -> Result<i32, ExprError> {
        let mut value = self.unary()?;
        loop {
            self.skip_space();
            if self.take(b"*") {
                value = value.checked_mul(self.unary()?).ok_or(ExprError::Message("overflow"))?;
            } else if self.take(b"/") {
                let divisor = self.unary()?;
                if divisor == 0 {
                    return Err(ExprError::Message("division by zero"));
                }
                value = value
                    .checked_div(divisor)
                    .ok_or(ExprError::Message("overflow"))?;
            } else if self.take(b"%") {
                let divisor = self.unary()?;
                if divisor == 0 {
                    return Err(ExprError::Message("modulo by zero"));
                }
                value = value
                    .checked_rem(divisor)
                    .ok_or(ExprError::Message("overflow"))?;
            } else {
                return Ok(value);
            }
        }
    }

    fn unary(&mut self) -> Result<i32, ExprError> {
        self.skip_space();
        if self.take(b"-") {
            return self
                .unary()?
                .checked_neg()
                .ok_or(ExprError::Message("overflow"));
        }
        if self.take(b"+") {
            return self.unary();
        }
        self.atom()
    }

    fn atom(&mut self) -> Result<i32, ExprError> {
        self.skip_space();
        match self.peek() {
            Some(b'(') => {
                self.pos += 1;
                let value = self.logical_or()?;
                self.skip_space();
                if !self.take(b")") {
                    return Err(ExprError::Message("missing closing parenthesis"));
                }
                Ok(value)
            }
            Some(b'#') => {
                self.pos += 1;
                let id = self.number()?;
                let id = u16::try_from(id).map_err(|_| ExprError::Message("variable above 65535"))?;
                self.skip_space();
                if self.peek() == Some(b'[') {
                    self.pos += 1;
                    self.logical_or()?;
                    self.skip_space();
                    if !self.take(b"]") {
                        return Err(ExprError::Message("missing closing bracket"));
                    }
                    // The subscripted storage is not modelled here, so the
                    // value is not computed and the caller counts it instead.
                    self.unresolved = true;
                    Ok(0)
                } else {
                    Ok(self.state.int(id))
                }
            }
            Some(b'$') => {
                self.pos += 1;
                let _id = self.number()?;
                self.skip_space();
                if !(self.take(b"==") || self.take(b"!=")) {
                    return Err(ExprError::Message("string variable without a comparison"));
                }
                self.skip_space();
                self.string_literal()?;
                // String variable values are not modelled here.
                self.unresolved = true;
                Ok(0)
            }
            Some(byte) if byte.is_ascii_digit() => self.number(),
            Some(b'@') => Err(ExprError::Unresolved),
            Some(_) => Err(ExprError::Message("unsupported token")),
            None => Err(ExprError::Message("expression ends before a value")),
        }
    }

    /// Consume a double-quoted string literal, validating its terminator.
    fn string_literal(&mut self) -> Result<(), ExprError> {
        if self.peek() != Some(b'"') {
            return Err(ExprError::Message("expected a string literal"));
        }
        let mut at = self.pos + 1;
        while at < self.bytes.len() {
            match self.bytes[at] {
                b'\\' => at += 2,
                b'"' => {
                    self.pos = at + 1;
                    return Ok(());
                }
                _ => at += 1,
            }
        }
        Err(ExprError::Message("unterminated string literal"))
    }

    fn number(&mut self) -> Result<i32, ExprError> {
        let start = self.pos;
        while matches!(self.peek(), Some(byte) if byte.is_ascii_digit()) {
            self.pos += 1;
        }
        if start == self.pos {
            return Err(ExprError::Message("expected a decimal number"));
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| ExprError::Message("number is not ASCII"))?;
        text.parse::<i32>()
            .map_err(|_| ExprError::Message("number above the 32-bit range"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{script, Instr};

    /// Run a fixture script through [`State::apply`] and collect the outcomes.
    fn run(seed: u64, instrs: &[Instr]) -> (State, Vec<Applied>) {
        let body = script(instrs);
        let decoded = crate::script::decode(&body).expect("fixture script decodes");
        let mut state = State::with_seed(seed);
        let outcomes = decoded
            .instructions()
            .iter()
            .map(|instruction| state.apply(instruction).expect("instruction applies"))
            .collect();
        (state, outcomes)
    }

    fn words(values: &[u16]) -> Vec<u8> {
        values.iter().flat_map(|value| value.to_le_bytes()).collect()
    }

    /// `variable, 0x7FFE, constant`.
    fn constant(opcode: u8, id: u16, value: u16) -> Instr {
        Instr::new(opcode, 0, words(&[id, CONSTANT_MARKER, value]))
    }

    /// `variable, -length, text, 0`.
    fn expression(opcode: u8, id: u16, text: &str) -> Instr {
        let mut params = words(&[id]);
        let length = i16::try_from(text.len()).expect("fixture expression is short");
        params.extend_from_slice(&(-length).to_le_bytes());
        params.extend_from_slice(text.as_bytes());
        params.push(0);
        Instr::new(opcode, 0, params)
    }

    fn equn(id: u16, value: u16) -> Instr {
        Instr::new(1, 0, words(&[id, value]))
    }

    fn varstr_alloc(id: u16, capacities: [u16; TEXT_SLOTS]) -> Instr {
        let mut params = words(&[0, id]);
        params.extend_from_slice(&words(&capacities));
        Instr::new(30, 1, params)
    }

    fn utf16_zero_terminated(text: &str) -> Vec<u8> {
        let mut out: Vec<u8> = text
            .encode_utf16()
            .flat_map(|unit| unit.to_le_bytes())
            .collect();
        out.extend_from_slice(&[0, 0]);
        out
    }

    /// `variable, count, count × three zero-terminated texts`.
    fn varstr(id: u16, texts: [&str; TEXT_SLOTS]) -> Instr {
        let mut params = words(&[id, 1]);
        for text in texts {
            params.extend_from_slice(&utf16_zero_terminated(text));
        }
        Instr::new(11, 0, params)
    }

    /// `label, variable, three length-prefixed texts`.
    fn varstr_set(label: &str, id: u16, texts: [&str; TEXT_SLOTS]) -> Instr {
        let mut params = words(&[0]);
        let length = i16::try_from(label.len()).expect("fixture label is short");
        params.extend_from_slice(&(-length).to_le_bytes());
        params.extend_from_slice(label.as_bytes());
        params.push(0);
        params.extend_from_slice(&words(&[id]));
        for text in texts {
            let units: Vec<u16> = text.encode_utf16().collect();
            params.extend_from_slice(&words(&[u16::try_from(units.len()).expect("short text")]));
            for unit in units {
                params.extend_from_slice(&unit.to_le_bytes());
            }
            if !text.is_empty() {
                params.extend_from_slice(&[0, 0]);
            }
        }
        Instr::new(29, 1, params)
    }

    /// Integer storage, every arithmetic operator and the text slots must stay
    /// independent: a shared register or a lost operand would break a branch
    /// condition several instructions later.
    #[test]
    fn arithmetic_and_string_vars_behave() {
        let instrs = [
            equn(6001, 10),
            constant(3, 6001, 1),  // ADD
            constant(4, 6001, 3),  // SUB
            constant(5, 6001, 5),  // MUL
            constant(6, 6001, 3),  // DIV
            constant(7, 6001, 5),  // MOD
            constant(3, 6001, 6),  // ADD
            constant(8, 6001, 6),  // AND
            constant(9, 6001, 5),  // OR
            expression(0, 6002, "#6001*3+1"),
            expression(0, 6003, "-#6002"),
            expression(0, 6004, "(#6001<10)"),
            varstr_alloc(101, [8, 8, 8]),
            varstr(101, ["静久", "Shizuku", "静久"]),
            varstr_set("00_test", 102, ["", "en", "中"]),
        ];

        let (state, outcomes) = run(1, &instrs);
        assert!(outcomes.iter().all(|outcome| *outcome == Applied::Handled));

        assert_eq!(state.int(6001), 5);
        assert_eq!(state.int(6002), 16);
        assert_eq!(state.int(6003), -16);
        assert_eq!(state.int(6004), 1);
        assert_eq!(state.int(4242), 0, "an unset variable reads as zero");

        assert_eq!(state.text(101, 0), Some("静久"));
        assert_eq!(state.text(101, 1), Some("Shizuku"));
        assert_eq!(state.text(101, 2), Some("静久"));
        assert_eq!(state.text(102, 0), Some(""));
        assert_eq!(state.text(102, 1), Some("en"));
        assert_eq!(state.text(102, 2), Some("中"));
        assert_eq!(state.string(101).and_then(|var| var.capacity(0)), Some(8));
    }

    /// An append past `VARSTR_ALLOC`'s capacity must be an error rather than a
    /// silent truncation, otherwise a branch reading the text sees different
    /// content than the script wrote.
    #[test]
    fn varstr_out_of_range_is_error() {
        let mut state = State::new();
        state.allocate(101, [2, 4, 1]);
        state
            .set_text(
                101,
                ["ab".to_string(), "abcd".to_string(), "x".to_string()],
            )
            .expect("exactly at capacity");

        assert!(state.append_text(101, 0, "c").is_err());
        assert!(state.append_text(101, 1, "e").is_err());
        assert!(state.append_text(101, 2, "y").is_err());
        assert_eq!(state.text(101, 0), Some("ab"), "a failed append keeps the text");
        assert!(state.append_text(101, TEXT_SLOTS, "z").is_err());

        let over = state.set_text(
            101,
            ["a".to_string(), "abcde".to_string(), "".to_string()],
        );
        assert!(matches!(over, Err(LucaError::Invalid(_))));

        // A variable without an allocation accepts any text.
        state
            .set_text(103, ["unbounded".to_string(), String::new(), String::new()])
            .expect("no capacity means no limit");
    }

    #[test]
    fn random_is_seeded_and_bounded() {
        for seed in [1u64, 99, 0xdead_beef] {
            let first = replay(seed);
            let second = replay(seed);
            assert_eq!(first, second, "same seed, same draws");
            assert!(first.iter().all(|value| (1..=6).contains(value)));
        }

        let mut state = State::new();
        assert!(state.random(5, 4).is_err());
        assert_eq!(state.random(3, 3).unwrap(), 3);
    }

    /// Run eight `RANDOM` draws over the range 1..=6 and return them.
    fn replay(seed: u64) -> Vec<i32> {
        let body = script(&[Instr::new(
            10,
            0,
            {
                let mut params = words(&[7001]);
                for text in ["1", "6"] {
                    let length = i16::try_from(text.len()).unwrap();
                    params.extend_from_slice(&(-length).to_le_bytes());
                    params.extend_from_slice(text.as_bytes());
                    params.push(0);
                }
                params
            },
        )]);
        let decoded = crate::script::decode(&body).unwrap();
        let mut state = State::with_seed(seed);
        let mut draws = Vec::new();
        for _ in 0..8 {
            state.apply(&decoded.instructions()[0]).unwrap();
            draws.push(state.int(7001));
        }
        draws
    }

    /// The long `EQUN` form names a destination the reference tables do not
    /// contain; writing to a guessed variable would corrupt an unrelated flag.
    #[test]
    fn equn_expression_form_is_unrecorded() {
        let mut params = words(&[6001]);
        params.extend_from_slice(&(-5i16).to_le_bytes());
        params.extend_from_slice(b"#6001");
        params.push(0);
        params.extend_from_slice(&words(&[1]));
        let instrs = [Instr::new(1, 0, params)];
        let (state, outcomes) = run(1, &instrs);
        assert!(matches!(outcomes[0], Applied::Unrecorded(_)));
        assert_eq!(state.int(6001), 0);
        assert_eq!(state.int(0xff6a), 0, "the first word is not a destination");
    }

    /// `VARSTR` with a copy-like body (`id, 0, source`) is not the recorded
    /// literal form; it must be counted, not interpreted.
    #[test]
    fn varstr_copy_form_is_unrecorded() {
        let instrs = [Instr::new(11, 1, words(&[0, 1, 0, 201]))];
        let (state, outcomes) = run(1, &instrs);
        assert!(matches!(outcomes[0], Applied::Unrecorded(_)));
        assert!(state.string(1).is_none());
    }

    /// A marker with a payload longer than one word is not the recorded constant
    /// form; it must not be truncated into a value.
    #[test]
    fn unrecorded_operand_marker_is_unrecorded() {
        let instrs = [Instr::new(
            0,
            0,
            words(&[6001, CONSTANT_MARKER, 1, 2]),
        )];
        let (state, outcomes) = run(1, &instrs);
        assert!(matches!(outcomes[0], Applied::Unrecorded(_)));
        assert_eq!(state.int(6001), 0);
    }

    /// An expression that calls an engine function cannot be evaluated here.
    #[test]
    fn engine_call_expression_is_unrecorded() {
        let instrs = [expression(0, 6001, "@math.rand(0,#6002-1)")];
        let (state, outcomes) = run(1, &instrs);
        assert!(matches!(outcomes[0], Applied::Unrecorded(_)));
        assert_eq!(state.int(6001), 0);
    }

    /// The logical operators return 1 or 0 and bind tighter than the bitwise
    /// operators, while bitwise `&` and `|` keep their integer meaning.
    #[test]
    fn logical_operators_follow_their_precedence() {
        let mut state = State::new();
        state.set_int(6001, 1);
        state.set_int(6002, 2);
        state.set_int(6003, 0);

        let value = |text: &str| state.evaluate(text.as_bytes()).expect("expression parses");
        assert_eq!(value("1&&1"), Some(1));
        assert_eq!(value("1&&0"), Some(0));
        assert_eq!(value("2&&3"), Some(1));
        assert_eq!(value("0||0"), Some(0));
        assert_eq!(value("0||2"), Some(1));
        assert_eq!(value("0&&0||1"), Some(1), "&& binds tighter than ||");
        assert_eq!(value("1||0&&0"), Some(1));
        assert_eq!(value("(1||0)&&0"), Some(0));
        assert_eq!(value("6&3"), Some(2));
        assert_eq!(value("4|1"), Some(5));
        assert_eq!(value("6&&3"), Some(1));
        assert_eq!(value("(#6001==1&&#6002==2)"), Some(1));
        assert_eq!(value("(#6001==1&&#6002==3)"), Some(0));
        assert_eq!(value("(#6001==1||#6002==3)"), Some(1));
        assert_eq!(value("(#6003==1||#6002==3)"), Some(0));
        assert_eq!(value("((#6001==1)&&(#6002==2))"), Some(1));
    }

    /// Indexed variables and string comparisons are parsed but not evaluated;
    /// they report `None` so the caller counts them instead of failing, while
    /// genuinely malformed syntax is still an error.
    #[test]
    fn indexed_and_string_expressions_are_unresolved() {
        let state = State::new();
        assert_eq!(
            state
                .evaluate(br#"(#367[#10003]==0)"#)
                .expect("indexed syntax parses"),
            None
        );
        assert_eq!(
            state
                .evaluate(r#"($106=="８月１日")"#.as_bytes())
                .expect("string comparison parses"),
            None
        );
        assert!(
            state.evaluate(b"#367[#10003").is_err(),
            "an unclosed bracket is a syntax error"
        );
        assert!(
            state.evaluate(br#"$106=="unterminated"#).is_err(),
            "an unterminated literal is a syntax error"
        );
    }

    #[test]
    fn flags_and_variables_are_separate_stores() {
        let mut state = State::new();
        state.set_flag(170);
        state.set_int(170, 7);
        assert!(state.flag(170));
        assert_eq!(state.int(170), 7);
        state.clear_flag(170);
        assert!(!state.flag(170));
        assert_eq!(state.int(170), 7);

        state.set_flag(u16::MAX);
        assert!(state.flag(u16::MAX));
    }

    #[test]
    fn non_variable_opcodes_are_not_handled() {
        let instrs = [Instr::new(36, 3, words(&[1, 2, 3]))];
        let (state, outcomes) = run(1, &instrs);
        assert_eq!(outcomes[0], Applied::NotHandled);
        assert_eq!(state.int(0), 0);
    }

    #[test]
    fn truncated_operand_is_an_error() {
        let instrs = [Instr::new(0, 0, words(&[6001, 0xfffb]))];
        let body = script(&instrs);
        let decoded = crate::script::decode(&body).unwrap();
        let mut state = State::new();
        assert!(state.apply(&decoded.instructions()[0]).is_err());
    }
}
