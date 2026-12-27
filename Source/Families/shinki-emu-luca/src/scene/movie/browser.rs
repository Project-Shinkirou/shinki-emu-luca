//! Worker-local WebCodecs transport. Only a generation token crosses the
//! Send boundary of the shared VM, never the JS-backed decoder.
use super::*;
use shinki_emu_sdk::video::BrowserMovieDecoder;
use std::{
    cell::RefCell,
    io::{Seek, SeekFrom},
};

thread_local! {
    static VIDEO: RefCell<(u64,Option<BrowserMovieDecoder>)> = const { RefCell::new((0,None)) };
}

fn invalid() -> LucaError {
    LucaError::Invalid("invalid browser movie range".into())
}

#[derive(Clone)]
pub(super) struct Source {
    name: String,
    len: u64,
}

pub(super) fn describe(
    source: &MovieSource,
) -> Result<(Source, Option<mvt::MvtHeader>), LucaError> {
    let (path, mut offset, mut len) = match source {
        MovieSource::Loose(path) => (path, 0, std::fs::metadata(path)?.len()),
        MovieSource::Range {
            path,
            offset,
            length,
        } => (path, *offset, u64::from(*length)),
        MovieSource::Packed(_) => {
            return Err(LucaError::Unsupported(
                "embedded movie has no file grant".into(),
            ));
        }
    };
    let mut file = File::open(path)?;
    let total = file.metadata()?.len();
    if len < 4 || offset.checked_add(len).is_none_or(|end| end > total) {
        return Err(invalid());
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut magic = [0; 4];
    file.read_exact(&mut magic)?;
    let header = if is_mvt(&magic) {
        if len < mvt::HEADER_LEN as u64 + 4 {
            return Err(invalid());
        }
        let mut bytes = [0; mvt::HEADER_LEN];
        bytes[..4].copy_from_slice(&magic);
        file.read_exact(&mut bytes[4..])?;
        let header = mvt::MvtHeader::parse(&bytes)?;
        len -= mvt::HEADER_LEN as u64;
        offset += mvt::HEADER_LEN as u64;
        if len != u64::from(header.payload_len) {
            return Err(invalid());
        }
        file.read_exact(&mut magic)?;
        Some(header)
    } else {
        None
    };
    if magic != mvt::WEBM_MAGIC {
        return Err(invalid());
    }
    let path = path
        .strip_prefix("/game")
        .ok()
        .and_then(|p| p.to_str())
        .ok_or_else(invalid)?;
    Ok((
        Source {
            name: format!("range/{offset}/{len}/{path}"),
            len,
        },
        header,
    ))
}

pub(super) fn open(
    source: &MovieSource,
    sound: Option<MovieAudio>,
) -> Result<(Decoder, Option<mvt::MvtHeader>), LucaError> {
    let (source, header) = describe(source)?;
    Ok((Decoder::new(&source, sound)?, header))
}

pub(super) struct Decoder {
    generation: u64,
    sound: Option<MovieAudio>,
    timeline: WebmTimeline,
    frames: VecDeque<MovieFrame>,
    eof: bool,
}
impl Decoder {
    fn new(source: &Source, sound: Option<MovieAudio>) -> Result<Self, LucaError> {
        let limits = movie_limits(source.len)?;
        let generation = VIDEO.with_borrow_mut(|(generation, current)| {
            if current.is_some() {
                return Err(LucaError::Unsupported("movie already playing".into()));
            }
            *generation = generation.wrapping_add(1).max(1);
            *current = Some(
                BrowserMovieDecoder::open(&source.name, limits, *generation).map_err(map_core)?,
            );
            Ok(*generation)
        })?;
        Ok(Self {
            generation,
            sound,
            timeline: Default::default(),
            frames: Default::default(),
            eof: false,
        })
    }
    fn close(&self) {
        VIDEO.with_borrow_mut(|(id, current)| {
            if *id == self.generation {
                current.take();
            }
        });
    }
}
impl Drop for Decoder {
    fn drop(&mut self) {
        self.close()
    }
}
impl MovieDecoder for Decoder {
    fn packets_ended(&self) -> bool {
        self.eof
    }
    fn finished(&self) -> bool {
        self.eof && self.frames.is_empty()
    }
    fn preroll(&self) -> bool {
        !self.eof
            && self.frames.len() < 6
            && self.sound.as_ref().is_some_and(|s| s.buffered() < 4800)
    }
    fn prefetch(&mut self) -> Result<(), LucaError> {
        for _ in 0..8 {
            if self.eof
                || self.frames.len() >= 6
                || self.sound.as_ref().is_some_and(|s| !s.can_accept(8192, 1))
            {
                break;
            }
            let result = VIDEO.with_borrow_mut(|(id, current)| {
                if *id != self.generation {
                    return Err(invalid());
                }
                current
                    .as_mut()
                    .ok_or_else(invalid)?
                    .poll()
                    .map_err(map_core)
            })?;
            let Some(DecodeCompletion::Packets { packets, eof }) = result else {
                break;
            };
            self.eof = eof;
            if eof {
                self.close();
            }
            for packet in packets {
                match packet {
                    DecodedMediaPacket::Audio { packet, samples } => {
                        if let Some(sound) = &self.sound {
                            self.timeline.push(sound, packet, samples)?;
                        }
                    }
                    DecodedMediaPacket::Video { packet, bgra8 } => {
                        self.frames.push_back(MovieFrame {
                            pts_us: packet.pts_us,
                            duration_us: packet.duration_us,
                            image: Arc::new(bgra_to_rgba(packet.width, packet.height, &bgra8)?),
                        });
                    }
                }
            }
        }
        Ok(())
    }
    fn poll(&mut self) -> Result<Option<MovieFrame>, LucaError> {
        if self.frames.is_empty() {
            self.prefetch()?
        }
        Ok(self.frames.pop_front())
    }
}

pub(crate) struct TitleMoviePlayer {
    source: Source,
    decoder: Decoder,
    current: Option<MovieFrame>,
    origin: u64,
}
impl TitleMoviePlayer {
    pub(crate) fn open(movie: &MovieSource) -> Result<Self, LucaError> {
        let (source, _) = describe(movie)?;
        let decoder = Decoder::new(&source, None)?;
        Ok(Self {
            source,
            decoder,
            current: None,
            origin: 0,
        })
    }
    pub(crate) fn current(&self) -> Option<&Arc<Image>> {
        self.current.as_ref().map(|f| &f.image)
    }
    pub(crate) fn advance_to(&mut self, now: u64) -> Result<(), LucaError> {
        self.decoder.prefetch()?;
        let elapsed = now.saturating_sub(self.origin);
        while self
            .decoder
            .frames
            .front()
            .is_some_and(|f| f.pts_us <= elapsed)
        {
            self.current = self.decoder.frames.pop_front();
        }
        if self.decoder.finished() {
            let frame = self.current.as_ref().ok_or_else(invalid)?;
            if elapsed >= frame.pts_us.saturating_add(frame.duration_us) {
                self.decoder.close();
                self.decoder = Decoder::new(&self.source, None)?;
                self.origin = now;
            }
        }
        Ok(())
    }
}

#[cfg(feature = "browser-movie-test")]
mod probe {
    use super::*;
    use crate::audio::output::{AudioDevice, AudioOutput};
    use std::sync::atomic::AtomicBool;
    thread_local! {
        static TITLE: RefCell<Option<TitleMoviePlayer>> = const { RefCell::new(None) };
        static PLAYER: RefCell<(MovieStage,AudioOutput)> = RefCell::new((MovieStage::new(),
            AudioOutput::new(AudioDevice::Null, Arc::new(AtomicBool::new(false)))));
    }
    // Only linked in the isolated test build. Input paths refer to File grants.
    #[unsafe(no_mangle)]
    pub extern "C" fn luca_movie_probe(command: u32, now_ms: u32) -> i32 {
        if command == 6 {
            return TITLE.with_borrow_mut(|title| {
                let result = (|| -> Result<i32, LucaError> {
                    if title.is_none() {
                        let path = std::path::PathBuf::from("/game/test.pak");
                        let length = (std::fs::metadata(&path)?.len() - 128) as u32;
                        *title = Some(TitleMoviePlayer::open(&MovieSource::Range {
                            path,
                            offset: 64,
                            length,
                        })?);
                    }
                    let player = title.as_mut().unwrap();
                    player.advance_to(u64::from(now_ms) * 1000)?;
                    if player.origin > 0
                        && player
                            .current
                            .as_ref()
                            .is_some_and(|frame| frame.pts_us < 500_000)
                    {
                        title.take();
                        return Ok(1);
                    }
                    Ok(0)
                })();
                result.unwrap_or(-2)
            });
        }
        PLAYER.with_borrow_mut(|(stage, output)| {
            let result = (|| -> Result<i32, LucaError> {
                if command == 3 {
                    stage.stop();
                    return Ok(0);
                }
                if command != 0 {
                    let source = if command == 5 {
                        let pak = crate::pak::Pak::open("/game/files/image/BGMOVIE.PAK")?;
                        let index = crate::profile::ResourceIndex::open("/game/files")?;
                        let name = pak.entry_name(0).ok_or_else(invalid)?;
                        index.movie(name)?
                    } else if command == 4 {
                        let path = std::path::PathBuf::from("/game/test.pak");
                        let length = (std::fs::metadata(&path)?.len() - 128) as u32;
                        MovieSource::Range {
                            path,
                            offset: 64,
                            length,
                        }
                    } else {
                        MovieSource::Loose(format!("/game/{command}.webm").into())
                    };
                    stage.play("test", None, source)?;
                }
                if !stage.advance(u64::from(now_ms) * 1000)? {
                    stage.stop();
                    return Ok(-1);
                }
                if let Some(mix) = stage.take_mix() {
                    output.play_movie(mix)?
                }
                Ok(stage.player().unwrap().frames_decoded() as i32)
            })();
            result.unwrap_or_else(|e| {
                eprintln!("LUCA movie probe: {e:?}");
                -2
            })
        })
    }
}
