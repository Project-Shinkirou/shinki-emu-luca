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

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use shinki_emu_sdk::CoreError;
use shinki_emu_sdk::video::{
    DecodeCompletion, DecodedMediaPacket, VideoDecoderWorker, VideoLimits, stage_movie_file,
};

use crate::cz::Image;
use crate::error::LucaError;
use crate::mvt::{self, MvtLoop, MvtNext};
use crate::profile::MovieSource;
use crate::scene::canvas::TextureSource;
use crate::mvt::bgra_to_rgba;

/// Largest single decoded packet the worker may hand back; matches the SDK
/// default video frame bound.
const FRAME_BUDGET: usize = 64 * 1024 * 1024;
/// Copy chunk for staging a loose movie file on the worker thread.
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
    finished: bool,
    error: Option<String>,
    mvt_header: Option<mvt::MvtHeader>,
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
                    let worker = VideoDecoderWorker::open_preferred_bytes(
                        &bytes,
                        None,
                        VideoLimits::default(),
                        None,
                    )
                    .map_err(map_core)?;
                    Box::new(SdkDecoder::new(worker))
                }
            }
            MovieSource::Loose(path) => {
                if loose_is_mvt(&path)? {
                    let bytes = read_mvt_file(&path)?;
                    let decoder = mvt::MvtDecoder::open(&bytes, MvtLoop::Once)?;
                    mvt_header = Some(decoder.header());
                    Box::new(MvtMovieDecoder { inner: decoder })
                } else {
                    let worker = VideoDecoderWorker::open_preferred_file(
                        move |stop| {
                            use std::io::Write;

                            let mut input = File::open(&path).map_err(source_error)?;
                            let mut staged = stage_movie_file(None, "shinki-luca-movie-")
                                .map_err(source_error)?;
                            let mut buffer = vec![0u8; COPY_CHUNK];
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
                                staged.write_all(&buffer[..read]).map_err(source_error)?;
                            }
                            Ok(staged)
                        },
                        None,
                        VideoLimits::default(),
                        None,
                    )
                    .map_err(map_core)?;
                    Box::new(SdkDecoder::new(worker))
                }
            }
        };
        let mut player = Self::with_decoder(name, target_image, decoder);
        player.mvt_header = mvt_header;
        Ok(player)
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
            finished: false,
            error: None,
            mvt_header: None,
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

/// The active movie of a session plus diagnostics for movies that could not
/// start.
#[derive(Default)]
pub struct MovieStage {
    player: Option<MoviePlayer>,
    mvt_opened: usize,
    mvt_unsupported: usize,
    diagnostics: Vec<MovieDiagnostic>,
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
        MovieSource::Loose(path) => read_mvt_file(path),
    }
}

fn source_is_mvt(source: &MovieSource) -> Result<bool, LucaError> {
    match source {
        MovieSource::Packed(bytes) => Ok(is_mvt(bytes)),
        MovieSource::Loose(path) => loose_is_mvt(path),
    }
}

fn loose_is_mvt(path: &Path) -> Result<bool, LucaError> {
    let mut file = File::open(path)?;
    let mut head = [0u8; 4];
    match file.read_exact(&mut head) {
        Ok(()) => Ok(is_mvt(&head)),
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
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
    let capacity = usize::try_from(metadata.len())
        .map_err(|_| LucaError::Invalid("MVT file length does not fit this platform".to_string()))?;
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
struct MvtMovieDecoder {
    inner: mvt::MvtDecoder,
}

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

fn source_error(error: std::io::Error) -> CoreError {
    CoreError::invalid("SHINKI_LUCA_MOVIE_SOURCE", error.to_string())
}

fn map_core(error: CoreError) -> LucaError {
    LucaError::Unsupported(format!("{}: {}", error.code(), error.message()))
}

/// Decoder backed by the SDK video worker.
struct SdkDecoder {
    worker: VideoDecoderWorker,
    ended: bool,
}

impl SdkDecoder {
    fn new(worker: VideoDecoderWorker) -> Self {
        Self {
            worker,
            ended: false,
        }
    }

    fn request_next(&mut self) -> Result<(), LucaError> {
        self.worker
            .request_next(1, FRAME_BUDGET)
            .map_err(map_core)
    }
}

impl MovieDecoder for SdkDecoder {
    fn poll(&mut self) -> Result<Option<MovieFrame>, LucaError> {
        if self.ended {
            return Ok(None);
        }
        let completion = self.worker.poll().map_err(map_core)?;
        match completion {
            None => Ok(None),
            Some(DecodeCompletion::Opened(config)) => {
                if !config.has_video {
                    self.ended = true;
                    return Err(LucaError::Unsupported(
                        "movie carries no video track".to_string(),
                    ));
                }
                self.request_next()?;
                Ok(None)
            }
            Some(DecodeCompletion::Packets { packets, eof }) => {
                let mut latest = None;
                for packet in packets {
                    if let DecodedMediaPacket::Video { packet, bgra8 } = packet {
                        let image = bgra_to_rgba(packet.width, packet.height, &bgra8)?;
                        latest = Some(MovieFrame {
                            pts_us: packet.pts_us,
                            duration_us: packet.duration_us,
                            image: Arc::new(image),
                        });
                    }
                }
                if eof {
                    self.ended = true;
                } else {
                    self.request_next()?;
                }
                Ok(latest)
            }
            Some(DecodeCompletion::Seeked { .. }) => Ok(None),
        }
    }

    fn finished(&self) -> bool {
        self.ended
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{Instr, script as encode_script};
    use crate::profile::MovieSource;
    use crate::scene::canvas;
    use crate::script;
    use crate::vm::exec::{StepOutcome, Vm};
    use std::sync::atomic::AtomicBool;

    const MOVIE: u8 = 119;
    const IMAGELOAD: u8 = 55;
    const DISP: u8 = 87;
    const END: u8 = 25;

    fn words(values: &[u16]) -> Vec<u8> {
        values.iter().flat_map(|value| value.to_le_bytes()).collect()
    }

    fn movie_params(name: &str, image: u16) -> Vec<u8> {
        // flag 3 carries two fixed words in the recorded shape.
        let mut params = vec![0u8; 4];
        let length = i16::try_from(name.len()).expect("fixture name fits");
        params.extend_from_slice(&(-length).to_le_bytes());
        params.extend_from_slice(name.as_bytes());
        params.push(0);
        params.extend_from_slice(&[0x00, 0x03]);
        params.extend_from_slice(&image.to_le_bytes());
        params
    }

    fn imageload_params(handle: u16, image: u16) -> Vec<u8> {
        let mut body = words(&[handle, image, 0]);
        body.extend_from_slice(&0.0f32.to_le_bytes());
        body.extend_from_slice(&0.0f32.to_le_bytes());
        body
    }

    struct PendingDecoder {
        ready: Arc<AtomicBool>,
        polls: Arc<std::sync::atomic::AtomicUsize>,
        frame: Arc<Image>,
        finished: Arc<AtomicBool>,
    }

    impl MovieDecoder for PendingDecoder {
        fn poll(&mut self) -> Result<Option<MovieFrame>, LucaError> {
            self.polls.fetch_add(1, Ordering::Relaxed);
            if !self.ready.swap(false, Ordering::AcqRel) {
                return Ok(None);
            }
            Ok(Some(MovieFrame {
                pts_us: 0,
                duration_us: 33_333,
                image: Arc::clone(&self.frame),
            }))
        }

        fn finished(&self) -> bool {
            self.finished.load(Ordering::Acquire)
        }
    }

    /// The VM must keep executing scene instructions while decoding is still
    /// pending, then hand the decoded frame to the layer with the movie's
    /// image surface word.
    #[test]
    fn video_frames_feed_layer_without_blocking_vm() {
        let script = encode_script(&[
            Instr::new(MOVIE, 3, movie_params("clip_00", 65000)),
            Instr::new(IMAGELOAD, 0, imageload_params(0, 65000)),
            Instr::new(DISP, 0, words(&[0, 0])),
            Instr::new(END, 0, Vec::new()),
        ]);
        let script = script::decode(&script).expect("fixture script decodes");

        let mut vm = Vm::new(crate::vm::state::State::with_seed(1));
        vm.begin("movie_fixture", script);

        assert_eq!(
            vm.step(1).expect("MOVIE executes"),
            StepOutcome::BudgetExhausted
        );
        let command = vm
            .movie_commands()
            .next()
            .expect("MOVIE emitted an event")
            .clone();
        assert_eq!(command.name, "clip_00");
        assert_eq!(command.image, Some(65000));

        let ready = Arc::new(AtomicBool::new(false));
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let finished = Arc::new(AtomicBool::new(false));
        let frame_image = Arc::new(Image {
            width: 2,
            height: 2,
            pixels: [10, 20, 30, 255].repeat(4),
            anchor: [0, 0],
            canvas: None,
        });
        vm.movie_mut().start_decoder(
            &command.name,
            command.image,
            Box::new(PendingDecoder {
                ready: Arc::clone(&ready),
                polls: Arc::clone(&polls),
                frame: Arc::clone(&frame_image),
                finished: Arc::clone(&finished),
            }),
        );

        // The remaining instructions execute while the decoder is pending.
        assert_eq!(
            vm.step(16).expect("rest of script executes"),
            StepOutcome::Ended
        );
        assert!(polls.load(Ordering::Relaxed) > 0, "the VM polls the decoder");
        assert!(vm.movie().player().expect("player exists").current_frame().is_none());

        ready.store(true, Ordering::Release);
        assert!(vm.movie_mut().poll(), "the ready frame becomes current");
        assert_eq!(vm.movie().player().expect("player exists").frames_decoded(), 1);

        let (canvas, stats) = canvas::render(vm.scene(), 4, 4, vm.movie())
            .expect("canvas allocates");
        assert_eq!(stats.layers, 1);
        assert_eq!(stats.drawn, 1);
        assert_eq!(stats.missing, 0);
        assert_eq!(canvas.pixel(0, 0), Some([10, 20, 30, 255]));
    }

    /// Malformed or unsupported `MVT` variants are counted and recorded as
    /// diagnostics without starting a decoder or aborting the stage.
    #[test]
    fn mvt_source_records_unsupported_diagnostic() {
        let mut stage = MovieStage::new();
        stage.open(
            "bg_effect",
            Some(65000),
            MovieSource::Packed(b"MVT\0payload".to_vec()),
        );
        assert!(stage.player().is_none());
        assert_eq!(stage.mvt_unsupported(), 1);
        assert_eq!(stage.mvt_opened(), 0);
        assert_eq!(stage.diagnostics().len(), 1);
        assert_eq!(stage.diagnostics()[0].name, "bg_effect");
        assert!(stage.diagnostics()[0].reason.contains("MVT"));
    }

    #[test]
    fn malformed_mvt_variants_do_not_break_later_stage_use() {
        use crate::fixtures::mvt;

        let alien = mvt(64, 32, 64, 32, 30, [0; 4], b"NOT-WEBM");
        let mut truncated = mvt(64, 32, 64, 32, 30, [0; 4], b"\x1a\x45\xdf\xa3trimmed");
        truncated.pop();

        let mut stage = MovieStage::new();
        stage.open("short", Some(1), MovieSource::Packed(b"MVT\0short".to_vec()));
        stage.open("alien", Some(2), MovieSource::Packed(alien));
        stage.open("truncated", Some(3), MovieSource::Packed(truncated));
        assert!(stage.player().is_none());
        assert_eq!(stage.mvt_unsupported(), 3);
        assert_eq!(stage.mvt_opened(), 0);
        assert_eq!(stage.diagnostics().len(), 3);
        assert!(
            stage
                .diagnostics()
                .iter()
                .all(|diagnostic| diagnostic.reason.contains("MVT"))
        );
        stage.record_missing("later", &LucaError::NotFound);
        assert_eq!(stage.diagnostics().len(), 4);
    }

    #[test]
    fn bgra_frames_convert_to_rgba() {
        let image = bgra_to_rgba(1, 1, &[1, 2, 3, 4]).expect("1x1 frame converts");
        assert_eq!((image.width, image.height), (1, 1));
        assert_eq!(image.pixels, vec![3, 2, 1, 255]);
        assert!(bgra_to_rgba(2, 2, &[0; 4]).is_err());
    }

    // Keeps the scene import used when the module is compiled without tests
    // elsewhere; this is exercised by the layer test above.
    #[test]
    fn movie_player_resolves_only_its_surface_word() {
        let ready = Arc::new(AtomicBool::new(true));
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let finished = Arc::new(AtomicBool::new(false));
        let decoder = PendingDecoder {
            ready,
            polls,
            frame: Arc::new(Image {
                width: 1,
                height: 1,
                pixels: vec![1, 2, 3, 4],
                anchor: [0, 0],
                canvas: None,
            }),
            finished,
        };
        let mut player = MoviePlayer::with_decoder("op", Some(65000), Box::new(decoder));
        assert!(player.poll());
        assert!(player.resolve(65000).is_some());
        assert!(player.resolve(65001).is_none());
    }
}
