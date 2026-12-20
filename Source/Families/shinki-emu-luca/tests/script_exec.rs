//! Script-level execution scenario assembled from synthetic fixtures.
//!
//! One combined script executes one record of each of the twenty most frequent
//! opcodes in `tasks/LUCA-SPEC.md` §4.2, plus a cross-script call and the
//! branches needed to skip trap records. Waits are driven through the injected
//! host clock, so the test never reads wall time.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use shinki_emu_luca::LucaError;
use shinki_emu_luca::fixtures::{Instr, script as encode_script};
use shinki_emu_luca::script;
use shinki_emu_luca::vm::audio::{AudioCommand, Bgm, Se};
use shinki_emu_luca::vm::exec::{Clock, StepOutcome, Vm, WAIT_TICKS_PER_SECOND};
use shinki_emu_luca::vm::flag::ControlEvent;
use shinki_emu_luca::vm::message::{CloseWindow, EventKind};

const EQU: u8 = 0;
const EQUN: u8 = 1;
const GOTO: u8 = 15;
const IFN: u8 = 19;
const FARCALL: u8 = 22;
const FARRETURN: u8 = 23;
const END: u8 = 25;
const MESSAGE: u8 = 36;
const CLOSE_WINDOW: u8 = 41;
const INIT: u8 = 53;
const IMAGELOAD: u8 = 55;
const IMAGEUPDATE: u8 = 56;
const MOVE: u8 = 58;
const FADE: u8 = 62;
const SCALE: u8 = 63;
const WAIT: u8 = 72;
const DRAW: u8 = 74;
const CUSTOMMOVE: u8 = 92;
const BGM: u8 = 107;
const SE: u8 = 113;
const SETCGFLAG: u8 = 120;
const TASK: u8 = 124;

/// Opcodes from the §4.2 table in the order they are listed.
const TOP_TWENTY: [u8; 20] = [
    MESSAGE, DRAW, IMAGEUPDATE, IMAGELOAD, WAIT, EQU, SETCGFLAG, INIT, CLOSE_WINDOW, MOVE,
    FADE, BGM, SE, IFN, GOTO, EQUN, TASK, CUSTOMMOVE, SCALE, FARCALL,
];

fn words(values: &[u16]) -> Vec<u8> {
    values.iter().flat_map(|value| value.to_le_bytes()).collect()
}

/// Fixed words per flag, mirroring §4.7.1.
fn fixed_words(flag: u8) -> usize {
    match flag {
        0 => 0,
        1 => 1,
        2 | 3 => 2,
        other => panic!("fixture flag {other} is outside the recorded range"),
    }
}

fn with_fixed(flag: u8, body: &[u8]) -> Vec<u8> {
    let mut params = vec![0u8; fixed_words(flag) * 2];
    params.extend_from_slice(body);
    params
}

fn expr_field(text: &str) -> Vec<u8> {
    let length = i16::try_from(text.len()).expect("fixture expression is short");
    let mut out = (-length).to_le_bytes().to_vec();
    out.extend_from_slice(text.as_bytes());
    out.push(0);
    out
}

fn equn(id: u16, value: u16) -> Instr {
    Instr::new(EQUN, 0, words(&[id, value]))
}

fn equ_constant(id: u16, value: u16) -> Instr {
    // `0x7FFE` marks a constant operand (§4.7.3).
    Instr::new(EQU, 0, words(&[id, 0x7ffe, value]))
}

fn marker(opcode: u8, flag: u8) -> Instr {
    Instr::new(opcode, flag, with_fixed(flag, &[]))
}

fn goto(flag: u8, target: u32) -> Instr {
    Instr::new(GOTO, flag, with_fixed(flag, &target.to_le_bytes()))
}

fn conditional(opcode: u8, flag: u8, expression: &str, target: u32) -> Instr {
    let mut body = expr_field(expression);
    body.extend_from_slice(&target.to_le_bytes());
    Instr::new(opcode, flag, with_fixed(flag, &body))
}

fn farcall(flag: u8, tag: u16, name: &str, target: u32) -> Instr {
    let mut body = words(&[tag]);
    body.extend_from_slice(&expr_field(name));
    body.extend_from_slice(&target.to_le_bytes());
    Instr::new(FARCALL, flag, with_fixed(flag, &body))
}

fn wait(flag: u8, body: &[u8]) -> Instr {
    Instr::new(WAIT, flag, with_fixed(flag, body))
}

fn message(voice_id: u16, texts: [&str; 3]) -> Instr {
    let mut body = voice_id.to_le_bytes().to_vec();
    let units: Vec<u16> = texts[0].encode_utf16().collect();
    body.extend_from_slice(&u16::try_from(units.len()).expect("short text").to_le_bytes());
    for unit in &units {
        body.extend_from_slice(&unit.to_le_bytes());
    }
    if !units.is_empty() {
        body.extend_from_slice(&[0, 0]);
    }
    if texts[1].is_empty() {
        body.extend_from_slice(&0u16.to_le_bytes());
    } else {
        let length = i16::try_from(texts[1].len()).expect("short text");
        body.extend_from_slice(&(-length).to_le_bytes());
        body.extend_from_slice(texts[1].as_bytes());
        body.push(0);
    }
    let units: Vec<u16> = texts[2].encode_utf16().collect();
    body.extend_from_slice(&u16::try_from(units.len()).expect("short text").to_le_bytes());
    for unit in &units {
        body.extend_from_slice(&unit.to_le_bytes());
    }
    if !units.is_empty() {
        body.extend_from_slice(&[0, 0]);
    }
    body.push(0x0b);
    Instr::new(MESSAGE, 3, with_fixed(3, &body))
}

fn bgm_body() -> Vec<u8> {
    let mut body = 100001u32.to_le_bytes().to_vec();
    body.extend_from_slice(&60u16.to_le_bytes());
    body.push(1);
    body
}

fn scene_body(id: u16, image: u16, tag: u16, x: f32, y: f32, tail: u16) -> Vec<u8> {
    let mut body = words(&[id, image, tag]);
    body.extend_from_slice(&x.to_le_bytes());
    body.extend_from_slice(&y.to_le_bytes());
    body.extend_from_slice(&tail.to_le_bytes());
    body
}

fn se_body() -> Vec<u8> {
    let mut body = vec![0u8];
    body.extend_from_slice(&200196u32.to_le_bytes());
    body
}

fn move_body(handle: u16, flags: u16, duration: u16, x: f32, y: f32) -> Vec<u8> {
    let mut body = handle.to_le_bytes().to_vec();
    body.push(0);
    body.extend_from_slice(&flags.to_le_bytes());
    body.extend_from_slice(&duration.to_le_bytes());
    body.extend_from_slice(&x.to_le_bytes());
    body.extend_from_slice(&y.to_le_bytes());
    body
}

fn fade_body(handle: u16, alpha: u8, duration: u16) -> Vec<u8> {
    let mut body = handle.to_le_bytes().to_vec();
    body.push(alpha);
    body.extend_from_slice(&duration.to_le_bytes());
    body
}

fn scale_body(handle: u16, duration: u16, sx: f32, sy: f32) -> Vec<u8> {
    let mut body = handle.to_le_bytes().to_vec();
    body.extend_from_slice(&duration.to_le_bytes());
    body.extend_from_slice(&sx.to_le_bytes());
    body.extend_from_slice(&sy.to_le_bytes());
    body.extend_from_slice(&256u16.to_le_bytes());
    body.extend_from_slice(&960u16.to_le_bytes());
    body.extend_from_slice(&540u16.to_le_bytes());
    body
}

/// Byte offset of every fixture record, matching `Instr::encode`.
fn layout(instrs: &[Instr]) -> Vec<usize> {
    let mut offsets = Vec::with_capacity(instrs.len());
    let mut pos = 0usize;
    for instr in instrs {
        offsets.push(pos);
        let len = 4 + instr.params.len();
        pos += (len + 1) & !1;
    }
    offsets
}

fn trace_pairs(vm: &Vm) -> Vec<(u32, usize)> {
    vm.trace()
        .iter()
        .map(|step| (step.script, step.pos))
        .collect()
}

struct FakeClock {
    now: Arc<AtomicU64>,
}

impl Clock for FakeClock {
    fn now_micros(&self) -> u64 {
        self.now.load(Ordering::Relaxed)
    }
}

/// The scenario executes every one of the Top 20 instructions, branches,
/// yields, waits and returns across the fixture script, and must reach `END`
/// with the expected trace, events, variables and unimplemented counts.
#[test]
fn fixture_scenario_reaches_expected_end() {
    let callee_skeleton = vec![
        equn(6004, 42),
        conditional(IFN, 0, "(#6004==0)", 0),
        equn(6006, 99),
        marker(FARRETURN, 0),
    ];
    let callee_offsets = layout(&callee_skeleton);
    let callee_instrs = vec![
        equn(6004, 42),
        conditional(
            IFN,
            0,
            "(#6004==0)",
            u32::try_from(callee_offsets[3]).expect("short fixture"),
        ),
        equn(6006, 99),
        marker(FARRETURN, 0),
    ];
    let callee_bytes = encode_script(&callee_instrs);

    let main_skeleton = vec![
        Instr::new(INIT, 0, vec![1, 0]),
        equn(6001, 1),
        equ_constant(6002, 10),
        Instr::new(SETCGFLAG, 0, 42u16.to_le_bytes().to_vec()),
        message(555, ["あいう", "abc", "甲乙"]),
        Instr::new(BGM, 0, bgm_body()),
        Instr::new(SE, 0, se_body()),
        Instr::new(CLOSE_WINDOW, 0, Vec::new()),
        Instr::new(
            IMAGELOAD,
            1,
            with_fixed(1, &scene_body(1, 12368, 0, 960.0, 270.0, 101)),
        ),
        Instr::new(IMAGEUPDATE, 0, words(&[1, 12377])),
        Instr::new(DRAW, 0, vec![1, 2]),
        Instr::new(MOVE, 0, move_body(1, 3, 60, 100.0, 200.0)),
        Instr::new(FADE, 0, fade_body(1, 128, 60)),
        Instr::new(SCALE, 0, scale_body(1, 60, 1.5, 1.5)),
        Instr::new(CUSTOMMOVE, 0, words(&[1, 2])),
        wait(0, &60u16.to_le_bytes()),
        conditional(IFN, 0, "(#6001==1)", 0),
        goto(0, 0),
        equn(6003, 99),
        equn(6003, 98),
        Instr::new(TASK, 0, words(&[43, 1])),
        farcall(1, 4, "callee", 0),
        wait(0, &0u16.to_le_bytes()),
        marker(END, 0),
    ];
    let offsets = layout(&main_skeleton);
    let at = |index: usize| u32::try_from(offsets[index]).expect("short fixture");
    let mut main_instrs = main_skeleton;
    // `(#6001==1)` is true, so `IFN` must fall through; pointing its target at
    // a trap record catches a reversed branch condition. `GOTO` must skip both
    // traps, and `FARCALL` enters the callee at its first record.
    main_instrs[16] = conditional(IFN, 0, "(#6001==1)", at(18));
    main_instrs[17] = goto(0, at(20));
    main_instrs[21] = farcall(
        1,
        4,
        "callee",
        u32::try_from(callee_offsets[0]).expect("short fixture"),
    );

    let main = script::decode(&encode_script(&main_instrs)).expect("fixture script decodes");

    let now = Arc::new(AtomicU64::new(0));
    let mut vm = Vm::with_seed(2);
    vm.set_clock(FakeClock {
        now: Arc::clone(&now),
    });
    let callee_for_loader = callee_bytes.clone();
    vm.set_loader(move |name| match name {
        "callee" => Ok(callee_for_loader.clone()),
        _ => Err(LucaError::NotFound),
    });
    vm.begin("main", main);

    let deadline = u64::from(60u16) * 1_000_000 / WAIT_TICKS_PER_SECOND;
    let waiting = StepOutcome::Waiting {
        until_micros: deadline,
    };

    // Records 0..=15 run until the first timed wait.
    assert_eq!(vm.step(64).expect("top of script runs"), waiting);
    let mut expected_trace: Vec<(u32, usize)> = offsets[..=15].iter().map(|&pos| (0, pos)).collect();
    assert_eq!(trace_pairs(&vm), expected_trace);
    assert_eq!(vm.state().int(6001), 1);
    assert_eq!(vm.state().int(6002), 10);
    assert!(vm.state().cg_flag(42));

    let kinds: Vec<&EventKind> = vm.events().iter().map(|event| &event.kind).collect();
    assert_eq!(kinds.len(), 5);
    assert_eq!(
        kinds[0],
        &EventKind::Control(ControlEvent::Init {
            first: 1,
            second: 0
        })
    );
    match kinds[1] {
        EventKind::Message(message) => {
            assert_eq!(message.voice_id, 555);
            assert_eq!(
                message.texts,
                ["あいう".to_string(), "abc".to_string(), "甲乙".to_string()]
            );
            assert_eq!(message.trailer, [0x0b]);
        }
        other => panic!("expected a message event, got {other:?}"),
    }
    assert_eq!(
        kinds[2],
        &EventKind::Audio(AudioCommand::Bgm(Bgm {
            id: Some(100001),
            duration: Some(60),
            flag: Some(1),
            tail: Vec::new(),
        }))
    );
    assert_eq!(
        kinds[3],
        &EventKind::Audio(AudioCommand::Se(Se {
            channel: Some(0),
            id: Some(200196),
            tail: Vec::new(),
        }))
    );
    assert_eq!(
        kinds[4],
        &EventKind::CloseWindow(CloseWindow {
            value: None,
            flag: None,
        })
    );

    let unimplemented = vm.unimplemented();
    assert_eq!(unimplemented.len(), 1);
    assert_eq!(unimplemented.get(&DRAW), Some(&1));
    assert_eq!(vm.unrecorded(), 0);

    let layer = vm
        .scene()
        .layer(shinki_emu_luca::scene::LayerId::from_bytes(1, 0))
        .expect("scene layer from IMAGELOAD");
    assert_eq!(layer.image, Some(12377));
    assert_eq!(layer.image_tail, Some(101));
    assert_eq!(layer.position, [960.0, 270.0]);

    // The script only moves when the injected clock reaches the deadline.
    let traced_before = vm.trace().len();
    for _ in 0..3 {
        assert_eq!(vm.step(64).expect("frozen clock keeps waiting"), waiting);
    }
    now.store(deadline - 1, Ordering::Relaxed);
    assert_eq!(vm.step(64).expect("one microsecond short"), waiting);
    assert_eq!(vm.trace().len(), traced_before);

    // At the deadline execution resumes, falls through `IFN`, takes `GOTO`
    // over both traps and yields at `TASK`.
    now.store(deadline, Ordering::Relaxed);
    assert_eq!(
        vm.step(64).expect("wait resumes"),
        StepOutcome::Task { id: 43 }
    );
    expected_trace.extend([(0, offsets[16]), (0, offsets[17]), (0, offsets[20])]);
    assert_eq!(trace_pairs(&vm), expected_trace);
    assert_eq!(vm.state().int(6003), 0);

    // `FARCALL` enters the callee, its `IFN` jumps over the trap to
    // `FARRETURN`, and the zero wait yields at the current clock value.
    assert_eq!(
        vm.step(64).expect("callee runs and zero wait yields"),
        waiting
    );
    expected_trace.extend([
        (0, offsets[21]),
        (1, callee_offsets[0]),
        (1, callee_offsets[1]),
        (1, callee_offsets[3]),
        (0, offsets[22]),
    ]);
    assert_eq!(trace_pairs(&vm), expected_trace);
    assert_eq!(vm.state().int(6004), 42);
    assert_eq!(vm.state().int(6006), 0);

    // A wait with a zero operand resumes at the same clock value.
    assert_eq!(vm.step(64).expect("zero wait resumes"), StepOutcome::Ended);
    expected_trace.push((0, offsets[23]));
    assert_eq!(trace_pairs(&vm), expected_trace);

    let executed: BTreeSet<u8> = vm.trace().iter().map(|step| step.opcode).collect();
    for opcode in TOP_TWENTY {
        assert!(
            executed.contains(&opcode),
            "top-20 opcode {opcode} was not executed"
        );
    }
    assert_eq!(vm.unimplemented().len(), 1);
    assert_eq!(vm.unrecorded(), 0);
}

/// `FFSTOP` jumps every running tween to its final value without waiting for
/// the host clock to reach the tween's end.
#[test]
fn ffstop_completes_tweens() {
    const END: u8 = 25;
    const FFSTOP: u8 = 52;

    let instrs = vec![
        Instr::new(IMAGELOAD, 0, words(&[1, 184])),
        Instr::new(MOVE, 0, move_body(1, 3, 6000, 640.0, 360.0)),
        Instr::new(SCALE, 0, scale_body(1, 1200, 2.0, 3.0)),
        Instr::new(FFSTOP, 0, vec![1]),
        marker(END, 0),
    ];
    let script = script::decode(&encode_script(&instrs)).expect("fixture script decodes");

    let now = Arc::new(AtomicU64::new(0));
    let mut vm = Vm::with_seed(1);
    vm.set_clock(FakeClock {
        now: Arc::clone(&now),
    });
    vm.begin("main", script);

    let outcome = vm.step(64).expect("script runs to FFSTOP");
    assert_eq!(outcome, StepOutcome::FastForwardStop { value: 1 });

    let id = shinki_emu_luca::scene::LayerId::from_bytes(1, 0);
    let layer = vm.scene().layer(id).expect("layer exists");
    assert_eq!(layer.position, [640.0, 360.0]);
    assert_eq!(layer.scale, [2.0, 3.0]);
    assert_eq!(vm.scene().active_tweens(), 0);
    assert_eq!(vm.unrecorded(), 0);
}
