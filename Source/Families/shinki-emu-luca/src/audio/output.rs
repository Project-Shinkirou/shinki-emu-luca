//! Session-owned 48 kHz stereo PCM output.
//!
//! The mixer is pull-based, so a dedicated worker thread pulls its blocks and
//! submits them to the shared SDK output backend. The device clock paces
//! playback; the session only starts the worker when a sound is requested and
//! pauses it through an atomic flag. `headless_audio_device` selects either
//! the real default device or the SDK's paced null endpoint, which consumes
//! the same PCM timeline without requiring hardware.

#[cfg(not(target_os = "emscripten"))]
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{
    Receiver, SyncSender, TrySendError, sync_channel,
};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
#[cfg(not(target_os = "emscripten"))]
use std::{thread, sync::mpsc::{RecvTimeoutError, TryRecvError}};
#[cfg(not(target_os = "emscripten"))]
use std::time::Duration;

#[cfg(target_env = "ohos")]
mod ohos;
#[cfg(target_env = "ohos")]
use ohos::NativeAudioOutput;
#[cfg(not(any(target_env = "ohos", target_arch="wasm32")))]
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

    pub(crate) fn indexed(word:u32, bytes:Arc<Vec<u8>>)->Self{
        Self::new(move || match TrackSource::open_word(bytes,word){
            Ok(source)=>Box::new(source),
            Err(_)=>Box::new(Silence),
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
    Restore(Option<Box<super::mixer::AudioResume>>),
    Movie(super::movie::MovieMix),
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
    PlaySeObject {
        channel: usize,
        source: SourceFactory,
    },
    Effect {
        channel: usize,
        source: SourceFactory,
        region: Option<LoopPoint>,
        volume: f32,
        frames: u64,
    },
    FadeEffect { channel: usize, frames: u64 },
    FadeAllEffects { frames: u64 },
    StopSe {
        channel: usize,
    },
    StopSeObject {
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
    snapshot: Option<super::mixer::AudioSnapshot>,
    blocks: u64,
    non_silent: u64,
    applied: u64,
    effects: u32,
    voices: usize,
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
    submitted: u64,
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
            submitted: 0,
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

    /// The latest block accepted by the output owns the playback cursor.
    pub(crate) fn snapshot(&self) -> Option<super::mixer::AudioSnapshot> {
        self.stats.lock().unwrap_or_else(|p|p.into_inner()).snapshot.clone()
    }

    pub(crate) fn failed(&self) -> bool {
        self.worker.as_ref().is_some_and(|worker| worker.is_finished())
            && self.error.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    /// Mixed PCM blocks and blocks with at least one nonzero sample.
    pub fn block_counts(&self) -> (u64, u64) {
        let stats = self.stats.lock().unwrap_or_else(|p| p.into_inner());
        (stats.blocks, stats.non_silent)
    }

    /// An in-flight play command must not look like an already completed
    /// sound. A mask is valid only after the corresponding block was mixed.
    pub fn playback(&self) -> Option<(u32, usize)> {
        if self.worker.as_ref().is_some_and(|worker| worker.is_finished()) {
            return Some((0, 0));
        }
        let stats = self.stats.lock().unwrap_or_else(|p| p.into_inner());
        (stats.applied == self.submitted).then_some((stats.effects, stats.voices))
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
            Ok(()) => {
                self.submitted = self.submitted.wrapping_add(1);
                Ok(())
            }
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

    /// Play a one-shot effect on one of the 16 legacy SE channels.
    pub fn play_se(&mut self, channel: usize, source: SourceFactory) -> Result<(), LucaError> {
        self.send(AudioCommand::PlaySe { channel, source })
    }

    /// Play a one-shot effect on any engine SE object slot (`0..24`).
    pub fn play_se_object(
        &mut self,
        channel: usize,
        source: SourceFactory,
    ) -> Result<(), LucaError> {
        self.send(AudioCommand::PlaySeObject { channel, source })
    }

    /// Stop one legacy SE channel.
    pub fn stop_se(&mut self, channel: usize) -> Result<(), LucaError> {
        self.send(AudioCommand::StopSe { channel })
    }

    /// Stop any engine SE object slot (`0..24`).
    pub fn stop_se_object(&mut self, channel: usize) -> Result<(), LucaError> {
        self.send(AudioCommand::StopSeObject { channel })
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

    pub(crate) fn play_movie(&mut self, movie: super::movie::MovieMix) -> Result<(), LucaError> {
        self.send(AudioCommand::Movie(movie))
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
        #[cfg(target_os = "emscripten")]
        self.stop.store(true, Ordering::Release);
        // Dropping the last sender disconnects the worker, which finishes the
        // current block, flushes accepted frames, and exits.
        #[cfg(target_os = "emscripten")]
        if self.sender.is_some() {
            WEB_AUDIO.with_borrow_mut(|slot| {
                if slot.as_ref().is_some_and(|a| Arc::ptr_eq(&a.stats, &self.stats)) {
                    *slot = None;
                }
            });
        }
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

    #[cfg(target_os="emscripten")]
    fn start(&mut self) -> Result<(), LucaError> {
        if self.sender.is_none() {
            let (tx, rx) = sync_channel(COMMAND_CAPACITY);
            WEB_AUDIO.with(|slot| slot.replace(Some(WebAudio {
                mixer: Mixer::new(), rx, stats: self.stats.clone(), paused: self.paused.clone(),
            })));
            self.sender = Some(tx);
        }
        Ok(())
    }

    #[cfg(not(target_os="emscripten"))]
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
        AudioCommand::PlaySeObject { channel, source } => {
            let _ = mixer.play_se_object(channel, source.build());
        }
        AudioCommand::Effect { channel, source, region, volume, frames } => {
            mixer.start_effect(channel, source.build(), region, volume, frames);
        }
        AudioCommand::FadeEffect { channel, frames } => {
            mixer.fade_effect(channel, frames);
        }
        AudioCommand::FadeAllEffects { frames } => mixer.fade_all_se(frames),
        AudioCommand::StopSe { channel } => {
            let _ = mixer.stop_se(channel);
        }
        AudioCommand::StopSeObject { channel } => {
            let _ = mixer.stop_se_object(channel);
        }
        AudioCommand::StopAllSe => mixer.stop_all_se(),
        AudioCommand::PlayVoice { source } => {
            let _ = mixer.play_voice(source.build());
        }
        AudioCommand::StopVoice => mixer.stop_voice(),
        AudioCommand::Movie(movie) => mixer.movie = Some(movie),
        AudioCommand::Restore(snapshot) => mixer.restore_audio(snapshot.map(|v|*v)),
        AudioCommand::SetVoicePolicy(policy) => mixer.set_voice_policy(policy),
        AudioCommand::SetMasterVolume(gain) => mixer.set_master_volume(gain, 0),
        AudioCommand::SetBgmVolume(gain) => mixer.set_bgm_volume(gain, 0),
        AudioCommand::SetSeVolume(gain) => mixer.set_output_se_volume(gain, 0),
        AudioCommand::SetVoiceVolume(gain) => mixer.set_voice_volume(gain, 0),
        AudioCommand::ApplyVolume(volume) => mixer.apply_volume(&volume),
    }
}

#[cfg(not(target_os="emscripten"))]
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
        let mut applied = 0u64;
        let mut block = vec![0.0f32; BLOCK_FRAMES * CHANNELS];
        while !stop.load(Ordering::Acquire) {
            let mut disconnected = false;
            loop {
                match receiver.try_recv() {
                    Ok(command) => {
                        apply(&mut mixer, command);
                        applied = applied.wrapping_add(1);
                    }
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
                    Ok(command) => {
                        apply(&mut mixer, command);
                        applied = applied.wrapping_add(1);
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                continue;
            }
            mixer.pull(&mut block);
            let peak = block
                .iter()
                .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
            match output.write(block, &stop) {
                Ok(Some(recycled)) => {
                    if let Some(movie) = &mut mixer.movie { movie.commit(); }
                    let mut stats=stats.lock().unwrap_or_else(|e|e.into_inner());
                    stats.blocks=stats.blocks.saturating_add(1);
                    stats.applied=applied;
                    (stats.effects,stats.voices)=mixer.active_channels();
                    stats.snapshot=Some(mixer.audio_snapshot());
                    if peak>0.0 {stats.non_silent=stats.non_silent.saturating_add(1);}
                    block = recycled;
                }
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




#[cfg(target_os="emscripten")]
struct WebAudio {
    mixer: Mixer,
    rx: Receiver<AudioCommand>,
    stats: Arc<Mutex<Stats>>,
    paused: Arc<AtomicBool>,
}

#[cfg(target_os="emscripten")]
thread_local! {
    static WEB_AUDIO: std::cell::RefCell<Option<WebAudio>> = const { std::cell::RefCell::new(None) };
}

#[cfg(target_os="emscripten")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn luca_pcm(ptr: *mut f32, frames: usize) {
    if ptr.is_null() || frames > 8192 { return; }
    let out = unsafe { std::slice::from_raw_parts_mut(ptr, frames * CHANNELS) };
    out.fill(0.0);
    WEB_AUDIO.with_borrow_mut(|slot| {
        let Some(audio) = slot else { return };
        if audio.paused.load(Ordering::Acquire) { return; }
        let mut stats = audio.stats.lock().unwrap_or_else(|p| p.into_inner());
        while let Ok(cmd) = audio.rx.try_recv() {
            apply(&mut audio.mixer, cmd);
            stats.applied = stats.applied.wrapping_add(1);
        }
        audio.mixer.pull(out);
        if let Some(movie) = &mut audio.mixer.movie { movie.commit(); }
        stats.blocks += 1;
        stats.non_silent += u64::from(out.iter().any(|x| *x != 0.0));
        (stats.effects, stats.voices) = audio.mixer.active_channels();
        stats.snapshot = Some(audio.mixer.audio_snapshot());
    });
}
