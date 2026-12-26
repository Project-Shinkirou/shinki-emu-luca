//! Public host input and CPU frame helpers for local acceptance.
use shinki_emu_abi as abi;
use shinki_emu_luca::{session::Session, vm::exec::Clock};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

#[derive(Clone)]
pub(super) struct TestClock(pub(super) Arc<AtomicU64>);
impl Clock for TestClock {
    fn now_micros(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

pub(super) fn press(session: &Session, previous: abi::FrameIdentity, keys: &[&str]) {
    for &key in keys {
        key_state(session, previous, key, true);
        key_state(session, previous, key, false);
    }
}

pub(super) fn key_state(session: &Session, previous: abi::FrameIdentity, key: &str, pressed: bool) {
    let event = abi::InputEvent {
        kind: abi::INPUT_KEY,
        pressed: u32::from(pressed),
        repeat: 0,
        button: 0,
        physical_key: abi::Bytes::new(key.as_bytes()),
        logical_key: abi::Bytes::new(key.as_bytes()),
        x: 0.0,
        y: 0.0,
        displayed: previous,
        window: abi::WindowState {
            drawable_width: 1920,
            drawable_height: 1080,
            scale_factor: 1.,
            focused: 1,
            suspended: 0,
        },
    };
    session.input(&[event]).unwrap();
}

pub(super) fn save_frame(out: &Path, name: &str, frame: &abi::FrameSurface) {
    frame.validate_cpu(frame.identity.session_epoch).unwrap();
    let info = &frame.info;
    assert_eq!(info.pixel_format, abi::PIXEL_RGBA8);
    assert_eq!(info.rows, abi::ROWS_TOP_DOWN);
    assert_eq!(info.stride, u64::from(info.raster.width) * 4);
    let len = info.cpu_bytes().unwrap();
    // The ready lease remains owned by the caller through this write.
    let bytes = unsafe { frame.cpu.pixels.as_slice(len) }.unwrap();
    image::save_buffer(
        out.join(format!("{name}.png")),
        bytes,
        info.raster.width,
        info.raster.height,
        image::ColorType::Rgba8,
    )
    .unwrap();
}
