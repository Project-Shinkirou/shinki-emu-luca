//! Choice menus: `SELECT` item layout, hit testing and input normalisation.
//!
//! `tasks/LUCA-SPEC.md` §4.9.5 records the `SELECT` payload: a destination
//! variable, three text slots and a declared choice count. The Japanese slot
//! carries the choices separated by `$d`, which the message parser treats as a
//! line break. This module splits that slot, wraps each choice with the same
//! layout engine as messages, stacks the items vertically and routes keyboard,
//! mouse and touch input through one action type so every path leaves the menu
//! and the variable state in the same shape.
//!
//! Menu geometry, focus wrap-around, the zero-based choice value and the
//! "ignore input after a choice was made" rule are not recorded in the
//! reference work; they are working hypotheses of this layer.

use crate::font::metrics::MetricsTable;
use crate::text::layout::{self, Layout};
use crate::vm::message::Select;
use crate::vm::state::State;

/// Axis-aligned hit rectangle in host frame pixels, origin at the top-left.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    /// Whether a pointer at `(x, y)` lands inside this rectangle.
    pub fn contains(&self, x: u32, y: u32) -> bool {
        x >= self.x
            && x < self.x.saturating_add(self.width)
            && y >= self.y
            && y < self.y.saturating_add(self.height)
    }

    /// The middle point of the rectangle, used by synthetic pointer input.
    pub fn center(&self) -> (u32, u32) {
        (
            self.x.saturating_add(self.width / 2),
            self.y.saturating_add(self.height / 2),
        )
    }
}

/// One rendered choice.
#[derive(Clone, Debug, PartialEq)]
pub struct SelectItem {
    /// Choice text as it appeared between `$d` separators.
    pub text: String,
    /// Wrapped glyph layout inside the menu width.
    pub layout: Layout,
    /// Hit rectangle; spans the full menu width for the height of the item.
    pub rect: Rect,
}

/// Keyboard keys that drive a choice menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectKey {
    Up,
    Down,
    Confirm,
}

/// A raw input event from any device the host can forward.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectInput {
    Key(SelectKey),
    MouseClick { x: u32, y: u32 },
    TouchTap { x: u32, y: u32 },
}

/// A menu action after device-specific details have been removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectAction {
    MoveUp,
    MoveDown,
    Confirm,
    /// A pointer activation at a frame position. Mouse clicks and touch taps
    /// both normalise to this action; the menu does not branch on the device.
    Pointer { x: u32, y: u32 },
}

impl SelectInput {
    /// Collapse a raw input into its menu action.
    pub fn action(self) -> SelectAction {
        match self {
            SelectInput::Key(SelectKey::Up) => SelectAction::MoveUp,
            SelectInput::Key(SelectKey::Down) => SelectAction::MoveDown,
            SelectInput::Key(SelectKey::Confirm) => SelectAction::Confirm,
            SelectInput::MouseClick { x, y } | SelectInput::TouchTap { x, y } => {
                SelectAction::Pointer { x, y }
            }
        }
    }
}

/// What one action changed in the menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectOutcome {
    /// Focus moved to this item; no choice has been made.
    Focus(usize),
    /// The choice at this index has been made.
    Chosen(usize),
    /// Pointer outside every item, empty menu, or input after a choice.
    Ignored,
}

/// A rendered choice menu with its selection state.
#[derive(Clone, Debug, PartialEq)]
pub struct SelectMenu {
    /// Destination variable for the chosen index.
    pub variable: u16,
    pub items: Vec<SelectItem>,
    /// Item that keyboard navigation currently highlights.
    pub focus: usize,
    /// Index of the made choice, if any.
    pub chosen: Option<usize>,
}

impl SelectMenu {
    /// Split the Japanese slot on `$d` and lay the choices out at the metrics
    /// table's own em size.
    ///
    /// Items stack from `(0, 0)` with no gap; each row is at least one line
    /// pitch high so an empty choice still has a hit area.
    pub fn build(select: &Select, metrics: &MetricsTable, width: u16) -> Self {
        let mut items = Vec::new();
        let mut y = 0u32;
        for segment in select.texts[0].split("$d") {
            let document = layout::parse(segment);
            let layout = layout::wrap(&document, metrics, width);
            let height = layout.height().max(u32::from(layout.line_height));
            let rect = Rect {
                x: 0,
                y,
                width: u32::from(width),
                height,
            };
            y = y.saturating_add(height);
            items.push(SelectItem {
                text: segment.to_string(),
                layout,
                rect,
            });
        }
        Self {
            variable: select.variable,
            items,
            focus: 0,
            chosen: None,
        }
    }

    /// Index of the item under a frame position.
    pub fn hit_test(&self, x: u32, y: u32) -> Option<usize> {
        self.items.iter().position(|item| item.rect.contains(x, y))
    }

    /// Route a raw input event through the shared action semantics.
    pub fn handle(&mut self, input: SelectInput) -> SelectOutcome {
        self.apply(input.action())
    }

    /// Apply one normalised action to the menu state.
    ///
    /// Focus wraps at both ends. Keyboard confirmation chooses the focused
    /// item; a pointer chooses the hit item after focusing it, so both paths
    /// end with the same focus and chosen index.
    pub fn apply(&mut self, action: SelectAction) -> SelectOutcome {
        if self.items.is_empty() || self.chosen.is_some() {
            return SelectOutcome::Ignored;
        }
        match action {
            SelectAction::MoveUp => {
                self.focus = if self.focus == 0 {
                    self.items.len() - 1
                } else {
                    self.focus - 1
                };
                SelectOutcome::Focus(self.focus)
            }
            SelectAction::MoveDown => {
                self.focus = (self.focus + 1) % self.items.len();
                SelectOutcome::Focus(self.focus)
            }
            SelectAction::Confirm => {
                let index = self.focus.min(self.items.len() - 1);
                self.chosen = Some(index);
                SelectOutcome::Chosen(index)
            }
            SelectAction::Pointer { x, y } => match self.hit_test(x, y) {
                Some(index) => {
                    self.focus = index;
                    self.chosen = Some(index);
                    SelectOutcome::Chosen(index)
                }
                None => SelectOutcome::Ignored,
            },
        }
    }

    /// Write the chosen index into the destination variable, zero-based.
    pub fn commit(&self, state: &mut State) -> Option<usize> {
        let index = self.chosen?;
        state.set_int(self.variable, i32::try_from(index).unwrap_or(i32::MAX));
        Some(index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Record 0 advances 8 px (also the fallback), record 1 advances 16 px.
    fn metrics() -> MetricsTable {
        let bytes = crate::fixtures::metrics_table(
            16,
            &[[0, 8, 0], [0, 16, 0]],
            &[(u32::from('A') as u16, 0), (0x3042, 1)],
            &[],
        );
        MetricsTable::parse(&bytes).expect("fixture follows the recorded layout")
    }

    fn select(japanese: &str) -> Select {
        let choices = japanese.matches("$d").count() as u16 + 1;
        Select {
            variable: 6001,
            texts: [japanese.to_string(), String::new(), String::new()],
            choices,
        }
    }

    #[test]
    fn select_layout_and_hit_test() {
        let table = metrics();
        // `AAAA` needs two 8 px cells per line at 20 px, `あああ` one 16 px
        // glyph per line, so the second item is three lines high.
        let menu = SelectMenu::build(&select("AAAA$d\u{3042}\u{3042}\u{3042}"), &table, 20);
        assert_eq!(menu.items.len(), 2);
        assert_eq!(menu.items[0].layout.lines.len(), 2);
        assert_eq!(menu.items[1].layout.lines.len(), 3);

        let pitch = u32::from(table.line_height());
        assert_eq!(menu.items[0].rect, Rect { x: 0, y: 0, width: 20, height: 2 * pitch });
        assert_eq!(
            menu.items[1].rect,
            Rect { x: 0, y: 2 * pitch, width: 20, height: 3 * pitch }
        );

        assert_eq!(menu.hit_test(5, 1), Some(0));
        assert_eq!(menu.hit_test(5, 2 * pitch + 1), Some(1));
        assert_eq!(menu.hit_test(20, 1), None, "right of the menu is outside");
        assert_eq!(menu.hit_test(5, 5 * pitch), None, "below the last item is outside");
    }

    #[test]
    fn select_inputs_converge() {
        let table = metrics();
        let source = select("AAAA$d\u{3042}\u{3042}$dAB");
        // Down from the initial focus 0 and Up wrapping from 0 reach every
        // item in this three-choice menu.
        for target in 0..3usize {
            let mut keyboard = SelectMenu::build(&source, &table, 40);
            let moves: Vec<SelectInput> = if target == 2 {
                vec![SelectInput::Key(SelectKey::Up)]
            } else {
                std::iter::repeat_n(SelectInput::Key(SelectKey::Down), target).collect()
            };
            for input in moves {
                let outcome = keyboard.handle(input);
                assert!(matches!(outcome, SelectOutcome::Focus(_)));
            }
            let outcome = keyboard.handle(SelectInput::Key(SelectKey::Confirm));
            assert_eq!(outcome, SelectOutcome::Chosen(target));

            let (x, y) = keyboard.items[target].rect.center();
            let mut mouse = SelectMenu::build(&source, &table, 40);
            assert_eq!(
                mouse.handle(SelectInput::MouseClick { x, y }),
                SelectOutcome::Chosen(target)
            );

            let mut touch = SelectMenu::build(&source, &table, 40);
            assert_eq!(
                touch.handle(SelectInput::TouchTap { x, y }),
                SelectOutcome::Chosen(target)
            );

            assert_eq!(mouse, keyboard, "mouse click leaves the same menu state");
            assert_eq!(touch, keyboard, "touch tap leaves the same menu state");
            assert_eq!(mouse.focus, target);
            assert_eq!(mouse.chosen, Some(target));

            let mut states: Vec<State> = Vec::new();
            for menu in [&keyboard, &mouse, &touch] {
                let mut state = State::default();
                assert_eq!(menu.commit(&mut state), Some(target));
                assert_eq!(state.int(source.variable), target as i32);
                assert_eq!(menu.commit(&mut State::default()), Some(target));
                states.push(state);
            }
            assert_eq!(states[0].ints().collect::<Vec<_>>(), states[1].ints().collect::<Vec<_>>());
            assert_eq!(states[0].ints().collect::<Vec<_>>(), states[2].ints().collect::<Vec<_>>());
        }

        // Input after a choice and clicks outside every item do nothing.
        let mut menu = SelectMenu::build(&source, &table, 40);
        assert_eq!(
            menu.handle(SelectInput::MouseClick { x: 0, y: 10_000 }),
            SelectOutcome::Ignored
        );
        assert_eq!(
            menu.handle(SelectInput::Key(SelectKey::Confirm)),
            SelectOutcome::Chosen(0)
        );
        assert_eq!(
            menu.handle(SelectInput::Key(SelectKey::Down)),
            SelectOutcome::Ignored
        );
        assert_eq!(
            menu.handle(SelectInput::TouchTap { x: 1, y: 1 }),
            SelectOutcome::Ignored
        );
        assert_eq!(menu.chosen, Some(0));
        assert_eq!(menu.focus, 0);
    }
}
