//! ABI input is copied at dispatch and translated only on the frame thread.
//! A cancelled contact never becomes a button activation.

use super::*;

pub(super) const GAMEPAD_EVENT: u32 = 0x1_0001;

// CoreKit's tap and swipe defaults, applied in design coordinates because
// CONTACT events only carry framebuffer pixels. These aren't native timings.
const TAP_SLOP: f64 = 12.;
const SWIPE_DELTA: f64 = 36.;
const TAP_US: u64 = 500_000;

pub(super) enum Event {
    Legacy(QueuedInput),
    Routed(abi::RoutedInput),
}

#[derive(Clone, Copy)]
struct Contact {
    id: u64,
    source: u32,
    start: (f64, f64),
    since: u64,
    moved: bool,
    drag: bool,
    text: bool,
    backlog: bool,
    overlay: bool,
}

#[derive(Default)]
pub(super) struct Devices {
    contact: Option<Contact>,
    window: Option<QueuedWindow>,
    pad: [i8; 20],
}

impl Session {
    pub(crate) fn routed_input(&self, e: abi::RoutedInput) -> Result<bool, NativeFailure> {
        if self.is_cancelled() {
            return Err(cancelled());
        }
        if e.reserved != 0 || e.source > abi::SOURCE_MOUSE || !e.x.is_finite() || !e.y.is_finite() {
            return Err(request("invalid routed input fields"));
        }
        match e.kind {
            abi::INPUT_BACK if e.code == 0 => {}
            abi::INPUT_CONTACT if (abi::CONTACT_DOWN..=abi::CONTACT_CANCEL).contains(&e.code) => {}
            _ => return Err(request("invalid routed input kind or code")),
        }
        self.check_identity(e.displayed)?;
        let mut pump = self.lock_pump();
        let back = e.kind == abi::INPUT_BACK;
        if back && !pump.can_handle_back() {
            return Ok(false);
        }
        if pump.inputs.len() >= INPUT_QUEUE_CAPACITY {
            return Err(NativeFailure::new(
                abi::CAPACITY,
                "LUCA_INPUT_QUEUE",
                "input queue is full",
            ));
        }
        pump.inputs.push_back(Event::Routed(e));
        Ok(back)
    }
}

impl Pump {
    pub(super) fn records_input(&mut self, input: &QueuedInput) {
        let Some(model) = self
            .engine
            .as_ref()
            .and_then(EngineProfile::behavior)
            .and_then(|p| p.records.as_ref())
        else {
            self.records.close();
            return;
        };
        if !input_active(input) {
            return;
        }
        let page = model.rows as i32;
        let delta = match input.kind {
            abi::INPUT_WHEEL if input.y != 0. => {
                if input.y > 0. {
                    -1
                } else {
                    1
                }
            }
            abi::INPUT_KEY if input.pressed => match input.physical_key.as_str() {
                "Escape" | "KeyX" | "Backspace" => {
                    self.records.close();
                    return;
                }
                "ArrowUp" => -1,
                "ArrowDown" => 1,
                "PageUp" | "ArrowLeft" => -page,
                "PageDown" | "ArrowRight" | "Enter" | "Space" => page,
                "Home" => i32::MIN,
                "End" => i32::MAX,
                _ => return,
            },
            abi::INPUT_POINTER_BUTTON if input.pressed && input.button == abi::BUTTON_SECONDARY => {
                self.records.close();
                return;
            }
            _ if is_primary_click(input) => {
                let Some((x, y)) = pointer_to_base(&self.config, input) else {
                    return;
                };
                if y >= f64::from(self.config.screen.base_height) * 0.90 {
                    self.records.close();
                    return;
                }
                if x < f64::from(self.config.screen.base_width) / 2. {
                    -page
                } else {
                    page
                }
            }
            _ => return,
        };
        self.records.navigate(model, delta);
    }

    fn can_handle_back(&self) -> bool {
        if self.finished || self.paused {
            return false;
        }
        if self.active_overlay().is_some() || self.interface.backlog.open {
            return true;
        }
        if self.frontend.is_some() {
            return false;
        }
        self.vm.as_ref().is_some_and(|vm| vm.movie_wait())
            || self.stage.blocking()
            || self.panel_task.is_some()
            || (self.vm.is_some() && !self.system_menu_plan.items.is_empty())
    }

    fn contact_event(&mut self, e: abi::RoutedInput, out: &mut Vec<QueuedInput>) {
        let (width, height) = self.config.screen.frame_size();
        let window = self.devices.window.unwrap_or(QueuedWindow {
            drawable_width: width,
            drawable_height: height,
            focused: true,
            suspended: false,
        });
        if !window.focused || window.suspended {
            return;
        }
        let mut event = QueuedInput {
            kind: abi::INPUT_POINTER_MOVE,
            pressed: false,
            repeat: false,
            button: 0,
            physical_key: String::new(),
            logical_key: String::new(),
            x: e.x,
            y: e.y,
            displayed: e.displayed,
            window,
        };
        if e.kind == abi::INPUT_BACK {
            out.push(key_event(event, "Escape", true));
            return;
        }
        let point = self.config.screen.pointer_to_base(e.x, e.y);
        if e.code == abi::CONTACT_DOWN {
            let Some((x, y)) = point else {
                return;
            };
            if self.devices.contact.is_some() {
                return;
            }
            let overlay = self.active_overlay().is_some();
            let backlog = self.interface.backlog.open && !overlay;
            let drag = backlog && self.interface.backlog_layout().hit_track(x, y);
            let text = !overlay
                && !backlog
                && self.frontend.is_none()
                && self.interface.pending == PendingWait::Message
                && self.interface.window_visible
                && self.interface.message.as_ref().is_some_and(|v| {
                    let r = v.window.visible_rect;
                    x >= f64::from(r.x)
                        && x < f64::from(r.right())
                        && y >= f64::from(r.y)
                        && y < f64::from(r.bottom())
                });
            self.devices.contact = Some(Contact {
                id: e.id,
                source: e.source,
                start: (x, y),
                since: e.timestamp_us,
                moved: false,
                drag,
                text,
                backlog,
                overlay,
            });
            if drag {
                event.kind = abi::INPUT_POINTER_BUTTON;
                event.button = abi::BUTTON_PRIMARY;
                event.pressed = true;
            }
            out.push(event);
            return;
        }
        let Some(t) = self.devices.contact.as_mut() else {
            return;
        };
        if t.id != e.id || t.source != e.source {
            return;
        }
        if e.code == abi::CONTACT_CANCEL || point.is_none() || e.timestamp_us < t.since {
            self.devices.contact = None;
            event.kind = abi::INPUT_POINTER_CANCEL;
            event.button = abi::BUTTON_PRIMARY;
            out.push(event);
            return;
        }
        let (x, y) = point.unwrap();
        let (dx, dy) = (x - t.start.0, y - t.start.1);
        t.moved |= dx.hypot(dy) > TAP_SLOP;
        if e.code == abi::CONTACT_MOVE {
            out.push(event);
            return;
        }
        let t = self.devices.contact.take().unwrap();
        if t.drag {
            event.kind = abi::INPUT_POINTER_BUTTON;
            event.button = abi::BUTTON_PRIMARY;
            out.push(event);
            return;
        }
        let held = e.timestamp_us - t.since > TAP_US;
        if !t.moved && !held {
            event.kind = abi::INPUT_POINTER_BUTTON;
            event.button = abi::BUTTON_PRIMARY;
            event.pressed = true;
            out.push(event.clone());
            event.pressed = false;
            out.push(event);
            return;
        }
        let key = if !t.moved && held && t.text {
            "KeyA"
        } else if !t.moved && held && t.backlog {
            // Keep the release point for selection of the historical entry.
            "BacklogResume"
        } else if dy.abs() > SWIPE_DELTA && dy.abs() >= dx.abs() {
            if t.backlog {
                if dy < 0. && t.start.1 >= f64::from(self.config.screen.base_height) * 0.85 {
                    "Escape"
                } else if dy < 0. {
                    "ArrowDown"
                } else {
                    "ArrowUp"
                }
            } else if t.overlay {
                if dy < 0. { "PageDown" } else { "PageUp" }
            } else if dy < 0. {
                "KeyW"
            } else {
                "KeyM"
            }
        } else if dx.abs() > SWIPE_DELTA && dx.abs() > dy.abs() {
            if t.text {
                if dx < 0. && self.config.options.touch_rewind != "disable" {
                    "RewindToggle"
                } else if dx > 0. && self.config.options.touch_skip != "disable" {
                    "SkipToggle"
                } else {
                    return;
                }
            } else if t.overlay || t.backlog {
                if dx < 0. { "PageUp" } else { "PageDown" }
            } else if dx < 0. && self.config.options.jump_backward != "disable" {
                "KeyQ"
            } else if dx > 0. && self.config.options.jump_forward != "disable" {
                "KeyE"
            } else {
                return;
            }
        } else {
            return;
        };
        out.push(key_event(event, key, true));
    }

    pub(super) fn translate_inputs(&mut self, events: VecDeque<Event>) -> Vec<QueuedInput> {
        let mut out = Vec::with_capacity(events.len());
        for event in events {
            match event {
                Event::Legacy(i) => {
                    self.devices.window = Some(i.window);
                    if !input_active(&i) {
                        self.devices.contact = None;
                        self.devices.pad.fill(0);
                    }
                    if i.kind == GAMEPAD_EVENT && input_active(&i) {
                        pad_event(&mut self.devices.pad, i, &mut out);
                    } else {
                        out.push(i);
                    }
                }
                Event::Routed(e) => self.contact_event(e, &mut out),
            }
        }
        out
    }

    pub(super) fn cancel_controls(&mut self) {
        self.rewind = Default::default();
        self.devices.contact = None;
        self.devices.pad.fill(0);
        self.interface.backlog.drag = None;
        self.interface.reading.held = 0;
    }
}

fn key_event(mut i: QueuedInput, key: &str, pressed: bool) -> QueuedInput {
    i.kind = abi::INPUT_KEY;
    i.pressed = pressed;
    i.physical_key = key.into();
    i.logical_key = String::new();
    i
}

// The Manager's direct pad path uses the libretro joypad order. It keeps
// remapped controllers on the legacy path. Preserve edges even if several
// axis updates arrive between two frames.
fn pad_event(pad: &mut [i8; 20], i: QueuedInput, out: &mut Vec<QueuedInput>) {
    let control = i.button as usize;
    let old = pad[control];
    let state = if i.x >= 0.5 {
        1
    } else if control >= 16 && i.x <= -0.5 {
        -1
    } else {
        0
    };
    if state == old {
        return;
    }
    pad[control] = state;
    for (dir, pressed) in [(old, false), (state, true)] {
        if dir == 0 {
            continue;
        }
        let key = match control {
            0 => "Enter",
            1 => "KeyW",
            2 => "KeyA",
            3 => "F1",
            4 => "ArrowUp",
            5 => "ArrowDown",
            6 => "ArrowLeft",
            7 => "ArrowRight",
            8 => "KeyX",
            9 => "KeyM",
            10 => "KeyZ",
            11 => "KeyC",
            15 => "KeyL",
            16 if dir < 0 => "KeyQ",
            16 => "KeyE",
            _ => continue,
        };
        out.push(key_event(i.clone(), key, pressed));
    }
}

impl ReadingRuntime {
    pub(super) fn set_held(&mut self, input: &QueuedInput, down: bool) {
        let bit = match (input.physical_key.as_str(), input.button) {
            ("ControlLeft", _) => 1,
            ("ControlRight", _) => 2,
            ("KeyC", 11) => 4,
            ("KeyC", _) => 8,
            ("KeyS", _) => 16,
            _ => return,
        };
        if down {
            self.held |= bit;
            self.auto = false;
            self.auto_ready_at = None;
        } else {
            self.held &= !bit;
        }
        if !self.skipping() {
            self.skip_ready_at = None;
        }
    }
    pub(super) fn skipping(&self) -> bool {
        self.skip || self.held != 0 || self.jump
    }
    pub(super) fn force_skip(&self) -> bool {
        self.held & 3 != 0
    }
    pub(super) fn stop_modes(&mut self) {
        self.jump = false;
        self.auto = false;
        self.skip = false;
        self.held = 0;
        self.auto_ready_at = None;
        self.skip_ready_at = None;
    }
}

impl Pump {
    pub(super) fn script_shortcut(&mut self, input: &QueuedInput, now: u64) -> bool {
        if self.vm.is_none()
            || self.panel_task.is_some()
            || self.scenario_map.is_some()
            || self.prologue_dialog.is_some()
            || self.interface.backlog.open
            || input.repeat
            || (!input.pressed && input.kind != abi::INPUT_WHEEL)
        {
            return false;
        }
        let key = if input.kind == abi::INPUT_KEY {
            if input.physical_key.is_empty() {
                input.logical_key.as_str()
            } else {
                input.physical_key.as_str()
            }
        } else {
            ""
        };
        // A choice owns its cursor keys, pointer and confirmation. The
        // manual still assigns dedicated shortcuts to history, language,
        // help and the quick slots. In particular Up must not open history.
        if self.interface.pending == PendingWait::Select
            && !matches!(key, "F1" | "F2" | "KeyS" | "KeyH" | "KeyL" | "KeyM")
        {
            return false;
        }
        let opts = &self.config.options;
        let mouse = if input.kind == abi::INPUT_POINTER_BUTTON {
            input.button
        } else {
            0
        };
        let wheel = if input.kind != abi::INPUT_WHEEL {
            ""
        } else if input.y > 0. {
            opts.mouse_wheel_up.as_str()
        } else if input.y < 0. {
            opts.mouse_wheel_down.as_str()
        } else {
            "disable"
        };
        if self.interface.reading.hidden_at.is_some() {
            if let Some(since) = self.interface.reading.hidden_at.take() {
                self.interface.delay_reading(now.saturating_sub(since));
            }
            return true;
        }
        if self.interface.pending == PendingWait::Message
            && (matches!(key, "Space" | "ArrowDown")
                || wheel == "hide_window"
                || (mouse == abi::BUTTON_SECONDARY && opts.mouse_hide_window == "right_click")
                || (mouse == abi::BUTTON_MIDDLE && opts.mouse_wheel_button == "hide_window"))
        {
            self.interface.reading.hidden_at = Some(now);
            return true;
        }
        let pad = input.button != 0 && input.kind == abi::INPUT_KEY;
        if key == "KeyM"
            || (key == "ArrowUp" && opts.keyboard_log != "disable")
            || wheel == "message_log"
        {
            self.interface.reading.stop_modes();
            self.interface.activate_hud(HudAction::Backlog, now);
            return true;
        }
        if wheel == "disable" {
            return true;
        }
        if key == "KeyL" {
            self.cycle_language();
            return true;
        }
        if key == "KeyH" {
            if !self.system_menu_plan.manual_names.is_empty() {
                self.open_manual();
            }
            return true;
        }
        if key == "F1" || (key == "KeyS" && opts.quick_save == "s_key") {
            self.quick_action(SystemMenuAction::QuickSave, now);
            return true;
        }
        if key == "F2" || (key == "KeyS" && opts.quick_load == "s_key") {
            self.quick_action(SystemMenuAction::QuickLoad, now);
            return true;
        }
        if self.interface.pending != PendingWait::Message {
            return false;
        }
        if key == "KeyA" {
            self.interface.reading.held = 0;
            self.interface.activate_hud(HudAction::Auto, now);
            return true;
        }
        if key == "SkipToggle" {
            self.interface.activate_hud(HudAction::Skip, now);
            return true;
        }
        if matches!(key, "ControlLeft" | "ControlRight")
            || (key == "KeyC" && (pad || opts.keyboard_skip == "c_key"))
            || (key == "KeyS" && opts.keyboard_skip == "s_key")
        {
            self.interface.reading.set_held(input, true);
            return true;
        }
        if key == "KeyX" {
            self.interface.reading.stop_modes();
            if let Some(view) = self.interface.message.as_mut() {
                view.feed.finish();
                self.interface.mark_seen();
            }
            return true;
        }
        if mouse == abi::BUTTON_PRIMARY
            && self.interface.base_pointer(input).is_some()
            && (self.interface.reading.auto || self.interface.reading.skipping())
        {
            self.interface.reading.stop_modes();
            return true;
        }
        false
    }

    fn quick_action(&mut self, action: SystemMenuAction, now: u64) {
        let enabled = self.system_menu_plan.items.iter().any(|i| {
            i.action == action && i.selector_flags & 255 == 0 && i.selector_flags >> 8 != 0
        });
        if enabled
            && self.save_load_plan.diagnostics.has_quick_save
            && (action != SystemMenuAction::QuickSave
                || matches!(
                    self.interface.pending,
                    PendingWait::Message | PendingWait::Select
                ))
        {
            match action {
                SystemMenuAction::QuickSave => self.ask(question::Action::QuickSave, now),
                SystemMenuAction::QuickLoad => {
                    self.ensure_save_manager();
                    if self
                        .save_occupied()
                        .contains(&self.save_load_plan.quick_slot())
                    {
                        self.ask(question::Action::QuickLoad, now);
                    } else {
                        self.save_ui_missing = self.save_ui_missing.saturating_add(1);
                    }
                }
                _ => {}
            }
        }
    }
    fn cycle_language(&mut self) {
        let current = self.config.language_tag();
        let languages = &self.system_menu_plan.language_options;
        if languages.len() < 2 {
            return;
        }
        let index = languages
            .iter()
            .position(|o| o.tag == current)
            .map_or(0, |i| (i + 1) % languages.len());
        self.apply_language_switch(languages[index].language.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contact(id: u64, code: u32, time: u64, x: f64, y: f64) -> abi::RoutedInput {
        abi::RoutedInput {
            kind: abi::INPUT_CONTACT,
            code,
            source: abi::SOURCE_TOUCH,
            id,
            timestamp_us: time,
            x,
            y,
            ..Default::default()
        }
    }
    fn queue(session: &Session) -> Vec<QueuedInput> {
        let mut pump = session.lock_pump();
        let events = std::mem::take(&mut pump.inputs);
        pump.translate_inputs(events)
    }
    fn legacy(kind: u32) -> abi::InputEvent {
        abi::InputEvent {
            kind,
            pressed: 0,
            repeat: 0,
            button: 1,
            physical_key: abi::Bytes::EMPTY,
            logical_key: abi::Bytes::EMPTY,
            x: 0.,
            y: 0.,
            displayed: Default::default(),
            window: abi::WindowState {
                drawable_width: 1280,
                drawable_height: 720,
                scale_factor: 1.,
                focused: 1,
                suspended: 0,
            },
        }
    }

    #[test]
    fn only_the_primary_contact_can_create_a_tap_and_cancel_never_clicks() {
        let session = Session::with_audio_device(1, AudioDevice::Null);
        for (time, (id, code)) in [
            (9, abi::CONTACT_DOWN),
            (7, abi::CONTACT_DOWN),
            (7, abi::CONTACT_UP),
            (9, abi::CONTACT_CANCEL),
            (9, abi::CONTACT_UP),
        ]
        .into_iter()
        .enumerate()
        {
            assert!(
                !session
                    .routed_input(contact(id, code, time as u64, 80., 90.))
                    .unwrap()
            );
        }
        let events = queue(&session);
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|e| !e.pressed));
        assert_eq!(events[1].kind, abi::INPUT_POINTER_CANCEL);
        for code in [abi::CONTACT_DOWN, abi::CONTACT_UP] {
            session.routed_input(contact(5, code, 0, 80., 90.)).unwrap();
        }
        let tap = queue(&session);
        assert_eq!(tap.len(), 3);
        assert_eq!(
            (tap[1].kind, tap[1].button, tap[1].pressed, tap[2].pressed),
            (abi::INPUT_POINTER_BUTTON, abi::BUTTON_PRIMARY, true, false)
        );
    }

    #[test]
    fn idle_back_falls_back_and_malformed_input_is_atomic() {
        let s = Session::with_audio_device(8, AudioDevice::Null);
        let back = abi::RoutedInput {
            kind: abi::INPUT_BACK,
            ..Default::default()
        };
        assert!(!s.routed_input(back).unwrap());
        let stale = abi::RoutedInput {
            displayed: abi::FrameIdentity {
                session_epoch: 4,
                ..Default::default()
            },
            ..back
        };
        assert!(s.routed_input(stale).is_err());
        for invalid in [
            abi::RoutedInput {
                reserved: 1,
                ..back
            },
            abi::RoutedInput { code: 1, ..back },
            abi::RoutedInput {
                x: f64::NAN,
                ..back
            },
        ] {
            assert!(s.routed_input(invalid).is_err());
        }
        let mut cancel = legacy(abi::INPUT_POINTER_CANCEL);
        cancel.pressed = 1;
        assert!(s.input(&[legacy(abi::INPUT_POINTER_MOVE), cancel]).is_err());
        assert!(queue(&s).is_empty());
        s.lock_pump().open_manual();
        assert!(s.routed_input(back).unwrap());
        let events = queue(&s);
        assert_eq!(events.len(), 1);
        assert!(is_key(&events[0], "Escape"));
        assert!(s.lock_pump().manual.is_some());
    }

    #[test]
    fn swipe_and_focus_loss_cannot_advance_a_message() {
        let s = Session::with_audio_device(2, AudioDevice::Null);
        for e in [
            contact(0, abi::CONTACT_DOWN, 1, 100., 210.),
            contact(0, abi::CONTACT_UP, 2, 100., 60.),
        ] {
            s.routed_input(e).unwrap();
        }
        let events = queue(&s);
        assert!(is_key(events.last().unwrap(), "KeyW"));
        s.routed_input(contact(1, abi::CONTACT_DOWN, 3, 100., 80.))
            .unwrap();
        let mut blur = legacy(abi::INPUT_WINDOW);
        blur.window.focused = 0;
        s.input(&[blur, legacy(abi::INPUT_WINDOW)]).unwrap();
        s.routed_input(contact(1, abi::CONTACT_UP, 4, 100., 80.))
            .unwrap();
        assert!(queue(&s).iter().all(|e| !e.pressed));
    }

    #[test]
    fn pad_edges_and_keyboard_holds_do_not_release_each_other() {
        let s = Session::with_audio_device(3, AudioDevice::Null);
        let mut pad = legacy(GAMEPAD_EVENT);
        pad.button = 11;
        pad.x = 1.;
        let mut key = legacy(abi::INPUT_KEY);
        key.pressed = 1;
        key.physical_key = abi::Bytes::from_static(b"KeyC");
        let mut up = pad;
        up.x = 0.;
        s.input(&[pad, pad, key, up]).unwrap();
        let events = queue(&s);
        assert_eq!(events.len(), 3);
        let mut reading = ReadingRuntime::default();
        for e in &events {
            reading.set_held(e, e.pressed);
        }
        assert!(reading.skipping());
        assert!(!reading.force_skip());
        reading.set_held(&events[1], false);
        assert!(!reading.skipping());
    }
}
