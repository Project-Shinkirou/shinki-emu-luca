//! Ogg Vorbis sources and, from phase 3, the mixer.
//!
//! Every recorded audio entry is an Ogg Vorbis stream (§6 of the spec), so the
//! only codec registered here is Vorbis inside Ogg. A [`Track`] borrows nothing
//! from the package: entry bytes are copied or handed over as an owned source,
//! and the decoder is driven by the caller's iteration.

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;

use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{Decoder, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use crate::error::LucaError;

pub mod catalog;
pub mod mixer;
pub mod movie;
pub mod output;

/// Magic of the wrapped Ogg container: two raw words followed by an Ogg
/// stream. The wrapper is fifteen bytes in the recorded entries.
pub const OGGPAK_MAGIC: &[u8; 7] = b"OGGPAK\0";
/// Bytes before the embedded Ogg stream: magic, rate word and opaque word.
pub const OGGPAK_HEADER_LEN: usize = 15;

/// Raw words of an `OGGPAK` wrapper.
///
/// The first word matches the stream sample rate in the recorded entries; the
/// second word varies per entry and is kept uninterpreted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OggPakHeader {
    pub rate_word: u32,
    pub opaque: u32,
}

/// Split an audio entry into its optional wrapper header and Ogg stream bytes.
///
/// A bare stream is returned with `None`. A prefix that starts like the
/// wrapper but does not carry the complete magic, length and `OggS` start is
/// rejected instead of being handed to the decoder as garbage.
pub fn split_container(bytes: &[u8]) -> Result<(Option<OggPakHeader>, &[u8]), LucaError> {
    if !bytes.starts_with(OGGPAK_MAGIC) {
        if bytes.starts_with(b"OGGP") {
            return Err(LucaError::Invalid(
                "OGGPAK wrapper magic is truncated".to_string(),
            ));
        }
        return Ok((None, bytes));
    }
    if bytes.len() < OGGPAK_HEADER_LEN {
        return Err(LucaError::Invalid(format!(
            "OGGPAK wrapper needs {OGGPAK_HEADER_LEN} bytes, got {}",
            bytes.len()
        )));
    }
    let stream = &bytes[OGGPAK_HEADER_LEN..];
    if !stream.starts_with(b"OggS") {
        return Err(LucaError::Invalid(
            "OGGPAK payload does not start with an Ogg page".to_string(),
        ));
    }
    let rate_word = u32::from_le_bytes([bytes[7], bytes[8], bytes[9], bytes[10]]);
    let opaque = u32::from_le_bytes([bytes[11], bytes[12], bytes[13], bytes[14]]);
    Ok((Some(OggPakHeader { rate_word, opaque }), stream))
}

/// One decoded Ogg Vorbis stream.
///
/// Iterating yields interleaved `i16` samples per packet, so a chunk holds
/// `samples.len() / channels` frames. A packet that fails to decode is skipped,
/// matching what the reference player does with a damaged page.
pub struct Track {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    sample_rate: u32,
    channels: u32,
    total_frames: Option<u64>,
    container: Option<OggPakHeader>,
}

impl Track {
    /// Sample rate of the stream in Hz. Every recorded entry reports 48 kHz.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Interleaved channel count, one or two in the reference work.
    pub fn channels(&self) -> u32 {
        self.channels
    }

    /// Total frames when the container states them.
    ///
    /// Vorbis leaves the codec parameter unset, so this falls back to the
    /// granule position of the last page for byte buffers; a forward-only
    /// source cannot look ahead and reports `None`.
    pub fn total_frames(&self) -> Option<u64> {
        self.total_frames
    }

    /// Wrapper header when the stream came from an `OGGPAK` container.
    pub fn container(&self) -> Option<OggPakHeader> {
        self.container
    }

    fn next_chunk(&mut self) -> Option<Result<Vec<i16>, LucaError>> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(packet) => packet,
                Err(SymphoniaError::IoError(error))
                    if error.kind() == io::ErrorKind::UnexpectedEof =>
                {
                    return None;
                }
                Err(SymphoniaError::ResetRequired) => return None,
                Err(error) => return Some(Err(map_error(error))),
            };
            if packet.track_id() != self.track_id {
                continue;
            }

            match self.decoder.decode(&packet) {
                Ok(buffer) => {
                    let mut samples =
                        SampleBuffer::<i16>::new(buffer.capacity() as u64, *buffer.spec());
                    samples.copy_interleaved_ref(buffer);
                    // The three Vorbis header packets decode to no frames; a
                    // caller that asked for audio should not have to filter
                    // them out.
                    if samples.samples().is_empty() {
                        continue;
                    }
                    return Some(Ok(samples.samples().to_vec()));
                }
                // A single damaged packet is not a reason to lose the rest.
                Err(SymphoniaError::DecodeError(_)) => continue,
                Err(SymphoniaError::IoError(error))
                    if error.kind() == io::ErrorKind::UnexpectedEof =>
                {
                    return None;
                }
                Err(error) => return Some(Err(map_error(error))),
            }
        }
    }
}

impl Iterator for Track {
    type Item = Result<Vec<i16>, LucaError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_chunk()
    }
}

/// Open an Ogg Vorbis stream from a complete entry.
///
/// The bytes are copied because the decoder keeps its source for the whole
/// track, while the package hands out entry buffers that do not outlive the
/// call. A single entry stays in the low megabytes, so the copy is bounded.
pub fn open(bytes: &[u8]) -> Result<Track, LucaError> {
    open_owned(bytes.to_vec())
}

/// Open a stream from bytes the caller already owns, without copying them
/// again.
pub fn open_owned(bytes: Vec<u8>) -> Result<Track, LucaError> {
    open_shared(Arc::new(bytes))
}

/// Open a stream from shared bytes, so a looping track can rebuild its decoder
/// without copying the entry again.
pub fn open_shared(bytes: Arc<Vec<u8>>) -> Result<Track, LucaError> {
    let (container, stream) = split_container(&bytes)?;
    let base = bytes.len() - stream.len();
    let total = ogg_total_frames(stream);
    let source = SliceSource {
        data: Arc::clone(&bytes),
        base,
        pos: 0,
    };
    let mut track = open_source(Box::new(source))?;
    track.total_frames = total.or(track.total_frames);
    track.container = container;
    Ok(track)
}

/// Open a stream from an owned source.
///
/// A source that reports itself non-seekable is never seeked: the Ogg reader
/// walks pages forward, and asking for a seek on such a source would fail the
/// whole track instead of decoding it.
pub fn open_source(source: Box<dyn MediaSource>) -> Result<Track, LucaError> {
    let stream = MediaSourceStream::new(source, MediaSourceStreamOptions::default());
    let mut hint = Hint::new();
    hint.with_extension("ogg");

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            stream,
            &FormatOptions {
                // Use the same PCM timeline as the loop markers and the
                // saved cursor, excluding codec preroll and end padding.
                enable_gapless: true,
                ..FormatOptions::default()
            },
            &MetadataOptions::default(),
        )
        .map_err(map_error)?;
    let format = probed.format;

    let track = format
        .default_track()
        .ok_or_else(|| LucaError::Invalid("Ogg stream has no audio track".to_string()))?;
    let track_id = track.id;
    let sample_rate = track
        .codec_params
        .sample_rate
        .ok_or_else(|| LucaError::Invalid("Ogg track states no sample rate".to_string()))?;
    let channels = track
        .codec_params
        .channels
        .map(|channels| channels.count() as u32)
        .ok_or_else(|| LucaError::Invalid("Ogg track states no channel layout".to_string()))?;
    let total_frames = track.codec_params.n_frames;

    let decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(map_error)?;

    Ok(Track {
        format,
        decoder,
        container: None,
        track_id,
        sample_rate,
        channels,
        total_frames,
    })
}

/// Total frames of an Ogg Vorbis stream, read from the granule position of the
/// last page.
///
/// The position counts PCM frames for Vorbis and the decoder reports no frame
/// count of its own, so this is the only place the length is available.
fn ogg_total_frames(bytes: &[u8]) -> Option<u64> {
    let last = find_last_page(bytes)?;
    let granule = i64::from_le_bytes(bytes.get(last + 6..last + 14)?.try_into().ok()?);
    // A negative granule marks a page that carries no complete packet.
    u64::try_from(granule).ok()
}

/// Read the second Vorbis packet out of its Ogg pages. Stop before the
/// codebooks and compressed audio. Tags in arbitrary PCM data do not count.
fn vorbis_comments(stream: &[u8]) -> Option<Vec<u8>> {
    let mut remaining = stream;
    let mut packet = Vec::new();
    let mut first = true;
    let serial = stream.get(14..18)?;
    while !remaining.is_empty() {
        let head = remaining.get(..27)?;
        if &head[..5] != b"OggS\0" || &head[14..18] != serial {
            return None;
        }
        let n = usize::from(head[26]);
        let laces = remaining.get(27..27 + n)?;
        remaining = remaining.get(27 + n..)?;
        for &length in laces {
            let (segment, rest) = remaining.split_at_checked(usize::from(length))?;
            remaining = rest;
            if packet.len() + segment.len() > 256 * 1024 {
                return None;
            }
            packet.extend_from_slice(segment);
            if length != 255 {
                if !first {
                    return Some(packet);
                }
                if !packet.starts_with(b"\x01vorbis") {
                    return None;
                }
                first = false;
                packet.clear();
            }
        }
    }
    None
}

fn comment_loop(packet: &[u8], frames: u64) -> Option<mixer::LoopPoint> {
    fn word(src: &mut &[u8]) -> Option<usize> {
        let (len, rest) = src.split_at_checked(4)?;
        *src = rest;
        Some(u32::from_le_bytes(len.try_into().ok()?) as usize)
    }
    let mut tail = packet.strip_prefix(b"\x03vorbis")?;
    let vendor_bytes = word(&mut tail)?;
    tail = tail.get(vendor_bytes..)?;
    let count = word(&mut tail)?;
    let (mut start, mut end, mut length) = (None, None, None);
    for _ in 0..count {
        let n = word(&mut tail)?;
        let (comment, rest) = tail.split_at_checked(n)?;
        tail = rest;
        let Some((key, value)) = std::str::from_utf8(comment).ok().and_then(|s| s.split_once('=')) else { continue };
        if key.eq_ignore_ascii_case("LOOPSTART") {
            start = value.parse::<u64>().ok();
        } else if key.eq_ignore_ascii_case("LOOPEND") {
            // Most LUCA tags specify the last included sample. Both -1
            // and the final Ogg granule also occur as end-of-stream.
            end = match value {
                "-1" => Some(frames),
                _ => match value.parse::<u64>().ok()? {
                    n if n == frames => Some(frames),
                    n if n < frames => Some(n + 1),
                    _ => return None,
                },
            };
        } else if key.eq_ignore_ascii_case("LOOPLENGTH") {
            length = Some(value.parse::<u64>().ok()?);
        }
    }
    let start = start?;
    let end = match (end, length) {
        (Some(end), _) => end,
        (_, Some(length)) => start.checked_add(length)?,
        _ => frames,
    };
    (end <= frames).then(|| mixer::LoopPoint::new(start, end).ok()).flatten()
}

pub fn embedded_loop(bytes: &[u8]) -> Option<mixer::LoopPoint> {
    let (_, stream) = split_container(bytes).ok()?;
    let frames = ogg_total_frames(stream)?;
    comment_loop(&vorbis_comments(stream)?, frames)
}

/// Find the last complete page of the original logical stream. A byte
/// sequence inside the compressed payload must not supply a frame count.
fn find_last_page(bytes: &[u8]) -> Option<usize> {
    let serial=bytes.get(14..18)?;
    let mut end=bytes.len();
    while let Some(pos)=memchr::memmem::rfind(&bytes[..end],b"OggS\0") {
        let tail=&bytes[pos..];
        if tail.get(14..18)==Some(serial) && let Some(n)=tail.get(26).copied()
            && let Some(laces)=tail.get(27..27+usize::from(n)) {
            let len=27+laces.len()+laces.iter().map(|&n|usize::from(n)).sum::<usize>();
            if tail.len()==len {return Some(pos);}
        }
        end=pos;
    }
    None
}

fn map_error(error: SymphoniaError) -> LucaError {
    match error {
        SymphoniaError::IoError(error) => LucaError::Io(error),
        SymphoniaError::Unsupported(reason) => LucaError::Unsupported(reason.to_string()),
        other => LucaError::Invalid(format!("Ogg stream rejected: {other}")),
    }
}

/// Whole-buffer source. It reports itself seekable, which nothing in the read
/// path uses today but precise seeking in phase 3 would need. `base` skips a
/// container prefix while keeping all positions relative to the stream start.
struct SliceSource {
    data: Arc<Vec<u8>>,
    base: usize,
    pos: usize,
}

impl SliceSource {
    fn len(&self) -> usize {
        self.data.len() - self.base
    }
}

impl Read for SliceSource {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let available = self.len() - self.pos;
        let count = out.len().min(available);
        let start = self.base + self.pos;
        out[..count].copy_from_slice(&self.data[start..start + count]);
        self.pos += count;
        Ok(count)
    }
}

impl Seek for SliceSource {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let target = match from {
            SeekFrom::Start(offset) => i64::try_from(offset)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset exceeds i64"))?,
            SeekFrom::End(offset) => self.len() as i64 + offset,
            SeekFrom::Current(offset) => self.pos as i64 + offset,
        };
        if target < 0 || target as usize > self.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek outside the entry",
            ));
        }
        self.pos = target as usize;
        Ok(self.pos as u64)
    }
}

impl MediaSource for SliceSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.len() as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// The wrapper header keeps its raw words and moves only the stream start;
    /// two configurations must produce their own preserved words while a bare
    /// stream passes through unchanged.
    #[test]
    fn wrapped_ogg_container_preserves_words_and_offsets() {
        use crate::fixtures::oggpak;

        let payload = b"OggS\x00\x02payload";
        for (rate_word, opaque) in [(44_100u32, 232_574u32), (48_000, 0)] {
            let wrapped = oggpak(rate_word, opaque, payload);
            let (header, stream) = split_container(&wrapped).expect("wrapper splits");
            assert_eq!(
                header,
                Some(OggPakHeader {
                    rate_word,
                    opaque
                })
            );
            assert_eq!(stream, payload);

            let (bare_header, bare_stream) =
                split_container(payload).expect("bare stream passes through");
            assert_eq!(bare_header, None);
            assert_eq!(bare_stream, payload);
        }

        assert!(matches!(
            split_container(b"OGGP"),
            Err(LucaError::Invalid(_))
        ));
        assert!(matches!(
            split_container(b"OGGPAK\0\x01\x02"),
            Err(LucaError::Invalid(_))
        ));
        let mut bad_payload = oggpak(44_100, 1, b"not-ogg");
        bad_payload.truncate(OGGPAK_HEADER_LEN + 7);
        assert!(matches!(
            split_container(&bad_payload),
            Err(LucaError::Invalid(_))
        ));
    }

    #[test]
    fn slice_source_positions_are_relative_to_the_wrapper_prefix() {
        let mut source = SliceSource {
            data: Arc::new(b"prefix-OggS-body".to_vec()),
            base: 7,
            pos: 0,
        };
        assert_eq!(source.len(), 9);
        let mut out = [0u8; 4];
        source.read_exact(&mut out).expect("stream bytes");
        assert_eq!(&out, b"OggS");
        source.seek(SeekFrom::Start(0)).expect("rewind to stream");
        let mut all = Vec::new();
        source.read_to_end(&mut all).expect("whole stream");
        assert_eq!(all, b"OggS-body");
    }

    /// A stream the package hands out forward-only must decode without a seek.
    /// Seeking a non-seekable source fails the whole track, so a probe that
    /// asked for one would turn every large entry into an error.
    #[test]
    fn ogg_stream_does_not_seek_a_forward_only_source() {
        struct Forward {
            data: Vec<u8>,
            pos: usize,
            seeks: Arc<AtomicUsize>,
        }

        impl Read for Forward {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                let count = out.len().min(self.data.len() - self.pos);
                out[..count].copy_from_slice(&self.data[self.pos..self.pos + count]);
                self.pos += count;
                Ok(count)
            }
        }

        impl Seek for Forward {
            fn seek(&mut self, _from: SeekFrom) -> io::Result<u64> {
                self.seeks.fetch_add(1, Ordering::Relaxed);
                Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "source is forward-only",
                ))
            }
        }

        impl MediaSource for Forward {
            fn is_seekable(&self) -> bool {
                false
            }

            fn byte_len(&self) -> Option<u64> {
                None
            }
        }

        let seeks = Arc::new(AtomicUsize::new(0));
        let source = Forward {
            data: b"not an ogg stream, just text".to_vec(),
            pos: 0,
            seeks: Arc::clone(&seeks),
        };

        let error = open_source(Box::new(source))
            .err()
            .expect("text is not an Ogg Vorbis stream");
        assert!(
            matches!(error, LucaError::Unsupported(_)),
            "unexpected error: {error}"
        );
        assert_eq!(
            seeks.load(Ordering::Relaxed),
            0,
            "a forward-only source must not be seeked"
        );
    }

    #[test]
    fn empty_entry_is_rejected() {
        let error = open(&[]).err().expect("empty bytes are not a stream");
        assert!(matches!(
            error,
            LucaError::Unsupported(_) | LucaError::Invalid(_)
        ));
    }

    /// The length comes from the last page granule, the only place Vorbis
    /// records it.
    #[test]
    fn total_frames_reads_the_last_granule() {
        let mut page = Vec::new();
        page.extend_from_slice(b"OggS");
        page.push(0); // stream structure version
        page.push(4); // header type: end of stream
        page.extend_from_slice(&1_234u64.to_le_bytes());
        page.extend_from_slice(&[0; 13]);

        assert_eq!(ogg_total_frames(&page), Some(1_234));
        assert_eq!(ogg_total_frames(b"no pages here"), None);
        // A negative granule marks a page that holds no complete packet.
        let mut negative = page.clone();
        negative[6..14].copy_from_slice(&(-1i64).to_le_bytes());
        assert_eq!(ogg_total_frames(&negative), None);
        page[26]=1;
        page.push(5);
        page.extend_from_slice(b"OggS\0");
        assert_eq!(ogg_total_frames(&page), Some(1_234));
        page.pop();
        assert_eq!(ogg_total_frames(&page), None);
    }

    #[test]
    fn inclusive_loop_end_and_both_eof_forms_preserve_the_start() {
        let point=|end:&str|{
            let mut b=b"\x03vorbis".to_vec();
            b.extend_from_slice(&0u32.to_le_bytes());
            b.extend_from_slice(&2u32.to_le_bytes());
            for text in ["LOOPSTART=29".to_owned(),format!("LOOPEND={end}")] {
                b.extend_from_slice(&(text.len() as u32).to_le_bytes());
                b.extend_from_slice(text.as_bytes());
            }
            comment_loop(&b,100)
        };
        for v in ["-1","99","100"] {
            assert_eq!(point(v),Some(mixer::LoopPoint{start:29,end:100}));
        }
        assert_eq!(point("98"),Some(mixer::LoopPoint{start:29,end:99}));
        assert!(point("101").is_none());
        assert!(point("28").is_none());
    }
}
