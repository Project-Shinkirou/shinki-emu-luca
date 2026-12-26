//! Read-only package declarations. The owner in a VARSTR_SET record is
//! significant. In particular, text number 201 may exist in many scripts.
//! Keep declaration data separate from the mutable contents of a save slot.
use super::exec::decode_signed_label;
use super::state::{StringVar, TEXT_SLOTS, decode_utf16, fixed_body, split_text, split_word};
use crate::error::LucaError;
use crate::profile::ResourceIndex;
use crate::script::{self, opcode::Sem, profile::ScriptProfile};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ScriptTables {
    pub(crate) extension: Option<crate::extensions::Extension>,
    pub(crate) scissor_first: Option<u16>,
    pub(crate) mask_source_group: Option<u8>,
    pub(crate) motion_presets: BTreeMap<u16, crate::scene::motion::Preset>,
    pub(crate) motion_programs: BTreeMap<u16, crate::scene::motion::curves::Program>,
    pub(crate) strips: BTreeMap<u16, crate::scene::frames::Strip>,
    pub(crate) completion_counter: Vec<u16>,
    pub(crate) live_skip: Option<u16>,
    pub(crate) symbols: BTreeMap<String, u16>,
    pub(crate) titles: BTreeMap<i16, String>,
    pub(crate) collection: BTreeMap<i16, String>,
    pub(crate) labels: BTreeMap<u32, BTreeMap<String, u32>>,
    pub(crate) scenarios: std::collections::BTreeSet<i32>,
    pub(crate) shared_banks: Vec<std::ops::RangeInclusive<u16>>,
    pub(crate) capacities: BTreeMap<u16, [u16; TEXT_SLOTS]>,
    pub(crate) strings: BTreeMap<(u16, u16), StringVar>,
    pub(crate) flag_counts: BTreeMap<u16, [u16; 4]>,
    pub(crate) triangles: BTreeMap<u16, Vec<[[i16; 2]; 3]>>,
    pub(crate) shakes: BTreeMap<u16, Vec<i16>>,
}

fn invalid(why: &str) -> LucaError {
    LucaError::Invalid(why.to_owned())
}

fn words<const N: usize>(body: &[u8]) -> Result<[u16; N], LucaError> {
    let (data, tail) = body.as_chunks::<2>();
    if !tail.is_empty() || data.len() != N {
        return Err(invalid("unexpected declaration width"));
    }
    Ok(std::array::from_fn(|i| u16::from_le_bytes(data[i])))
}

pub(super) fn text_entry(body: &[u8]) -> Result<(String, u16, [String; TEXT_SLOTS]), LucaError> {
    let (name, rest) = decode_signed_label(body)?;
    let (id, mut rest) = split_word(rest).ok_or_else(|| invalid("missing VARSTR_SET slot"))?;
    if !(0xc9..0xc9 + 10_000).contains(&id) {
        return Err(invalid("VARSTR_SET slot outside string table"));
    }
    let mut texts: [String; TEXT_SLOTS] = Default::default();
    for text in &mut texts {
        let (bytes, tail) = split_text(rest)?.ok_or_else(|| invalid("invalid VARSTR_SET text"))?;
        *text = decode_utf16(bytes)?;
        rest = tail;
    }
    if !rest.is_empty() {
        return Err(invalid("trailing VARSTR_SET operands"));
    }
    Ok((name, id, texts))
}

impl ScriptTables {
    pub(crate) fn read_labels(&mut self, data: &[u8]) -> Result<(), LucaError> {
        let decoded = crate::save::native::unpack_lzw_entry(data)
            .map_err(|_| invalid("invalid script label container"))?;
        let text =
            std::str::from_utf8(&decoded).map_err(|_| invalid("invalid UTF-8 script labels"))?;
        let mut labels = BTreeMap::new();
        for (slot, row) in text.lines().enumerate() {
            if row.is_empty() {
                continue;
            }
            if slot == 0 {
                return Err(invalid("missing reserved script label row"));
            }
            let mut entries = BTreeMap::new();
            for field in row.split(',').filter(|v| !v.is_empty()) {
                let (name, rest) = field
                    .rsplit_once(':')
                    .ok_or_else(|| invalid("missing label separator"))?;
                let (target, line) = rest
                    .split_once('(')
                    .ok_or_else(|| invalid("missing label location"))?;
                let offset = target
                    .parse::<u32>()
                    .map_err(|_| invalid("invalid label target"))?;
                line.strip_suffix(')')
                    .and_then(|s| s.parse::<u32>().ok())
                    .ok_or_else(|| invalid("invalid label line"))?;
                if !name.is_empty() {
                    entries.insert(name.to_owned(), offset);
                }
            }
            labels.insert(slot as u32, entries);
        }
        self.labels = labels;
        Ok(())
    }

    pub(crate) fn bind_extension(
        &mut self,
        extension: crate::extensions::Extension,
        bytes: &[u8],
    ) -> Result<(), LucaError> {
        self.symbols = Self::symbol_ids(bytes)?;
        self.extension = Some(extension);
        Ok(())
    }

    pub(crate) fn symbol_ids(bytes:&[u8]) -> Result<BTreeMap<String,u16>,LucaError> {
        let mut symbols = BTreeMap::new();
        let mut rest = bytes;
        while !rest.is_empty() {
            let (id, data) = split_word(rest).ok_or_else(|| invalid("truncated variable id"))?;
            let length = data
                .iter()
                .position(|&b| b == 0)
                .ok_or_else(|| invalid("unterminated variable name"))?;
            let name = std::str::from_utf8(&data[..length])
                .map_err(|_| invalid("invalid UTF-8 variable name"))?;
            if name.is_empty() || symbols.insert(name.to_owned(), id).is_some() {
                return Err(invalid("empty or duplicate named variable"));
            }
            rest = &data[length + 1..];
        }
        Ok(symbols)
    }

    pub(crate) fn add_shared_banks(
        &mut self,
        counts: &[u8],
        selected: &[[u16; 2]],
    ) -> Result<(), LucaError> {
        let mut ranges = Vec::new();
        for &[first, word] in selected {
            let pos = usize::from(word) * 2;
            let raw = counts
                .get(pos..pos + 2)
                .ok_or_else(|| invalid("missing variable count"))?;
            let Some(offset) = u16::from_le_bytes([raw[0], raw[1]]).checked_sub(1) else {
                continue;
            };
            let last = first
                .checked_add(offset)
                .ok_or_else(|| invalid("variable bank overflows"))?;
            ranges.push(first..=last);
        }
        self.shared_banks = ranges;
        Ok(())
    }

    pub(crate) fn shared(&self, id: u16) -> bool {
        self.shared_banks.iter().any(|range| range.contains(&id))
    }

    pub(crate) fn load(index: &ResourceIndex, profile: &ScriptProfile) -> Result<Self, LucaError> {
        let mut result = Self::default();
        if profile.is_second_recorded_variant() {
            return Ok(result);
        }
        for name in ["_varstr", "_arflag", "_shakelist", "_scissor_trianglelist"] {
            let bytes = match index.entry_bytes(name) {
                Ok(bytes) => bytes,
                Err(LucaError::NotFound | LucaError::EmptyEntry) => continue,
                Err(error) => return Err(error),
            };
            let script = script::decode(&bytes)?;
            for op in script.instructions() {
                let body = fixed_body(op)?;
                let sem = profile.semantic(op.opcode);
                match (name, sem) {
                    ("_varstr", Some(Sem::VarStrAlloc)) => {
                        let [id, a, b, c] = words(body)?;
                        if !(0x65..0xc9).contains(&id)
                            || result.capacities.insert(id, [a, b, c]).is_some()
                        {
                            return Err(invalid("invalid or duplicate VARSTR_ALLOC"));
                        }
                    }
                    ("_varstr", Some(Sem::VarStrSet)) => {
                        let (owner, id, texts) = text_entry(body)?;
                        let slot = index
                            .script_slot(&owner)
                            .and_then(|n| u16::try_from(n).ok())
                            .ok_or_else(|| {
                                invalid("VARSTR_SET owner does not resolve to a script")
                            })?;
                        result.define_string(slot, id, texts)?;
                    }
                    ("_arflag", Some(Sem::Arflagset)) => {
                        let [slot, a, b, c, d] = words(body)?;
                        let counts = [a, b, c, d];
                        if slot == 0
                            || counts.iter().any(|n| *n > 0x4000)
                            || result.flag_counts.insert(slot, counts).is_some()
                        {
                            return Err(invalid("invalid or duplicate flag declaration"));
                        }
                    }
                    ("_shakelist", Some(Sem::ShakelistSet)) => result.define_shake(body)?,
                    ("_scissor_trianglelist", Some(Sem::ScissorTriangleListSet)) => {
                        result.define_triangles(body)?
                    }
                    _ => return Err(invalid("unexpected opcode in script declaration table")),
                }
            }
        }
        Ok(result)
    }

    fn define_string(
        &mut self,
        slot: u16,
        id: u16,
        texts: [String; TEXT_SLOTS],
    ) -> Result<(), LucaError> {
        let key = (slot, id);
        if self.strings.contains_key(&key) {
            return Err(invalid("duplicate local text in the same script"));
        }
        self.strings.insert(key, StringVar::from_texts(texts));
        Ok(())
    }

    pub(super) fn define_triangles(&mut self, body: &[u8]) -> Result<(), LucaError> {
        let (header, coordinates) = body
            .split_at_checked(4)
            .ok_or_else(|| invalid("missing scissor list header"))?;
        let [id, count] = words(header)?;
        let (triangles, trailing) = coordinates.as_chunks::<12>();
        if !trailing.is_empty() || triangles.len() != usize::from(count) {
            return Err(invalid(
                "scissor triangle count disagrees with coordinate data",
            ));
        }
        self.triangles.insert(
            id,
            triangles
                .iter()
                .map(|tri| {
                    std::array::from_fn(|i| {
                        std::array::from_fn(|j| {
                            let pos = 4 * i + 2 * j;
                            i16::from_le_bytes([tri[pos], tri[pos + 1]])
                        })
                    })
                })
                .collect(),
        );
        Ok(())
    }

    pub(super) fn define_shake(&mut self, body: &[u8]) -> Result<(), LucaError> {
        let (id, bytes) = split_word(body).ok_or_else(|| invalid("missing SHAKELIST_SET index"))?;
        let (values, trailing) = bytes.as_chunks::<2>();
        if !trailing.is_empty() || values.is_empty() {
            return Err(invalid("invalid SHAKELIST_SET data"));
        }
        self.shakes
            .insert(id, values.iter().copied().map(i16::from_le_bytes).collect());
        Ok(())
    }

    pub(crate) fn contains_tag(&self, slot: u16, tag: u16) -> bool {
        self.flag_counts
            .get(&slot)
            .is_some_and(|counts| (tag & 0x3fff) < counts[usize::from(tag >> 14)])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::state::State;
    use std::sync::Arc;

    #[test]
    fn owner_resolves_duplicate_ids_across_a_snapshot() {
        let mut tables = ScriptTables::default();
        tables.capacities.insert(101, [3, 3, 3]);
        for (slot, name) in [(2, "one"), (3, "two")] {
            tables
                .define_string(slot, 201, [name.into(), "en".into(), "zh".into()])
                .unwrap();
        }
        assert!(tables.define_string(2, 201, Default::default()).is_err());
        let tables = Arc::new(tables);
        let mut state = State::new();
        state.bind_tables(Arc::clone(&tables));
        state.set_script_pair(1, 2, 201);
        assert_eq!(state.text(1, 0), Some("one"));
        state.set_script_pair(1, 3, 201);
        let mut restored = State::from_snapshot(state.snapshot());
        assert_eq!(restored.text(1, 0), None);
        restored.bind_tables(tables);
        assert_eq!(restored.text(1, 0), Some("two"));
        assert_eq!(restored.text(1, 2), Some("zh"));
        assert!(
            restored
                .set_text(101, ["long".into(), "".into(), "".into()])
                .is_err()
        );
        restored.set_script_pair(1, 4, 201);
        assert_eq!(restored.text(1, 0), None);
    }

    #[test]
    fn group_boundaries_and_shared_counts_are_checked() {
        let mut tables = ScriptTables::default();
        tables.flag_counts.insert(4, [1, 17, 0, 2]);
        assert!(tables.contains_tag(4, 0));
        assert!(!tables.contains_tag(4, 1));
        assert!(tables.contains_tag(4, 0x4010));
        assert!(!tables.contains_tag(4, 0x4011));
        assert!(!tables.contains_tag(4, 0x8000));
        assert!(tables.contains_tag(4, 0xc001));
        assert!(!tables.contains_tag(5, 0xc001));
        tables
            .add_shared_banks(&[0, 0, 3, 0], &[[91, 0], [10, 1]])
            .unwrap();
        assert!(tables.shared(10) && tables.shared(12));
        assert!(!tables.shared(13) && !tables.shared(91));
        assert!(tables.add_shared_banks(&[2, 0], &[[u16::MAX, 0]]).is_err());
        assert!(tables.add_shared_banks(&[2, 0], &[[7, 1]]).is_err());
        assert!(tables.shared(10));
    }

    #[test]
    fn triangle_decode_checks_count_before_overwriting_geometry() {
        let mut tables = ScriptTables::default();
        let bytes = [3, 0, 1, 0, 0xff, 0xff, 0, 0, 20, 0, 0, 0, 20, 0, 10, 0];
        tables.define_triangles(&bytes).unwrap();
        assert!(tables.define_triangles(&bytes[..14]).is_err());
        assert_eq!(tables.triangles[&3], vec![[[-1, 0], [20, 0], [20, 10]]]);
    }
}
