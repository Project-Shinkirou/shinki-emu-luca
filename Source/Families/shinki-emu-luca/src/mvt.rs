//! `MVT` movie container (`tasks/LUCA-SPEC.md` §6 and §11.14).
//!
//! A container is a 34-byte little-endian header followed by an embedded
//! WebM stream of exactly `payload_len` bytes. The header carries the
//! WebM pixel dimensions (`width`/`height`), a second display size
//! (`display_width`/`display_height`), the recorded playback frame rate and
//! four raw bytes whose semantics are not established. Decoding hands the
//! embedded WebM payload to the SDK video worker and converts its BGRA8
//! frames to the scene's RGBA8 layout.

use std::sync::Arc;
use std::time::Duration;

use shinki_emu_sdk::CoreError;
use shinki_emu_sdk::video::{
    DecodeCompletion, DecodedMediaPacket, VideoDecoderWorker, VideoLimits,
};

use crate::cz::Image;
use crate::error::LucaError;

/// Container magic at offset zero.
pub const MAGIC: [u8; 4] = *b"MVT\0";
/// Fixed header length in bytes.
pub const HEADER_LEN: usize = 34;
/// EBML header magic every recorded payload starts with.
pub const WEBM_MAGIC: [u8; 4] = [0x1a, 0x45, 0xdf, 0xa3];

/// Largest encoded payload accepted by the SDK video worker.
const MAX_ENCODED_BYTES: usize = 256 * 1024 * 1024;
/// Largest single decoded frame handed back by the SDK worker.
const FRAME_BUDGET: usize = 64 * 1024 * 1024;

/// Parsed 34-byte `MVT` header.
///
/// `reserved_a`, `reserved_b` and `flags` are stored verbatim because their
/// meanings are not recorded; they never drive offset arithmetic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MvtHeader {
    /// WebM `PixelWidth` of the embedded stream.
    pub width: u16,
    /// WebM `PixelHeight` of the embedded stream.
    pub height: u16,
    /// Recorded display width; semantic not established.
    pub display_width: u16,
    /// Recorded display height; semantic not established.
    pub display_height: u16,
    /// Recorded playback frame rate in frames per second.
    pub fps: u16,
    /// Four raw bytes at offset `0x16`; values observed are `0..=2`.
    pub flags: [u8; 4],
    /// Eight zero bytes at offset `0x0c`.
    pub reserved_a: [u8; 8],
    /// Four zero bytes at offset `0x1a`.
    pub reserved_b: [u8; 4],
    /// Embedded WebM payload length; equals `entry_length - 34`.
    pub payload_len: u32,
}

impl MvtHeader {
    /// Parse the fixed header from the front of `bytes`.
    pub fn parse(bytes: &[u8]) -> Result<Self, LucaError> {
        let head = bytes
            .get(..HEADER_LEN)
            .ok_or_else(|| LucaError::Invalid(format!("MVT header needs {HEADER_LEN} bytes")))?;
        if head.get(..MAGIC.len()) != Some(MAGIC.as_slice()) {
            return Err(LucaError::Invalid("not an MVT container".to_string()));
        }
        let width = le_u16(head, 4)?;
        let height = le_u16(head, 6)?;
        let display_width = le_u16(head, 8)?;
        let display_height = le_u16(head, 10)?;
        let reserved_a = fixed::<8>(head, 12)?;
        let fps = le_u16(head, 20)?;
        let flags = fixed::<4>(head, 22)?;
        let reserved_b = fixed::<4>(head, 26)?;
        let payload_len = le_u32(head, 30)?;
        if width == 0 || height == 0 || fps == 0 {
            return Err(LucaError::Invalid(
                "MVT header dimensions and frame rate must be non-zero".to_string(),
            ));
        }
        Ok(Self {
            width,
            height,
            display_width,
            display_height,
            fps,
            flags,
            reserved_a,
            reserved_b,
            payload_len,
        })
    }

    /// Recorded frame interval in microseconds derived from `fps`.
    ///
    /// Frame timestamps of the embedded WebM remain the authoritative stream
    /// timing; this metadata interval follows the header's recorded rate.
    pub fn frame_interval_us(&self) -> Option<u64> {
        (self.fps > 0).then(|| 1_000_000 / u64::from(self.fps))
    }
}

/// Header plus the bounded slice holding the embedded WebM stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MvtContainer<'a> {
    pub header: MvtHeader,
    pub payload: &'a [u8],
}

impl<'a> MvtContainer<'a> {
    /// Parse a complete entry and check its declared payload against the
    /// actual slice bounds before handing out the payload.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, LucaError> {
        let header = MvtHeader::parse(bytes)?;
        let available = bytes.len().checked_sub(HEADER_LEN).ok_or_else(|| {
            LucaError::Invalid("MVT entry is shorter than its header".to_string())
        })?;
        let declared = usize::try_from(header.payload_len).map_err(|_| {
            LucaError::Invalid("MVT payload length does not fit this platform".to_string())
        })?;
        if declared != available {
            return Err(LucaError::Invalid(format!(
                "MVT payload length {} does not match {} available bytes",
                header.payload_len, available
            )));
        }
        let payload = bytes
            .get(HEADER_LEN..)
            .ok_or_else(|| LucaError::Invalid("MVT payload lies outside the entry bounds".to_string()))?;
        if payload.len() > MAX_ENCODED_BYTES {
            return Err(LucaError::Unsupported(
                "MVT payload exceeds the decoder byte limit".to_string(),
            ));
        }
        if payload.get(..WEBM_MAGIC.len()) != Some(WEBM_MAGIC.as_slice()) {
            return Err(LucaError::Unsupported(
                "MVT payload is not an EBML/WebM stream".to_string(),
            ));
        }
        Ok(Self { header, payload })
    }
}

/// One RGBA8 frame decoded from an `MVT` payload.
#[derive(Clone, Debug)]
pub struct MvtFrame {
    pub pts_us: u64,
    pub duration_us: u64,
    pub image: Arc<Image>,
}

/// Loop policy for an MVT frame stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MvtLoop {
    /// Stop after the embedded stream reaches its end.
    Once,
    /// Restart from the first frame after the last frame.
    Forever,
}

/// Result of polling an [`MvtDecoder`] once without waiting.
#[derive(Debug)]
pub enum MvtNext {
    Frame(MvtFrame),
    Pending,
    End,
}

/// Stable FNV-1a 64 checksum of one decoded frame's dimensions and RGBA8
/// pixels, matching `scene::capture::pixels_hash` (§4.21).
pub fn frame_hash(frame: &MvtFrame) -> u64 {
    crate::scene::capture::pixels_hash(frame.image.width, frame.image.height, &frame.image.pixels)
}

/// Convert the SDK's BGRA8 raster to the scene's RGBA8 layout.
pub(crate) fn bgra_to_rgba(width: u32, height: u32, bgra: &[u8]) -> Result<Image, LucaError> {
    let expected = usize::try_from(width)
        .ok()
        .and_then(|w| {
            usize::try_from(height)
                .ok()
                .and_then(|h| w.checked_mul(h))
        })
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| LucaError::Invalid("movie frame dimensions overflow".to_string()))?;
    if bgra.len() != expected {
        return Err(LucaError::Invalid(format!(
            "movie frame has {} bytes, expected {expected}",
            bgra.len()
        )));
    }
    let mut pixels = vec![0; expected];
    for (dst, pixel) in pixels.as_chunks_mut::<4>().0.iter_mut().zip(bgra.as_chunks::<4>().0) {
        *dst = [pixel[2], pixel[1], pixel[0], 255];
    }
    Ok(Image {
        width,
        height,
        pixels,
        anchor: [0, 0],
        canvas: None,
    })
}

enum SourceStep {
    Pending,
    Frame {
        pts_us: u64,
        duration_us: u64,
        image: Arc<Image>,
    },
    End,
}

trait MvtSource: Send {
    fn step(&mut self) -> Result<SourceStep, LucaError>;
    fn rewind(&mut self) -> Result<(), LucaError>;
}

/// SDK worker decoding the embedded WebM payload.
struct SdkSource {
    payload: Arc<[u8]>,
    worker: VideoDecoderWorker,
    state: SdkState,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SdkState {
    AwaitOpen,
    AwaitFrame,
    Eof,
}

impl SdkSource {
    fn open(payload: Arc<[u8]>) -> Result<Self, LucaError> {
        let worker =
            VideoDecoderWorker::open_preferred_bytes(&payload, None, VideoLimits::default(), None)
                .map_err(map_core)?;
        Ok(Self {
            payload,
            worker,
            state: SdkState::AwaitOpen,
        })
    }
}

impl MvtSource for SdkSource {
    fn step(&mut self) -> Result<SourceStep, LucaError> {
        let mut spins = 0usize;
        loop {
            match self.state {
                SdkState::Eof => return Ok(SourceStep::End),
                SdkState::AwaitOpen => {
                    let completion = self.worker.poll().map_err(map_core)?;
                    match completion {
                        None => return Ok(SourceStep::Pending),
                        Some(DecodeCompletion::Opened(config)) => {
                            if !config.has_video {
                                return Err(LucaError::Unsupported(
                                    "MVT payload carries no video track".to_string(),
                                ));
                            }
                            self.worker
                                .request_next(1, FRAME_BUDGET)
                                .map_err(map_core)?;
                            self.state = SdkState::AwaitFrame;
                        }
                        Some(DecodeCompletion::Packets { .. }) => {
                            return Err(LucaError::Invalid(
                                "MVT decoder returned packets before opening".to_string(),
                            ));
                        }
                        Some(DecodeCompletion::Seeked { .. }) => {
                            return Err(LucaError::Invalid(
                                "MVT decoder returned an unsolicited seek".to_string(),
                            ));
                        }
                    }
                }
                SdkState::AwaitFrame => {
                    let completion = self.worker.poll().map_err(map_core)?;
                    match completion {
                        None => return Ok(SourceStep::Pending),
                        Some(DecodeCompletion::Opened(_)) => {
                            return Err(LucaError::Invalid(
                                "MVT decoder reopened mid-stream".to_string(),
                            ));
                        }
                        Some(DecodeCompletion::Seeked { .. }) => {
                            return Err(LucaError::Invalid(
                                "MVT decoder returned an unsolicited seek".to_string(),
                            ));
                        }
                        Some(DecodeCompletion::Packets { packets, eof }) => {
                            let mut frame = None;
                            for packet in packets {
                                if let DecodedMediaPacket::Video { packet, bgra8 } = packet {
                                    let image = bgra_to_rgba(packet.width, packet.height, &bgra8)?;
                                    frame = Some((packet.pts_us, packet.duration_us, Arc::new(image)));
                                }
                            }
                            if eof {
                                self.state = SdkState::Eof;
                            } else {
                                self.worker
                                    .request_next(1, FRAME_BUDGET)
                                    .map_err(map_core)?;
                            }
                            if let Some((pts_us, duration_us, image)) = frame {
                                return Ok(SourceStep::Frame {
                                    pts_us,
                                    duration_us,
                                    image,
                                });
                            }
                            if eof {
                                return Ok(SourceStep::End);
                            }
                        }
                    }
                }
            }
            spins += 1;
            if spins >= 4 {
                return Ok(SourceStep::Pending);
            }
        }
    }

    fn rewind(&mut self) -> Result<(), LucaError> {
        let worker = VideoDecoderWorker::open_preferred_bytes(
            &self.payload,
            None,
            VideoLimits::default(),
            None,
        )
        .map_err(map_core)?;
        self.worker = worker;
        self.state = SdkState::AwaitOpen;
        Ok(())
    }
}

/// Pull decoder over an `MVT` stream.
///
/// The VM thread must use [`MvtDecoder::try_next`] and never wait; the
/// blocking helper exists for offline probes and asset tests.
pub struct MvtDecoder {
    header: MvtHeader,
    looping: MvtLoop,
    loops_completed: u32,
    frames_yielded: u64,
    frames_in_cycle: u64,
    ended: bool,
    source: Option<Box<dyn MvtSource>>,
}

impl MvtDecoder {
    /// Parse `bytes` as an `MVT` container and prepare its WebM decoder.
    pub fn open(bytes: &[u8], looping: MvtLoop) -> Result<Self, LucaError> {
        let container = MvtContainer::parse(bytes)?;
        let payload: Arc<[u8]> = Arc::from(container.payload);
        let source = SdkSource::open(payload)?;
        Ok(Self::with_source(container.header, looping, Box::new(source)))
    }

    fn with_source(header: MvtHeader, looping: MvtLoop, source: Box<dyn MvtSource>) -> Self {
        Self {
            header,
            looping,
            loops_completed: 0,
            frames_yielded: 0,
            frames_in_cycle: 0,
            ended: false,
            source: Some(source),
        }
    }

    #[cfg(test)]
    fn from_test_source(
        header: MvtHeader,
        looping: MvtLoop,
        source: Box<dyn MvtSource>,
    ) -> Self {
        Self::with_source(header, looping, source)
    }

    pub fn header(&self) -> MvtHeader {
        self.header
    }

    pub fn loop_mode(&self) -> MvtLoop {
        self.looping
    }

    /// Number of full stream passes completed after restarting a looping
    /// stream.
    pub fn loops_completed(&self) -> u32 {
        self.loops_completed
    }

    /// Frames handed out since opening.
    pub fn frames_yielded(&self) -> u64 {
        self.frames_yielded
    }

    /// Whether the stream reached its final end.
    pub fn finished(&self) -> bool {
        self.ended
    }

    /// Poll without waiting. `Pending` means the worker has not produced the
    /// next frame yet; `End` is final and repeats on later calls.
    pub fn try_next(&mut self) -> Result<MvtNext, LucaError> {
        loop {
            if self.ended {
                return Ok(MvtNext::End);
            }
            let step = match self.source.as_mut() {
                Some(source) => source.step()?,
                None => {
                    self.ended = true;
                    return Ok(MvtNext::End);
                }
            };
            match step {
                SourceStep::Pending => return Ok(MvtNext::Pending),
                SourceStep::Frame {
                    pts_us,
                    duration_us,
                    image,
                } => {
                    self.frames_yielded = self.frames_yielded.saturating_add(1);
                    self.frames_in_cycle = self.frames_in_cycle.saturating_add(1);
                    return Ok(MvtNext::Frame(MvtFrame {
                        pts_us,
                        duration_us,
                        image,
                    }));
                }
                SourceStep::End => {
                    if self.frames_in_cycle == 0 {
                        self.ended = true;
                        self.source = None;
                        return Ok(MvtNext::End);
                    }
                    match self.looping {
                        MvtLoop::Once => {
                            self.ended = true;
                            self.source = None;
                            return Ok(MvtNext::End);
                        }
                        MvtLoop::Forever => {
                            let Some(source) = self.source.as_mut() else {
                                self.ended = true;
                                return Ok(MvtNext::End);
                            };
                            source.rewind()?;
                            self.frames_in_cycle = 0;
                            self.loops_completed =
                                self.loops_completed.checked_add(1).ok_or_else(|| {
                                    LucaError::Invalid("MVT loop count overflowed".to_string())
                                })?;
                        }
                    }
                }
            }
        }
    }

    /// Wait for the next frame or the end.
    ///
    /// Only offline probes and asset tests may call this; decoder playback in
    /// the VM uses [`MvtDecoder::try_next`] from the host pump.
    pub fn next_blocking(&mut self) -> Result<Option<MvtFrame>, LucaError> {
        loop {
            match self.try_next()? {
                MvtNext::Frame(frame) => return Ok(Some(frame)),
                MvtNext::End => return Ok(None),
                MvtNext::Pending => std::thread::sleep(Duration::from_millis(1)),
            }
        }
    }
}

fn le_u16(bytes: &[u8], at: usize) -> Result<u16, LucaError> {
    let raw = bytes
        .get(at..at + 2)
        .and_then(|slice| <[u8; 2]>::try_from(slice).ok())
        .ok_or_else(|| LucaError::Invalid("MVT header field lies outside the header".to_string()))?;
    Ok(u16::from_le_bytes(raw))
}

fn le_u32(bytes: &[u8], at: usize) -> Result<u32, LucaError> {
    let raw = bytes
        .get(at..at + 4)
        .and_then(|slice| <[u8; 4]>::try_from(slice).ok())
        .ok_or_else(|| LucaError::Invalid("MVT header field lies outside the header".to_string()))?;
    Ok(u32::from_le_bytes(raw))
}

fn fixed<const N: usize>(bytes: &[u8], at: usize) -> Result<[u8; N], LucaError> {
    bytes
        .get(at..at + N)
        .and_then(|slice| <[u8; N]>::try_from(slice).ok())
        .ok_or_else(|| LucaError::Invalid("MVT header field lies outside the header".to_string()))
}

fn map_core(error: CoreError) -> LucaError {
    LucaError::Unsupported(format!("{}: {}", error.code(), error.message()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::mvt;

    #[test]
    fn decoded_movie_pixels_are_opaque_even_with_a_reserved_alpha_byte() {
        let bgra = [3, 2, 1, 0, 7, 6, 5, 5];
        let frame = bgra_to_rgba(2, 1, &bgra).unwrap();
        assert_eq!(frame.pixels, [1, 2, 3, 255, 5, 6, 7, 255]);
        assert!(bgra_to_rgba(2, 2, &bgra).is_err());
    }

    fn fixture_header(width: u16, height: u16, fps: u16) -> MvtHeader {
        MvtHeader {
            width,
            height,
            display_width: width,
            display_height: height,
            fps,
            flags: [0; 4],
            reserved_a: [0; 8],
            reserved_b: [0; 4],
            payload_len: 0,
        }
    }

    struct FakeSource {
        frames: Vec<(u64, u64, u8)>,
        at: usize,
        rewinds: usize,
    }

    impl MvtSource for FakeSource {
        fn step(&mut self) -> Result<SourceStep, LucaError> {
            let Some(&(pts_us, duration_us, value)) = self.frames.get(self.at) else {
                return Ok(SourceStep::End);
            };
            self.at += 1;
            Ok(SourceStep::Frame {
                pts_us,
                duration_us,
                image: Arc::new(Image {
                    width: 1,
                    height: 1,
                    pixels: vec![value, value, value, 255],
                    anchor: [0, 0],
                    canvas: None,
                }),
            })
        }

        fn rewind(&mut self) -> Result<(), LucaError> {
            self.at = 0;
            self.rewinds += 1;
            Ok(())
        }
    }

    #[test]
    fn mvt_container_parses_header_and_payload_for_two_configs() {
        let payload_a = b"\x1a\x45\xdf\xa3first-fixture";
        let payload_b = b"\x1a\x45\xdf\xa3second-fixture-with-more-bytes";
        let bytes_a = mvt(320, 240, 640, 480, 24, [0, 0, 1, 0], payload_a);
        let bytes_b = mvt(1920, 1080, 1920, 540, 60, [1, 2, 0, 1], payload_b);

        let a = MvtContainer::parse(&bytes_a).expect("fixture A parses");
        assert_eq!((a.header.width, a.header.height), (320, 240));
        assert_eq!(
            (a.header.display_width, a.header.display_height),
            (640, 480)
        );
        assert_eq!(a.header.fps, 24);
        assert_eq!(a.header.flags, [0, 0, 1, 0]);
        assert_eq!(a.header.reserved_a, [0; 8]);
        assert_eq!(a.header.reserved_b, [0; 4]);
        assert_eq!(a.header.payload_len as usize, payload_a.len());
        assert_eq!(a.payload, payload_a);
        assert_eq!(a.header.frame_interval_us(), Some(41_666));

        let b = MvtContainer::parse(&bytes_b).expect("fixture B parses");
        assert_eq!((b.header.width, b.header.height), (1920, 1080));
        assert_eq!(
            (b.header.display_width, b.header.display_height),
            (1920, 540)
        );
        assert_eq!(b.header.fps, 60);
        assert_eq!(b.header.flags, [1, 2, 0, 1]);
        assert_eq!(b.header.payload_len as usize, payload_b.len());
        assert_eq!(b.payload, payload_b);
        assert_eq!(b.header.frame_interval_us(), Some(16_666));
        assert_ne!(a.header, b.header);
        assert_ne!(a.header.frame_interval_us(), b.header.frame_interval_us());
    }

    #[test]
    fn mvt_decoder_never_reads_past_entry_bounds() {
        let payload = b"\x1a\x45\xdf\xa3bounded";
        let valid = mvt(64, 32, 64, 32, 30, [0, 0, 0, 0], payload);

        // Shorter than the fixed header.
        let short = &valid[..HEADER_LEN - 1];
        assert!(matches!(
            MvtContainer::parse(short),
            Err(LucaError::Invalid(_))
        ));
        assert!(MvtDecoder::open(short, MvtLoop::Once).is_err());

        // Header claiming more payload bytes than the entry carries.
        let truncated = &valid[..valid.len() - 1];
        assert!(matches!(
            MvtContainer::parse(truncated),
            Err(LucaError::Invalid(_))
        ));
        assert!(MvtDecoder::open(truncated, MvtLoop::Once).is_err());

        // Header claiming fewer bytes than the entry carries.
        let mut extended = valid.clone();
        extended.push(0x7f);
        assert!(matches!(
            MvtContainer::parse(&extended),
            Err(LucaError::Invalid(_))
        ));

        // A huge declared length on a header-only slice must not allocate or
        // read outside the slice.
        let mut huge = valid[..HEADER_LEN].to_vec();
        huge[30..34].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            MvtContainer::parse(&huge),
            Err(LucaError::Invalid(_))
        ));

        // A payload of the right length but without the EBML magic is an
        // unsupported variant, not a read past the entry.
        let alien = mvt(64, 32, 64, 32, 30, [0; 4], b"NOT-WEBM");
        assert!(matches!(
            MvtContainer::parse(&alien),
            Err(LucaError::Unsupported(_))
        ));
        assert!(MvtDecoder::open(&alien, MvtLoop::Once).is_err());

        // Wrong magic with a full-length header.
        let mut wrong_magic = valid;
        wrong_magic[..4].copy_from_slice(b"NOPE");
        assert!(MvtContainer::parse(&wrong_magic).is_err());
    }

    #[test]
    fn mvt_decoder_yields_timed_frames_loops_and_ends() {
        let header = fixture_header(320, 240, 24);
        let frames = vec![
            (0u64, 41_666u64, 10u8),
            (41_667, 41_666, 20),
            (83_333, 41_666, 30),
        ];

        let mut once = MvtDecoder::from_test_source(
            header,
            MvtLoop::Once,
            Box::new(FakeSource {
                frames: frames.clone(),
                at: 0,
                rewinds: 0,
            }),
        );
        let mut collected = Vec::new();
        while let Some(frame) = once.next_blocking().expect("fake source decodes") {
            collected.push((
                frame.pts_us,
                frame.duration_us,
                frame.image.pixels.first().copied().unwrap_or(0),
            ));
        }
        assert_eq!(
            collected,
            vec![(0, 41_666, 10), (41_667, 41_666, 20), (83_333, 41_666, 30)]
        );
        assert!(once.finished());
        assert_eq!(once.frames_yielded(), 3);
        assert_eq!(once.loops_completed(), 0);
        assert!(matches!(once.try_next(), Ok(MvtNext::End)));

        let mut looping = MvtDecoder::from_test_source(
            header,
            MvtLoop::Forever,
            Box::new(FakeSource {
                frames,
                at: 0,
                rewinds: 0,
            }),
        );
        let first = match looping.try_next().expect("first frame") {
            MvtNext::Frame(frame) => frame,
            other => panic!("expected frame one, got {other:?}"),
        };
        assert_eq!(first.pts_us, 0);
        assert_eq!(first.duration_us, 41_666);
        assert_eq!(first.image.pixels.first().copied(), Some(10));
        for expected in [20u8, 30] {
            let MvtNext::Frame(frame) = looping.try_next().expect("cycle frame") else {
                panic!("expected cycle frame {expected}");
            };
            assert_eq!(frame.image.pixels.first().copied(), Some(expected));
        }
        assert_eq!(looping.loops_completed(), 0);
        let wrapped = match looping.try_next().expect("wrapped frame") {
            MvtNext::Frame(frame) => frame,
            other => panic!("expected wrapped frame, got {other:?}"),
        };
        assert_eq!(wrapped.pts_us, 0);
        assert_eq!(wrapped.image.pixels.first().copied(), Some(10));
        assert_eq!(looping.loops_completed(), 1);
        assert_eq!(looping.frames_yielded(), 4);
        assert!(!looping.finished());
    }

    #[test]
    fn empty_looping_stream_ends_instead_of_spinning() {
        let header = fixture_header(320, 240, 30);
        let mut empty = MvtDecoder::from_test_source(
            header,
            MvtLoop::Forever,
            Box::new(FakeSource {
                frames: Vec::new(),
                at: 0,
                rewinds: 0,
            }),
        );
        assert!(matches!(empty.try_next(), Ok(MvtNext::End)));
        assert!(empty.finished());
        assert_eq!(empty.loops_completed(), 0);
    }
}
