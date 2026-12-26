//! Pull-based 48 kHz stereo mixer.
//!
//! The script VM only records [`crate::vm::audio::AudioCommand`] values; this
//! module turns decoded Ogg streams and the recorded commands into interleaved
//! stereo `f32` frames at 48 kHz, the rate every reference stream reports
//! (`tasks/LUCA-SPEC.md` §6). The caller pulls frames and nothing here reads a
//! clock or sleeps.
//!
//! Loop points, the linear gain ramps used for fades, the half-float volume
//! encoding and the mapping of the `VOLUME` target byte are not recorded in the
//! reference work; they are working hypotheses of this layer and are marked
//! accordingly in `tasks/LUCA-SPEC.md` §4.18.

use std::sync::Arc;

use crate::audio::{self, Track};
use crate::error::LucaError;
use crate::vm::audio::Volume;

/// Sample rate of the mixer and of every recorded stream.
pub const SAMPLE_RATE: u32 = 48_000;
mod resume;
pub use resume::{AudioResume, AudioSnapshot};
/// Interleaved channel count of the mixer output.
pub const CHANNELS: usize = 2;
/// Legacy SE channel count (batch-volume table and original mixer API).
pub const SE_CHANNELS: usize = 16;
/// Addressable SE objects in the engine (`channel < 0x18`); additive
/// 24-slot mixer API keeps the legacy 16-channel methods unchanged.
pub const SE_OBJECT_CHANNELS: usize = crate::vm::audio::SE_CHANNEL_SLOTS as usize;
/// Convert a 60 Hz tick count to 48 kHz mixer frames through the recorded
/// integer millisecond truncation (`trunc(ticks*1000/60) * 48`).
pub fn fade_frames_from_ticks(ticks: u16) -> u64 {
    crate::vm::audio::ticks_to_frames(u64::from(ticks))
}
/// Frames processed per internal block, which bounds scratch memory.
const BLOCK_FRAMES: usize = 1024;

/// A stereo 48 kHz PCM producer pulled by the mixer.
///
/// `read` writes up to `out.len() / 2` interleaved frames and returns the
/// frames written; zero means the stream ended. `restart` rewinds to the first
/// frame and is only required by looping BGM voices.
pub trait Source {
    fn asset_word(&self) -> Option<u32> {None}
    fn read(&mut self, out: &mut [f32]) -> usize;

    fn restart(&mut self) -> bool {
        false
    }
}

/// Frames `[start, end)` replayed when a BGM stream reaches `end`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LoopPoint {
    /// First frame of the loop region, inclusive.
    pub start: u64,
    /// Frame after the end of the loop region.
    pub end: u64,
}

impl LoopPoint {
    /// Build a loop point, rejecting an empty or reversed region.
    pub fn new(start: u64, end: u64) -> Result<Self, LucaError> {
        if end <= start {
            return Err(LucaError::Invalid(format!(
                "loop point end {end} must be after start {start}"
            )));
        }
        Ok(Self { start, end })
    }
}

/// What happens when a new voice line starts while another is playing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceInterrupt {
    /// Cut the playing line at the current frame.
    Interrupt,
    /// Keep the playing line and drop the new request.
    Ignore,
    /// Mix both lines until they end.
    Mix,
}

/// Bus selected by the leading byte of a `VOLUME` record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VolumeTarget {
    /// Leading byte 0: background music.
    Bgm,
    /// Leading byte 1: sound effects on `channel`.
    Se,
    /// Any leading byte outside the two observed values.
    Other(u8),
}

impl VolumeTarget {
    /// Map the leading byte; 0 as BGM and 1 as SE is a hypothesis because the
    /// reference work carries no runtime sample (§4.10.6).
    pub fn from_byte(byte: u8) -> Self {
        match byte {
            0 => Self::Bgm,
            1 => Self::Se,
            other => Self::Other(other),
        }
    }
}

/// Decode an IEEE-754 binary16 bit pattern into an `f32`.
///
/// The level word of a `VOLUME` record matches half-float bit patterns for
/// 0.0–1.0 (`0x3c00` = 1.0, §4.10.6).
pub fn half_float(bits: u16) -> f32 {
    let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exponent = i32::from((bits >> 10) & 0x1f);
    let mantissa = f32::from(bits & 0x03ff);
    let magnitude = match exponent {
        0 => mantissa * (1.0 / 1024.0) * 2f32.powi(-14),
        31 => {
            if mantissa == 0.0 {
                f32::INFINITY
            } else {
                f32::NAN
            }
        }
        _ => (1.0 + mantissa / 1024.0) * 2f32.powi(exponent - 15),
    };
    sign * magnitude
}

/// A constant or ramped gain, sampled per frame within the current block.
#[derive(Clone, Copy, Debug)]
struct Ramp {
    from: f32,
    to: f32,
    elapsed: u64,
    total: u64,
}

impl Ramp {
    fn value_at(&self, frame: u64) -> f32 {
        let elapsed = self.elapsed.saturating_add(frame);
        if elapsed >= self.total {
            return self.to;
        }
        let progress = elapsed as f32 / self.total as f32;
        self.from + (self.to - self.from) * progress
    }
}

#[derive(Clone, Copy, Debug)]
struct Level {
    value: f32,
    ramp: Option<Ramp>,
}

impl Level {
    fn unity() -> Self {
        Self {
            value: 1.0,
            ramp: None,
        }
    }

    fn constant(value: f32) -> Self {
        Self { value, ramp: None }
    }

    fn value_at(&self, frame: u64) -> f32 {
        match self.ramp {
            Some(ramp) => ramp.value_at(frame),
            None => self.value,
        }
    }

    /// Ramp from the current value to `target` over `frames`; zero frames
    /// change the gain immediately.
    fn set(&mut self, target: f32, frames: u64) {
        let current = self.value_at(0);
        if frames == 0 || (target - current).abs() <= f32::EPSILON {
            self.value = target;
            self.ramp = None;
            return;
        }
        self.ramp = Some(Ramp {
            from: current,
            to: target,
            elapsed: 0,
            total: frames,
        });
    }

    /// Advance the ramp by the frames just rendered and land on the target
    /// when the ramp was the last one.
    fn advance(&mut self, frames: u64) {
        if let Some(ramp) = self.ramp.as_mut() {
            ramp.elapsed = ramp.elapsed.saturating_add(frames);
            if ramp.elapsed >= ramp.total {
                self.value = ramp.to;
                self.ramp = None;
            }
        }
    }

    fn settled_at(&self, value: f32) -> bool {
        self.ramp.is_none() && (self.value - value).abs() <= f32::EPSILON
    }
}

/// One playing stream with its loop region and stream position.
struct Voice {
    source: Box<dyn Source>,
    loop_point: Option<LoopPoint>,
    position: u64,
    dead: bool,
}

impl Voice {
    fn new(source: Box<dyn Source>, loop_point: Option<LoopPoint>) -> Self {
        Self {
            source,
            loop_point,
            position: 0,
            dead: false,
        }
    }

    fn is_dead(&self) -> bool {
        self.dead
    }

    /// Fill `out` with up to `out.len() / 2` frames, wrapping at the loop
    /// point when one is set. A stream that runs dry restarts; a failed
    /// restart is counted as an underrun so a broken decoder is visible.
    fn read_frames(&mut self, out: &mut [f32], underruns: &mut u64) -> usize {
        if self.dead {
            return 0;
        }
        let frames = out.len() / CHANNELS;
        let mut filled = 0usize;
        let mut stalls = 0u32;
        while filled < frames {
            let want = frames - filled;
            let limit = match self.loop_point {
                Some(point) => {
                    let remaining = point.end.saturating_sub(self.position);
                    remaining.min(want as u64) as usize
                }
                None => want,
            };
            if limit == 0 {
                if !self.wrap(underruns) {
                    self.dead = true;
                    break;
                }
                stalls += 1;
                if stalls > 2 {
                    *underruns = underruns.saturating_add(1);
                    self.dead = true;
                    break;
                }
                continue;
            }
            let slice = &mut out[filled * CHANNELS..(filled + limit) * CHANNELS];
            let reported = self.source.read(slice);
            let got = if reported > limit {
                *underruns = underruns.saturating_add(1);
                limit
            } else {
                reported
            };
            filled += got;
            self.position = self.position.saturating_add(got as u64);
            if got == 0 {
                if self.loop_point.is_some() {
                    if !self.wrap(underruns) {
                        self.dead = true;
                        break;
                    }
                    stalls += 1;
                    if stalls > 2 {
                        *underruns = underruns.saturating_add(1);
                        self.dead = true;
                        break;
                    }
                    continue;
                }
                self.dead = true;
                break;
            }
            stalls = 0;
        }
        filled
    }

    /// Rebuild the stream and skip forward to the loop start frame.
    fn wrap(&mut self, underruns: &mut u64) -> bool {
        let Some(point) = self.loop_point else {
            return false;
        };
        if !self.source.restart() {
            *underruns = underruns.saturating_add(1);
            return false;
        }
        self.position = 0;
        if self.discard_to(point.start) { return true; }
        *underruns = underruns.saturating_add(1);
        false
    }

    fn discard_to(&mut self, target:u64)->bool {
        let mut remaining = target.saturating_sub(self.position);
        let mut discard = [0.0f32; 256];
        while remaining > 0 {
            let chunk = remaining.min((discard.len() / CHANNELS) as u64) as usize;
            let got = self
                .source
                .read(&mut discard[..chunk * CHANNELS])
                .min(chunk);
            if got == 0 {
                return false;
            }
            remaining -= got as u64;
            self.position = self.position.saturating_add(got as u64);
        }
        true
    }
}

struct FadingVoice {
    voice: Voice,
    fade: Level,
    stopping: bool,
}

/// Pull-based mixer with one BGM crossfade set, [`SE_CHANNELS`] effect slots
/// and voice lines.
pub struct Mixer {
    pub(super) movie: Option<super::movie::MovieMix>,
    master: Level,
    user_bgm: Level,
    user_se: Level,
    bgm_level: Level,
    se_levels: Vec<Level>,
    voice_level: Level,
    bgms: Vec<FadingVoice>,
    se: Vec<Option<FadingVoice>>,
    voices: Vec<Voice>,
    voice_policy: VoiceInterrupt,
    underruns: u64,
    scratch: Vec<f32>,
}

impl Default for Mixer {
    fn default() -> Self {
        Self::new()
    }
}

impl Mixer {
    pub fn new() -> Self {
        Self {
            master: Level::unity(),
            user_bgm: Level::unity(),
            user_se: Level::unity(),
            movie: None,
            bgm_level: Level::unity(),
            se_levels: vec![Level::unity(); SE_OBJECT_CHANNELS],
            voice_level: Level::unity(),
            bgms: Vec::new(),
            se: (0..SE_OBJECT_CHANNELS).map(|_| None).collect(),
            voices: Vec::new(),
            voice_policy: VoiceInterrupt::Interrupt,
            underruns: 0,
            scratch: vec![0.0; BLOCK_FRAMES * CHANNELS],
        }
    }

    pub fn sample_rate(&self) -> u32 {
        SAMPLE_RATE
    }

    /// Number of frames an active stream failed to supply (broken decoder,
    /// failed loop restart, or an over-long read).
    pub fn underruns(&self) -> u64 {
        self.underruns
    }

    pub(super) fn active_channels(&self) -> (u32, usize) {
        let mask = self.se.iter().enumerate().fold(0, |mask, (index, entry)| {
            mask | (u32::from(entry.is_some()) << index)
        });
        (mask, self.voices.len())
    }

    pub fn set_master_volume(&mut self, volume: f32, frames: u64) {
        self.master.set(sanitize(volume), frames);
    }

    pub fn set_bgm_volume(&mut self, volume: f32, frames: u64) {
        self.user_bgm.set(sanitize(volume), frames);
    }

    pub fn set_output_se_volume(&mut self, volume: f32, frames: u64) {
        self.user_se.set(sanitize(volume), frames);
    }

    /// Set one legacy SE channel gain (`0..16`); an out-of-range channel
    /// returns `false`.
    pub fn set_se_volume(&mut self, channel: usize, volume: f32, frames: u64) -> bool {
        if channel >= SE_CHANNELS {
            return false;
        }
        let Some(level) = self.se_levels.get_mut(channel) else {
            return false;
        };
        level.set(sanitize(volume), frames);
        true
    }

    /// Set one SE object gain in the engine's 24-slot channel space.
    pub fn set_se_object_volume(&mut self, channel: usize, volume: f32, frames: u64) -> bool {
        if channel >= SE_OBJECT_CHANNELS {
            return false;
        }
        let Some(level) = self.se_levels.get_mut(channel) else {
            return false;
        };
        level.set(sanitize(volume), frames);
        true
    }

    pub fn set_voice_volume(&mut self, volume: f32, frames: u64) {
        self.voice_level.set(sanitize(volume), frames);
    }

    pub fn set_voice_policy(&mut self, policy: VoiceInterrupt) {
        self.voice_policy = policy;
    }

    pub fn voice_policy(&self) -> VoiceInterrupt {
        self.voice_policy
    }

    /// Apply a decoded `VOLUME` record: the level word is a half float and the
    /// optional duration uses the script clock, converted once at the mixer
    /// boundary. Target 1 with a negative/0xFF channel
    /// covers all 16 batch SE channels; other values target one channel.
    pub fn apply_volume(&mut self, volume: &Volume) {
        let level = sanitize(half_float(volume.level));
        let frames = fade_frames_from_ticks(volume.duration.unwrap_or(0));
        match crate::vm::audio::decode_volume_scope(volume.target, volume.channel) {
            crate::vm::audio::VolumeScope::Bgm => self.bgm_level.set(level, frames),
            crate::vm::audio::VolumeScope::SeSingle(channel) => {
                if let Some(level_slot) = self.se_levels.get_mut(usize::from(channel)) {
                    level_slot.set(level, frames);
                }
            }
            crate::vm::audio::VolumeScope::SeAll => {
                for level_slot in self
                    .se_levels
                    .iter_mut()
                    .take(usize::from(crate::vm::audio::SE_VOLUME_CHANNELS))
                {
                    level_slot.set(level, frames);
                }
            }
            crate::vm::audio::VolumeScope::Invalid => {}
        }
    }

    /// Start a background track, fading any playing track out over
    /// `fade_frames`. Zero fade stops the previous track immediately.
    pub fn play_bgm(
        &mut self,
        source: Box<dyn Source>,
        loop_point: Option<LoopPoint>,
        fade_frames: u64,
    ) {
        if fade_frames == 0 {
            self.bgms.clear();
        } else {
            for bgm in &mut self.bgms {
                if !bgm.stopping {
                    bgm.fade = Level::constant(bgm.fade.value_at(0) * self.bgm_level.value_at(0));
                }
                bgm.stopping = true;
                bgm.fade.set(0.0, fade_frames);
            }
        }
        self.bgm_level=Level::unity();
        let mut fade = Level::constant(if fade_frames == 0 { 1.0 } else { 0.0 });
        if fade_frames > 0 {
            fade.set(1.0, fade_frames);
        }
        self.bgms.push(FadingVoice {
            voice: Voice::new(source, loop_point),
            fade,
            stopping: false,
        });
    }

    /// Fade out every background track; zero fade removes them immediately.
    pub fn stop_bgm(&mut self, fade_frames: u64) {
        if fade_frames == 0 {
            self.bgms.clear();
            return;
        }
        for bgm in &mut self.bgms {
            if !bgm.stopping {
                bgm.fade = Level::constant(bgm.fade.value_at(0) * self.bgm_level.value_at(0));
            }
            bgm.stopping = true;
            bgm.fade.set(0.0, fade_frames);
        }
    }

    /// Play a one-shot effect on a legacy SE channel (`0..16`), replacing
    /// what was on that channel. Returns `false` for an out-of-range channel.
    pub fn play_se(&mut self, channel: usize, source: Box<dyn Source>) -> bool {
        channel < SE_CHANNELS && self.play_se_object(channel, source)
    }

    /// Play a one-shot effect on any engine SE object slot (`0..24`).
    pub fn play_se_object(&mut self, channel: usize, source: Box<dyn Source>) -> bool {
        self.start_effect(channel, source, None, 1.0, 0)
    }

    pub fn start_effect(&mut self, channel: usize, source: Box<dyn Source>,
        region: Option<LoopPoint>, volume: f32, frames: u64) -> bool {
        let Some(slot) = self.se.get_mut(channel) else {
            return false;
        };
        let mut fade = Level::constant(0.0);
        fade.set(sanitize(volume), frames);
        *slot = Some(FadingVoice { voice: Voice::new(source, region), fade, stopping: false });
        true
    }

    pub fn fade_effect(&mut self, channel: usize, frames: u64) -> bool {
        if frames == 0 {
            return self.stop_se_object(channel);
        }
        let Some(Some(slot)) = self.se.get_mut(channel) else {
            return false;
        };
        slot.fade.set(0.0, frames);
        slot.stopping = true;
        true
    }

    pub fn stop_se(&mut self, channel: usize) -> bool {
        if channel >= SE_CHANNELS {
            return false;
        }
        let Some(slot) = self.se.get_mut(channel) else {
            return false;
        };
        *slot = None;
        true
    }

    /// Stop any engine SE object slot (`0..24`).
    pub fn stop_se_object(&mut self, channel: usize) -> bool {
        if channel >= SE_OBJECT_CHANNELS {
            return false;
        }
        let Some(slot) = self.se.get_mut(channel) else {
            return false;
        };
        *slot = None;
        true
    }

    pub fn stop_all_se(&mut self) {
        for slot in &mut self.se {
            *slot = None;
        }
    }

    pub fn fade_all_se(&mut self, frames:u64) {
        for channel in 0..self.se.len() {
            self.fade_effect(channel,frames);
        }
    }

    /// Start a voice line according to the interruption policy. Returns `false`
    /// when the policy drops the request.
    pub fn play_voice(&mut self, source: Box<dyn Source>) -> bool {
        self.voices.retain(|voice| !voice.is_dead());
        match self.voice_policy {
            VoiceInterrupt::Interrupt => {
                self.voices.clear();
                self.voices.push(Voice::new(source, None));
                true
            }
            VoiceInterrupt::Ignore => {
                if self.voices.is_empty() {
                    self.voices.push(Voice::new(source, None));
                    true
                } else {
                    false
                }
            }
            VoiceInterrupt::Mix => {
                self.voices.push(Voice::new(source, None));
                true
            }
        }
    }

    pub fn stop_voice(&mut self) {
        self.voices.clear();
    }

    /// Pull `out.len() / 2` frames into `out`, interleaved stereo. Returns the
    /// frames written, which is always the requested count; missing channels
    /// mix as silence.
    pub fn pull(&mut self, out: &mut [f32]) -> usize {
        let total_frames = out.len() / CHANNELS;
        if !out.len().is_multiple_of(CHANNELS) {
            out[out.len() - 1] = 0.0;
        }
        let mut done = 0usize;
        while done < total_frames {
            let block = (total_frames - done).min(BLOCK_FRAMES);
            let slice = &mut out[done * CHANNELS..(done + block) * CHANNELS];
            self.render_block(slice);
            done += block;
        }
        total_frames
    }

    /// Allocate `frames` frames and pull them.
    pub fn render(&mut self, frames: usize) -> Vec<f32> {
        let mut out = vec![0.0; frames.saturating_mul(CHANNELS)];
        self.pull(&mut out);
        out
    }

    fn render_block(&mut self, out: &mut [f32]) {
        out.fill(0.0);
        let frames = out.len() / CHANNELS;
        let block = frames as u64;

        {
            let scratch = &mut self.scratch[..frames * CHANNELS];

            for bgm in &mut self.bgms {
                let written = bgm.voice.read_frames(scratch, &mut self.underruns);
                for frame in 0..written {
                    let script = if bgm.stopping {1.0} else {self.bgm_level.value_at(frame as u64)};
                    let gain = bgm.fade.value_at(frame as u64)
                        * self.user_bgm.value_at(frame as u64) * script;
                    let index = frame * CHANNELS;
                    out[index] += scratch[index] * gain;
                    out[index + 1] += scratch[index + 1] * gain;
                }
            }

            for channel in 0..self.se.len() {
                let Some(voice) = self.se[channel].as_mut() else {
                    continue;
                };
                let written = voice.voice.read_frames(scratch, &mut self.underruns);
                let level = self.se_levels[channel];
                for frame in 0..written {
                    let gain = level.value_at(frame as u64) * voice.fade.value_at(frame as u64)
                        * self.user_se.value_at(frame as u64);
                    let index = frame * CHANNELS;
                    out[index] += scratch[index] * gain;
                    out[index + 1] += scratch[index + 1] * gain;
                }
                voice.fade.advance(block);
                if voice.voice.is_dead() || (voice.stopping && voice.fade.settled_at(0.0)) {
                    self.se[channel] = None;
                }
            }

            for voice in &mut self.voices {
                let written = voice.read_frames(scratch, &mut self.underruns);
                for frame in 0..written {
                    let gain = self.voice_level.value_at(frame as u64);
                    let index = frame * CHANNELS;
                    out[index] += scratch[index] * gain;
                    out[index + 1] += scratch[index + 1] * gain;
                }
            }
        }

        for bgm in &mut self.bgms {
            bgm.fade.advance(block);
        }
        self.bgm_level.advance(block);
        self.user_bgm.advance(block);
        self.user_se.advance(block);
        for level in &mut self.se_levels {
            level.advance(block);
        }
        self.voice_level.advance(block);

        self.bgms
            .retain(|bgm| !bgm.voice.is_dead() && !(bgm.stopping && bgm.fade.settled_at(0.0)));
        self.voices.retain(|voice| !voice.is_dead());

        if let Some(movie) = &mut self.movie {
            movie.add(out);
        }
        for frame in 0..frames {
            let gain = self.master.value_at(frame as u64);
            let index = frame * CHANNELS;
            out[index] = bound(out[index] * gain);
            out[index + 1] = bound(out[index + 1] * gain);
        }
        self.master.advance(block);
    }
}

fn sanitize(volume: f32) -> f32 {
    if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn bound(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// Adapter from a decoded Ogg [`Track`] to a stereo 48 kHz [`Source`].
///
/// Every reference stream is 48 kHz (§6); another rate is rejected instead of
/// being resampled, and mono is duplicated to both channels. The shared bytes
/// let a loop rebuild its decoder without copying the entry again.
pub struct TrackSource {
    word: Option<u32>,
    bytes: Arc<Vec<u8>>,
    track: Track,
    channels: u32,
    pending: Vec<f32>,
    pending_pos: usize,
}

impl TrackSource {
    pub(crate) fn open_word(bytes:Arc<Vec<u8>>,word:u32) -> Result<Self,LucaError>{
        let mut track=Self::open(bytes)?;
        track.word=Some(word);
        Ok(track)
    }

    pub fn open(bytes: Arc<Vec<u8>>) -> Result<Self, LucaError> {
        let track = audio::open_shared(Arc::clone(&bytes))?;
        if track.sample_rate() != SAMPLE_RATE {
            return Err(LucaError::Unsupported(format!(
                "stream sample rate {} is not {SAMPLE_RATE}",
                track.sample_rate()
            )));
        }
        let channels = track.channels();
        if channels != 1 && channels != 2 {
            return Err(LucaError::Unsupported(format!(
                "stream has {channels} channels; only mono and stereo are recorded"
            )));
        }
        Ok(Self {
            bytes,
            word:None,
            track,
            channels,
            pending: Vec::new(),
            pending_pos: 0,
        })
    }
}

impl Source for TrackSource {
    fn asset_word(&self)->Option<u32>{self.word}

    fn read(&mut self, out: &mut [f32]) -> usize {
        let frames = out.len() / CHANNELS;
        let mut filled = 0usize;
        while filled < frames {
            if self.pending_pos >= self.pending.len() {
                match self.track.next() {
                    Some(Ok(chunk)) => {
                        self.pending.clear();
                        self.pending_pos = 0;
                        if convert_chunk(&chunk, self.channels, &mut self.pending).is_err() {
                            return filled;
                        }
                        if self.pending.is_empty() {
                            continue;
                        }
                    }
                    Some(Err(_)) | None => return filled,
                }
            }
            let available = (self.pending.len() - self.pending_pos) / CHANNELS;
            if available == 0 {
                return filled;
            }
            let take = available.min(frames - filled);
            let end = self.pending_pos + take * CHANNELS;
            out[filled * CHANNELS..(filled + take) * CHANNELS]
                .copy_from_slice(&self.pending[self.pending_pos..end]);
            self.pending_pos = end;
            filled += take;
        }
        filled
    }

    fn restart(&mut self) -> bool {
        match audio::open_shared(Arc::clone(&self.bytes)) {
            Ok(track) => {
                self.track = track;
                self.pending.clear();
                self.pending_pos = 0;
                true
            }
            Err(_) => false,
        }
    }
}

/// Convert one interleaved `i16` chunk into stereo `f32` frames.
fn convert_chunk(chunk: &[i16], channels: u32, out: &mut Vec<f32>) -> Result<(), LucaError> {
    let channels = channels as usize;
    if channels != 1 && channels != 2 {
        return Err(LucaError::Unsupported(format!(
            "stream has {channels} channels"
        )));
    }
    if !chunk.len().is_multiple_of(channels) {
        return Err(LucaError::Invalid(
            "decoded chunk is not a whole number of frames".to_string(),
        ));
    }
    const SCALE: f32 = 1.0 / 32_768.0;
    out.reserve(chunk.len() * (CHANNELS / channels));
    match channels {
        1 => {
            for &sample in chunk {
                let value = f32::from(sample) * SCALE;
                out.push(value);
                out.push(value);
            }
        }
        _ => {
            for frame in chunk.as_chunks::<2>().0 {
                out.push(f32::from(frame[0]) * SCALE);
                out.push(f32::from(frame[1]) * SCALE);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::audio::Volume;

    struct NullSource;

    impl Source for NullSource {
        fn read(&mut self, _out: &mut [f32]) -> usize {
            0
        }
    }

    #[test]
    fn output_preference_and_script_gains_are_independent() {
        struct Ones;
        impl Source for Ones {
            fn read(&mut self,out:&mut [f32])->usize {out.fill(1.0);out.len()/2}
        }
        let mut m=Mixer::new();
        m.set_bgm_volume(0.5,0);
        m.play_bgm(Box::new(Ones),None,0);
        m.apply_volume(&Volume{target:0,channel:0,level:0x3800,duration:None,fade2:None});
        let mut out=[0.;2];
        m.pull(&mut out);
        assert_eq!(out,[0.25;2]);
        m.play_bgm(Box::new(Ones),None,0);
        m.pull(&mut out);
        assert_eq!(out,[0.5;2]);
        m.stop_bgm(0);
        m.set_output_se_volume(0.25,0);
        m.play_se(0,Box::new(Ones));
        m.apply_volume(&Volume{target:1,channel:0,level:0x3800,duration:None,fade2:None});
        m.pull(&mut out);
        assert_eq!(out,[0.125;2]);
        m.fade_all_se(48);
        m.pull(&mut [0.0;96]);
        assert_eq!(m.active_channels().0,0);
    }

    #[test]
    fn legacy_se_api_stays_16_while_object_api_reaches_24() {
        assert_eq!(SE_CHANNELS, 16);
        assert_eq!(SE_OBJECT_CHANNELS, 24);
        let mut mixer = Mixer::new();

        assert!(mixer.play_se(15, Box::new(NullSource)));
        assert!(!mixer.play_se(16, Box::new(NullSource)));
        assert!(mixer.play_se_object(16, Box::new(NullSource)));
        assert!(mixer.play_se_object(23, Box::new(NullSource)));
        assert!(!mixer.play_se_object(24, Box::new(NullSource)));

        assert!(mixer.set_se_volume(15, 0.5, 0));
        assert!(!mixer.set_se_volume(16, 0.5, 0));
        assert!(mixer.set_se_object_volume(23, 0.5, 0));
        assert!(!mixer.set_se_object_volume(24, 0.5, 0));

        assert!(mixer.stop_se(15));
        assert!(!mixer.stop_se(16));
        assert!(mixer.stop_se_object(23));
        assert!(!mixer.stop_se_object(24));
    }

    #[test]
    fn apply_volume_auto_scope_updates_all_batch_channels_only() {
        let mut mixer = Mixer::new();
        mixer.apply_volume(&Volume {
            target: 1,
            channel: 0xff,
            level: 0x0000,
            duration: None,
            fade2: None,
        });
        for level in &mixer.se_levels[..SE_CHANNELS] {
            assert_eq!(level.value_at(0), 0.0);
        }
        for level in &mixer.se_levels[SE_CHANNELS..] {
            assert_eq!(level.value_at(0), 1.0);
        }
    }

    #[test]
    fn apply_volume_single_channel_and_invalid_scopes() {
        let mut mixer = Mixer::new();
        mixer.apply_volume(&Volume {
            target: 1,
            channel: 5,
            level: 0x0000,
            duration: None,
            fade2: None,
        });
        assert_eq!(mixer.se_levels[5].value_at(0), 0.0);
        assert_eq!(mixer.se_levels[4].value_at(0), 1.0);
        assert_eq!(mixer.se_levels[6].value_at(0), 1.0);

        // Channels beyond the 16-entry batch table and unknown targets are
        // ignored, leaving all levels untouched.
        for (target, channel) in [(1, 16), (1, 23), (2, 0)] {
            mixer.apply_volume(&Volume {
                target,
                channel,
                level: 0x0000,
                duration: None,
                fade2: None,
            });
        }
        assert_eq!(mixer.se_levels[7].value_at(0), 1.0);

        // Ten script ticks become 166 ms at the existing conversion boundary.
        mixer.apply_volume(&Volume {
            target: 0,
            channel: 0,
            level: 0x0000,
            duration: Some(10),
            fade2: None,
        });
        assert_eq!(mixer.bgm_level.value_at(0), 1.0);
        assert!(mixer.bgm_level.value_at(10)>0.99);
        assert_eq!(mixer.bgm_level.value_at(3984), 0.5);
        assert_eq!(mixer.bgm_level.value_at(7968), 0.0);
    }

    #[test]
    fn fade_frames_from_ticks_truncates_milliseconds() {
        assert_eq!(fade_frames_from_ticks(0), 0);
        assert_eq!(fade_frames_from_ticks(1), 768);
        assert_eq!(fade_frames_from_ticks(7), 5_568);
        assert_eq!(fade_frames_from_ticks(60), 48_000);
        assert_eq!(fade_frames_from_ticks(300), 240_000);
    }
}



