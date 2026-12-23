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
use crate::exe::profile::{
    IMAGELOAD_SKIP_A, IMAGELOAD_SKIP_B, WIPE_DURATIONS_A, WIPE_STYLES_A,
};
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

/// Engine table plus operand layout used by every script decoder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptProfile {
    table: Table,
    layout: ScriptLayout,
}

/// Observed `WIPE` operand words for a recorded engine variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WipeObservations {
    pub styles: &'static [u16],
    pub durations: &'static [u16],
}

impl Default for ScriptProfile {
    fn default() -> Self {
        Self {
            table: Table::default(),
            layout: ScriptLayout::MULTILINGUAL,
        }
    }
}

impl ScriptProfile {
    pub fn new(table: Table, layout: ScriptLayout) -> Self {
        Self { table, layout }
    }

    pub fn from_names(names: &[String], layout: ScriptLayout) -> Self {
        Self {
            table: Table::from_names(names),
            layout,
        }
    }

    pub fn table(&self) -> &Table {
        &self.table
    }

    pub fn layout(&self) -> ScriptLayout {
        self.layout
    }

    /// Whether the active mnemonic table is the second recorded variant
    /// (B table: `LOG_PAUSE` at 44 and `FFSTOP` at 51 instead of A's
    /// `LOG_BREAK` and `COUNTER_WAIT`).
    pub fn is_second_recorded_variant(&self) -> bool {
        self.table.name(44) == Some("LOG_PAUSE")
            || self.table.name(51) == Some("FFSTOP")
    }

    /// First `IMAGELOAD`/`IMAGEUPDATE` operand byte that lets the recorded
    /// wait scan skip the instruction without waiting (A=7, B=8).
    pub fn imagedload_skip_word(&self) -> u8 {
        if self.is_second_recorded_variant() {
            IMAGELOAD_SKIP_B
        } else {
            IMAGELOAD_SKIP_A
        }
    }

    /// Recorded opcode range whose remaining scene instructions set the wait
    /// scan's local wait: A `0x35..=0x6a`, B `0x34..=0x6a`.
    pub fn wait_scan_low_range(&self) -> (u8, u8) {
        if self.is_second_recorded_variant() {
            (0x34, 0x6a)
        } else {
            (0x35, 0x6a)
        }
    }

    /// Extra opcodes the first recorded variant skips transparently during
    /// wait scanning (A `0x40` and `0x41`; B has none).
    pub fn wait_scan_extra_transparent(&self) -> &'static [u8] {
        if self.is_second_recorded_variant() {
            &[]
        } else {
            &[0x40, 0x41]
        }
    }

    /// Observed `WIPE` style/duration words for this profile.
    ///
    /// Only the first recorded reference work has a complete observed set;
    /// `None` means the scenario has no recorded set and must not inherit the
    /// first work's constants. A `[open]` note is tracked for the second
    /// variant's complete set.
    pub fn wipe_observations(&self) -> Option<WipeObservations> {
        if self.is_second_recorded_variant() {
            None
        } else {
            Some(WipeObservations {
                styles: &WIPE_STYLES_A,
                durations: &WIPE_DURATIONS_A,
            })
        }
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
        Ok(Self::from_names(&file.opcodes, layout))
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
    /// operand layout. Falls back to the recorded default table when the
    /// executable carries no table.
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

    #[test]
    fn wait_scan_profile_constants_follow_the_mnemonic_table() {
        let first = ScriptProfile::default();
        assert_eq!(first.imagedload_skip_word(), IMAGELOAD_SKIP_A);
        assert_eq!(first.imagedload_skip_word(), 7);
        assert_eq!(first.wait_scan_low_range(), (0x35, 0x6a));
        assert_eq!(first.wait_scan_extra_transparent(), &[0x40, 0x41]);

        let mut names: Vec<String> = opcode::DEFAULT
            .iter()
            .map(|entry| entry.name.to_owned())
            .collect();
        names[44] = "LOG_PAUSE".to_owned();
        names[51] = "FFSTOP".to_owned();
        let second = ScriptProfile::from_names(&names, ScriptLayout::MULTILINGUAL);
        assert_eq!(second.imagedload_skip_word(), IMAGELOAD_SKIP_B);
        assert_eq!(second.imagedload_skip_word(), 8);
        assert_eq!(second.wait_scan_low_range(), (0x34, 0x6a));
        assert!(second.wait_scan_extra_transparent().is_empty());
    }

    #[test]
    fn wipe_observed_sets_remain_first_variant_only() {
        let first = ScriptProfile::default();
        let observed = first.wipe_observations().expect("A observed set");
        assert_eq!(observed.styles, &WIPE_STYLES_A);
        assert_eq!(observed.durations, &WIPE_DURATIONS_A);

        let mut names: Vec<String> = opcode::DEFAULT
            .iter()
            .map(|entry| entry.name.to_owned())
            .collect();
        names[44] = "LOG_PAUSE".to_owned();
        names[51] = "FFSTOP".to_owned();
        let second = ScriptProfile::from_names(&names, ScriptLayout::MULTILINGUAL);
        assert!(second.wipe_observations().is_none());
    }
}
