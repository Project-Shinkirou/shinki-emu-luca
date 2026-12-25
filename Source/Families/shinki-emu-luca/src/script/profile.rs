//! Script face of the active engine profile.
//!
//! A profile pairs the engine's own opcode mnemonic table with the operand
//! layout variant used by its compiler. Nothing in the VM or the operand
//! decoders keys on a fixed opcode number: an instruction is identified by its
//! mnemonic in the active table, so a title whose engine table renumbers or
//! extends the mnemonics runs on the same code.
//!
//! The default profile is the recorded reference table. An external profile
//! file can be selected through `SHINKI_LUCA_PROFILE`; its JSON shape is
//! `{"opcodes": ["EQU", ...], "text_slots": 3}` where the list index is the
//! opcode number and `text_slots` is 1 or 3.

use std::path::Path;

use serde::Deserialize;

use crate::error::LucaError;
use crate::exe::EngineProfile;
use crate::script::opcode::{self, Sem, Table};

/// Environment variable naming an external profile JSON file.
pub const PROFILE_ENV: &str = "SHINKI_LUCA_PROFILE";

/// Operand layout of the message-family text slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScriptLayout {
    /// Number of language text slots carried by `MESSAGE`, `SELECT` and
    /// `LOG_BEGIN`: 3 for the multilingual layout, 1 for the single-slot
    /// layout.
    pub text_slots: u8,
}

impl ScriptLayout {
    /// Japanese, English and Chinese slots.
    pub const MULTILINGUAL: Self = Self { text_slots: 3 };
    /// One Japanese slot.
    pub const SINGLE: Self = Self { text_slots: 1 };

    pub fn new(text_slots: u8) -> Result<Self, LucaError> {
        if matches!(text_slots, 1 | 3) {
            Ok(Self { text_slots })
        } else {
            Err(LucaError::Invalid(format!(
                "profile text_slots must be 1 or 3, got {text_slots}"
            )))
        }
    }

    pub fn is_single(self) -> bool {
        self.text_slots == 1
    }
}

impl Default for ScriptLayout {
    fn default() -> Self {
        Self::MULTILINGUAL
    }
}

/// Optional wait-scan exceptions carried by an executable-keyed profile.
/// An absent field means no exception is applied.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScriptBehavior {
    pub imagedload_skip: Option<u8>,
    pub wait_scan_low: Option<(u8, u8)>,
    pub wait_scan_extra_transparent: Vec<u8>,
    pub extended_operands: bool,
}

/// Engine table plus operand layout used by every script decoder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptProfile {
    table: Table,
    layout: ScriptLayout,
    behavior: ScriptBehavior,
}

impl Default for ScriptProfile {
    fn default() -> Self {
        Self {
            table: Table::default(),
            layout: ScriptLayout::MULTILINGUAL,
            behavior: ScriptBehavior::default(),
        }
    }
}

impl ScriptProfile {
    pub fn new(table: Table, layout: ScriptLayout) -> Self {
        Self {
            table,
            layout,
            behavior: ScriptBehavior::default(),
        }
    }

    pub fn from_names(names: &[String], layout: ScriptLayout) -> Self {
        Self {
            table: Table::from_names(names),
            layout,
            behavior: ScriptBehavior::default(),
        }
    }

    pub fn with_behavior(mut self, behavior: ScriptBehavior) -> Self {
        self.behavior = behavior;
        self
    }

    pub fn set_behavior(&mut self, behavior: ScriptBehavior) {
        self.behavior = behavior;
    }

    pub fn behavior(&self) -> &ScriptBehavior {
        &self.behavior
    }

    pub fn imagedload_skip_word(&self) -> Option<u8> {
        self.behavior.imagedload_skip
    }

    pub fn wait_scan_low_range(&self) -> Option<(u8, u8)> {
        self.behavior.wait_scan_low
    }

    pub fn wait_scan_extra_transparent(&self) -> &[u8] {
        &self.behavior.wait_scan_extra_transparent
    }

    pub fn table(&self) -> &Table {
        &self.table
    }

    pub fn layout(&self) -> ScriptLayout {
        self.layout
    }

    /// Whether the executable keyed profile selects the extended operand
    /// layout for the active instruction table.
    pub fn is_second_recorded_variant(&self) -> bool {
        self.behavior.extended_operands
    }

    /// Semantic slot of an opcode under the active engine table.
    pub fn semantic(&self, opcode: u8) -> Option<Sem> {
        self.table.semantic(opcode)
    }

    /// Load a profile from a JSON file.
    pub fn load(path: &Path) -> Result<Self, LucaError> {
        let bytes = std::fs::read(path)?;
        Self::parse(&bytes)
    }

    /// Parse profile JSON bytes.
    pub fn parse(bytes: &[u8]) -> Result<Self, LucaError> {
        #[derive(Deserialize)]
        struct File {
            opcodes: Vec<String>,
            #[serde(default)]
            text_slots: Option<u8>,
            #[serde(default)]
            imagedload_skip: Option<u8>,
            #[serde(default)]
            wait_scan_low: Option<[u8; 2]>,
            #[serde(default)]
            wait_scan_extra_transparent: Option<Vec<u8>>,
            #[serde(default)]
            extended_operands: Option<bool>,
        }

        let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
        let file: File = serde_json::from_slice(bytes)
            .map_err(|error| LucaError::Invalid(format!("profile JSON: {error}")))?;
        if file.opcodes.len() > 256 {
            return Err(LucaError::Invalid(format!(
                "profile lists {} opcode names, more than the 256 opcode space",
                file.opcodes.len()
            )));
        }
        if file.opcodes.iter().any(|name| name.is_empty()) {
            return Err(LucaError::Invalid(
                "profile opcode name is empty".to_string(),
            ));
        }
        let layout = match file.text_slots {
            Some(slots) => ScriptLayout::new(slots)?,
            None => ScriptLayout::MULTILINGUAL,
        };
        let wait_scan_low = match file.wait_scan_low {
            Some([low, high]) if low > high => {
                return Err(LucaError::Invalid(
                    "profile wait_scan_low must be low <= high".to_owned(),
                ));
            }
            Some([low, high]) => Some((low, high)),
            None => None,
        };
        let behavior = ScriptBehavior {
            imagedload_skip: file.imagedload_skip,
            wait_scan_low,
            wait_scan_extra_transparent: file.wait_scan_extra_transparent.unwrap_or_default(),
            extended_operands: file.extended_operands.unwrap_or(false),
        };
        Ok(Self::from_names(&file.opcodes, layout).with_behavior(behavior))
    }

    /// Profile named by [`PROFILE_ENV`] when the variable is set.
    pub fn try_from_env() -> Result<Option<Self>, LucaError> {
        match std::env::var(PROFILE_ENV) {
            Ok(path) if !path.is_empty() => Self::load(Path::new(&path)).map(Some),
            _ => Ok(None),
        }
    }

    /// Profile named by [`PROFILE_ENV`], or the default profile when unset.
    pub fn from_env() -> Result<Self, LucaError> {
        Ok(Self::try_from_env()?.unwrap_or_default())
    }

    /// Profile built from the executable's own mnemonic table and the given
    /// operand layout. An executable without a table leaves the profile
    /// empty rather than assuming another build's instruction set.
    pub fn from_engine_profile(profile: &EngineProfile, layout: ScriptLayout) -> Self {
        match profile.opcode_table() {
            Some(table) => Self::new(table, layout),
            None => Self::default(),
        }
    }
}

/// Whether `name` is a mnemonic this core assigns semantics to.
pub fn handles(name: &str) -> bool {
    opcode::semantic_from_name(name).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_renumbers_by_name_not_number() {
        // Take the default table and rotate the mnemonic list by two slots so
        // every opcode number changes while the names stay the same.
        let mut names: Vec<String> = opcode::DEFAULT
            .iter()
            .map(|entry| entry.name.to_owned())
            .collect();
        names.rotate_right(2);
        let profile = ScriptProfile::from_names(&names, ScriptLayout::MULTILINGUAL);
        let message = opcode::DEFAULT
            .iter()
            .find(|entry| entry.name == "MESSAGE")
            .expect("recorded table has MESSAGE");
        assert_eq!(profile.semantic(message.opcode + 2), Some(Sem::Message));
        assert_eq!(profile.semantic(message.opcode), Some(Sem::ShakelistSet));
    }

    #[test]
    fn profile_json_round_trips_and_validates_slots() {
        let json = br#"{"opcodes":["EQU","MESSAGE","WAIT"],"text_slots":1}"#;
        let profile = ScriptProfile::parse(json).expect("valid profile");
        assert_eq!(profile.layout(), ScriptLayout::SINGLE);
        assert_eq!(profile.semantic(0), Some(Sem::Eq));
        assert_eq!(profile.semantic(1), Some(Sem::Message));
        assert_eq!(profile.semantic(2), Some(Sem::Wait));
        assert_eq!(profile.semantic(3), None);
        assert!(
            ScriptProfile::parse(br#"{"opcodes":[],"text_slots":2}"#).is_err(),
            "unsupported slot count is rejected"
        );
        assert!(ScriptProfile::parse(br#"{"opcodes":[""]}"#).is_err());
        let mut bom = vec![0xef, 0xbb, 0xbf];
        bom.extend_from_slice(json);
        assert_eq!(
            ScriptProfile::parse(&bom).expect("BOM prefixed profile"),
            profile
        );
    }

}
