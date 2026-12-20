//! Session-owned 48 kHz stereo PCM output.
//!
//! The mixer is pull-based, so a dedicated worker thread pulls its blocks and
//! submits them to the shared SDK output backend. The device clock paces
//! playback; the session only starts the worker when a sound is requested and
//! pauses it through an atomic flag. `headless_audio_device` selects either
//! the real default device or the SDK's paced null endpoint, which consumes
//! the same PCM timeline without requiring hardware.

use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{
    Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError, sync_channel,
};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use shinki_emu_sdk::NativeAudioOutput;

use crate::audio::mixer::{
    CHANNELS, LoopPoint, Mixer, Source, TrackSource, VoiceInterrupt,
};
use crate::error::LucaError;
use crate::family::{AUDIO_DEVICE_NATIVE, AUDIO_DEVICE_NULL};
use crate::vm::audio::Volume;

/// Frames rendered per output block: 512 frames at 48 kHz is about 10.7 ms.
pub const BLOCK_FRAMES: usize = 512;
/// Largest number of pending commands accepted from the session.
pub const COMMAND_CAPACITY: usize = 128;
/// Sampling rate of the submitted PCM.
pub const OUTPUT_SAMPLE_RATE: u32 = 48_000;
/// Channel count of the submitted PCM.
pub const OUTPUT_CHANNELS: u16 = 2;

/// Output endpoint selected by the `headless_audio_device` configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioDevice {
    /// The system default output device.
    Native,
    /// The paced SDK null endpoint used by headless runs.
    Null,
}

impl AudioDevice {
    /// Map the declared configuration choice; unknown names return `None`.
    pub fn from_name(name: &str) -> Option<Self> {
        if name == AUDIO_DEVICE_NATIVE {
            Some(Self::Native)
        } else if name == AUDIO_DEVICE_NULL {
            Some(Self::Null)
        } else {
            None
        }
    }

    /// Configuration choice text of this device.
    pub fn name(self) -> &'static str {
        match self {
            Self::Native => AUDIO_DEVICE_NATIVE,
            Self::Null => AUDIO_DEVICE_NULL,
        }
    }
}

/// Deferred source construction.
///
/// Factories are invoked on the audio worker so decoded streams do not cross
/// threads and need not be `Send`.
pub struct SourceFactory {
    build: Box<dyn FnOnce() -> Box<dyn Source> + Send>,
}

impl SourceFactory {
    /// Build a source with a closure that runs on the audio worker.
    pub fn new(build: impl FnOnce() -> Box<dyn Source> + Send + 'static) -> Self {
        Self {
            build: Box::new(build),
        }
    }

    /// Decode Ogg Vorbis bytes on the worker; damaged streams become silence
    /// so the command still completes.
    pub fn bytes(bytes: Arc<Vec<u8>>) -> Self {
        Self::new(move || match TrackSource::open(Arc::clone(&bytes)) {
            Ok(source) => Box::new(source),
            Err(_) => Box::new(Silence),
        })
    }

    /// A source that ends immediately.
    pub fn silent() -> Self {
        Self::new(|| Box::new(Silence))
    }

    fn build(self) -> Box<dyn Source> {
        (self.build)()
    }
}

struct Silence;

impl Source for Silence {
    fn read(&mut self, _out: &mut [f32]) -> usize {
        0
    }
}

/// One playback operation handed to the audio worker.
pub enum AudioCommand {
    PlayBgm {
        source: SourceFactory,
        loop_point: Option<LoopPoint>,
        fade_frames: u64,
    },
    StopBgm {
        fade_frames: u64,
    },
    PlaySe {
        channel: usize,
        source: SourceFactory,
    },
    StopSe {
        channel: usize,
    },
    StopAllSe,
    PlayVoice {
        source: SourceFactory,
    },
    StopVoice,
    SetVoicePolicy(VoiceInterrupt),
    SetMasterVolume(f32),
    SetBgmVolume(f32),
    SetSeVolume(f32),
    SetVoiceVolume(f32),
    ApplyVolume(Volume),
}

#[derive(Default)]
struct Stats {
    blocks: u64,
    last_peak: f32,
}

type SharedError = Arc<Mutex<Option<String>>>;

/// Owner handle for the session audio worker.
///
/// The worker is spawned lazily by the first playback command; pause and close
/// remain safe before that point.
pub struct AudioOutput {
    device: AudioDevice,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    closed: bool,
    sender: Option<SyncSender<AudioCommand>>,
    worker: Option<JoinHandle<()>>,
    error: SharedError,
    stats: Arc<Mutex<Stats>>,
}

impl AudioOutput {
    /// Create an output handle bound to the session stop flag.
    pub fn new(device: AudioDevice, stop: Arc<AtomicBool>) -> Self {
        Self {
            device,
            stop,
            paused: Arc::new(AtomicBool::new(false)),
            closed: false,
            sender: None,
            worker: None,
            error: Arc::new(Mutex::new(None)),
            stats: Arc::new(Mutex::new(Stats::default())),
        }
    }

    /// Selected output device.
    pub fn device(&self) -> AudioDevice {
        self.device
    }

    /// Whether the audio worker has been started.
    pub fn is_started(&self) -> bool {
        self.sender.is_some()
    }

    /// Whether mixing and submission are currently paused.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Pause or resume mixing and submission without stopping the worker.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
    }

    /// Pause mixing and submission without stopping the worker.
    pub fn pause(&self) {
        self.set_paused(true);
    }

    /// Resume mixing and submission.
    pub fn resume(&self) {
        self.set_paused(false);
    }

    /// Queue one playback operation, starting the worker on first use.
    pub fn send(&mut self, command: AudioCommand) -> Result<(), LucaError> {
        if self.closed {
            return Err(LucaError::Invalid("audio output is closed".into()));
        }
        self.start()?;
        let sender = self
            .sender
            .as_ref()
            .expect("starting the worker installs a sender");
        match sender.try_send(command) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(LucaError::Invalid(
                "audio command queue is full".into(),
            )),
            Err(TrySendError::Disconnected(_)) => Err(LucaError::Invalid(
                "audio worker has stopped".into(),
            )),
        }
    }

    /// Play background music. A nonzero fade crossfades from the previous BGM.
    pub fn play_bgm(
        &mut self,
        source: SourceFactory,
        loop_point: Option<LoopPoint>,
        fade_frames: u64,
    ) -> Result<(), LucaError> {
        self.send(AudioCommand::PlayBgm {
            source,
            loop_point,
            fade_frames,
        })
    }

    /// Play background music decoded from Ogg Vorbis bytes.
    pub fn play_bgm_bytes(
        &mut self,
        bytes: Arc<Vec<u8>>,
        loop_point: Option<LoopPoint>,
        fade_frames: u64,
    ) -> Result<(), LucaError> {
        self.play_bgm(SourceFactory::bytes(bytes), loop_point, fade_frames)
    }

    /// Fade out or immediately stop background music.
    pub fn stop_bgm(&mut self, fade_frames: u64) -> Result<(), LucaError> {
        self.send(AudioCommand::StopBgm { fade_frames })
    }

    /// Play a one-shot effect on one of the 16 SE channels.
    pub fn play_se(&mut self, channel: usize, source: SourceFactory) -> Result<(), LucaError> {
        self.send(AudioCommand::PlaySe { channel, source })
    }

    /// Stop one SE channel.
    pub fn stop_se(&mut self, channel: usize) -> Result<(), LucaError> {
        self.send(AudioCommand::StopSe { channel })
    }

    /// Stop every SE channel.
    pub fn stop_all_se(&mut self) -> Result<(), LucaError> {
        self.send(AudioCommand::StopAllSe)
    }

    /// Play a voice line according to the configured interruption policy.
    pub fn play_voice(&mut self, source: SourceFactory) -> Result<(), LucaError> {
        self.send(AudioCommand::PlayVoice { source })
    }

    /// Stop the active voice line.
    pub fn stop_voice(&mut self) -> Result<(), LucaError> {
        self.send(AudioCommand::StopVoice)
    }

    /// Select the voice interruption policy.
    pub fn set_voice_policy(&mut self, policy: VoiceInterrupt) -> Result<(), LucaError> {
        self.send(AudioCommand::SetVoicePolicy(policy))
    }

    /// Set the master gain (`0.0..=1.0`).
    pub fn set_master_volume(&mut self, gain: f32) -> Result<(), LucaError> {
        self.send(AudioCommand::SetMasterVolume(gain.clamp(0.0, 1.0)))
    }

    /// Set the background-music bus gain (`0.0..=1.0`).
    pub fn set_bgm_volume(&mut self, gain: f32) -> Result<(), LucaError> {
        self.send(AudioCommand::SetBgmVolume(gain.clamp(0.0, 1.0)))
    }

    /// Set every sound-effect channel gain (`0.0..=1.0`).
    pub fn set_se_volume(&mut self, gain: f32) -> Result<(), LucaError> {
        self.send(AudioCommand::SetSeVolume(gain.clamp(0.0, 1.0)))
    }

    /// Set the voice bus gain (`0.0..=1.0`).
    pub fn set_voice_volume(&mut self, gain: f32) -> Result<(), LucaError> {
        self.send(AudioCommand::SetVoiceVolume(gain.clamp(0.0, 1.0)))
    }

    /// Apply a decoded `VOLUME` record to the mixer.
    pub fn apply_volume(&mut self, volume: Volume) -> Result<(), LucaError> {
        self.send(AudioCommand::ApplyVolume(volume))
    }

    /// Stop the worker, drain the device queue, and return the worker failure
    /// if one was recorded. Repeated calls are no-ops.
    pub fn close(&mut self) -> Result<(), LucaError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        // Dropping the last sender disconnects the worker, which finishes the
        // current block, flushes accepted frames, and exits.
        self.sender.take();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        let failure = self
            .error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        match failure {
            Some(message) => Err(LucaError::Unsupported(format!("audio output: {message}"))),
            None => Ok(()),
        }
    }

    fn start(&mut self) -> Result<(), LucaError> {
        if self.sender.is_some() {
            return Ok(());
        }
        if self.closed {
            return Err(LucaError::Invalid("audio output is closed".into()));
        }
        let output = match self.device {
            AudioDevice::Native => NativeAudioOutput::open(Arc::clone(&self.stop)),
            AudioDevice::Null => NativeAudioOutput::open_null(),
        }
        .map_err(|cause| LucaError::Invalid(format!("audio device unavailable: {cause}")))?;
        let (sender, receiver) = sync_channel(COMMAND_CAPACITY);
        let stop = Arc::clone(&self.stop);
        let paused = Arc::clone(&self.paused);
        let error = Arc::clone(&self.error);
        let stats = Arc::clone(&self.stats);
        let handle = thread::Builder::new()
            .name("luca-audio".into())
            .spawn(move || worker_main(output, receiver, stop, paused, error, stats))
            .map_err(|cause| {
                LucaError::Invalid(format!("audio worker could not start: {cause}"))
            })?;
        self.sender = Some(sender);
        self.worker = Some(handle);
        Ok(())
    }

    #[cfg(test)]
    fn stats(&self) -> (u64, f32) {
        let stats = self
            .stats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (stats.blocks, stats.last_peak)
    }
}

impl Drop for AudioOutput {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn apply(mixer: &mut Mixer, command: AudioCommand) {
    match command {
        AudioCommand::PlayBgm {
            source,
            loop_point,
            fade_frames,
        } => mixer.play_bgm(source.build(), loop_point, fade_frames),
        AudioCommand::StopBgm { fade_frames } => mixer.stop_bgm(fade_frames),
        AudioCommand::PlaySe { channel, source } => {
            let _ = mixer.play_se(channel, source.build());
        }
        AudioCommand::StopSe { channel } => {
            let _ = mixer.stop_se(channel);
        }
        AudioCommand::StopAllSe => mixer.stop_all_se(),
        AudioCommand::PlayVoice { source } => {
            let _ = mixer.play_voice(source.build());
        }
        AudioCommand::StopVoice => mixer.stop_voice(),
        AudioCommand::SetVoicePolicy(policy) => mixer.set_voice_policy(policy),
        AudioCommand::SetMasterVolume(gain) => mixer.set_master_volume(gain, 0),
        AudioCommand::SetBgmVolume(gain) => mixer.set_bgm_volume(gain, 0),
        AudioCommand::SetSeVolume(gain) => {
            for channel in 0..crate::audio::mixer::SE_CHANNELS {
                let _ = mixer.set_se_volume(channel, gain, 0);
            }
        }
        AudioCommand::SetVoiceVolume(gain) => mixer.set_voice_volume(gain, 0),
        AudioCommand::ApplyVolume(volume) => mixer.apply_volume(&volume),
    }
}

fn worker_main(
    mut output: NativeAudioOutput,
    receiver: Receiver<AudioCommand>,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    error: SharedError,
    stats: Arc<Mutex<Stats>>,
) {
    let result = panic::catch_unwind(AssertUnwindSafe(|| -> Result<(), String> {
        let mut mixer = Mixer::new();
        let mut block = vec![0.0f32; BLOCK_FRAMES * CHANNELS];
        while !stop.load(Ordering::Acquire) {
            let mut disconnected = false;
            loop {
                match receiver.try_recv() {
                    Ok(command) => apply(&mut mixer, command),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            if disconnected {
                break;
            }
            if paused.load(Ordering::Acquire) {
                match receiver.recv_timeout(Duration::from_millis(10)) {
                    Ok(command) => apply(&mut mixer, command),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                continue;
            }
            mixer.pull(&mut block);
            let peak = block
                .iter()
                .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
            {
                let mut stats = stats
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                stats.blocks = stats.blocks.saturating_add(1);
                stats.last_peak = peak;
            }
            match output.write(block, &stop) {
                Ok(Some(recycled)) => block = recycled,
                Ok(None) => break,
                Err(cause) => return Err(cause.to_string()),
            }
        }
        if let Err(cause) = output.flush(&stop) {
            return Err(cause.to_string());
        }
        Ok(())
    }));
    match result {
        Ok(Ok(())) => {}
        Ok(Err(message)) => {
            *error
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(message);
        }
        Err(_) => {
            *error
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                Some("audio worker panicked".into());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    struct ConstantSource(f32);

    impl Source for ConstantSource {
        fn read(&mut self, out: &mut [f32]) -> usize {
            out.fill(self.0);
            out.len() / CHANNELS
        }
    }

    fn loud() -> SourceFactory {
        SourceFactory::new(|| Box::new(ConstantSource(1.0)))
    }

    fn quiet() -> SourceFactory {
        SourceFactory::new(|| Box::new(ConstantSource(0.0)))
    }

    fn wait_for_blocks(output: &AudioOutput, target: u64) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while output.stats().0 < target {
            assert!(
                Instant::now() < deadline,
                "audio worker did not reach block {target}"
            );
            thread::yield_now();
        }
    }

    /// The worker emits silence while idle and clips every active mix into the
    /// bounded sample range, independently of how many sources play at once.
    #[test]
    fn audio_is_bounded_and_silent_when_idle() {
        let mut output = AudioOutput::new(AudioDevice::Null, Arc::new(AtomicBool::new(false)));
        // Starting with a source that ends immediately leaves the mixer idle.
        output
            .play_bgm(SourceFactory::silent(), None, 0)
            .expect("idle output starts");
        wait_for_blocks(&output, 1);
        let (blocks, peak) = output.stats();
        assert!(blocks >= 1);
        assert_eq!(peak, 0.0, "idle output must be silent");

        for channel in 0..16 {
            output
                .play_se(channel, loud())
                .expect("se command queues");
        }
        output
            .play_bgm(loud(), Some(LoopPoint::new(0, 64).expect("loop")), 0)
            .expect("bgm command queues");
        output
            .set_voice_policy(VoiceInterrupt::Mix)
            .expect("policy command queues");
        for _ in 0..4 {
            output.play_voice(loud()).expect("voice command queues");
        }
        let target = output.stats().0 + 2;
        wait_for_blocks(&output, target);
        let (_, peak) = output.stats();
        assert!(peak.is_finite());
        assert!(peak <= 1.0, "mixed output exceeded full scale: {peak}");
        assert!(peak > 0.0, "active sources must produce signal");

        output
            .apply_volume(Volume {
                target: 0,
                channel: 0,
                level: 0x3c00,
                duration: None,
            })
            .expect("volume command queues");
        output.pause();
        assert!(output.is_paused(), "pause flag is visible to the worker");
        output.resume();
        assert!(!output.is_paused(), "resume clears the pause flag");
        output.close().expect("clean close");
        assert!(output.close().is_ok(), "close is idempotent");
    }

    /// Closing with active BGM, effects and voice drains the worker without a
    /// panic, even after a pause and volume change.
    #[test]
    fn close_drains_audio_without_panic() {
        let mut output = AudioOutput::new(AudioDevice::Null, Arc::new(AtomicBool::new(false)));
        output
            .play_bgm(loud(), Some(LoopPoint::new(0, 64).expect("loop")), 0)
            .expect("bgm starts");
        output.play_se(0, loud()).expect("se starts");
        output.set_voice_policy(VoiceInterrupt::Interrupt).expect("policy");
        output.play_voice(loud()).expect("voice starts");
        output.play_voice(quiet()).expect("interrupting voice starts");
        wait_for_blocks(&output, output.stats().0 + 1);
        output.pause();
        output.resume();
        output.stop_all_se().expect("se stops");
        output.close().expect("close drains audio");
        assert!(output.close().is_ok(), "repeated close is harmless");
        assert!(!output.is_started());
    }
}
