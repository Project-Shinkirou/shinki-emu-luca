//! Sidecar state for long-lived script audio. Store asset ids and sample
//! positions, never PCM, encoded game data, or the player's device settings.
use super::{FadingVoice, Level, LoopPoint, Mixer, SE_OBJECT_CHANNELS, TrackSource, Voice};
use crate::error::LucaError;
use crate::profile::{AudioWordKind, ResourceIndex};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Gain {
    current: u32,
    target: u32,
    remaining: u64,
}

impl Gain {
    fn capture(level: Level) -> Self {
        let current = level.value_at(0);
        let (target, remaining) = level
            .ramp
            .map_or((current, 0), |r| (r.to, r.total.saturating_sub(r.elapsed)));
        Self {
            current: current.to_bits(),
            target: target.to_bits(),
            remaining,
        }
    }

    fn restore(self) -> Level {
        let mut level = Level::constant(super::sanitize(f32::from_bits(self.current)));
        level.set(super::sanitize(f32::from_bits(self.target)), self.remaining);
        level
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Cue {
    word: u32,
    frame: u64,
    region: Option<LoopPoint>,
    fade: Gain,
    stopping: bool,
}

impl Cue {
    fn capture(track: &FadingVoice) -> Option<Self> {
        let v = &track.voice;
        if v.dead {
            return None;
        }
        Some(Self {
            word: v.source.asset_word()?,
            frame: v.position,
            region: v.loop_point,
            fade: Gain::capture(track.fade),
            stopping: track.stopping,
        })
    }

    fn load(self, index: &ResourceIndex, domain: AudioWordKind) -> Result<Ready, LucaError> {
        if let Some(region) = self.region
            && (region.start >= region.end || self.frame > region.end)
        {
            return Err(LucaError::Invalid("invalid saved audio loop".into()));
        }
        let bytes = index
            .audio_bytes_for(self.word, domain)
            .ok_or(LucaError::NotFound)?;
        Ok(Ready {
            cue: self,
            bytes: Arc::new(bytes),
        })
    }
}

struct Ready {
    cue: Cue,
    bytes: Arc<Vec<u8>>,
}

impl Ready {
    fn restore(self) -> Option<FadingVoice> {
        let source = TrackSource::open_word(self.bytes, self.cue.word).ok()?;
        if source
            .track
            .total_frames()
            .is_some_and(|n| self.cue.frame > n)
        {
            return None;
        }
        let mut voice = Voice::new(Box::new(source), self.cue.region);
        // Decode on the mixer worker. Skipping in decoded sample units also
        // works for a wrapped Vorbis stream with no seek table.
        if !voice.discard_to(self.cue.frame) {
            return None;
        }
        Some(FadingVoice {
            voice,
            fade: self.cue.fade.restore(),
            stopping: self.cue.stopping,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioSnapshot {
    music: Option<Cue>,
    effects: [Option<Cue>; SE_OBJECT_CHANNELS],
    music_gain: Gain,
    effect_gains: [Gain; SE_OBJECT_CHANNELS],
}

pub struct AudioResume {
    music: Option<Ready>,
    effects: Vec<(usize, Ready)>,
    snapshot: AudioSnapshot,
}

impl AudioSnapshot {
    pub(crate) fn load(&self, index: &ResourceIndex) -> Result<AudioResume, LucaError> {
        let music = self
            .music
            .map(|cue| cue.load(index, AudioWordKind::Music))
            .transpose()?;
        let mut effects = Vec::new();
        for (i, cue) in self.effects.iter().copied().enumerate() {
            if let Some(cue) = cue {
                effects.push((i, cue.load(index, AudioWordKind::Se)?));
            }
        }
        Ok(AudioResume {
            music,
            effects,
            snapshot: self.clone(),
        })
    }
    pub(crate) fn channel_words(&self) -> [Option<u32>; SE_OBJECT_CHANNELS] {
        self.effects.map(|cue| cue.map(|x| x.word))
    }
}

impl Mixer {
    pub(crate) fn audio_snapshot(&self) -> AudioSnapshot {
        AudioSnapshot {
            music: self.bgms.last().and_then(Cue::capture),
            effects: std::array::from_fn(|i| {
                let track = self.se.get(i)?.as_ref()?;
                track.voice.loop_point?;
                Cue::capture(track)
            }),
            music_gain: Gain::capture(self.bgm_level),
            effect_gains: std::array::from_fn(|i| Gain::capture(self.se_levels[i])),
        }
    }

    pub(crate) fn restore_audio(&mut self, saved: Option<AudioResume>) {
        self.bgms.clear();
        self.stop_all_se();
        self.stop_voice();
        self.movie = None;
        self.bgm_level = Level::unity();
        self.se_levels.fill(Level::unity());
        let Some(saved) = saved else { return };
        self.bgm_level = saved.snapshot.music_gain.restore();
        for (channel, gain) in saved.snapshot.effect_gains.into_iter().enumerate() {
            self.se_levels[channel] = gain.restore();
        }
        if let Some(music) = saved.music {
            if let Some(track) = music.restore() {
                self.bgms.push(track);
            } else {
                self.underruns = self.underruns.saturating_add(1);
            }
        }
        for (channel, effect) in saved.effects {
            self.se[channel] = effect.restore();
            if self.se[channel].is_none() {
                self.underruns = self.underruns.saturating_add(1);
            }
        }
    }
}
