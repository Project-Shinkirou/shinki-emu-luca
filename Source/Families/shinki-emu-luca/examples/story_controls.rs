//! Verify ordinary title, text, history, save and rollback controls
//! on the three-language story profile using an independent empty store.
mod support;
use serde_json::json;
use shinki_emu_abi as abi;
use shinki_emu_luca::session::{RuntimeDiagnostics, RuntimeWait};
use shinki_emu_luca::ui::{SaveLoadMode, system_menu::SystemMenuAction};
use shinki_emu_luca::{
    audio::output::AudioDevice,
    config::GlobalConfig,
    discovery::{
        BootConfig, discover_boot_script_with, discover_engine_image, resolve_script_profile,
    },
    exe::EngineProfile,
    profile::ResourceIndex,
    save::resolve_directories,
    session::{RuntimePhase, Session},
};
use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use support::{TestClock, key_state, press, save_frame};

fn click(session: &Session, previous: abi::FrameIdentity, x: f64, y: f64) {
    let mut evt = abi::InputEvent {
        kind: abi::INPUT_POINTER_MOVE,
        button: 0,
        pressed: 0,
        repeat: 0,
        x,
        y,
        physical_key: abi::Bytes::EMPTY,
        logical_key: abi::Bytes::EMPTY,
        displayed: previous,
        window: abi::WindowState {
            drawable_width: 1920,
            drawable_height: 1080,
            focused: 1,
            suspended: 0,
            scale_factor: 1.,
        },
    };
    session.input(&[evt]).unwrap();
    evt.kind = abi::INPUT_POINTER_BUTTON;
    evt.pressed = 1;
    evt.button = abi::BUTTON_PRIMARY;
    session.input(&[evt]).unwrap();
    evt.pressed = 0;
    session.input(&[evt]).unwrap();
}
fn open_game(root: &Path, sav: &Path, clock: TestClock, epoch: u64) -> Session {
    let (_, exe) = discover_engine_image(root).unwrap();
    let engine = EngineProfile::from_exe(&exe).unwrap();
    let res = root.join("files");
    let index = ResourceIndex::open_with_exe(&res, &exe).unwrap();
    let profile = resolve_script_profile(Some(&engine), &res);
    let boot = discover_boot_script_with(&res, &profile, Some(&engine), &BootConfig::default())
        .into_result()
        .unwrap();
    let cfg = GlobalConfig::engine_defaults(Some(&engine), &index).with_language("zc");
    let dirs = resolve_directories(
        &sav.to_string_lossy(),
        root,
        "accept",
        Some(sav.join("cache")),
        Some(sav.join("data")),
    )
    .unwrap();
    let s = Session::with_clock_and_audio(epoch, clock, AudioDevice::Null)
        .with_directories(dirs)
        .with_game_root(root.to_path_buf())
        .with_executable_directory(root.to_path_buf());
    s.attach_boot_script_with_config(
        Arc::new(Mutex::new(index)),
        boot,
        profile,
        Some(&engine),
        Some(cfg),
    );
    s
}

fn reopen_slot(root: &Path, sav: &Path, expected: Option<(u32, u32)>, history: usize) {
    // Rebuild the entire session and resource index, leaving only
    // persisted data as the link to the previous game.
    let clock = TestClock(Arc::new(AtomicU64::new(0)));
    let cold = open_game(root, sav, clock.clone(), 9);
    let mut prev = abi::FrameIdentity::default();
    let mut step = |keys: &[&str], point: Option<(f64, f64)>| {
        if let Some((x, y)) = point {
            click(&cold, prev, x, y);
        }
        press(&cold, prev, keys);
        clock.0.fetch_add(2_000_000, Ordering::Relaxed);
        let frame = cold.frame(prev).unwrap();
        frame.validate_cpu(9).unwrap();
        prev = frame.identity;
        if frame.state == abi::FRAME_READY {
            unsafe {
                frame.cpu.release.unwrap()(frame.cpu.owner);
            }
        }
    };
    for _ in 0..25 {
        if cold.diagnostics().phase == RuntimePhase::Title {
            break;
        }
        step(&["Enter"], None);
    }
    assert_eq!(cold.diagnostics().phase, RuntimePhase::Title);
    step(&[], None);
    step(&["ArrowRight", "Enter"], None);
    let hit = cold
        .save_load_cell_center(SaveLoadMode::Load, 0, 0)
        .unwrap();
    step(&[], Some(hit));
    if let Some(yes) = cold.save_load_confirm_yes_center() {
        step(&[], Some(yes));
    }
    for _ in 0..8 {
        if cold.current_script_position().is_some() {
            break;
        }
        step(&[], None);
    }
    assert_eq!(
        cold.current_script_position()
            .map(|v| (v.script_slot, v.script_offset)),
        expected
    );
    // The first input after the new session exposes its restored script
    // position must already see the current line in the history panel.
    assert_eq!(cold.diagnostics().waiting, RuntimeWait::Message);
    step(&["KeyM"], None);
    let d = cold.diagnostics();
    assert!(d.backlog_open);
    assert_eq!(d.backlog_entries, history);
    assert_eq!(d.save_ui_restored, 1);
    assert_eq!(
        d.save_ui_load_rejected + d.save_ui_errors + d.outcomes.errors,
        0
    );
    cold.close().unwrap();
}

fn main() {
    let args: Vec<_> = env::args().skip(1).collect();
    assert_eq!(
        args.len(),
        5,
        "--audio-device nullaudiodevice COPIED_GAME EMPTY_SAVE_ROOT OUTPUT"
    );
    assert_eq!(args[0], "--audio-device");
    assert_eq!(args[1], "nullaudiodevice");
    let root = PathBuf::from(&args[2]).canonicalize().unwrap();
    let sav = PathBuf::from(&args[3]);
    let out = PathBuf::from(&args[4]);
    fs::create_dir_all(&sav).unwrap();
    assert!(
        fs::read_dir(&sav).unwrap().next().is_none(),
        "use an empty test store"
    );
    fs::create_dir(&out).unwrap();
    assert!(!out.canonicalize().unwrap().starts_with(&root));
    assert!(!sav.canonicalize().unwrap().starts_with(&root));
    let clock = TestClock(Arc::new(AtomicU64::new(0)));
    let s = open_game(&root, &sav, clock.clone(), 8);
    let ctrl = std::cell::Cell::new(None::<bool>);
    let mut prev = abi::FrameIdentity::default();
    let loc = || {
        s.current_script_position()
            .map(|p| (p.script_slot, p.script_offset))
    };
    let mut frame_count = 0usize;
    let mut frame = |keys: &[&str],
                     button: Option<(f64, f64)>,
                     capture: &str|
     -> RuntimeDiagnostics {
        if let Some(pressed) = ctrl.take() {
            key_state(&s, prev, "ControlLeft", pressed);
        }
        if let Some((x, y)) = button {
            click(&s, prev, x, y);
        }
        if !keys.is_empty() {
            press(&s, prev, keys);
        }
        clock.0.fetch_add(2_000_000, Ordering::Relaxed);
        let view = s.frame(prev).unwrap();
        prev = view.identity;
        frame_count += 1;
        if view.state == abi::FRAME_READY {
            if !capture.is_empty() {
                save_frame(&out, capture, &view);
            }
            unsafe {
                view.cpu.release.unwrap()(view.cpu.owner);
            }
        }
        let d = s.diagnostics();
        assert_eq!(d.outcomes.errors, 0);
        if !capture.is_empty() {
            println!(
                "{} {}",
                frame_count,
                json!({"point":capture,"phase":d.phase.as_str(),"slot":loc(),"items":d.title_items,
        "lang":d.language_current,"backlog":d.backlog_open,"system":d.system_menu_open,"options":d.options_open,
        "save":d.save_ui_open,"writes":d.save_ui_saved,"read":d.save_ui_restored,"rejected":d.save_ui_load_rejected,
        "save_errors":d.save_ui_errors,"messages":d.events.messages,"errs":d.outcomes.errors,
        "pcm":d.pcm_blocks,"nonsilent":d.non_silent_blocks,"wait":d.waiting.as_str(),"hud":d.hud_visible})
            );
            io::stdout().flush().unwrap();
        }
        d
    };
    let mut start = frame(&[], None, "");
    for _ in 0..24 {
        if start.phase == RuntimePhase::Title {
            break;
        }
        start = frame(&["Enter"], None, "")
    }
    assert_eq!(start.phase, RuntimePhase::Title);
    let d = frame(&[], None, "title");
    assert_eq!(d.title_items, 5);
    let d = frame(&["Tab"], None, "extras");
    assert_eq!(d.title_items, 3);
    frame(&["ArrowRight", "ArrowRight", "Enter"], None, "records");
    frame(&["Escape"], None, "");
    let d = frame(&["Tab"], None, "title-return");
    assert_eq!(d.title_items, 5);
    frame(&["Enter"], None, "");
    let mut d = frame(&[], None, "");
    for _ in 0..180 {
        if d.waiting == RuntimeWait::Message && d.events.messages > 5 {
            break;
        }
        d = frame(&["Enter"], None, "");
    }
    assert_eq!(d.waiting, RuntimeWait::Message);
    frame(&[], None, "story-0");
    let original = loc();
    for n in 1..=3 {
        frame(&["KeyL"], None, &format!("story-{n}"));
        assert_eq!(loc(), original);
    }
    frame(&["Space"], None, "hidden");
    frame(&["Space"], None, "restored");
    assert_eq!(loc(), original);
    assert!(frame(&["KeyM"], None, "backlog").backlog_open);
    frame(&["Escape"], None, "story");
    let manual = frame(&["KeyH"], None, "manual");
    assert!(manual.manual_open);
    frame(&["Escape"], None, "story-again");
    frame(&["F1"], None, "quick-prompt");
    let quick = frame(&["Enter"], None, "quick-save");
    let mut auto = frame(&["KeyA"], None, "auto");
    assert!(auto.reading_auto);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(90);
    while auto.auto_advances == 0 || auto.waiting != RuntimeWait::Message {
        assert!(
            std::time::Instant::now() < until,
            "automatic advance stalled"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
        auto = frame(&[], None, "");
    }
    let auto_count = auto.auto_advances;
    assert_ne!(loc(), original);
    if auto.reading_auto {
        assert!(!frame(&["KeyA"], None, "").reading_auto);
    }
    ctrl.set(Some(true));
    let mut skipping = frame(&[], None, "ctrl-held");
    for _ in 0..180 {
        if skipping.waiting == RuntimeWait::Select {
            break;
        }
        skipping = frame(&[], None, "");
    }
    assert_eq!(skipping.waiting, RuntimeWait::Select);
    assert!(skipping.skip_advances > 0);
    let menu = loc();
    ctrl.set(Some(false));
    let release = frame(&[], None, "ctrl-release");
    assert!(!release.reading_skip);
    assert_eq!(menu, loc());
    assert!(frame(&["KeyW"], None, "choice-menu").system_menu_open);
    let closing = frame(&["Escape"], None, "choice-return");
    assert!(!closing.system_menu_open);
    assert_eq!(menu, loc());
    assert_eq!(closing.select_focus, release.select_focus);
    frame(&["F2"], None, "quick-load-prompt");
    let d = frame(&["Enter"], None, "quick-load");
    let quick_ok = d.save_ui_restored > 0 && quick.save_ui_saved > 0 && loc() == original;
    assert!(
        quick_ok,
        "quick load at choice did not return to the saved text"
    );
    for _ in 0..140 {
        if s.diagnostics().waiting == RuntimeWait::Select {
            break;
        }
        frame(&["Enter"], None, "");
    }
    let d = frame(&[], None, "choice");
    let choice = loc();
    assert_eq!(d.waiting, RuntimeWait::Select);
    let cursor = frame(&["ArrowDown"], None, "focus");
    assert_ne!(cursor.select_focus, d.select_focus);
    assert_eq!(cursor.waiting, RuntimeWait::Select);
    for n in 1..=3 {
        let changed = frame(&["KeyL"], None, &format!("menu-language-{n}"));
        assert_eq!(changed.select_focus, cursor.select_focus);
        assert_eq!(choice, loc());
    }
    frame(&["F1"], None, "choice-save-prompt");
    let save = frame(&["Enter"], None, "choice-save");
    assert_eq!(save.save_ui_saved, 2);
    let moved = frame(&["ArrowUp"], None, "move-focus");
    assert_eq!(moved.select_focus, d.select_focus);
    assert!(!moved.backlog_open);
    frame(&["F2"], None, "choice-load-prompt");
    frame(&["Enter"], None, "choice-load");
    let restored = frame(&[], None, "choice-loaded");
    assert_eq!(choice, loc());
    assert_eq!(restored.waiting, RuntimeWait::Select);
    assert_eq!(restored.save_ui_restored, 2);
    assert_eq!(restored.select_focus, cursor.select_focus);
    frame(&["Enter"], None, "");
    let mut d = frame(&[], None, "");
    for _ in 0..100 {
        if d.waiting == RuntimeWait::Message {
            break;
        }
        d = frame(&["Enter"], None, "");
    }
    let slot = loc();
    frame(&["KeyW"], None, "menu");
    let hit = s.system_menu_action_center(SystemMenuAction::Save);
    println!("save target {hit:?}");
    assert!(hit.is_some());
    let d = frame(&[], hit, "save-grid");
    assert!(d.save_ui_open);
    let cell = s.save_load_cell_center(SaveLoadMode::Save, 0, 0).unwrap();
    frame(&[], Some(cell), "save-press");
    if let Some(yes) = s.save_load_confirm_yes_center() {
        frame(&[], Some(yes), "save-yes");
    }
    if s.diagnostics().save_ui_open {
        frame(&["Escape"], None, "");
    }
    frame(&[], None, "saved");
    for _ in 0..8 {
        frame(&["Enter"], None, "");
    }
    frame(&["KeyW"], None, "menu-return");
    let hit = s.system_menu_action_center(SystemMenuAction::BackToTitle);
    assert!(hit.is_some());
    frame(&[], hit, "return-prompt");
    frame(&["Enter"], None, "");
    let d = frame(&[], None, "return-title");
    assert_eq!(d.phase, RuntimePhase::Title);
    frame(&["ArrowRight", "Enter"], None, "load-grid");
    let cell = s.save_load_cell_center(SaveLoadMode::Load, 0, 0).unwrap();
    frame(&[], Some(cell), "load-press");
    if let Some(yes) = s.save_load_confirm_yes_center() {
        frame(&[], Some(yes), "load-yes");
    }
    for _ in 0..8 {
        if s.current_script_position().is_some() {
            break;
        }
        frame(&[], None, "");
    }
    let d = frame(&[], None, "loaded");
    let normal_ok = d.save_ui_restored == 3 && loc() == slot;
    let d = frame(&["KeyM"], None, "loaded-history");
    let history = d.backlog_entries;
    frame(&["Escape"], None, "");
    frame(&["KeyQ"], None, "rewind-prompt");
    frame(&["Enter"], None, "");
    let d = frame(&[], None, "rewind");
    let rewind = loc() == choice;
    s.close().unwrap();
    drop(s);
    reopen_slot(&root, &sav, slot, history);
    let result = json!({"audio_device":args[1],"cold_reload":true,
        "choice_focus":cursor.select_focus,"auto":auto_count,"held_skip":skipping.skip_advances,"stop_at_choice":true,"quick":quick_ok,"normal":normal_ok,"rewind":rewind,"message":slot,"choice":choice,
 "history":history,"languages":d.language_switches,"pcm":d.pcm_blocks,"non_silent":d.non_silent_blocks,
 "save_errors":d.save_ui_errors,"rejected":d.save_ui_load_rejected,"writes":d.save_ui_saved,"restored":d.save_ui_restored});
    println!("result {result}");
    fs::write(out.join("result.json"), result.to_string()).unwrap();
    assert!(
        quick_ok
            && normal_ok
            && rewind
            && history > 0
            && d.language_switches == 6
            && d.save_ui_errors == 0
            && d.non_silent_blocks > 0
            && d.save_ui_load_rejected == 0
    );
}
