//! Session pump: input queue, host-clock stepping, CPU frame publication.
//!
//! The ABI lifecycle in `native` owns the session registry; a [`Session`]
//! holds the per-session epochs, the advertised CPU surface and the
//! cancellation flag that concurrent `cancel` calls publish. Ordinary calls
//! are serialized by the host and reach the pump behind a lock.
//!
//! Time comes only from the injected [`Clock`]. The pump never sleeps or
//! reads elapsed real time unless the default monotonic clock is in use; each
//! [`Session::frame`] poll checks the clock, samples the scene at the 60 Hz
//! host grid and publishes a new generation when a tick is due. Published
//! pixels are immutable and shared with the host through a CPU lease, so
//! releasing a lease never touches session state and stays valid after close.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use shinki_emu_abi as abi;
use shinki_emu_sdk::native::{NativeFailure, lease_cpu};

use crate::audio::output::{AudioCommand, AudioDevice, AudioOutput};
use crate::cz::Image;
use crate::error::LucaError;
use crate::save::Directories;
use crate::scene::canvas::{self, TextureSource};
use crate::scene::capture::{FRAMES_PER_SECOND, frame_micros};
use crate::scene::layer::Scene;
use crate::vm::exec::Clock;

/// Initial context epoch reported by every new session.
pub const CONTEXT_EPOCH: u64 = 1;
/// Output epoch of the fixed session raster.
pub const OUTPUT_EPOCH: u64 = 1;
/// Native raster width of the reference work.
const RASTER_WIDTH: u32 = 1920;
/// Native raster height of the reference work.
const RASTER_HEIGHT: u32 = 1080;
/// Largest number of events accepted by one `input` call.
pub const MAX_INPUT_EVENTS: usize = 256;
/// Largest number of ordered events retained by one session.
pub const INPUT_QUEUE_CAPACITY: usize = 4096;
/// Largest physical key name accepted from the host.
const PHYSICAL_KEY_LIMIT: usize = 128;
/// Largest logical key or committed text accepted from the host.
const LOGICAL_KEY_LIMIT: usize = 32_768;

/// Owned copy of the window facts carried by an input event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueuedWindow {
    pub drawable_width: u32,
    pub drawable_height: u32,
    pub focused: bool,
    pub suspended: bool,
}

/// Owned copy of one host input event.
///
/// The host keeps ownership of the memory behind the ABI pointers; the queue
/// stores its own copies so nothing borrows across calls.
#[derive(Clone, Debug, PartialEq)]
pub struct QueuedInput {
    pub kind: u32,
    pub pressed: bool,
    pub repeat: bool,
    pub button: u32,
    pub physical_key: String,
    pub logical_key: String,
    pub x: f64,
    pub y: f64,
    pub displayed: abi::FrameIdentity,
    pub window: QueuedWindow,
}

/// Default host clock: monotonic elapsed time since session creation.
struct MonotonicClock {
    origin: Instant,
}

impl Clock for MonotonicClock {
    fn now_micros(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_micros()).unwrap_or(u64::MAX)
    }
}

/// Resolves no textures: the image word to package entry mapping is still
/// open, so the session frame keeps unresolved layers transparent.
struct NoTextures;

impl TextureSource for NoTextures {
    fn resolve(&self, _image: u16) -> Option<Arc<Image>> {
        None
    }
}

/// One immutable raster published to the host.
struct Published {
    generation: u64,
    timestamp_ns: u64,
    pixels: Arc<Vec<u8>>,
}

/// Largest 60 Hz tick whose `frame_micros` does not exceed `now_micros`.
fn due_tick(now_micros: u64) -> u64 {
    let numerator = (u128::from(now_micros) + 1) * u128::from(FRAMES_PER_SECOND);
    u64::try_from((numerator - 1) / 1_000_000).unwrap_or(u64::MAX)
}

struct Pump {
    clock: Box<dyn Clock + Send + Sync>,
    paused: bool,
    finished: bool,
    inputs: VecDeque<QueuedInput>,
    scene: Scene,
    audio: AudioOutput,
    published: Option<Published>,
    next_tick: u64,
    generation: u64,
}

impl Pump {
    fn new(clock: Box<dyn Clock + Send + Sync>, audio: AudioOutput) -> Self {
        Self {
            clock,
            paused: false,
            finished: false,
            inputs: VecDeque::new(),
            scene: Scene::new(),
            audio,
            published: None,
            next_tick: 0,
            generation: 0,
        }
    }

    /// Sample the scene and publish a frame when the host clock reached the
    /// next 60 Hz tick. Paused or finished pumps hold their last frame.
    fn advance(&mut self, now_micros: u64) -> Result<(), NativeFailure> {
        if self.paused || self.finished || now_micros < frame_micros(self.next_tick) {
            return Ok(());
        }
        self.scene.sample(now_micros);
        let (canvas, _) = canvas::render(&self.scene, RASTER_WIDTH, RASTER_HEIGHT, &NoTextures)
            .map_err(|_| {
                NativeFailure::new(
                    abi::CORE_ERROR,
                    "LUCA_FRAME",
                    "scene frame could not be rendered",
                )
            })?;
        let generation = self.generation.checked_add(1).ok_or_else(|| {
            NativeFailure::new(abi::CORE_ERROR, "LUCA_FRAME", "frame generation exhausted")
        })?;
        self.generation = generation;
        self.published = Some(Published {
            generation,
            timestamp_ns: now_micros.saturating_mul(1000),
            pixels: Arc::new(canvas.pixels),
        });
        self.next_tick = due_tick(now_micros).saturating_add(1);
        Ok(())
    }
}

fn request(message: &'static str) -> NativeFailure {
    NativeFailure::new(abi::INVALID_ARGUMENT, "LUCA_REQUEST", message)
}

fn state_failure(message: &'static str) -> NativeFailure {
    NativeFailure::new(abi::INVALID_STATE, "LUCA_STATE", message)
}

fn stale(message: &'static str) -> NativeFailure {
    NativeFailure::new(abi::STALE_CONTEXT, "LUCA_STALE", message)
}

fn cancelled() -> NativeFailure {
    NativeFailure::new(abi::CANCELLED, "LUCA_CANCELLED", "session was cancelled")
}

/// Per-session state owned by the ABI lifecycle.
pub struct Session {
    session_epoch: u64,
    context_epoch: u64,
    output_epoch: u64,
    surface: abi::SurfaceInfo,
    cancelled: AtomicBool,
    audio_stop: Arc<AtomicBool>,
    leases: Arc<AtomicUsize>,
    directories: Option<Directories>,
    pump: Mutex<Pump>,
}

impl Session {
    /// Create a session for the host-provided epoch with a fixed RGBA8 raster.
    pub fn new(session_epoch: u64) -> Self {
        let clock = Box::new(MonotonicClock {
            origin: Instant::now(),
        });
        Self::build(session_epoch, clock, AudioDevice::Native)
    }

    /// Create a session driven by an injected host clock.
    pub fn with_clock<C>(session_epoch: u64, clock: C) -> Self
    where
        C: Clock + Send + Sync + 'static,
    {
        Self::build(session_epoch, Box::new(clock), AudioDevice::Native)
    }

    /// Create a session that uses the requested audio device.
    pub fn with_audio_device(session_epoch: u64, device: AudioDevice) -> Self {
        let clock = Box::new(MonotonicClock {
            origin: Instant::now(),
        });
        Self::build(session_epoch, clock, device)
    }

    /// Create a session driven by an injected clock and audio device.
    pub fn with_clock_and_audio<C>(
        session_epoch: u64,
        clock: C,
        device: AudioDevice,
    ) -> Self
    where
        C: Clock + Send + Sync + 'static,
    {
        Self::build(session_epoch, Box::new(clock), device)
    }

    fn build(session_epoch: u64, clock: Box<dyn Clock + Send + Sync>, device: AudioDevice) -> Self {
        let surface = abi::SurfaceInfo {
            kind: abi::SURFACE_CPU,
            pixel_format: abi::PIXEL_RGBA8,
            color: abi::COLOR_SRGB,
            // Complete game frames are opaque; the host ignores alpha bytes.
            alpha: abi::ALPHA_IGNORED,
            rows: abi::ROWS_TOP_DOWN,
            logical: abi::Extent {
                width: RASTER_WIDTH,
                height: RASTER_HEIGHT,
            },
            raster: abi::Extent {
                width: RASTER_WIDTH,
                height: RASTER_HEIGHT,
            },
            stride: u64::from(RASTER_WIDTH) * 4,
        };
        let audio_stop = Arc::new(AtomicBool::new(false));
        let audio = AudioOutput::new(device, Arc::clone(&audio_stop));
        Self {
            session_epoch,
            context_epoch: CONTEXT_EPOCH,
            output_epoch: OUTPUT_EPOCH,
            surface,
            cancelled: AtomicBool::new(false),
            audio_stop,
            leases: Arc::new(AtomicUsize::new(0)),
            directories: None,
            pump: Mutex::new(Pump::new(clock, audio)),
        }
    }

    pub fn session_epoch(&self) -> u64 {
        self.session_epoch
    }

    pub fn context_epoch(&self) -> u64 {
        self.context_epoch
    }

    pub fn output_epoch(&self) -> u64 {
        self.output_epoch
    }

    pub fn surface(&self) -> abi::SurfaceInfo {
        self.surface
    }

    /// Install the resolved save/cache directories for this session.
    pub fn with_directories(mut self, directories: Directories) -> Self {
        self.directories = Some(directories);
        self
    }

    /// Resolved write-scoped directories, when the session was opened with them.
    pub fn directories(&self) -> Option<&Directories> {
        self.directories.as_ref()
    }

    /// Write a save container, thumbnail included, below the declared save root.
    pub fn write_save(&self, save: &crate::save::SaveFile, name: &str) -> Result<PathBuf, LucaError> {
        let directories = self.directories.as_ref().ok_or_else(|| {
            LucaError::Invalid("session has no declared save directory".to_string())
        })?;
        directories.save_path(Path::new(name))?;
        save.write(&directories.save_directory, name)
    }

    fn lock_pump(&self) -> MutexGuard<'_, Pump> {
        self.pump
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn check_identity(&self, identity: abi::FrameIdentity) -> Result<(), NativeFailure> {
        if identity.session_epoch != 0 && identity.session_epoch != self.session_epoch {
            return Err(stale("frame identity belongs to another session"));
        }
        if identity.output_epoch != 0 && identity.output_epoch != self.output_epoch {
            return Err(stale("frame identity belongs to another output epoch"));
        }
        Ok(())
    }

    fn validate_event(&self, event: &abi::InputEvent) -> Result<QueuedInput, NativeFailure> {
        if !matches!(
            event.kind,
            abi::INPUT_KEY
                | abi::INPUT_POINTER_MOVE
                | abi::INPUT_POINTER_BUTTON
                | abi::INPUT_WHEEL
                | abi::INPUT_WINDOW
                | abi::INPUT_POINTER_CANCEL
        ) {
            return Err(request("input event kind is not supported"));
        }
        if event.pressed > 1 || event.repeat > 1 {
            return Err(request("pressed and repeat must be zero or one"));
        }
        if event.window.focused > 1 || event.window.suspended > 1 {
            return Err(request("window booleans must be zero or one"));
        }
        if !event.x.is_finite() || !event.y.is_finite() || !event.window.scale_factor.is_finite()
        {
            return Err(request("input coordinates must be finite"));
        }
        if matches!(event.kind, abi::INPUT_POINTER_BUTTON | abi::INPUT_POINTER_CANCEL)
            && !(abi::BUTTON_PRIMARY..=5).contains(&event.button)
        {
            return Err(request("pointer button is not supported"));
        }
        self.check_identity(event.displayed)?;
        let physical_key = unsafe { event.physical_key.text(PHYSICAL_KEY_LIMIT) }
            .map_err(|_| request("physical key is not valid UTF-8"))?
            .to_owned();
        let logical_key = unsafe { event.logical_key.text(LOGICAL_KEY_LIMIT) }
            .map_err(|_| request("logical key is not valid UTF-8"))?
            .to_owned();
        Ok(QueuedInput {
            kind: event.kind,
            pressed: event.pressed != 0,
            repeat: event.repeat != 0,
            button: event.button,
            physical_key,
            logical_key,
            x: event.x,
            y: event.y,
            displayed: event.displayed,
            window: QueuedWindow {
                drawable_width: event.window.drawable_width,
                drawable_height: event.window.drawable_height,
                focused: event.window.focused != 0,
                suspended: event.window.suspended != 0,
            },
        })
    }

    /// Copy host input events into the ordered session queue.
    pub fn input(&self, events: &[abi::InputEvent]) -> Result<(), NativeFailure> {
        if events.len() > MAX_INPUT_EVENTS {
            return Err(request("too many input events in one call"));
        }
        if self.is_cancelled() {
            return Err(cancelled());
        }
        let mut records = Vec::with_capacity(events.len());
        for event in events {
            records.push(self.validate_event(event)?);
        }
        let mut pump = self.lock_pump();
        if pump.inputs.len() + records.len() > INPUT_QUEUE_CAPACITY {
            return Err(NativeFailure::new(
                abi::CAPACITY,
                "LUCA_INPUT_QUEUE",
                "input queue is full",
            ));
        }
        pump.inputs.extend(records);
        Ok(())
    }

    /// Pause or resume the pump. Unknown controls are unsupported.
    pub fn control(&self, command: u32) -> Result<(), NativeFailure> {
        if self.is_cancelled() {
            return Err(cancelled());
        }
        let mut pump = self.lock_pump();
        match command {
            abi::CONTROL_PAUSE => {
                if pump.finished {
                    return Err(state_failure("session already finished"));
                }
                pump.paused = true;
                pump.audio.set_paused(true);
                Ok(())
            }
            abi::CONTROL_RESUME => {
                if pump.finished {
                    return Err(state_failure("session already finished"));
                }
                pump.paused = false;
                pump.audio.set_paused(false);
                Ok(())
            }
            _ => Err(NativeFailure::new(
                abi::UNSUPPORTED,
                "LUCA_UNSUPPORTED",
                "control command is not supported",
            )),
        }
    }

    /// Snapshot the ABI-visible session state.
    pub fn state(&self) -> abi::SessionState {
        let pump = self.lock_pump();
        let state = if self.is_cancelled() || pump.finished {
            abi::SESSION_FINISHED
        } else if pump.paused {
            abi::SESSION_PAUSED
        } else {
            abi::SESSION_RUNNING
        };
        abi::SessionState {
            state,
            flags: 0,
            context_epoch: self.context_epoch,
            output_epoch: self.output_epoch,
            error: abi::Error::default(),
        }
    }

    /// Step the pump on the host clock and return the current frame lease.
    ///
    /// `previous` names the frame the host already holds; an identity from a
    /// different session or output epoch is rejected as stale, and an exact
    /// match reports `FRAME_UNCHANGED` without granting another lease.
    pub fn frame(&self, previous: abi::FrameIdentity) -> Result<abi::FrameSurface, NativeFailure> {
        if self.is_cancelled() {
            return Err(cancelled());
        }
        self.check_identity(previous)?;
        let mut pump = self.lock_pump();
        let now = pump.clock.now_micros();
        pump.advance(now)?;
        if previous.generation > pump.generation {
            return Err(stale("frame identity is ahead of the published generation"));
        }
        let mut surface = abi::FrameSurface {
            state: abi::FRAME_PENDING,
            reserved: 0,
            identity: abi::FrameIdentity {
                session_epoch: self.session_epoch,
                output_epoch: self.output_epoch,
                generation: pump.generation,
            },
            timestamp_ns: 0,
            info: self.surface,
            cpu: abi::CpuLease {
                pixels: abi::Bytes::EMPTY,
                owner: ptr::null_mut(),
                release: None,
            },
        };
        if let Some(published) = &pump.published {
            surface.identity.generation = published.generation;
            surface.timestamp_ns = published.timestamp_ns;
            if previous == surface.identity {
                surface.state = abi::FRAME_UNCHANGED;
            } else {
                surface.cpu = lease_cpu(&published.pixels, &self.leases, |pixels| pixels.as_slice())
                    .ok_or_else(|| {
                        NativeFailure::new(
                            abi::CAPACITY,
                            "LUCA_FRAME_LEASES",
                            "too many unreleased CPU frame leases",
                        )
                    })?;
                surface.state = abi::FRAME_READY;
            }
        }
        Ok(surface)
    }

    /// Queue one playback operation on the session audio output.
    ///
    /// The audio worker starts lazily on the first playback command; pause
    /// stops mixing and `close` drains and joins the worker.
    pub fn send_audio(&self, command: AudioCommand) -> Result<(), NativeFailure> {
        if self.is_cancelled() {
            return Err(cancelled());
        }
        let mut pump = self.lock_pump();
        pump.audio.send(command).map_err(|_| {
            NativeFailure::new(
                abi::CORE_ERROR,
                "LUCA_AUDIO",
                "audio output is unavailable",
            )
        })
    }

    /// Drop the session's reference to the last published frame.
    ///
    /// Leases already handed to the host own their pixel buffer, so they stay
    /// readable and releasable after this call and after `close`.
    pub fn release_frame(&self) {
        let mut pump = self.lock_pump();
        pump.published = None;
    }

    /// Drain and stop session audio, then release the published frame.
    ///
    /// Called by the ABI `close` callback before the handle is forgotten.
    pub fn close(&self) -> Result<(), NativeFailure> {
        let mut pump = self.lock_pump();
        pump.published = None;
        pump.audio.close().map_err(|_| {
            NativeFailure::new(
                abi::CORE_ERROR,
                "LUCA_AUDIO",
                "audio output could not be drained",
            )
        })
    }

    /// Publish cancellation to the owner thread. Safe to call concurrently
    /// with ordinary lifecycle calls and on an already cancelled session.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.audio_stop.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn lease_count(&self) -> usize {
        self.leases.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn lease_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.leases)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;
    use std::time::Duration;

    use super::*;

    struct FakeClock(Arc<AtomicU64>);

    impl Clock for FakeClock {
        fn now_micros(&self) -> u64 {
            self.0.load(Ordering::Acquire)
        }
    }

    fn clocked_session(epoch: u64) -> (Session, Arc<AtomicU64>) {
        let now = Arc::new(AtomicU64::new(0));
        let session = Session::with_clock(epoch, FakeClock(Arc::clone(&now)));
        (session, now)
    }

    fn key_event(physical: &'static str, logical: &'static str, pressed: u32) -> abi::InputEvent {
        abi::InputEvent {
            kind: abi::INPUT_KEY,
            pressed,
            repeat: 0,
            button: 0,
            physical_key: abi::Bytes::from_static(physical.as_bytes()),
            logical_key: abi::Bytes::from_static(logical.as_bytes()),
            x: 0.0,
            y: 0.0,
            displayed: abi::FrameIdentity::default(),
            window: abi::WindowState {
                drawable_width: 1920,
                drawable_height: 1080,
                scale_factor: 1.0,
                focused: 1,
                suspended: 0,
            },
        }
    }

    fn adopt(surface: abi::FrameSurface, epoch: u64) -> abi::CpuFrame {
        unsafe { abi::CpuFrame::adopt(surface, epoch) }.expect("lease is valid")
    }

    fn code(error: &NativeFailure) -> String {
        let diagnostic = error.diagnostic();
        String::from_utf8_lossy(&diagnostic.code[..diagnostic.code_len as usize]).into_owned()
    }

    /// Frame publication advances only when the injected host clock reaches a
    /// 60 Hz tick; a frozen clock returns immediately without real-time waits.
    #[test]
    fn session_step_is_clock_driven() {
        let (session, now) = clocked_session(7);
        let first = session.frame(abi::FrameIdentity::default()).expect("first frame");
        assert_eq!(first.state, abi::FRAME_READY);
        assert_eq!(first.identity.session_epoch, 7);
        assert_eq!(first.identity.output_epoch, OUTPUT_EPOCH);
        assert_eq!(first.identity.generation, 1);
        assert_eq!(first.timestamp_ns, 0);
        assert_eq!(first.info.raster.width, RASTER_WIDTH);
        assert_eq!(first.info.raster.height, RASTER_HEIGHT);
        assert_eq!(first.info.stride, u64::from(RASTER_WIDTH) * 4);
        assert_eq!(first.info.pixel_format, abi::PIXEL_RGBA8);
        assert_eq!(first.validate_cpu(7), Ok(()));

        let lease = adopt(first, 7);
        let identity = lease.identity();
        assert_eq!(
            lease.pixels().len(),
            (RASTER_WIDTH as usize) * (RASTER_HEIGHT as usize) * 4
        );
        assert_eq!(session.lease_count(), 1);
        drop(lease);
        assert_eq!(session.lease_count(), 0);

        // Frozen clock: no new generation, no lease, no real-time sleep.
        let started = Instant::now();
        for _ in 0..100 {
            let surface = session.frame(identity).expect("frozen poll");
            assert_eq!(surface.state, abi::FRAME_UNCHANGED);
            assert_eq!(surface.identity, identity);
            assert!(surface.cpu.release.is_none());
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "frame polls on a frozen clock must not wait for real time"
        );
        assert_eq!(now.load(Ordering::Acquire), 0);

        // Reaching the next 60 Hz deadline publishes generation 2 stably.
        now.store(frame_micros(1), Ordering::Release);
        let second = session.frame(identity).expect("second tick");
        assert_eq!(second.state, abi::FRAME_READY);
        assert_eq!(second.identity.generation, 2);
        assert_ne!(second.identity, identity);
        assert_eq!(second.timestamp_ns, frame_micros(1) * 1000);
        let lease = adopt(second, 7);
        assert_eq!(lease.identity().generation, 2);
        let second_identity = lease.identity();
        drop(lease);
        let unchanged = session.frame(second_identity).expect("unchanged poll");
        assert_eq!(unchanged.state, abi::FRAME_UNCHANGED);
        assert_eq!(unchanged.identity, second_identity);
    }

    /// Identities from another session, output epoch or a future generation
    /// must be rejected instead of being reported as unchanged.
    #[test]
    fn stale_epoch_frames_are_rejected() {
        let (session, _now) = clocked_session(7);
        let first = session.frame(abi::FrameIdentity::default()).expect("first frame");
        let current = first.identity;
        drop(adopt(first, 7));

        for previous in [
            abi::FrameIdentity {
                session_epoch: 8,
                ..current
            },
            abi::FrameIdentity {
                output_epoch: current.output_epoch + 1,
                ..current
            },
            abi::FrameIdentity {
                generation: current.generation + 1,
                ..current
            },
        ] {
            let error = session.frame(previous).expect_err("stale identity");
            assert_eq!(error.status, abi::STALE_CONTEXT);
            assert_eq!(code(&error), "LUCA_STALE");
        }

        let mut event = key_event("Enter", "Enter", 1);
        event.displayed = abi::FrameIdentity {
            session_epoch: 8,
            ..current
        };
        let error = session.input(&[event]).expect_err("stale input frame");
        assert_eq!(error.status, abi::STALE_CONTEXT);

        // A surface from this session cannot be adopted under another epoch.
        let fresh = session
            .frame(abi::FrameIdentity::default())
            .expect("fresh request");
        assert_eq!(fresh.state, abi::FRAME_READY);
        assert_eq!(
            unsafe { abi::CpuFrame::adopt(fresh, 8) }.err(),
            Some(abi::STALE_CONTEXT)
        );
        assert_eq!(session.lease_count(), 0);
    }

    /// Each lease is released exactly once, at most three are outstanding,
    /// and outstanding leases survive `release_frame` and session close.
    #[test]
    fn frame_lease_released_once() {
        let (session, _now) = clocked_session(7);
        let first = session.frame(abi::FrameIdentity::default()).expect("first frame");
        assert_eq!(first.state, abi::FRAME_READY);
        assert_eq!(session.lease_count(), 1);
        let lease = adopt(first, 7);
        assert_eq!(session.lease_count(), 1);
        drop(lease);
        assert_eq!(session.lease_count(), 0);

        let mut surfaces = Vec::new();
        for _ in 0..3 {
            let surface = session.frame(abi::FrameIdentity::default()).expect("lease");
            assert_eq!(surface.state, abi::FRAME_READY);
            surfaces.push(surface);
        }
        assert_eq!(session.lease_count(), 3);
        let error = session.frame(abi::FrameIdentity::default()).expect_err("fourth lease");
        assert_eq!(error.status, abi::CAPACITY);
        assert_eq!(code(&error), "LUCA_FRAME_LEASES");

        let returned = surfaces.pop().expect("three surfaces");
        drop(adopt(returned, 7));
        assert_eq!(session.lease_count(), 2);
        let replacement = session.frame(abi::FrameIdentity::default()).expect("lease again");
        assert_eq!(replacement.state, abi::FRAME_READY);
        assert_eq!(session.lease_count(), 3);
        drop(adopt(replacement, 7));
        assert_eq!(session.lease_count(), 2);

        let leases = session.lease_counter();
        session.release_frame();
        drop(session);
        for surface in surfaces {
            let lease = adopt(surface, 7);
            assert_eq!(
                lease.pixels().len(),
                (RASTER_WIDTH as usize) * (RASTER_HEIGHT as usize) * 4
            );
            drop(lease);
        }
        assert_eq!(leases.load(Ordering::Acquire), 0);
    }

    /// Pause and resume move the reported state; a paused pump ignores clock
    /// advance until it resumes.
    #[test]
    fn control_pauses_and_resumes_the_pump() {
        let (session, now) = clocked_session(7);
        let first = session.frame(abi::FrameIdentity::default()).expect("first frame");
        let identity = first.identity;
        drop(adopt(first, 7));

        session.control(abi::CONTROL_PAUSE).expect("pause");
        assert_eq!(session.state().state, abi::SESSION_PAUSED);
        now.store(frame_micros(1), Ordering::Release);
        let held = session.frame(identity).expect("paused poll");
        assert_eq!(held.state, abi::FRAME_UNCHANGED);
        assert_eq!(held.identity, identity);

        session.control(abi::CONTROL_RESUME).expect("resume");
        assert_eq!(session.state().state, abi::SESSION_RUNNING);
        let next = session.frame(identity).expect("resumed poll");
        assert_eq!(next.state, abi::FRAME_READY);
        assert_eq!(next.identity.generation, 2);
        drop(adopt(next, 7));

        let error = session.control(abi::CONTROL_RETRY).expect_err("retry");
        assert_eq!(error.status, abi::UNSUPPORTED);

        session.cancel();
        assert_eq!(session.state().state, abi::SESSION_FINISHED);
        assert_eq!(
            session.frame(abi::FrameIdentity::default()).expect_err("cancelled frame").status,
            abi::CANCELLED
        );
        assert_eq!(
            session.control(abi::CONTROL_PAUSE).expect_err("cancelled control").status,
            abi::CANCELLED
        );
    }

    /// The queue keeps host event order and owns copies after the host memory
    /// goes away; malformed events and overflow are rejected.
    #[test]
    fn input_queue_preserves_order_and_copies_host_storage() {
        let (session, _now) = clocked_session(7);
        let expected = ["KeyA", "KeyB", "KeyC"];
        let mut events = Vec::new();
        {
            let physical = expected.map(str::to_owned);
            let logical = [String::from("a"), String::from("b"), String::from("c")];
            for index in 0..3 {
                events.push(abi::InputEvent {
                    kind: abi::INPUT_KEY,
                    pressed: 1,
                    repeat: 0,
                    button: 0,
                    physical_key: abi::Bytes::new(physical[index].as_bytes()),
                    logical_key: abi::Bytes::new(logical[index].as_bytes()),
                    x: 0.0,
                    y: 0.0,
                    displayed: abi::FrameIdentity::default(),
                    window: abi::WindowState {
                        drawable_width: 1920,
                        drawable_height: 1080,
                        scale_factor: 1.0,
                        focused: 1,
                        suspended: 0,
                    },
                });
            }
            session.input(&events).expect("events queue");
        }
        drop(events);

        {
            let pump = session.lock_pump();
            let queued: Vec<_> = pump.inputs.iter().collect();
            assert_eq!(queued.len(), 3);
            for (index, item) in queued.iter().enumerate() {
                assert_eq!(item.physical_key, expected[index]);
                assert_eq!(item.logical_key, ["a", "b", "c"][index]);
                assert!(item.pressed);
                assert!(!item.repeat);
                assert!(item.window.focused);
            }
        }

        let mut bad = key_event("KeyA", "a", 1);
        bad.pressed = 2;
        assert_eq!(
            session.input(&[bad]).expect_err("bad pressed").status,
            abi::INVALID_ARGUMENT
        );
        let mut bad_kind = key_event("KeyA", "a", 1);
        bad_kind.kind = 99;
        assert_eq!(
            session.input(&[bad_kind]).expect_err("bad kind").status,
            abi::INVALID_ARGUMENT
        );
        let mut bad_utf8 = key_event("KeyA", "a", 1);
        let invalid = [0xffu8, 0xfe];
        bad_utf8.logical_key = abi::Bytes::new(&invalid);
        assert_eq!(
            session.input(&[bad_utf8]).expect_err("bad utf8").status,
            abi::INVALID_ARGUMENT
        );

        // The queue stays ordered and bounded.
        for _ in 0..15 {
            let batch: Vec<_> = (0..MAX_INPUT_EVENTS)
                .map(|_| key_event("KeyA", "a", 1))
                .collect();
            session.input(&batch).expect("batch queues");
        }
        let remaining = INPUT_QUEUE_CAPACITY - 3 - 15 * MAX_INPUT_EVENTS;
        let tail: Vec<_> = (0..remaining)
            .map(|_| key_event("KeyA", "a", 1))
            .collect();
        session.input(&tail).expect("tail fits");
        assert_eq!(
            session
                .input(&[key_event("KeyA", "a", 1)])
                .expect_err("queue full")
                .status,
            abi::CAPACITY
        );
        let pump = session.lock_pump();
        assert_eq!(pump.inputs.len(), INPUT_QUEUE_CAPACITY);
        assert_eq!(pump.inputs.front().expect("front").physical_key, "KeyA");
        assert_eq!(pump.inputs.back().expect("back").physical_key, "KeyA");
    }

    /// Repeated polls on a frozen clock must return immediately rather than
    /// sleeping or spinning for the next host tick.
    #[test]
    fn no_wallclock_sleep() {
        let (session, now) = clocked_session(7);
        let first = session.frame(abi::FrameIdentity::default()).expect("first frame");
        let identity = first.identity;
        drop(adopt(first, 7));

        let started = Instant::now();
        for _ in 0..100 {
            let surface = session.frame(identity).expect("frozen poll");
            assert_eq!(surface.state, abi::FRAME_UNCHANGED);
            let state = session.state();
            assert_eq!(state.state, abi::SESSION_RUNNING);
            session.input(&[key_event("Enter", "Enter", 1)]).expect("input");
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "pump polls must not sleep until the next deadline"
        );
        assert_eq!(now.load(Ordering::Acquire), 0);
    }
}
