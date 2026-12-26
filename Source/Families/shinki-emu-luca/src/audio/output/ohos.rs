//! OpenHarmony uses CoreKit's OHAudio sink. CPAL only offers desktop Linux
//! drivers on this target. Both output paths consume the same mixer blocks.
use super::{BLOCK_FRAMES, OUTPUT_CHANNELS, OUTPUT_SAMPLE_RATE};
use roukaku_platform::{AudioOutputLane, AudioOutputRequest, AudioWakeRegistration};
use roukaku_platform_common::{NativeAudioProducer, NullAudioDevice};
use shinki_emu_sdk::runtime::{AudioSink, OhosAudioOutput, PcmFormat, PcmFormatSpec};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

const STALL_TIMEOUT: Duration = Duration::from_secs(3);

pub(super) enum NativeAudioOutput {
    Device(OhosAudioOutput),
    Null {
        _clock: NullAudioDevice,
        lane: Box<NativeAudioProducer>,
        submitted: u64,
    },
}

impl NativeAudioOutput {
    pub(super) fn open(stop: Arc<AtomicBool>) -> Result<Self, String> {
        if stop.load(Ordering::Acquire) {
            return Err("audio session already stopped".into());
        }
        let device = OhosAudioOutput::tracked(STALL_TIMEOUT);
        device
            .configure(PcmFormatSpec {
                sample_rate: OUTPUT_SAMPLE_RATE,
                channels: OUTPUT_CHANNELS,
                format: PcmFormat::F32,
            })
            .map_err(|e| e.to_string())?;
        Ok(Self::Device(device))
    }

    pub(super) fn open_null() -> Result<Self, String> {
        let request = AudioOutputRequest {
            sample_rate: OUTPUT_SAMPLE_RATE,
            channels: OUTPUT_CHANNELS,
            chunk_frames: BLOCK_FRAMES,
            max_buffered_frames: 4 * BLOCK_FRAMES,
            start_paused: false,
            capture_samples: false,
        };
        let (clock, lane) = NullAudioDevice::open(request, AudioWakeRegistration::default())
            .map_err(|e| e.to_string())?;
        Ok(Self::Null {
            _clock: clock,
            lane: Box::new(lane),
            submitted: 0,
        })
    }

    pub(super) fn write(
        &mut self,
        samples: Vec<f32>,
        stop: &AtomicBool,
    ) -> Result<Option<Vec<f32>>, String> {
        if stop.load(Ordering::Acquire) {
            return Ok(None);
        }
        match self {
            Self::Device(sink) => sink.write(samples).map_err(|e| e.to_string()),
            Self::Null {
                lane, submitted, ..
            } => {
                let len = samples.len();
                lane.wait_for_capacity(len, stop)
                    .map_err(|e| e.to_string())?;
                if stop.load(Ordering::Acquire) {
                    return Ok(None);
                }
                let recycled = lane.submit(samples).map_err(|e| e.to_string())?;
                *submitted = submitted.saturating_add(len as u64);
                Ok(Some(recycled))
            }
        }
    }

    pub(super) fn flush(&mut self, stop: &AtomicBool) -> Result<(), String> {
        match self {
            Self::Device(sink) if stop.load(Ordering::Acquire) => {
                sink.cancel().map_err(|e| e.to_string())
            }
            Self::Device(sink) => sink.drain().map(|_| ()).map_err(|e| e.to_string()),
            Self::Null {
                lane, submitted, ..
            } => {
                let start = Instant::now();
                while !stop.load(Ordering::Acquire) && lane.consumed_samples() < *submitted {
                    if start.elapsed() >= STALL_TIMEOUT {
                        return Err("null audio clock stopped during drain".into());
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                Ok(())
            }
        }
    }
}
