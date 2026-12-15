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
/// Interleaved channel count of the mixer output.
pub const CHANNELS: usize = 2;
/// Number of addressable SE channels; the `SE` channel byte is 0–15 (§4.10.4).
pub const SE_CHANNELS: usize = 16;
/// Frames processed per internal block, which bounds scratch memory.
const BLOCK_FRAMES: usize = 1024;

/// A stereo 48 kHz PCM producer pulled by the mixer.
///
/// `read` writes up to `out.len() / 2` interleaved frames and returns the
/// frames written; zero means the stream ended. `restart` rewinds to the first
/// frame and is only required by looping BGM voices.
pub trait Source {
    fn read(&mut self, out: &mut [f32]) -> usize;

    fn restart(&mut self) -> bool {
        false
    }
}

/// Frames `[start, end)` replayed when a BGM stream reaches `end`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
        let mut remaining = point.start;
        let mut discard = [0.0f32; 256];
        while remaining > 0 {
            let chunk = remaining.min((discard.len() / CHANNELS) as u64) as usize;
            let got = self
                .source
                .read(&mut discard[..chunk * CHANNELS])
                .min(chunk);
            if got == 0 {
                *underruns = underruns.saturating_add(1);
                return false;
            }
            remaining -= got as u64;
            self.position = self.position.saturating_add(got as u64);
        }
        true
    }
}

struct BgmVoice {
    voice: Voice,
    fade: Level,
    stopping: bool,
}

/// Pull-based mixer with one BGM crossfade set, [`SE_CHANNELS`] effect slots
/// and voice lines.
pub struct Mixer {
    master: Level,
    bgm_level: Level,
    se_levels: Vec<Level>,
    voice_level: Level,
    bgms: Vec<BgmVoice>,
    se: Vec<Option<Voice>>,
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
            bgm_level: Level::unity(),
            se_levels: vec![Level::unity(); SE_CHANNELS],
            voice_level: Level::unity(),
            bgms: Vec::new(),
            se: (0..SE_CHANNELS).map(|_| None).collect(),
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

    pub fn set_master_volume(&mut self, volume: f32, frames: u64) {
        self.master.set(sanitize(volume), frames);
    }

    pub fn set_bgm_volume(&mut self, volume: f32, frames: u64) {
        self.bgm_level.set(sanitize(volume), frames);
    }

    /// Set one SE channel gain; an out-of-range channel returns `false`.
    pub fn set_se_volume(&mut self, channel: usize, volume: f32, frames: u64) -> bool {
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
    /// optional trailing `u16` is taken as a ramp length in frames.
    pub fn apply_volume(&mut self, volume: &Volume) {
        let level = sanitize(half_float(volume.level));
        let frames = u64::from(volume.duration.unwrap_or(0));
        match VolumeTarget::from_byte(volume.target) {
            VolumeTarget::Bgm => self.bgm_level.set(level, frames),
            VolumeTarget::Se => {
                if let Some(channel) = self.se_levels.get_mut(usize::from(volume.channel)) {
                    channel.set(level, frames);
                }
            }
            VolumeTarget::Other(_) => {}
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
                bgm.stopping = true;
                bgm.fade.set(0.0, fade_frames);
            }
        }
        let mut fade = Level::constant(if fade_frames == 0 { 1.0 } else { 0.0 });
        if fade_frames > 0 {
            fade.set(1.0, fade_frames);
        }
        self.bgms.push(BgmVoice {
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
            bgm.stopping = true;
            bgm.fade.set(0.0, fade_frames);
        }
    }

    /// Play a one-shot effect on `channel`, replacing what was on that
    /// channel. Returns `false` for an out-of-range channel.
    pub fn play_se(&mut self, channel: usize, source: Box<dyn Source>) -> bool {
        let Some(slot) = self.se.get_mut(channel) else {
            return false;
        };
        *slot = Some(Voice::new(source, None));
        true
    }

    pub fn stop_se(&mut self, channel: usize) -> bool {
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
                    let gain = bgm.fade.value_at(frame as u64)
                        * self.bgm_level.value_at(frame as u64);
                    let index = frame * CHANNELS;
                    out[index] += scratch[index] * gain;
                    out[index + 1] += scratch[index + 1] * gain;
                }
            }

            for channel in 0..self.se.len() {
                let Some(voice) = self.se[channel].as_mut() else {
                    continue;
                };
                let written = voice.read_frames(scratch, &mut self.underruns);
                let level = self.se_levels[channel];
                for frame in 0..written {
                    let gain = level.value_at(frame as u64);
                    let index = frame * CHANNELS;
                    out[index] += scratch[index] * gain;
                    out[index + 1] += scratch[index + 1] * gain;
                }
                if voice.is_dead() {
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
        for level in &mut self.se_levels {
            level.advance(block);
        }
        self.voice_level.advance(block);

        self.bgms
            .retain(|bgm| !bgm.voice.is_dead() && !(bgm.stopping && bgm.fade.settled_at(0.0)));
        self.voices.retain(|voice| !voice.is_dead());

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
    bytes: Arc<Vec<u8>>,
    track: Track,
    channels: u32,
    pending: Vec<f32>,
    pending_pos: usize,
}

impl TrackSource {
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
            track,
            channels,
            pending: Vec::new(),
            pending_pos: 0,
        })
    }
}

impl Source for TrackSource {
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

    /// Deterministic in-memory stream with rewind support.
    struct MemorySource {
        frames: Vec<[f32; 2]>,
        pos: usize,
    }

    impl MemorySource {
        fn constant(value: f32, frames: usize) -> Self {
            Self {
                frames: vec![[value, value]; frames],
                pos: 0,
            }
        }

        fn from_positions(frames: usize) -> Self {
            Self {
                frames: (0..frames)
                    .map(|index| {
                        let value = index as f32 / 100.0;
                        [value, value]
                    })
                    .collect(),
                pos: 0,
            }
        }
    }

    impl Source for MemorySource {
        fn read(&mut self, out: &mut [f32]) -> usize {
            let want = out.len() / CHANNELS;
            let take = want.min(self.frames.len() - self.pos);
            for (index, target) in out
                .as_chunks_mut::<CHANNELS>()
                .0
                .iter_mut()
                .take(take)
                .enumerate()
            {
                let frame = self.frames[self.pos + index];
                target[0] = frame[0];
                target[1] = frame[1];
            }
            self.pos += take;
            take
        }

        fn restart(&mut self) -> bool {
            self.pos = 0;
            true
        }
    }

    /// Ten seconds pulled in small chunks while a looping track plays must
    /// fill every request without a short read or a failed restart.
    #[test]
    fn mixer_ten_seconds_have_no_underflow() {
        let mut mixer = Mixer::new();
        let loop_point = LoopPoint::new(0, 480).expect("valid loop point");
        let pattern = MemorySource::from_positions(480);
        mixer.play_bgm(Box::new(pattern), Some(loop_point), 0);

        let total = 10 * SAMPLE_RATE as usize;
        let mut buffer = vec![0.0f32; 512 * CHANNELS];
        let mut pulled = 0usize;
        let mut peak = 0.0f32;
        while pulled < total {
            let frames = (total - pulled).min(512);
            let slice = &mut buffer[..frames * CHANNELS];
            let written = mixer.pull(slice);
            assert_eq!(written, frames, "pull must fill the whole request");
            assert!(
                slice.iter().all(|sample| sample.is_finite() && sample.abs() <= 1.0),
                "mixed frames must stay within [-1, 1]"
            );
            for sample in slice.iter() {
                peak = peak.max(sample.abs());
            }
            pulled += written;
        }
        assert_eq!(pulled, total);
        assert_eq!(mixer.underruns(), 0, "a looping track must not underrun");
        assert!(peak > 0.0, "a playing track must not mix to silence");
    }

    /// An idle mixer is silent, and stacking loud channels still produces
    /// bounded samples.
    #[test]
    fn mixer_output_is_bounded_and_silent_when_idle() {
        let mut mixer = Mixer::new();
        let idle = mixer.render(4096);
        assert_eq!(idle.len(), 4096 * CHANNELS);
        assert!(idle.iter().all(|sample| *sample == 0.0));
        assert_eq!(mixer.underruns(), 0);

        let mut loud = Mixer::new();
        loud.play_bgm(Box::new(MemorySource::constant(0.9, 256)), None, 0);
        for channel in 0..SE_CHANNELS {
            assert!(loud.play_se(channel, Box::new(MemorySource::constant(0.9, 256))));
        }
        assert!(loud.play_voice(Box::new(MemorySource::constant(0.9, 256))));
        let mixed = loud.render(128);
        assert_eq!(mixed.len(), 128 * CHANNELS);
        assert!(
            mixed.iter().all(|sample| sample.is_finite() && sample.abs() <= 1.0),
            "output must be clamped to the unit range"
        );
        assert!(
            mixed.contains(&1.0),
            "stacked channels must reach the clamp"
        );
    }

    /// Interrupting a voice line must drop every remaining sample of the old
    /// line; stopping a channel must remove its signal too.
    #[test]
    fn interrupted_playback_leaves_no_residue() {
        let mut mixer = Mixer::new();
        assert!(mixer.play_voice(Box::new(MemorySource::constant(0.8, 4096))));
        let before = mixer.render(64);
        assert!(before.iter().any(|sample| *sample > 0.5));

        assert!(mixer.play_voice(Box::new(MemorySource::constant(0.0, 4096))));
        let after = mixer.render(256);
        assert!(
            after.iter().all(|sample| *sample == 0.0),
            "the interrupted line must leave no samples behind"
        );

        let mut stopped = Mixer::new();
        stopped.play_bgm(Box::new(MemorySource::constant(0.5, 4096)), None, 0);
        assert!(stopped.play_se(2, Box::new(MemorySource::constant(0.4, 4096))));
        let active = stopped.render(32);
        assert!(active.iter().any(|sample| *sample > 0.8));
        stopped.stop_bgm(0);
        stopped.stop_se(2);
        let silent = stopped.render(256);
        assert!(silent.iter().all(|sample| *sample == 0.0));
    }

    /// The three interruption policies pick between old line, new line and
    /// both.
    #[test]
    fn voice_policies_choose_between_lines() {
        let mut mixer = Mixer::new();
        mixer.set_voice_policy(VoiceInterrupt::Ignore);
        assert!(mixer.play_voice(Box::new(MemorySource::constant(0.25, 1024))));
        assert!(!mixer.play_voice(Box::new(MemorySource::constant(0.5, 1024))));
        let ignored = mixer.render(16);
        assert!(ignored
            .iter()
            .all(|sample| (*sample - 0.25).abs() <= 1e-6));

        mixer.set_voice_policy(VoiceInterrupt::Mix);
        assert!(mixer.play_voice(Box::new(MemorySource::constant(0.5, 1024))));
        let mixed = mixer.render(16);
        assert!(mixed.iter().all(|sample| (*sample - 0.75).abs() <= 1e-6));

        mixer.set_voice_policy(VoiceInterrupt::Interrupt);
        assert!(mixer.play_voice(Box::new(MemorySource::constant(0.1, 1024))));
        let cut = mixer.render(16);
        assert!(cut.iter().all(|sample| (*sample - 0.1).abs() <= 1e-6));
    }

    /// Playback wraps to the loop start and replays the region exactly.
    #[test]
    fn loop_point_replays_from_start_frame() {
        let mut mixer = Mixer::new();
        let loop_point = LoopPoint::new(16, 48).expect("valid loop point");
        mixer.play_bgm(
            Box::new(MemorySource::from_positions(64)),
            Some(loop_point),
            0,
        );

        let out = mixer.render(80);
        for (frame, pair) in out.as_chunks::<CHANNELS>().0.iter().enumerate() {
            let position = if frame < 48 { frame } else { 16 + (frame - 48) };
            let expected = position as f32 / 100.0;
            assert!(
                (pair[0] - expected).abs() <= 1e-6 && (pair[1] - expected).abs() <= 1e-6,
                "frame {frame}: expected {expected}, got ({}, {})",
                pair[0],
                pair[1]
            );
        }
        assert_eq!(mixer.underruns(), 0);
    }

    #[test]
    fn loop_point_rejects_empty_region() {
        assert!(matches!(LoopPoint::new(10, 10), Err(LucaError::Invalid(_))));
        assert!(matches!(LoopPoint::new(20, 10), Err(LucaError::Invalid(_))));
        assert!(LoopPoint::new(0, 1).is_ok());
    }

    /// A new BGM crossfades linearly from the old track to the new one and the
    /// old track is dropped when the fade finishes.
    #[test]
    fn crossfade_ramps_between_bgm_tracks() {
        let mut mixer = Mixer::new();
        mixer.play_bgm(Box::new(MemorySource::constant(0.4, 4096)), None, 0);
        let initial = mixer.render(8);
        assert!(initial.iter().all(|sample| (*sample - 0.4).abs() <= 1e-6));

        mixer.play_bgm(Box::new(MemorySource::constant(0.8, 4096)), None, 100);
        let out = mixer.render(200);
        let at = |frame: usize| out[frame * CHANNELS];
        assert!((at(0) - 0.4).abs() <= 1e-6, "fade starts on the old track");
        assert!((at(50) - 0.6).abs() <= 1e-5, "midpoint blends both tracks");
        assert!((at(100) - 0.8).abs() <= 1e-6, "new track is alone after fade");
        assert!((at(199) - 0.8).abs() <= 1e-6);
        assert_eq!(mixer.bgms.len(), 1, "the faded track must be dropped");
        assert!(!mixer.bgms[0].stopping);

        mixer.stop_bgm(0);
        assert!(mixer.bgms.is_empty());
    }

    /// `VOLUME` level words decode as half floats, target 0 drives BGM and
    /// target 1 drives one SE channel; the trailing word ramps the gain.
    #[test]
    fn volume_word_decodes_half_float_and_scales_output() {
        assert_eq!(half_float(0x0000), 0.0);
        assert_eq!(half_float(0x3400), 0.25);
        assert_eq!(half_float(0x3800), 0.5);
        assert_eq!(half_float(0x3c00), 1.0);
        assert_eq!(half_float(0xbc00), -1.0);
        assert!(half_float(0x7c00).is_infinite());
        assert!(half_float(0x7e00).is_nan());

        let mut mixer = Mixer::new();
        mixer.play_bgm(Box::new(MemorySource::constant(0.8, 4096)), None, 0);
        mixer.apply_volume(&Volume {
            target: 0,
            channel: 0,
            level: 0x3800,
            duration: None,
        });
        let half = mixer.render(8);
        assert!(half.iter().all(|sample| (*sample - 0.4).abs() <= 1e-6));

        mixer.apply_volume(&Volume {
            target: 0,
            channel: 0,
            level: 0x3c00,
            duration: Some(100),
        });
        let ramp = mixer.render(100);
        assert!((ramp[50 * CHANNELS] - 0.6).abs() <= 1e-5);
        let last = 0.5 + 0.5 * 99.0 / 100.0;
        assert!((ramp[99 * CHANNELS] - 0.8 * last).abs() <= 1e-5);

        let mut effects = Mixer::new();
        assert!(effects.play_se(3, Box::new(MemorySource::constant(0.5, 4096))));
        assert!(effects.play_se(4, Box::new(MemorySource::constant(0.5, 4096))));
        effects.apply_volume(&Volume {
            target: 1,
            channel: 3,
            level: 0x3400,
            duration: None,
        });
        let scaled = effects.render(8);
        assert!((scaled[0] - 0.625).abs() <= 1e-6);
        effects.apply_volume(&Volume {
            target: 1,
            channel: 3,
            level: 0x3c00,
            duration: None,
        });
        let restored = effects.render(8);
        assert!((restored[0] - 1.0).abs() <= 1e-6);
        effects.apply_volume(&Volume {
            target: 9,
            channel: 0,
            level: 0x0000,
            duration: None,
        });
        let untouched = effects.render(8);
        assert!((untouched[0] - 1.0).abs() <= 1e-6);
    }

    #[test]
    fn se_channel_out_of_range_is_reported() {
        let mut mixer = Mixer::new();
        assert!(!mixer.play_se(SE_CHANNELS, Box::new(MemorySource::constant(0.1, 8))));
        assert!(!mixer.stop_se(SE_CHANNELS));
        assert!(!mixer.set_se_volume(SE_CHANNELS, 0.5, 0));
        assert!(mixer.play_se(SE_CHANNELS - 1, Box::new(MemorySource::constant(0.1, 8))));
    }

    #[test]
    fn decode_chunk_converts_mono_and_stereo() {
        let mut out = Vec::new();
        convert_chunk(&[16384, -16384], 1, &mut out).expect("mono chunk converts");
        assert_eq!(out, vec![0.5, 0.5, -0.5, -0.5]);

        out.clear();
        convert_chunk(&[8192, -8192, 16384, 0], 2, &mut out).expect("stereo chunk converts");
        assert_eq!(out, vec![0.25, -0.25, 0.5, 0.0]);

        assert!(convert_chunk(&[1, 2, 3], 2, &mut out).is_err());
        assert!(convert_chunk(&[1], 3, &mut out).is_err());
    }

    /// A source that hits its end without a loop ends naturally instead of
    /// counting an underrun; a failed restart does count one.
    #[test]
    fn natural_end_is_not_an_underrun_but_failed_restart_is() {
        struct NoRestart(MemorySource);
        impl Source for NoRestart {
            fn read(&mut self, out: &mut [f32]) -> usize {
                self.0.read(out)
            }
        }

        let mut natural = Mixer::new();
        natural.play_bgm(Box::new(MemorySource::constant(0.1, 4)), None, 0);
        let out = natural.render(32);
        assert!(out[..8].iter().all(|sample| (*sample - 0.1).abs() <= 1e-6));
        assert!(out[8..].iter().all(|sample| *sample == 0.0));
        assert_eq!(natural.underruns(), 0);
        assert!(natural.bgms.is_empty());

        let mut broken = Mixer::new();
        broken.play_bgm(
            Box::new(NoRestart(MemorySource::constant(0.1, 4))),
            Some(LoopPoint::new(0, 4).expect("valid loop point")),
            0,
        );
        let _ = broken.render(32);
        assert!(broken.underruns() >= 1, "a failed loop restart must be counted");
        assert!(broken.bgms.is_empty());
    }
}
