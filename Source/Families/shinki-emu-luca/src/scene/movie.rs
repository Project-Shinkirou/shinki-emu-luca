//! Movie playback feeding decoded frames to scene layers.
//!
//! `MOVIE` names a movie and, in the four-byte tail form, the image surface
//! word its frames belong to (`tasks/LUCA-SPEC.md` §4.20). Decoding runs on the
//! worker thread of `shinki-emu-sdk`; [`MovieStage::poll`] only drains completed
//! work, so a VM step never waits for the decoder. Frames are presented as
//! [`Image`] through [`TextureSource`], so layers whose image reference equals
//! the surface word composite the current frame with the rest of the scene.
//!
//! `MVT` containers are parsed by [`crate::mvt`] and decoded through the same
//! worker contract; malformed or unsupported variants are recorded as
//! diagnostics and counted without breaking the session.

use std::collections::VecDeque;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
#[cfg(not(target_os = "emscripten"))]
use std::sync::atomic::Ordering;

use shinki_emu_sdk::CoreError;
use shinki_emu_sdk::video::{
    DecodeCompletion, DecodedMediaPacket, VideoLimits,
};

use crate::audio::movie::{MovieAudio, MovieMix, WebmTimeline};
use crate::cz::Image;
use crate::error::LucaError;
use crate::mvt::bgra_to_rgba;
use crate::mvt;
#[cfg(not(target_os = "emscripten"))]
use crate::mvt::{MvtLoop,MvtNext};
#[cfg(not(target_os = "emscripten"))]
use shinki_emu_sdk::video::{AudioOutputFormat, VideoDecoderWorker, stage_movie_file};
use crate::profile::MovieSource;
use crate::scene::canvas::TextureSource;

/// Largest single decoded packet the worker may hand back; matches the SDK
/// default video frame bound.
#[cfg(not(target_os = "emscripten"))]
const FRAME_BUDGET: usize = 64 * 1024 * 1024;
// A Vorbis block can be as short as 128 samples. A fixed eight-packet
// batch can empty the audio queue even when VP9 keeps up with the clock.
#[cfg(not(target_os = "emscripten"))]
const BATCH_PACKETS: usize = 16;
// Limit lookahead by bytes as well as picture count. A stalled audio
// clock cannot accumulate the rest of the film in memory.
#[cfg(not(target_os = "emscripten"))]
const COMPACT: bool = cfg!(any(
    target_os = "android",
    target_os = "ios",
    target_env = "ohos",
    target_arch = "wasm32"
));
#[cfg(not(target_os = "emscripten"))]
const QUEUED_BYTES: usize = if COMPACT { 48 } else { 96 } * 1024 * 1024;
#[cfg(not(target_os = "emscripten"))]
const QUEUED_PICTURES: usize = if COMPACT { 6 } else { 12 };
const MAX_MOVIE_BYTES: usize = 512 * 1024 * 1024;
/// Copy chunk for staging a loose movie file on the worker thread.
#[cfg(not(target_os = "emscripten"))]
const COPY_CHUNK: usize = 64 * 1024;
/// Largest loose `MVT` file read for decoding.
const MAX_MVT_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// One decoded video frame with its presentation time.
#[derive(Clone, Debug)]
pub struct MovieFrame {
    pub pts_us: u64,
    pub duration_us: u64,
    pub image: Arc<Image>,
}

/// Non-blocking frame source used by [`MoviePlayer`].
///
/// The production implementation wraps the SDK worker; tests use the same
/// contract to drive frames without a media file.
pub trait MovieDecoder: Send {
    /// Transport EOF can precede the last queued picture. This permits a
    /// silent video tail to continue once submitted PCM has drained.
    fn packets_ended(&self) -> bool {
        self.finished()
    }
    /// Buffer a short lead before starting a clocked PCM track. Decoders
    /// without audio, or with their own buffer, can start immediately.
    fn preroll(&self) -> bool {
        false
    }
    /// Feed associated audio even if a video frame is waiting for its PTS.
    fn prefetch(&mut self) -> Result<(), LucaError> {
        Ok(())
    }
    /// Poll without waiting. `Ok(None)` means no frame is ready yet.
    fn poll(&mut self) -> Result<Option<MovieFrame>, LucaError>;
    /// Whether the stream reached its end and will produce no more frames.
    fn finished(&self) -> bool {
        false
    }
}

/// One movie being played.
pub struct MoviePlayer {
    name: String,
    target_image: Option<u16>,
    decoder: Option<Box<dyn MovieDecoder>>,
    frame: Option<MovieFrame>,
    frames_decoded: u64,
    frame_changes: u64,
    finished: bool,
    error: Option<String>,
    mvt_header: Option<mvt::MvtHeader>,
    playback: Option<MovieClock>,
}

#[derive(Default)]
struct MovieClock {
    audio: MovieAudio,
    attached: bool,
    origin: Option<u64>,
    next: Option<MovieFrame>,
    tail: Option<(u64, u64)>,
    position: u64,
}

impl MovieClock {
    fn position(&mut self, now: u64, eof: bool) -> u64 {
        let start = *self.origin.get_or_insert(now);
        let time = match self.audio.clock() {
            Some((pcm, true)) if eof => {
                // A silent tail after the final submitted audio packet
                // advances from the presentation clock at the drain point.
                let (at, offset) = *self.tail.get_or_insert((now, pcm));
                offset.saturating_add(now.saturating_sub(at))
            }
            Some((pcm, _)) => pcm,
            None => now.saturating_sub(start),
        };
        self.position = self.position.max(time);
        self.position
    }
}

impl MoviePlayer {
    /// Open `source` with the SDK video decoder.
    ///
    /// A loose file is staged on the worker thread in bounded chunks; packed
    /// and loose entries starting with the `MVT` magic go through
    /// [`mvt::MvtDecoder`] over their embedded WebM payload.
    pub fn open(
        name: &str,
        target_image: Option<u16>,
        source: MovieSource,
    ) -> Result<Self, LucaError> {
        Self::open_inner(name, target_image, source, None)
    }

    fn open_inner(
        name: &str,
        target_image: Option<u16>,
        source: MovieSource,
        playback: Option<MovieClock>,
    ) -> Result<Self, LucaError> {
        let sound = playback.as_ref().map(|clock| clock.audio.clone());
        #[cfg(target_os = "emscripten")]
        {
            let (decoder, header) = browser::open(&source, sound)?;
            let mut player = Self::with_decoder(name, target_image, Box::new(decoder));
            player.mvt_header = header;
            player.playback = playback;
            Ok(player)
        }
        #[cfg(not(target_os = "emscripten"))]
        {
            let format = sound.as_ref().map(|_| AudioOutputFormat {
                sample_rate: crate::audio::mixer::SAMPLE_RATE,
                channels: crate::audio::mixer::CHANNELS as u16,
            });
            let mut mvt_header = None;
            let decoder: Box<dyn MovieDecoder> = match source {
                MovieSource::Packed(bytes) => {
                    if is_mvt(&bytes) {
                        let decoder = mvt::MvtDecoder::open(&bytes, MvtLoop::Once)?;
                        mvt_header = Some(decoder.header());
                        Box::new(MvtMovieDecoder { inner: decoder })
                    } else {
                        if bytes.is_empty() {
                            return Err(LucaError::Invalid("movie entry is empty".to_string()));
                        }
                        let limits = movie_limits(bytes.len() as u64)?;
                        let worker =
                            VideoDecoderWorker::open_preferred_bytes(&bytes, None, limits, format)
                                .map_err(map_core)?;
                        Box::new(SdkDecoder::new(worker, sound, &bytes))
                    }
                }
                MovieSource::Loose(path) => {
                    let header = loose_header(&path)?;
                    if is_mvt(&header) {
                        let bytes = read_mvt_file(&path)?;
                        let decoder = mvt::MvtDecoder::open(&bytes, MvtLoop::Once)?;
                        mvt_header = Some(decoder.header());
                        Box::new(MvtMovieDecoder { inner: decoder })
                    } else {
                        let limits = movie_limits(std::fs::metadata(&path)?.len())?;
                        let worker = VideoDecoderWorker::open_preferred_file(
                            move |stop| {
                                use std::io::Write;

                                let mut input = File::open(&path).map_err(source_error)?;
                                let mut staged = stage_movie_file(None, "shinki-luca-movie-")
                                    .map_err(source_error)?;
                                let mut buffer = vec![0u8; COPY_CHUNK];
                                let mut remaining = limits.max_encoded_bytes;
                                loop {
                                    if stop.load(Ordering::Acquire) {
                                        return Err(CoreError::invalid(
                                            "SHINKI_LUCA_MOVIE_CANCELLED",
                                            "movie staging was cancelled",
                                        ));
                                    }
                                    let read = input.read(&mut buffer).map_err(source_error)?;
                                    if read == 0 {
                                        break;
                                    }
                                    remaining = remaining.checked_sub(read).ok_or_else(|| {
                                        CoreError::invalid(
                                            "SHINKI_LUCA_MOVIE_SIZE",
                                            "movie changed while staging",
                                        )
                                    })?;
                                    staged.write_all(&buffer[..read]).map_err(source_error)?;
                                }
                                Ok(staged)
                            },
                            None,
                            limits,
                            format,
                        )
                        .map_err(map_core)?;
                        Box::new(SdkDecoder::new(worker, sound, &header))
                    }
                }
            };
            let mut player = Self::with_decoder(name, target_image, decoder);
            player.mvt_header = mvt_header;
            player.playback = playback;
            Ok(player)
        }
    }

    /// Build a player around an injected decoder.
    pub fn with_decoder(
        name: &str,
        target_image: Option<u16>,
        decoder: Box<dyn MovieDecoder>,
    ) -> Self {
        Self {
            name: name.to_owned(),
            target_image,
            decoder: Some(decoder),
            frame: None,
            frames_decoded: 0,
            frame_changes: 0,
            finished: false,
            error: None,
            mvt_header: None,
            playback: None,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Header metadata when this player decodes an `MVT` container.
    pub fn mvt_header(&self) -> Option<mvt::MvtHeader> {
        self.mvt_header
    }

    pub fn target_image(&self) -> Option<u16> {
        self.target_image
    }

    pub fn current_frame(&self) -> Option<&MovieFrame> {
        self.frame.as_ref()
    }

    pub fn frames_decoded(&self) -> u64 {
        self.frames_decoded
    }

    pub fn finished(&self) -> bool {
        self.finished
    }

    fn advance_clocked(&mut self, now: u64) -> Result<bool, LucaError> {
        let Some(clock) = self.playback.as_mut() else {
            return Ok(self.poll());
        };
        if self.finished {
            return Ok(false);
        }
        let Some(decoder) = &mut self.decoder else {
            return Ok(false);
        };
        decoder.prefetch()?;
        let mut changed = false;
        for _ in 0..8 {
            if clock.next.is_none() && !decoder.finished() {
                clock.next = decoder.poll()?;
            }
            if self.frame.is_none() && clock.next.is_none() && !decoder.finished() {
                return Ok(changed);
            }
            let elapsed = clock.position(now, decoder.packets_ended());
            if let Some(next) = &clock.next {
                if next.pts_us > elapsed {
                    break;
                }
                self.frame = clock.next.take();
                self.frames_decoded += 1;
                changed = true;
                continue;
            }
            if decoder.finished() {
                let video_done = self
                    .frame
                    .as_ref()
                    .is_none_or(|f| elapsed >= f.pts_us.saturating_add(f.duration_us.max(1)));
                let audio_done = clock.audio.clock().is_none_or(|(_, drained)| drained);
                self.finished = video_done && audio_done;
            }
            break;
        }
        Ok(changed)
    }

    fn take_mix(&mut self) -> Option<MovieMix> {
        let clock = self.playback.as_mut()?;
        if clock.attached
            || clock.audio.clock().is_none()
            || self
                .decoder
                .as_ref()
                .is_some_and(|decoder| decoder.preroll())
        {
            return None;
        }
        clock.attached = true;
        Some(clock.audio.mix())
    }

    /// Failure reported by the decoder; the player stops polling afterwards.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Poll the decoder without waiting. Returns whether a new frame became
    /// current.
    pub fn poll(&mut self) -> bool {
        if self.error.is_some() {
            return false;
        }
        let Some(decoder) = self.decoder.as_mut() else {
            return false;
        };
        let result = decoder.poll();
        let finished = decoder.finished();
        self.finished = finished;
        match result {
            Ok(Some(frame)) => {
                self.frame = Some(frame);
                self.frames_decoded += 1;
                true
            }
            Ok(None) => false,
            Err(error) => {
                self.error = Some(error.to_string());
                false
            }
        }
    }
}

impl TextureSource for MoviePlayer {
    fn resolve(&self, image: u16) -> Option<Arc<Image>> {
        if self.target_image != Some(image) {
            return None;
        }
        self.frame.as_ref().map(|frame| Arc::clone(&frame.image))
    }
}

/// One diagnostic produced while starting a movie.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MovieDiagnostic {
    pub name: String,
    pub reason: String,
}

/// Numeric playback evidence, without media names, paths or samples.
/// Pictures consumed while catching up in one tick count only once toward
/// frame changes. The audio time is the submitted sample clock, including
/// any authored lead-in and gaps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Playback {
    pub eof: bool,
    pub frames: u64,
    pub frame_changes: u64,
    pub video_end_us: u64,
    pub audio_end_us: Option<u64>,
    pub starved_audio_frames: u64,
}

/// The active movie of a session plus diagnostics for movies that could not
/// start.
#[derive(Default)]
pub struct MovieStage {
    player: Option<MoviePlayer>,
    mvt_opened: usize,
    mvt_unsupported: usize,
    diagnostics: Vec<MovieDiagnostic>,
    pub(crate) playback: Vec<Playback>,
    last_error: Option<String>,
}

impl MovieStage {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn player(&self) -> Option<&MoviePlayer> {
        self.player.as_ref()
    }

    pub fn player_mut(&mut self) -> Option<&mut MoviePlayer> {
        self.player.as_mut()
    }

    pub(crate) fn play(
        &mut self,
        name: &str,
        target: Option<u16>,
        source: MovieSource,
    ) -> Result<(), LucaError> {
        self.player = None;
        self.last_error = None;
        self.player = Some(MoviePlayer::open_inner(
            name,
            target,
            source,
            Some(MovieClock::default()),
        )?);
        Ok(())
    }

    pub(crate) fn active(&self) -> bool {
        self.player
            .as_ref()
            .is_some_and(|p| p.playback.is_some() && !p.finished)
    }

    pub(crate) fn advance(&mut self, now: u64) -> Result<bool, LucaError> {
        let Some(player) = self.player.as_mut() else {
            return Ok(false);
        };
        match player.advance_clocked(now) {
            Ok(changed) => {
                if changed && !player.finished {
                    player.frame_changes += 1;
                }
                Ok(!player.finished)
            }
            Err(error) => {
                self.diagnostics.push(MovieDiagnostic {
                    name: player.name.clone(),
                    reason: error.to_string(),
                });
                self.player = None;
                Err(error)
            }
        }
    }

    pub(crate) fn take_mix(&mut self) -> Option<MovieMix> {
        self.player.as_mut()?.take_mix()
    }

    pub(crate) fn stop(&mut self) {
        if let Some(player) = self.player.take()
            && let Some(clock) = player.playback
        {
            self.playback.push(Playback {
                eof: player.finished,
                frames: player.frames_decoded,
                frame_changes: player.frame_changes,
                video_end_us: player
                    .frame
                    .map_or(0, |f| f.pts_us.saturating_add(f.duration_us)),
                audio_end_us: clock.audio.clock().map(|(us, _)| us),
                starved_audio_frames: clock.audio.starved_frames(),
            });
        }
    }

    pub(crate) fn fullscreen(&self) -> Option<&Arc<Image>> {
        let player = self.player.as_ref()?;
        player.playback.as_ref()?;
        player.current_frame().map(|f| &f.image)
    }

    /// Number of `MVT` containers opened for decoding.
    pub fn mvt_opened(&self) -> usize {
        self.mvt_opened
    }

    /// Number of `MVT` variants rejected with an unsupported diagnostic.
    pub fn mvt_unsupported(&self) -> usize {
        self.mvt_unsupported
    }

    pub fn diagnostics(&self) -> &[MovieDiagnostic] {
        &self.diagnostics
    }

    /// Start one movie from a resolved source. Opening failures are recorded
    /// as diagnostics instead of aborting the script; malformed or unsupported
    /// `MVT` variants are counted without breaking later commands.
    pub fn open(&mut self, name: &str, target_image: Option<u16>, source: MovieSource) {
        let is_mvt = match source_is_mvt(&source) {
            Ok(value) => value,
            Err(error) => {
                self.diagnostics.push(MovieDiagnostic {
                    name: name.to_owned(),
                    reason: error.to_string(),
                });
                return;
            }
        };
        // Browser decoders own the single Worker movie slot until dropped.
        #[cfg(target_os = "emscripten")]
        self.stop();
        match MoviePlayer::open(name, target_image, source) {
            Ok(player) => {
                if is_mvt {
                    self.mvt_opened += 1;
                }
                self.player = Some(player);
            }
            Err(error) => {
                if is_mvt {
                    self.mvt_unsupported += 1;
                }
                self.diagnostics.push(MovieDiagnostic {
                    name: name.to_owned(),
                    reason: error.to_string(),
                });
            }
        }
    }

    /// Start one movie around an injected decoder.
    pub fn start_decoder(
        &mut self,
        name: &str,
        target_image: Option<u16>,
        decoder: Box<dyn MovieDecoder>,
    ) {
        self.player = Some(MoviePlayer::with_decoder(name, target_image, decoder));
    }

    /// Record a movie name that did not resolve to a source.
    pub fn record_missing(&mut self, name: &str, error: &LucaError) {
        self.diagnostics.push(MovieDiagnostic {
            name: name.to_owned(),
            reason: error.to_string(),
        });
    }

    /// Poll the active movie without waiting. Returns whether a new frame
    /// became current. A decoder failure is recorded once as a diagnostic and
    /// never aborts the stage.
    pub fn poll(&mut self) -> bool {
        let (changed, report) = match self.player.as_mut() {
            Some(player) => {
                let changed = player.poll();
                let report = player
                    .error()
                    .filter(|error| self.last_error.as_deref() != Some(*error))
                    .map(|error| {
                        (
                            player.name().to_owned(),
                            error.to_owned(),
                            player.mvt_header().is_some(),
                        )
                    });
                (changed, report)
            }
            None => (false, None),
        };
        if let Some((name, reason, is_mvt)) = report {
            self.last_error = Some(reason.clone());
            if is_mvt {
                self.mvt_unsupported += 1;
            }
            self.diagnostics.push(MovieDiagnostic { name, reason });
        }
        changed
    }
}

impl TextureSource for MovieStage {
    fn resolve(&self, image: u16) -> Option<Arc<Image>> {
        self.player.as_ref()?.resolve(image)
    }
}

/// Whether bytes start with the `MVT` container magic.
pub fn is_mvt(bytes: &[u8]) -> bool {
    bytes.starts_with(b"MVT\0")
}

/// Read an `MVT` container's bytes from a resolved movie source, enforcing
/// the loose-file byte limit.
pub fn mvt_bytes(source: &MovieSource) -> Result<Vec<u8>, LucaError> {
    match source {
        MovieSource::Packed(bytes) => {
            if bytes.len() as u64 > MAX_MVT_FILE_BYTES {
                return Err(LucaError::Unsupported(
                    "MVT file exceeds the decoder byte limit".to_string(),
                ));
            }
            Ok(bytes.clone())
        }
        #[cfg(target_os = "emscripten")]
        MovieSource::Range { .. } => source.read(),
        MovieSource::Loose(path) => read_mvt_file(path),
    }
}

fn source_is_mvt(source: &MovieSource) -> Result<bool, LucaError> {
    match source {
        MovieSource::Packed(bytes) => Ok(is_mvt(bytes)),
        #[cfg(target_os = "emscripten")]
        MovieSource::Range { .. } => Ok(browser::describe(source)?.1.is_some()),
        MovieSource::Loose(path) => Ok(is_mvt(&loose_header(path)?)),
    }
}

fn loose_header(path: &Path) -> Result<[u8; 4], LucaError> {
    let mut file = File::open(path)?;
    let mut head = [0u8; 4];
    match file.read_exact(&mut head) {
        Ok(()) => Ok(head),
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => Ok([0; 4]),
        Err(error) => Err(error.into()),
    }
}

fn read_mvt_file(path: &Path) -> Result<Vec<u8>, LucaError> {
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    if metadata.len() > MAX_MVT_FILE_BYTES {
        return Err(LucaError::Unsupported(
            "MVT file exceeds the decoder byte limit".to_string(),
        ));
    }
    let capacity = usize::try_from(metadata.len()).map_err(|_| {
        LucaError::Invalid("MVT file length does not fit this platform".to_string())
    })?;
    let mut bytes = Vec::with_capacity(capacity);
    let mut limited = file.take(MAX_MVT_FILE_BYTES + 1);
    limited.read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_MVT_FILE_BYTES {
        return Err(LucaError::Unsupported(
            "MVT file exceeds the decoder byte limit".to_string(),
        ));
    }
    Ok(bytes)
}

/// Adapter from [`mvt::MvtDecoder`] to the movie worker contract.
#[cfg(not(target_os = "emscripten"))]
struct MvtMovieDecoder {
    inner: mvt::MvtDecoder,
}

#[cfg(not(target_os = "emscripten"))]
impl MovieDecoder for MvtMovieDecoder {
    fn poll(&mut self) -> Result<Option<MovieFrame>, LucaError> {
        match self.inner.try_next()? {
            MvtNext::Frame(frame) => Ok(Some(MovieFrame {
                pts_us: frame.pts_us,
                duration_us: frame.duration_us,
                image: frame.image,
            })),
            MvtNext::Pending | MvtNext::End => Ok(None),
        }
    }

    fn finished(&self) -> bool {
        self.inner.finished()
    }
}

#[cfg(not(target_os = "emscripten"))]
fn source_error(error: std::io::Error) -> CoreError {
    CoreError::invalid("SHINKI_LUCA_MOVIE_SOURCE", error.to_string())
}

fn map_core(error: CoreError) -> LucaError {
    LucaError::Unsupported(format!("{}: {}", error.code(), error.message()))
}

fn movie_limits(len: u64) -> Result<VideoLimits, LucaError> {
    if len == 0 || len > MAX_MOVIE_BYTES as u64 {
        return Err(LucaError::Unsupported(
            "movie length outside the encoded byte budget".into(),
        ));
    }
    Ok(VideoLimits {
        max_encoded_bytes: len as usize,
        ..VideoLimits::default()
    })
}

/// Decoder backed by the SDK video worker.
#[cfg(not(target_os = "emscripten"))]
struct SdkDecoder {
    worker: VideoDecoderWorker,
    ended: bool,
    sound: Option<MovieAudio>,
    webm: Option<WebmTimeline>,
    // Preserve the worker's allocation until presentation. Converting an
    // entire batch of HD pictures in a single host tick delays its audio.
    frames: VecDeque<DecodedMediaPacket>,
    queued_bytes: usize,
}

#[cfg(not(target_os = "emscripten"))]
impl SdkDecoder {
    fn new(worker: VideoDecoderWorker, sound: Option<MovieAudio>, header: &[u8]) -> Self {
        Self {
            worker,
            ended: false,
            sound,
            webm: header
                .starts_with(b"\x1a\x45\xdf\xa3")
                .then(WebmTimeline::default),
            frames: VecDeque::new(),
            queued_bytes: 0,
        }
    }

    fn request_next(&mut self) -> Result<(), LucaError> {
        let packets = if self.sound.is_some() {
            BATCH_PACKETS
        } else {
            8
        };
        self.worker
            .request_next(packets, FRAME_BUDGET)
            .map_err(map_core)
    }
}

#[cfg(not(target_os = "emscripten"))]
impl SdkDecoder {
    fn room_for_audio(&self) -> bool {
        // Polling transfers ownership of a whole SDK batch. Only the one
        // producer can add PCM. The output worker can only free space.
        self.sound.as_ref().is_none_or(|sound| {
            let frames = VideoLimits::default().max_audio_packet_bytes
                / (crate::audio::mixer::CHANNELS * size_of::<i16>());
            sound.can_accept(frames * BATCH_PACKETS, BATCH_PACKETS)
        })
    }

    fn room_for_video(&self) -> bool {
        self.frames.len() < QUEUED_PICTURES && self.queued_bytes < QUEUED_BYTES
    }

    fn receive(&mut self) -> Result<(), LucaError> {
        if self.ended || !self.room_for_audio() {
            return Ok(());
        }
        let completion = self.worker.poll().map_err(map_core)?;
        match completion {
            None => Ok(()),
            Some(DecodeCompletion::Opened(config)) => {
                if !config.has_video {
                    self.ended = true;
                    return Err(LucaError::Unsupported(
                        "movie carries no video track".to_string(),
                    ));
                }
                self.request_next()?;
                Ok(())
            }
            Some(DecodeCompletion::Packets { packets, eof }) => {
                // Keep at most one bounded worker request in flight. Start
                // the next decode before transferring this batch to the mixer.
                if eof {
                    self.ended = true;
                } else {
                    self.request_next()?;
                }
                for packet in packets {
                    match packet {
                        DecodedMediaPacket::Video { ref bgra8, .. } => {
                            self.queued_bytes += bgra8.len();
                            self.frames.push_back(packet);
                        }
                        DecodedMediaPacket::Audio { packet, samples } => {
                            if let Some(sound) = &self.sound {
                                if let Some(webm) = &mut self.webm {
                                    webm.push(sound, packet, samples)?;
                                } else {
                                    sound.push(packet, samples)?;
                                }
                            }
                        }
                    }
                }
                Ok(())
            }
            Some(DecodeCompletion::Seeked { .. }) => Ok(()),
        }
    }
}

#[cfg(not(target_os = "emscripten"))]
impl MovieDecoder for SdkDecoder {
    fn packets_ended(&self) -> bool {
        self.ended
    }
    fn preroll(&self) -> bool {
        // Release even a short clip or sparse audio when no more
        // packets can be pulled without advancing a picture.
        !self.ended
            && self.room_for_video()
            && self.room_for_audio()
            && self.sound.as_ref().is_some_and(|track| {
                track.buffered()
                    < crate::audio::mixer::SAMPLE_RATE as usize / if COMPACT { 10 } else { 5 }
            })
    }

    fn prefetch(&mut self) -> Result<(), LucaError> {
        if self.room_for_video() {
            self.receive()?;
        }
        Ok(())
    }

    fn poll(&mut self) -> Result<Option<MovieFrame>, LucaError> {
        if self.frames.is_empty() {
            self.receive()?;
        }
        let Some(DecodedMediaPacket::Video { packet, bgra8 }) = self.frames.pop_front() else {
            return Ok(None);
        };
        self.queued_bytes -= bgra8.len();
        let image = bgra_to_rgba(packet.width, packet.height, &bgra8)?;
        Ok(Some(MovieFrame {
            pts_us: packet.pts_us,
            duration_us: packet.duration_us,
            image: Arc::new(image),
        }))
    }

    fn finished(&self) -> bool {
        self.ended && self.frames.is_empty()
    }
}

#[cfg(test)]
mod clock_tests {
    use super::*;

    struct Frames(VecDeque<MovieFrame>);
    impl MovieDecoder for Frames {
        fn poll(&mut self) -> Result<Option<MovieFrame>, LucaError> {
            Ok(self.0.pop_front())
        }
        fn finished(&self) -> bool {
            self.0.is_empty()
        }
    }

    #[test]
    fn playback_keeps_a_future_picture_and_holds_the_final_duration() {
        let image = Arc::new(Image {
            width: 1,
            height: 1,
            pixels: vec![0, 0, 0, 255],
            anchor: [0, 0],
            canvas: None,
        });
        let frames = [0, 30_000, 80_000].map(|pts_us| MovieFrame {
            pts_us,
            duration_us: 20_000,
            image: Arc::clone(&image),
        });
        let mut p = MoviePlayer::with_decoder("clip", None, Box::new(Frames(frames.into())));
        p.playback = Some(MovieClock::default());
        assert!(p.advance_clocked(10_000).unwrap());
        assert!(!p.advance_clocked(39_999).unwrap());
        assert_eq!(p.current_frame().unwrap().pts_us, 0);
        assert!(p.advance_clocked(40_000).unwrap());
        assert_eq!(p.current_frame().unwrap().pts_us, 30_000);
        assert!(p.advance_clocked(90_000).unwrap());
        assert!(!p.finished());
        p.advance_clocked(109_999).unwrap();
        assert!(!p.finished());
        p.advance_clocked(110_000).unwrap();
        assert!(p.finished());
    }

    #[test]
    fn stage_counts_eof_and_manual_skip_separately() {
        let mut stage = MovieStage::new();
        for wait_for_end in [false, true] {
            let frame = MovieFrame {
                pts_us: 0,
                duration_us: 40_000,
                image: Arc::new(Image {
                    width: 1,
                    height: 1,
                    pixels: vec![0, 0, 0, 255],
                    anchor: [0, 0],
                    canvas: None,
                }),
            };
            stage.start_decoder("clip", None, Box::new(Frames([frame].into())));
            stage.player_mut().unwrap().playback = Some(MovieClock::default());
            assert!(stage.advance(0).unwrap());
            if wait_for_end {
                assert!(!stage.advance(40_000).unwrap());
            }
            stage.stop();
            stage.stop();
        }
        assert_eq!(stage.playback.len(), 2);
        assert!(!stage.playback[0].eof);
        assert!(stage.playback[1].eof);
        assert_eq!(stage.playback[1].video_end_us, 40_000);
        assert_eq!(stage.playback[1].frame_changes, 1);
        assert_eq!(stage.playback[1].audio_end_us, None);
    }

    #[test]
    #[ignore = "needs an external unmodified VP9 movie and real-time playback"]
    fn external_movie_plays_to_eof_on_clocked_null_audio() {
        use crate::audio::output::{AudioDevice, AudioOutput};
        use std::sync::atomic::AtomicBool;
        use std::time::{Duration, Instant};
        let source = std::path::PathBuf::from(
            std::env::var_os("SHINKI_LUCA_MOVIE_SAMPLE").expect("movie fixture"),
        );
        let requested = std::env::var("SHINKI_LUCA_AUDIO_DEVICE").expect("explicit clocked null");
        assert_eq!(AudioDevice::from_name(&requested), Some(AudioDevice::Null));
        let mut audio = AudioOutput::new(AudioDevice::Null, Arc::new(AtomicBool::new(false)));
        let mut stage = MovieStage::new();
        let timer = Instant::now();
        stage
            .play("clip", None, MovieSource::Loose(source))
            .unwrap();
        let mut first = None;
        let mut ticks = 0;
        let mut next = Instant::now();
        let interval = Duration::from_nanos(1_000_000_000 / 60);
        while stage.advance(timer.elapsed().as_micros() as u64).unwrap() {
            assert!(timer.elapsed().as_secs() < 1200 && !audio.failed());
            if let Some(mix) = stage.take_mix() {
                audio.play_movie(mix).unwrap();
            }
            if stage.fullscreen().is_some() && first.is_none() {
                first = Some(timer.elapsed().as_millis());
            }
            ticks += 1;
            next += interval;
            let now = Instant::now();
            if let Some(delay) = next.checked_duration_since(now) {
                std::thread::sleep(delay);
            } else {
                next = now;
            }
        }
        stage.stop();
        let (blocks, non_silent) = audio.block_counts();
        audio.close().unwrap();
        let [result] = stage.playback.as_slice() else {
            panic!("one playback expected")
        };
        println!(
            "{}",
            serde_json::json!({"device": requested, "ticks":ticks, "first_ms":first,
            "elapsed_ms": timer.elapsed().as_millis(), "pcm":blocks, "non_silent":non_silent,
            "playback":result})
        );
        assert!(stage.diagnostics().is_empty());
        assert!(result.eof && result.frames >= result.frame_changes && result.frame_changes > 0);
        assert!(result.video_end_us > 0 && first.is_some());
        if let Some(submitted) = result.audio_end_us {
            assert!(blocks != 0 && submitted != 0);
        }
    }

    #[test]
    fn encoded_budget_accepts_large_films_without_unbounded_allocation() {
        let len = 300 * 1024 * 1024;
        assert_eq!(movie_limits(len).unwrap().max_encoded_bytes, len as usize);
        assert!(movie_limits(MAX_MOVIE_BYTES as u64 + 1).is_err());
    }
}

#[cfg(target_os = "emscripten")]
pub(crate) mod browser;
