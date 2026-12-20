//! Audio parameter tables and music/voice entry catalogs.
//!
//! `PARAM*.PAK` carries the engine's voice, character-volume and SE tables.
//! The module interprets only the fields whose framing is recorded in the
//! specification: voice count, adjustment bytes, character bitmasks, flag
//! words, the opaque extra-voice table and the framed `_se_used` /
//! `_movie_adjust` / `_music_adjust` rows. Fields whose meaning is `[open]`
//! stay raw and are never converted into guessed gain values.

use std::collections::BTreeSet;

use crate::error::LucaError;
use crate::exe::EngineProfile;
use crate::param::{self, NamedAdjustRecord, ParamPayload, SeUsedRecord, VoiceParamTable};
use crate::profile::{AudioWordKind, ResourceIndex};

pub const VOICE_PARAM_TABLE: &str = "_voice_param";
pub const CHAR_VOLUME_TABLE: &str = "_char_volume";
pub const SE_USED_TABLE: &str = "_se_used";
pub const SE_ADJUST_TABLE: &str = "_se_adjust";
pub const MOVIE_ADJUST_TABLE: &str = "_movie_adjust";
pub const MUSIC_ADJUST_TABLE: &str = "_music_adjust";
const BASE_TABLE_NAMES: [&str; 6] = [
    VOICE_PARAM_TABLE,
    CHAR_VOLUME_TABLE,
    SE_USED_TABLE,
    SE_ADJUST_TABLE,
    MOVIE_ADJUST_TABLE,
    MUSIC_ADJUST_TABLE,
];
const MAX_CATALOG_ISSUES: usize = 64;

/// One voice entry addressed by its engine voice word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoiceEntry {
    /// Zero-based position in the catalog (base voices first, then extras).
    pub index: usize,
    /// Engine voice word; also the package entry id for the voice stream.
    pub word: u32,
    /// Whether the entry comes from the opaque extra-voice table.
    pub extra: bool,
    /// Primary character when the mask names exactly one recorded character.
    pub character: Option<usize>,
    /// Raw character bitmask (zero for extra voices).
    pub mask: u64,
    /// Raw per-voice adjustment byte.
    pub adjustment: i8,
    /// Raw per-voice flag word.
    pub flags: u16,
}

/// Voice table decoded from `_voice_param`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VoiceCatalog {
    pub characters: u32,
    pub columns: u32,
    pub declared_columns: bool,
    pub names: Vec<String>,
    pub header_tag: u32,
    pub voices: u32,
    pub adjustments: Vec<i8>,
    pub character_masks: Vec<u64>,
    pub mask_bytes: usize,
    pub voice_flags: Vec<u16>,
    pub extra_voice_id_start: u32,
    pub extra_voice_count: u32,
    pub extra_opaque_bytes: usize,
    pub masks_distinct: usize,
    pub adjust_nonzero: usize,
    pub flags_nonzero: usize,
    pub classified: usize,
    pub unclassified: usize,
    pub character_counts: Vec<usize>,
    primary_characters: Vec<i16>,
}

impl VoiceCatalog {
    pub fn from_table(table: &VoiceParamTable) -> Self {
        let voices = table.voices as usize;
        let characters = table.characters as usize;
        let mut primary_characters = Vec::with_capacity(voices);
        let mut character_counts = vec![0usize; characters];
        let mut classified = 0usize;
        for index in 0..voices {
            let mask = table.character_masks.get(index).copied().unwrap_or(0);
            let primary = if mask.count_ones() == 1 {
                let bit = mask.trailing_zeros() as usize;
                if bit < characters {
                    character_counts[bit] = character_counts[bit].saturating_add(1);
                    classified += 1;
                    Some(bit)
                } else {
                    None
                }
            } else {
                None
            };
            primary_characters.push(
                primary
                    .and_then(|value| i16::try_from(value).ok())
                    .unwrap_or(-1),
            );
        }
        let masks: BTreeSet<u64> = table.character_masks.iter().copied().collect();
        Self {
            characters: table.characters,
            columns: table.name_columns,
            declared_columns: table.declared_columns,
            names: table.names.clone(),
            header_tag: table.header_tag,
            voices: table.voices,
            adjustments: table.adjustments.clone(),
            character_masks: table.character_masks.clone(),
            mask_bytes: table.mask_bytes,
            voice_flags: table.voice_flags.clone(),
            extra_voice_id_start: table.extra_voice_id_start,
            extra_voice_count: table.extra_voice_count,
            extra_opaque_bytes: table.extra_opaque.len(),
            masks_distinct: masks.len(),
            adjust_nonzero: table.adjustments.iter().filter(|value| **value != 0).count(),
            flags_nonzero: table.voice_flags.iter().filter(|value| **value != 0).count(),
            classified,
            unclassified: voices.saturating_sub(classified),
            character_counts,
            primary_characters,
        }
    }

    pub fn base_voices(&self) -> usize {
        self.voices as usize
    }

    pub fn total_voices(&self) -> usize {
        self.base_voices()
            .saturating_add(self.extra_voice_count as usize)
    }

    pub fn character_name(&self, character: usize, column: usize) -> Option<&str> {
        let columns = self.columns as usize;
        if columns == 0 || character >= self.characters as usize || column >= columns {
            return None;
        }
        self.names.get(character.saturating_mul(columns).saturating_add(column))
            .map(String::as_str)
    }

    pub fn entry(&self, index: usize) -> Option<VoiceEntry> {
        if index < self.base_voices() {
            let mask = self.character_masks.get(index).copied().unwrap_or(0);
            let primary = self.primary_characters.get(index).copied().unwrap_or(-1);
            Some(VoiceEntry {
                index,
                word: u32::try_from(index).ok()?.checked_add(1)?,
                extra: false,
                character: usize::try_from(primary).ok(),
                mask,
                adjustment: self.adjustments.get(index).copied().unwrap_or(0),
                flags: self.voice_flags.get(index).copied().unwrap_or(0),
            })
        } else {
            let extra_index = index.checked_sub(self.base_voices())?;
            if extra_index >= self.extra_voice_count as usize {
                return None;
            }
            let offset = u32::try_from(extra_index).ok()?;
            Some(VoiceEntry {
                index,
                word: self.extra_voice_id_start.checked_add(offset)?,
                extra: true,
                character: None,
                mask: 0,
                adjustment: 0,
                flags: 0,
            })
        }
    }

    pub fn word_for_index(&self, index: usize) -> Option<u32> {
        self.entry(index).map(|entry| entry.word)
    }

    pub fn summary(&self) -> String {
        format!(
            "voice_chars={} voice_columns={} declared_columns={} voice_names={} voices={} extra_voices={} extra_bytes={} masks_distinct={} adjust_nonzero={} flags_nonzero={} classified={} unclassified={}",
            self.characters,
            self.columns,
            self.declared_columns,
            self.names.len(),
            self.voices,
            self.extra_voice_count,
            self.extra_opaque_bytes,
            self.masks_distinct,
            self.adjust_nonzero,
            self.flags_nonzero,
            self.classified,
            self.unclassified,
        )
    }
}

/// Parsed audio parameter tables found below the resource root.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AudioParamCatalog {
    pub voice: VoiceCatalog,
    pub char_volume: Vec<u32>,
    pub se_used: Vec<SeUsedRecord>,
    pub se_adjust: Vec<u16>,
    pub movie_adjust: Vec<NamedAdjustRecord>,
    pub music_adjust: Vec<NamedAdjustRecord>,
    pub parsed_tables: usize,
    pub invalid_tables: usize,
    pub missing_tables: usize,
    pub voice_present: bool,
    pub issues: Vec<&'static str>,
}

impl AudioParamCatalog {
    pub fn discover(index: &ResourceIndex, _profile: Option<&EngineProfile>) -> Self {
        let mut catalog = Self::default();
        let present: BTreeSet<String> = index.named_entries().into_iter().collect();
        for name in BASE_TABLE_NAMES {
            if !present.contains(name) {
                catalog.missing_tables += 1;
                continue;
            }
            let bytes = match index.entry_bytes(name) {
                Ok(bytes) => bytes,
                Err(LucaError::NotFound) => {
                    catalog.missing_tables += 1;
                    continue;
                }
                Err(_) => {
                    catalog.invalid_tables += 1;
                    catalog.note_issue("unreadable param entry");
                    continue;
                }
            };
            let table = match param::parse_entry(0, Some(name), &bytes) {
                Ok(table) => table,
                Err(_) => {
                    catalog.invalid_tables += 1;
                    catalog.note_issue("invalid param table");
                    continue;
                }
            };
            let accepted = match (name, table.payload) {
                (VOICE_PARAM_TABLE, ParamPayload::VoiceParam(voice)) => {
                    catalog.voice = VoiceCatalog::from_table(&voice);
                    catalog.voice_present = true;
                    true
                }
                (CHAR_VOLUME_TABLE, ParamPayload::CharVolume { words }) => {
                    catalog.char_volume = words;
                    true
                }
                (SE_USED_TABLE, ParamPayload::SeUsed { records }) => {
                    catalog.se_used = records;
                    true
                }
                (SE_ADJUST_TABLE, ParamPayload::SeAdjust { words }) => {
                    catalog.se_adjust = words;
                    true
                }
                (MOVIE_ADJUST_TABLE, ParamPayload::NamedAdjust { records }) => {
                    catalog.movie_adjust = records;
                    true
                }
                (MUSIC_ADJUST_TABLE, ParamPayload::NamedAdjust { records }) => {
                    catalog.music_adjust = records;
                    true
                }
                _ => false,
            };
            if accepted {
                catalog.parsed_tables += 1;
            } else {
                catalog.invalid_tables += 1;
                catalog.note_issue("param table family mismatch");
            }
        }
        catalog
    }

    fn note_issue(&mut self, issue: &'static str) {
        if self.issues.len() < MAX_CATALOG_ISSUES {
            self.issues.push(issue);
        }
    }

    pub fn se_used_ids(&self, label: &str) -> Option<&[u32]> {
        self.se_used
            .iter()
            .find(|record| record.label == label)
            .map(|record| record.ids.as_slice())
    }

    pub fn se_adjust_row(&self, row: usize) -> Option<[u16; 2]> {
        let start = row.checked_mul(2)?;
        Some([
            *self.se_adjust.get(start)?,
            *self.se_adjust.get(start.checked_add(1)?)?,
        ])
    }

    pub fn movie_adjust_value(&self, key: &str) -> Option<u8> {
        self.movie_adjust
            .iter()
            .find(|record| record.key == key)
            .map(|record| record.value)
    }

    pub fn music_adjust_value(&self, key: &str) -> Option<u8> {
        self.music_adjust
            .iter()
            .find(|record| record.key == key)
            .map(|record| record.value)
    }

    pub fn se_used_ids_total(&self) -> usize {
        self.se_used.iter().map(|record| record.ids.len()).sum()
    }

    pub fn summary(&self) -> String {
        format!(
            "tables={} parsed={} invalid={} missing={} char_volume_words={} se_used_rows={} se_used_ids={} se_adjust_words={} movie_adjust_rows={} music_adjust_rows={} issues={} {}",
            self.parsed_tables + self.invalid_tables,
            self.parsed_tables,
            self.invalid_tables,
            self.missing_tables,
            self.char_volume.len(),
            self.se_used.len(),
            self.se_used_ids_total(),
            self.se_adjust.len(),
            self.movie_adjust.len(),
            self.music_adjust.len(),
            self.issues.len(),
            self.voice.summary(),
        )
    }
}

/// One music track discovered in a music package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MusicTrack {
    pub word: u32,
    pub package: String,
    pub name: String,
}

/// Music entries ordered by engine word.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MusicCatalog {
    pub tracks: Vec<MusicTrack>,
    pub packages: usize,
}

impl MusicCatalog {
    pub fn discover(index: &ResourceIndex) -> Self {
        let words = index.audio_words_of_kind(AudioWordKind::Music);
        let packages: BTreeSet<String> = words.iter().map(|word| word.package.clone()).collect();
        let tracks = words
            .into_iter()
            .map(|word| MusicTrack {
                word: word.word,
                package: word.package,
                name: word.name,
            })
            .collect();
        Self {
            tracks,
            packages: packages.len(),
        }
    }

    pub fn track(&self, index: usize) -> Option<&MusicTrack> {
        self.tracks.get(index)
    }

    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    pub fn index_of_word(&self, word: u32) -> Option<usize> {
        self.tracks.iter().position(|track| track.word == word)
    }

    pub fn summary(&self) -> String {
        let first = self.tracks.first().map_or(0, |track| track.word);
        let last = self.tracks.last().map_or(0, |track| track.word);
        format!(
            "music_tracks={} music_packages={} music_first={} music_last={}",
            self.tracks.len(),
            self.packages,
            first,
            last,
        )
    }
}
