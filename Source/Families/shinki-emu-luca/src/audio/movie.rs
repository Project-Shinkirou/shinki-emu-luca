//! Bounded movie PCM shared between the video decoder and the existing
//! clocked audio output. No second device, worker, or independent timer.
use super::mixer::{CHANNELS, SAMPLE_RATE};
use crate::error::LucaError;
use shinki_emu_sdk::video::{AudioFramePacket, PcmQueue};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

#[derive(Default)]
struct Track {
    queue: Mutex<Option<PcmQueue>>,
    submitted: AtomicU64,
    starved_frames: AtomicU64,
}

#[derive(Clone, Default)]
pub(crate) struct MovieAudio(Arc<Track>);

/// WebM often timestamps audio blocks in whole milliseconds. Preserve the
/// first timestamp (including encoder delay), then use the exact sample count
/// when consecutive timestamps differ by less than one tick. Compare to the
/// running sample cursor, never to the last rounded duration.
#[derive(Default)]
pub(crate) struct WebmTimeline {
    next_frame: Option<u64>,
}

impl WebmTimeline {
    pub(crate) fn push(
        &mut self,
        audio: &MovieAudio,
        mut packet: AudioFramePacket,
        samples: Vec<i16>,
    ) -> Result<(), LucaError> {
        let rate = u128::from(SAMPLE_RATE);
        let mut start = ((u128::from(packet.pts_us) * rate + 500_000) / 1_000_000) as u64;
        if let Some(expected) = self.next_frame {
            let error = u128::from(expected.abs_diff(start));
            if error <= 1 || (packet.pts_us.is_multiple_of(1000) && error * 1000 < rate) {
                start = expected;
                packet.pts_us = u64::try_from((u128::from(start) * 1_000_000 + rate / 2) / rate)
                    .map_err(|_| LucaError::Invalid("WebM audio clock overflow".into()))?;
            }
        }
        let end = start
            .checked_add(u64::from(packet.frame_count))
            .ok_or_else(|| LucaError::Invalid("WebM sample count overflow".into()))?;
        audio.push(packet, samples)?;
        self.next_frame = Some(end);
        Ok(())
    }
}

/// A weak subscription. Replacing or skipping a player cannot leave audio
/// from the previous film in the mixer.
pub struct MovieMix {
    track: Weak<Track>,
    pending: Option<(u64, usize, usize)>,
    unfilled: u64,
}

impl MovieAudio {
    pub(crate) fn mix(&self) -> MovieMix {
        MovieMix {
            track: Arc::downgrade(&self.0),
            pending: None,
            unfilled: 0,
        }
    }

    pub(crate) fn push(
        &self,
        packet: AudioFramePacket,
        samples: Vec<i16>,
    ) -> Result<(), LucaError> {
        let mut track = self.0.queue.lock().unwrap_or_else(|e| e.into_inner());
        if track.is_none() {
            *track = Some(
                PcmQueue::new(
                    SAMPLE_RATE,
                    CHANNELS as u16,
                    packet.generation,
                    0,
                    SAMPLE_RATE as usize * 4,
                    512,
                )
                .map_err(invalid)?,
            );
        }
        track
            .as_mut()
            .expect("queue initialized")
            .push(packet, samples)
            .map_err(invalid)
    }

    pub(crate) fn can_accept(&self, frames: usize, packets: usize) -> bool {
        self.0
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_none_or(|q| q.can_buffer(frames, packets))
    }

    pub(crate) fn buffered(&self) -> usize {
        self.0
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or(0, PcmQueue::resident_frames)
    }

    pub(crate) fn starved_frames(&self) -> u64 {
        self.0.starved_frames.load(Ordering::Acquire)
    }

    pub(crate) fn clock(&self) -> Option<(u64, bool)> {
        let locked = self.0.queue.lock().unwrap_or_else(|e| e.into_inner());
        let queue = locked.as_ref()?;
        let submitted = self.0.submitted.load(Ordering::Acquire);
        Some((
            submitted,
            queue.is_empty() && submitted >= queue.position_us(),
        ))
    }
}

fn invalid(error: shinki_emu_sdk::CoreError) -> LucaError {
    LucaError::Invalid(format!("movie PCM: {}: {}", error.code(), error.message()))
}

impl MovieMix {
    pub(super) fn add(&mut self, out: &mut [f32]) {
        let Some(track) = self.track.upgrade() else {
            return;
        };
        let mut guard = track.queue.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(queue) = guard.as_mut()
            && let Ok(mixed) = queue.mix_into(out)
        {
            self.pending = Some((
                mixed.position_us,
                mixed.advanced_frames,
                out.len() / CHANNELS,
            ));
        }
    }

    pub(super) fn commit(&mut self) {
        if let Some(track) = self.track.upgrade()
            && let Some((time, advanced, requested)) = self.pending.take()
        {
            // A short block is an underrun only if more PCM follows. Do
            // not count a normal tail or silence authored by the container.
            if advanced != 0 {
                track
                    .starved_frames
                    .fetch_add(self.unfilled, Ordering::Relaxed);
                self.unfilled = 0;
            }
            self.unfilled = self.unfilled.saturating_add((requested - advanced) as u64);
            track.submitted.store(time, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(sequence: u64, pts_us: u64, frames: u32) -> AudioFramePacket {
        AudioFramePacket {
            generation: 1,
            sequence,
            resource_id: "test".into(),
            pts_us,
            duration_us: u64::from(frames) * 1_000_000 / u64::from(SAMPLE_RATE),
            sample_rate: SAMPLE_RATE,
            channels: CHANNELS as u16,
            frame_count: frames,
        }
    }

    #[test]
    fn webm_millisecond_rounding_preserves_lead_in_and_sample_boundaries() {
        let audio = MovieAudio::default();
        let mut mix = audio.mix();
        let mut timeline = WebmTimeline::default();
        for (i, pts) in [3000, 15000, 36000, 58000, 79000, 100000, 122000]
            .into_iter()
            .enumerate()
        {
            let count = if i == 0 { 576 } else { 1024 };
            timeline
                .push(
                    &audio,
                    packet(i as u64 + 1, pts, count),
                    vec![8192; count as usize * 2],
                )
                .unwrap();
        }
        let frames = 144 + 576 + 6 * 1024;
        let mut data = vec![0.0; (frames + 1) * 2];
        mix.add(&mut data);
        mix.commit();
        assert!(data[..288].iter().all(|&v| v == 0.0));
        assert!(data[288..frames * 2].iter().all(|&v| v == 0.25));
        assert_eq!(&data[frames * 2..], &[0.0, 0.0]);
        assert_eq!(audio.clock(), Some((143000, true)));
    }

    #[test]
    fn webm_real_gap_and_rejected_packet_do_not_slide_clock() {
        let audio = MovieAudio::default();
        let mut timeline = WebmTimeline::default();
        let mut mix = audio.mix();
        timeline
            .push(&audio, packet(1, 0, 480), vec![8192; 960])
            .unwrap();
        assert!(
            timeline
                .push(&audio, packet(2, 9000, 48), vec![8192; 96])
                .is_err()
        );
        assert!(
            timeline
                .push(&audio, packet(2, 9750, 48), vec![8192; 96])
                .is_err()
        );
        assert!(
            timeline
                .push(&audio, packet(1, 10000, 48), vec![8192; 96])
                .is_err()
        );
        assert_eq!(timeline.next_frame, Some(480));
        timeline
            .push(&audio, packet(2, 11000, 48), vec![8192; 96])
            .unwrap();
        let mut data = vec![0.0; 1152];
        mix.add(&mut data);
        mix.commit();
        assert!(data[960..1056].iter().all(|&v| v == 0.0));
        assert!(data[1056..].iter().all(|&v| v == 0.25));
        assert_eq!(audio.clock(), Some((12000, true)));
    }

    #[test]
    fn movie_underflow_counts_only_internal_gaps_between_submissions() {
        let audio = MovieAudio::default();
        let mut mix = audio.mix();
        audio.push(packet(1, 0, 48), vec![1024; 96]).unwrap();
        assert_eq!(audio.buffered(), 48);
        for _ in 0..2 {
            mix.add(&mut [0.0; 192]);
            mix.commit();
        }
        assert_eq!(audio.starved_frames(), 0);
        audio.push(packet(2, 1000, 48), vec![1024; 96]).unwrap();
        mix.add(&mut [0.0; 192]);
        assert_eq!(audio.starved_frames(), 0);
        mix.commit();
        assert_eq!(audio.starved_frames(), 144);
        assert_eq!(audio.clock(), Some((2000, true)));
    }

    #[test]
    fn movie_clock_follows_submitted_pcm_and_stops_at_underrun() {
        let audio = MovieAudio::default();
        let mut mix = audio.mix();
        let packet = AudioFramePacket {
            generation: 1,
            sequence: 1,
            resource_id: "test".into(),
            pts_us: 0,
            duration_us: 1_000,
            sample_rate: 48_000,
            channels: 2,
            frame_count: 48,
        };
        audio.push(packet, vec![8192; 96]).unwrap();
        let mut data = vec![0.0; 192];
        mix.add(&mut data);
        assert_eq!(audio.clock(), Some((0, false)));
        assert!(data[0] > 0.0 && data[96] == 0.0);
        mix.commit();
        assert_eq!(audio.clock(), Some((1_000, true)));
        mix.add(&mut data);
        mix.commit();
        assert_eq!(audio.clock(), Some((1_000, true)));
        drop(audio);
        assert!(mix.track.upgrade().is_none());
    }
}
