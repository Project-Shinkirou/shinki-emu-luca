//! Confirmation while the underlying message or history view is suspended.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    PreviousChoice,
    NextChoice,
    Resume(usize),
    QuickSave,
    QuickLoad,
}

impl Action {
    fn key(self) -> &'static str {
        match self {
            Self::PreviousChoice => "previous_choice",
            Self::NextChoice => "next_choice",
            Self::Resume(_) => "history",
            Self::QuickSave => "quick_save",
            Self::QuickLoad => "load",
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Question {
    action: Action,
    opened: u64,
    yes: bool,
}

impl Pump {
    pub(super) fn label(&self, key: &str) -> Option<&str> {
        self.engine
            .as_ref()?
            .behavior()?
            .prompt_label(key, &self.config.language_tag())
    }
    pub(super) fn answers(&self) -> [&str; 2] {
        [
            self.label("yes").unwrap_or("Yes"),
            self.label("no").unwrap_or("No"),
        ]
    }
    pub(super) fn ask(&mut self, action: Action, now: u64) {
        if self.question.is_some() {
            return;
        }
        if self.label(action.key()).is_none() {
            self.resolve(action, now);
            return;
        }
        self.interface.reading.held = 0;
        self.rewind = Default::default();
        self.question = Some(Question {
            action,
            opened: now,
            yes: self.config.options.initial_cursor_position!="no",
        });
    }
    fn resolve(&mut self, action: Action, now: u64) {
        match action {
            Action::PreviousChoice => {
                self.rewind(None, true);
            }
            Action::Resume(i) => {
                self.rewind(Some(i), false);
            }
            Action::NextChoice => {
                self.interface.reading.stop_modes();
                self.interface.reading.jump = true;
            }
            Action::QuickSave => self.route_system_menu_action(SystemMenuAction::QuickSave, now),
            Action::QuickLoad => self.route_system_menu_action(SystemMenuAction::QuickLoad, now),
        }
    }
    pub(super) fn draw_question(&self, canvas: &mut Canvas) {
        let Some(q) = self.question else {
            return;
        };
        if let Some(prompt) = self.label(q.action.key()) {
            SystemMenuPlan::draw_labeled_confirm(
                canvas,
                &self.config,
                prompt,
                q.yes,
                self.interface.font.as_ref(),
                self.answers(),
            );
        }
    }
    pub(super) fn question_input(&mut self, i: &QueuedInput, now: u64) {
        let Some(q) = self.question.as_mut() else {
            return;
        };
        if i.repeat || !input_active(i) {
            return;
        }
        let answer = match i.kind {
            abi::INPUT_KEY if i.pressed => match i.physical_key.as_str() {
                "Escape" | "KeyX" | "Backspace" => false,
                "ArrowLeft" | "ArrowUp" | "KeyA" | "KeyW" => {
                    q.yes = true;
                    return;
                }
                "ArrowRight" | "ArrowDown" | "KeyD" | "KeyS" => {
                    q.yes = false;
                    return;
                }
                _ if is_confirm_input(i) => q.yes,
                _ => return,
            },
            abi::INPUT_POINTER_BUTTON if i.pressed && i.button == abi::BUTTON_SECONDARY => false,
            k if k == abi::INPUT_POINTER_MOVE || is_primary_click(i) => {
                let Some((x, y)) = pointer_to_base(&self.config, i) else {
                    return;
                };
                let layout = confirm_layout(&self.config);
                if layout.yes.contains(x, y) {
                    q.yes = true;
                } else if layout.no.contains(x, y) {
                    q.yes = false;
                } else {
                    return;
                }
                if !is_primary_click(i) {
                    return;
                }
                q.yes
            }
            _ => return,
        };
        let Some(q) = self.question.take() else {
            return;
        };
        if !self.interface.backlog.open {
            self.interface.delay_reading(now.saturating_sub(q.opened));
        }
        if let Some(trace) = &self.trace {
            trace.emit(
                "ui_confirm",
                None,
                None,
                json!({"action":q.action.key(),"accepted":answer}),
            );
        }
        if answer {
            self.resolve(q.action, now);
        }
    }
}
