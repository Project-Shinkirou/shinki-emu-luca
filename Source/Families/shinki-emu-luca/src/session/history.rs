//! Log and rewind points. Only actual script prompts are resumable. An
//! informational log line has no continuation address of its own.
//! The slot companion is independent of the native record layout.

use super::*;
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};

const VERSION: u16 = 1;
const MAX_RAW: usize = 64 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct Window {
    frame: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    focus: Option<(u16, u16, usize)>,
    depth: usize,
    chapter: usize,
}
impl Window {
    fn capture(ui: &Interface) -> Self {
        Self {
            frame: ui.forced_frame,
            focus: ui.select.as_ref().and_then(|v| {
                let (slot, tag) = v.tag?;
                Some((slot, tag, v.menu.items.get(v.menu.focus)?.choice))
            }),
            depth: ui.reading.skip_scope_depth,
            chapter: ui.backlog.chapter,
        }
    }
    fn apply(&self, ui: &mut Interface) {
        ui.forced_frame = self.frame.filter(|&i| i < ui.message_window.frames().len());
        ui.restore_focus = self.focus;
        ui.reading.skip_scope_depth = self.depth;
        ui.backlog.chapter = self.chapter;
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Mark {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stage: Option<crate::ui::stage::StageSnapshot>,
    entry: usize,
    choice: bool,
    name: String,
    position: NativeScriptPosition,
    frames: Vec<VmScriptFrame>,
    state: crate::vm::state::StateSnapshot,
    scene: crate::scene::SceneSnapshot,
    audio: Option<Box<crate::audio::mixer::AudioSnapshot>>,
    window: Window,
}
#[derive(Serialize, Deserialize)]
struct Line {
    kind: BacklogKind,
    text: String,
    voice: u16,
    chapter: usize,
    script: u32,
    pos: usize,
    header: Option<u16>,
    end: Option<u16>,
}

#[derive(Serialize, Deserialize)]
struct Archive<M> {
    version: u16,
    lines: Vec<Line>,
    marks: M,
    window: Window,
}
pub(super) struct Restored(Archive<VecDeque<Mark>>);

fn invalid() -> LucaError {
    LucaError::Invalid("invalid rewind companion".into())
}

/// Avoid materializing the uncompressed JSON of hundreds of scenes.
struct Bounded {
    enc: ZlibEncoder<Vec<u8>>,
    remaining: usize,
}
impl Write for Bounded {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.len() > self.remaining
            || self.enc.get_ref().len() > native_save::MAX_NATIVE_FILE_BYTES
        {
            return Err(std::io::Error::other("rewind storage limit"));
        }
        let n = self.enc.write(buf)?;
        self.remaining -= n;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.enc.flush()
    }
}

impl Interface {
    pub(super) fn encode_history(&self, vm: Option<&Vm>) -> Result<Option<Vec<u8>>, LucaError> {
        let backlog = &self.backlog;
        let window = Window::capture(self);
        // The live record is re-emitted by the restored VM. Do not add
        // a second copy of it to the list on every save / load cycle.
        let replay = self.pending == PendingWait::Message
            && self.message.is_some()
            && vm.is_some_and(|v| v.at_prompt(false))
            && backlog
                .entries
                .last()
                .is_some_and(|e| e.kind == BacklogKind::Message);
        let n = backlog.entries.len().saturating_sub(usize::from(replay));
        if n == 0
            && window.frame.is_none()
            && window.focus.is_none()
            && window.depth == 0
            && window.chapter == 0
        {
            return Ok(None);
        }
        let lines = backlog.entries[..n]
            .iter()
            .map(|e| Line {
                kind: e.kind,
                text: e.text.clone(),
                voice: e.voice_id,
                chapter: e.chapter,
                script: e.script,
                pos: e.pos,
                header: e.log_header,
                end: e.log_end_code,
            })
            .collect();
        let marks: Vec<&Mark> = backlog.marks.iter().filter(|p| p.entry < n).collect();
        let archive = Archive {
            version: VERSION,
            lines,
            marks,
            window,
        };
        let mut dest = Bounded {
            enc: ZlibEncoder::new(Vec::new(), Compression::fast()),
            remaining: MAX_RAW,
        };
        serde_json::to_writer(&mut dest, &archive).map_err(|_| invalid())?;
        let bytes = dest.enc.finish()?;
        if bytes.len() > native_save::MAX_NATIVE_FILE_BYTES {
            return Err(invalid());
        }
        Ok(Some(bytes))
    }
}

impl Restored {
    pub(super) fn decode(bytes: &[u8]) -> Result<Self, LucaError> {
        if bytes.is_empty() || bytes.len() > native_save::MAX_NATIVE_FILE_BYTES {
            return Err(invalid());
        }
        let mut source = ZlibDecoder::new(bytes);
        let mut raw = Vec::new();
        source
            .by_ref()
            .take(MAX_RAW as u64 + 1)
            .read_to_end(&mut raw)?;
        if raw.len() > MAX_RAW || source.total_in() != bytes.len() as u64 {
            return Err(invalid());
        }
        let a: Archive<VecDeque<Mark>> = serde_json::from_slice(&raw).map_err(|_| invalid())?;
        if a.version != VERSION
            || a.lines.len() > MAX_BACKLOG_ENTRIES
            || a.marks.len() > a.lines.len()
            || a.lines.iter().any(|e| e.text.len() > MAX_LINE_BYTES)
        {
            return Err(invalid());
        }
        let mut prev = None;
        for mark in &a.marks {
            let line = a.lines.get(mark.entry).ok_or_else(invalid)?;
            let kind = if mark.choice {
                BacklogKind::Choice
            } else {
                BacklogKind::Message
            };
            if prev.is_some_and(|p| p >= mark.entry)
                || line.kind != kind
                || line.pos != mark.position.script_offset as usize
                || mark.position.script_slot == 0
                || mark.name.is_empty()
                || mark.frames.len() > native_save::NATIVE_BODY_FRAME_SLOTS
            {
                return Err(invalid());
            }
            prev = Some(mark.entry);
        }
        Ok(Self(a))
    }

    pub(super) fn apply(self, ui: &mut Interface, resources: Option<&Mutex<ResourceIndex>>) {
        let a = self.0;
        let index = resources.map(|r| r.lock().unwrap_or_else(|e| e.into_inner()));
        for line in a.lines {
            if line.text.contains("$S")
                && let (Some(font), Some(index)) = (ui.font.as_mut(), index.as_deref())
            {
                font.prepare_inline(&line.text, index, &ui.config.language);
            }
            let document = layout::parse(&line.text);
            ui.backlog.chapter = line.chapter;
            if let Some(i) = ui.append_backlog(
                line.kind,
                document.speaker.clone(),
                line.text,
                &document,
                line.voice,
                line.script,
                line.pos,
                line.header,
            ) {
                ui.backlog.entries[i].log_end_code = line.end;
            }
        }
        ui.backlog.marks = a.marks;
        a.window.apply(ui);
    }
}

impl BacklogRuntime {
    pub(super) fn evict_mark(&mut self) {
        while self.marks.front().is_some_and(|p| p.entry == 0) {
            self.marks.pop_front();
        }
        for p in &mut self.marks {
            p.entry -= 1;
        }
    }
    fn truncate_from(&mut self, index: usize) {
        self.entries.truncate(index);
        self.marks.retain(|m| m.entry < index);
        self.pending_log = None;
        self.open = false;
        self.opened_at = None;
        self.drag = None;
        self.focus = None;
        self.scroll = 0;
    }
}

impl Pump {
    pub(super) fn remember_prompt(&mut self) {
        let Some(vm) = self.vm.as_ref() else {
            return;
        };
        let choice = match self.interface.pending {
            PendingWait::Message if self.interface.message.is_some() => false,
            PendingWait::Select => true,
            _ => return,
        };
        if !vm.at_prompt(choice) {
            return;
        }
        let (Some(position), Some(name)) = (vm.script_position(), vm.script_name()) else {
            return;
        };
        if position.script_slot == 0 {
            return;
        }
        let backlog = &self.interface.backlog;
        let entry = if choice {
            backlog.entries.len()
        } else {
            let Some(index) = backlog.entries.len().checked_sub(1) else {
                return;
            };
            let line = &backlog.entries[index];
            if line.kind != BacklogKind::Message || line.pos != position.script_offset as usize {
                return;
            }
            index
        };
        let frames = vm.return_stack();
        if frames.len() > native_save::NATIVE_BODY_FRAME_SLOTS {
            return;
        }
        let mut scene = vm.scene().clone();
        self.presentation.prepare_save(&mut scene);
        let mark = Mark {
            stage: self.stage_snapshot(self.clock.now_micros()),
            entry,
            choice,
            name,
            position,
            frames,
            state: vm.state().snapshot(),
            scene: scene.snapshot(),
            audio: self.audio.snapshot().map(Box::new),
            window: Window::capture(&self.interface),
        };
        let marks = &mut self.interface.backlog.marks;
        if marks.back().is_some_and(|p| p.entry == entry) {
            marks.pop_back();
        }
        marks.push_back(mark);
        self.pending_mark_audio = true;
    }

    // Wait for the first PCM block that applied any commands preceding this
    // prompt. Never move the rewind point forward while a reader is idle.
    pub(super) fn sync_prompt_audio(&mut self) {
        if self.pending_mark_audio && self.audio.playback().is_some() {
            self.pending_mark_audio = false;
            if let Some(mark) = self.interface.backlog.marks.back_mut() {
                mark.audio = self.audio.snapshot().map(Box::new);
            }
        }
    }

    fn resume_mark(&mut self, mark: Mark) -> Result<(), LucaError> {
        let Mark {
            stage: stamp,
            entry,
            choice,
            name,
            position,
            frames,
            state,
            scene,
            audio,
            window,
        } = mark;
        if !self.script_position_valid(&name, Some(position))
            || frames.iter().any(|f| {
                f.slot == 0
                    || !self.script_position_valid(
                        &f.name,
                        Some(NativeScriptPosition {
                            script_slot: f.slot,
                            script_offset: f.return_offset,
                        }),
                    )
            })
        {
            return Err(invalid());
        }
        let resources = self.resources.as_ref().ok_or_else(invalid)?;
        let mut vm = self.new_vm(resources)?;
        vm.restore_snapshot(
            State::from_snapshot(state),
            Scene::from_snapshot(scene),
            Some(&name),
            Some(position),
        )?;
        if !vm.at_prompt(choice) {
            return Err(invalid());
        }
        vm.restore_return_stack(&frames)?;
        let stage = self.prepare_stage(&vm, stamp.as_ref())?;
        let restored = if let Some(snapshot) = audio.as_ref() {
            let index = resources.lock().unwrap_or_else(|e| e.into_inner());
            Some(Box::new(snapshot.load(&index)?))
        } else {
            None
        };
        if self.audio.is_started() || restored.is_some() {
            self.ensure_audio_config();
            self.audio.send(AudioCommand::Restore(restored))?;
        }
        // Commit only after validation. Shared progress and read history
        // survive the jump, all later local choices and prompts are dropped.
        self.collect_progress();
        let seen = std::mem::take(&mut self.interface.reading.seen);
        let mut backlog = std::mem::take(&mut self.interface.backlog);
        backlog.truncate_from(entry);
        self.se_slots = audio
            .as_ref()
            .map_or([None; AUDIO_SE_OBJECT_SLOTS], |s| s.channel_words());
        vm.scene_mut().resume_at(self.clock.now_micros());
        self.scene = vm.scene().clone();
        self.activate_vm(vm);
        self.install_stage(stage, stamp.as_ref());
        self.interface.reading.seen.extend(
            seen.into_iter()
                .filter(|k| matches!(k, ReadKey::Package(..))),
        );
        self.interface.backlog = backlog;
        window.apply(&mut self.interface);
        Ok(())
    }

    pub(super) fn rewind(&mut self, entry: Option<usize>, choice: bool) -> bool {
        let log = &self.interface.backlog;
        let before = log
            .entries
            .len()
            .saturating_sub(usize::from(self.interface.pending == PendingWait::Message));
        let target = log
            .marks
            .iter()
            .rev()
            .find(|p| match entry {
                Some(i) => p.entry == i,
                None => p.entry < before && (!choice || p.choice),
            })
            .cloned();
        let Some(mark) = target else {
            return false;
        };
        let ok = self.resume_mark(mark).is_ok();
        if let Some(trace) = &self.trace {
            trace.emit(
                "history_resume",
                None,
                None,
                json!({"choice":choice,"ok":ok}),
            );
        }
        ok
    }
}

/// Rewind runs at most once per published frame. A controller shoulder
/// and its keyboard equivalent retain independent release edges.
#[derive(Default)]
pub(super) struct Rewind {
    mask: u8,
    due: u64,
}
impl Rewind {
    fn source(i: &QueuedInput) -> u8 {
        match (i.physical_key.as_str(), i.button) {
            ("KeyZ", 10) => 1,
            ("KeyZ", _) => 2,
            ("KeyS", _) => 4,
            ("RewindToggle", _) => 8,
            _ => 0,
        }
    }
    pub(super) fn release(&mut self, input: &QueuedInput) {
        self.mask &= !Self::source(input);
    }
}

impl Pump {
    pub(super) fn repeat_rewind(&mut self, now: u64) {
        if self.rewind.mask == 0 {
            return;
        }
        if self.active_overlay().is_some()
            || self.interface.backlog.open
            || self.interface.pending == PendingWait::Select
            || self.scenario_map.is_some()
            || self.panel_task.is_some()
            || self.prologue_dialog.is_some()
        {
            self.rewind = Rewind::default();
            return;
        }
        if self.interface.pending == PendingWait::Message && now >= self.rewind.due {
            if !self.rewind(None, false) {
                self.rewind = Rewind::default();
            }
            self.rewind.due = now.saturating_add(self.config.fast_delay(false));
        }
    }

    pub(super) fn history_input(&mut self, i: &QueuedInput, now: u64) -> bool {
        if i.repeat || (!i.pressed && i.kind != abi::INPUT_WHEEL) {
            return false;
        }
        let key = if i.kind == abi::INPUT_KEY {
            i.physical_key.as_str()
        } else {
            ""
        };
        if self.interface.backlog.open {
            if matches!(key, "Enter" | "NumpadEnter" | "BacklogResume") {
                let index = if key == "BacklogResume" {
                    self.interface
                        .base_pointer(i)
                        .and_then(|(x, y)| self.interface.backlog_layout().hit_entry(x, y))
                } else {
                    self.interface.backlog.focus
                };
                if let Some(index) = index
                    && self
                        .interface
                        .backlog
                        .marks
                        .iter()
                        .any(|p| p.entry == index)
                {
                    self.ask(question::Action::Resume(index), now);
                }
                return true;
            }
            return false;
        }
        if self.panel_task.is_some()
            || self.scenario_map.is_some()
            || self.prologue_dialog.is_some()
            || self.interface.reading.hidden_at.is_some()
            || !matches!(
                self.interface.pending,
                PendingWait::Message | PendingWait::Select
            )
        {
            return false;
        }
        if self.rewind.mask != 0 && matches!(i.kind, abi::INPUT_POINTER_BUTTON | abi::INPUT_KEY) {
            let held = Rewind::source(i);
            if held == 0 || held == 8 {
                self.rewind = Rewind::default();
                return true;
            }
        }
        let opt = &self.config.options;
        let side = if i.kind == abi::INPUT_POINTER_BUTTON
            && opt.mouse_return_button == "jump_switch_pages"
        {
            i.button
        } else {
            0
        };
        if key == "KeyQ" || side == 4 {
            if self
                .interface
                .backlog
                .marks
                .iter()
                .any(|m| m.choice && m.entry < self.interface.backlog.entries.len())
            {
                self.ask(question::Action::PreviousChoice, now);
            }
            return true;
        }
        if self.interface.pending == PendingWait::Select {
            return false;
        }
        if key == "KeyE" || side == 5 {
            self.ask(question::Action::NextChoice, now);
            return true;
        }
        if key == "ArrowLeft"
            || (i.kind == abi::INPUT_WHEEL && i.y > 0. && opt.mouse_wheel_up == "rewind_once")
        {
            self.rewind(None, false);
            return true;
        }
        if key == "RewindToggle"
            || key == "KeyZ" && (i.button == 10 || opt.keyboard_rewind == "z_key")
            || key == "KeyS" && opt.keyboard_rewind == "s_key"
        {
            self.rewind.mask |= Rewind::source(i);
            self.rewind.due = now.saturating_add(self.config.fast_delay(false));
            if !self.rewind(None, false) {
                self.rewind = Rewind::default();
            }
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(entry: usize) -> Mark {
        let mut state = State::new();
        state.set_int(5, entry as i32);
        Mark {
            stage: None,
            entry,
            choice: false,
            name: "demo".to_owned(),
            position: NativeScriptPosition {
                script_slot: 2,
                script_offset: entry as u32,
            },
            frames: Vec::new(),
            state: state.snapshot(),
            scene: Scene::new().snapshot(),
            window: Window::default(),
            audio: None,
        }
    }
    fn add_line(ui: &mut Interface, id: usize) {
        let i = ui
            .push_backlog_entry(
                BacklogKind::Message,
                None,
                format!("page {id}"),
                Layout::default(),
                1,
                4,
                id,
                None,
            )
            .unwrap();
        let mut p = mark(id);
        p.entry = i;
        ui.backlog.marks.push_back(p);
    }
    #[test]
    fn wraparound_and_rewind_preserve_prompt_correspondence() {
        let session = Session::with_audio_device(7, AudioDevice::Null);
        let mut pump = session.lock_pump();
        let ui = &mut pump.interface;
        for i in 0..MAX_BACKLOG_ENTRIES + 3 {
            add_line(ui, i);
        }
        assert_eq!(ui.backlog.entries.len(), MAX_BACKLOG_ENTRIES);
        assert_eq!(ui.backlog.marks.front().unwrap().position.script_offset, 3);
        ui.backlog.truncate_from(5);
        assert_eq!(ui.backlog.marks.len(), 5);
        assert!(
            ui.backlog
                .marks
                .iter()
                .enumerate()
                .all(|(i, m)| m.entry == i
                    && m.position.script_offset as usize == ui.backlog.entries[i].pos)
        );
    }
    #[test]
    fn companions_roundtrip_without_game_files_and_reject_unpaired_offsets() {
        let session = Session::with_audio_device(7, AudioDevice::Null);
        let mut pump = session.lock_pump();
        let ui = &mut pump.interface;
        assert!(ui.encode_history(None).unwrap().is_none());
        add_line(ui, 0);
        add_line(ui, 1);
        ui.backlog.chapter = 3;
        ui.reading.skip_scope_depth = 2;
        let bytes = ui.encode_history(None).unwrap().unwrap();
        ui.reset();
        Restored::decode(&bytes).unwrap().apply(ui, None);
        assert_eq!(ui.backlog.entries[1].text, "page 1");
        assert_eq!(ui.backlog.marks[1].state.ints[&5], 1);
        assert_eq!(ui.backlog.chapter, 3);
        assert_eq!(ui.reading.skip_scope_depth, 2);
        ui.backlog.marks[1].position.script_offset = 9;
        let wrong = ui.encode_history(None).unwrap().unwrap();
        assert!(Restored::decode(&wrong).is_err());
        let mut extra = bytes.clone();
        extra.push(0);
        assert!(Restored::decode(&extra).is_err());
        assert!(Restored::decode(&bytes[..bytes.len() / 2]).is_err());
    }
    #[test]
    fn legacy_sidecar_still_loads_without_audio_history_or_curve_tables() {
        let legacy = json!({"state":State::new().snapshot(),"scene":Scene::new().snapshot()});
        let state: SlotCoreState = serde_json::from_value(legacy).unwrap();
        assert!(state.audio.is_none() && state.history_hash.is_none());
        assert!(state.state.spline_tables.is_empty() && state.state.shakelist_tables.is_empty());
        let mut updated = state.state;
        updated.spline_tables.insert(-1, vec![1, 3, 5]);
        updated.shakelist_tables.insert(2, vec![1, 2, 3, 4]);
        assert_eq!(State::from_snapshot(updated.clone()).snapshot(), updated);
    }
}
