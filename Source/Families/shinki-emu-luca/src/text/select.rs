//! Choice menus: `SELECT` item layout, hit testing and input normalisation.
//!
//! `tasks/LUCA-SPEC.md` §4.9.5 records the `SELECT` payload: a destination
//! variable, three text slots and a declared choice count. The Japanese slot
//! carries the choices separated by `$d`, which the message parser treats as a
//! line break. This module splits that slot, wraps each choice with the same
//! layout engine as messages and routes keyboard, mouse and touch input
//! through one action type so every path leaves the menu and the variable
//! state in the same shape.
//!
//! Presentation geometry is supplied by `ui::select` from the game's choice
//! assets; this module never invents item sizes or colours. Focus wrap-around,
//! the zero-based choice value and the "ignore input after a choice was made"
//! rule are working hypotheses of this layer.

use crate::font::metrics::MetricsTable;
use crate::text::layout::{self, Layout};
use crate::text::markup;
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
    /// Choice text with conditional tags removed, as it appeared between
    /// `$d` separators.
    pub text: String,
    /// Zero-based index of this choice in the script's `$d` list. Hidden
    /// choices are omitted from the menu, so this can differ from the item's
    /// position and is what the destination variable receives.
    pub choice: usize,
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
    Cancel,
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
    Cancel,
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
            SelectInput::Key(SelectKey::Cancel) => SelectAction::Cancel,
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
    /// Cancel left the menu open without changing focus.
    Cancelled,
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
    /// Split the Japanese slot on `$d` and wrap the choices at the text width
    /// supplied by the active presentation plan.
    ///
    /// Item rectangles start empty and are filled by `ui::select` from the
    /// shapes and states of the game's choice assets.
    pub fn build(select: &Select, metrics: &MetricsTable, width: u16) -> Self {
        Self::build_with_ruby(select, metrics, width, Some(metrics.size()))
    }

    /// Build a menu while measuring ruby annotations at `ruby_size`.
    pub fn build_with_ruby(
        select: &Select,
        metrics: &MetricsTable,
        width: u16,
        ruby_size: Option<u16>,
    ) -> Self {
        Self::assemble(select, metrics, width, ruby_size, |segment| {
            markup::resolve_choice_with(segment, |_| true)
        })
    }

    /// Build a menu while evaluating conditional choice guards against `state`.
    ///
    /// A `$d` choice hidden by a false guard is omitted from the menu; every
    /// remaining item keeps its original choice index for [`SelectMenu::commit`].
    pub fn build_with_state(
        select: &Select,
        state: &State,
        metrics: &MetricsTable,
        width: u16,
        ruby_size: Option<u16>,
    ) -> Self {
        Self::assemble(select, metrics, width, ruby_size, |segment| {
            markup::resolve_choice(segment, state)
        })
    }

    fn assemble(
        select: &Select,
        metrics: &MetricsTable,
        width: u16,
        ruby_size: Option<u16>,
        mut resolve: impl FnMut(&str) -> Option<String>,
    ) -> Self {
        let mut items = Vec::new();
        for (choice, segment) in select.texts[0].split("$d").enumerate() {
            let Some(text) = resolve(segment) else {
                continue;
            };
            let document = layout::parse(&text);
            let layout =
                layout::wrap_with_ruby_at(&document, metrics, width, metrics.size(), ruby_size);
            items.push(SelectItem {
                text,
                choice,
                layout,
                rect: Rect::default(),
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
    /// end with the same focus and chosen index. Cancel leaves the menu open
    /// and keeps the current focus.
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
            SelectAction::Cancel => SelectOutcome::Cancelled,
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

    /// Write the chosen choice's original zero-based index into the destination
    /// variable.
    pub fn commit(&self, state: &mut State) -> Option<usize> {
        let index = self.chosen?;
        let choice = self.items.get(index)?.choice;
        state.set_int(self.variable, i32::try_from(choice).unwrap_or(i32::MAX));
        Some(choice)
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
        let mut menu = SelectMenu::build(&select("AAAA$d\u{3042}\u{3042}\u{3042}"), &table, 20);
        assert_eq!(menu.items.len(), 2);
        assert_eq!(menu.items[0].layout.lines.len(), 2);
        assert_eq!(menu.items[1].layout.lines.len(), 3);
        assert_eq!(
            menu.items[0].rect,
            Rect::default(),
            "text layout does not invent item geometry"
        );
        assert_eq!(menu.hit_test(5, 1), None);
        place_rows(&mut menu, 20, 10, 0);
        let pitch = u32::from(table.line_height());
        assert_eq!(
            menu.items[0].rect,
            Rect { x: 10, y: 0, width: 20, height: 2 * pitch }
        );
        assert_eq!(
            menu.items[1].rect,
            Rect { x: 10, y: 2 * pitch, width: 20, height: 3 * pitch }
        );
        assert_eq!(menu.hit_test(15, 1), Some(0));
        assert_eq!(menu.hit_test(15, 2 * pitch + 1), Some(1));
        assert_eq!(menu.hit_test(5, 1), None, "left of the menu is outside");
        assert_eq!(menu.hit_test(30, 1), None, "right of the menu is outside");
        assert_eq!(menu.hit_test(15, 5 * pitch), None, "below the last item is outside");
    }

    /// Place test rows in a centred column so input tests exercise the hit
    /// rectangles an asset-driven layout supplies at runtime.
    fn place_rows(menu: &mut SelectMenu, width: u16, x: u32, gap: u32) {
        let mut y = 0u32;
        for item in &mut menu.items {
            let height = item
                .layout
                .height()
                .max(u32::from(item.layout.line_height))
                .max(1);
            item.rect = Rect {
                x,
                y,
                width: u32::from(width),
                height,
            };
            y = y.saturating_add(height).saturating_add(gap);
        }
    }

    #[test]
    fn select_inputs_converge() {
        let table = metrics();
        let source = select("AAAA$d\u{3042}\u{3042}$dAB");
        // Down from the initial focus 0 and Up wrapping from 0 reach every
        // item in this three-choice menu.
        for target in 0..3usize {
            let mut keyboard = SelectMenu::build(&source, &table, 40);
            place_rows(&mut keyboard, 40, 10, 0);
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
            place_rows(&mut mouse, 40, 10, 0);
            assert_eq!(
                mouse.handle(SelectInput::MouseClick { x, y }),
                SelectOutcome::Chosen(target)
            );

            let mut touch = SelectMenu::build(&source, &table, 40);
            place_rows(&mut touch, 40, 10, 0);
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

        // Cancel keeps the menu open and the focus unchanged.
        let mut cancel = SelectMenu::build(&source, &table, 40);
        place_rows(&mut cancel, 40, 10, 0);
        assert_eq!(
            cancel.handle(SelectInput::Key(SelectKey::Cancel)),
            SelectOutcome::Cancelled
        );
        assert_eq!(cancel.focus, 0);
        assert_eq!(cancel.chosen, None);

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

    #[test]
    fn conditional_choices_hide_and_keep_script_indices() {
        let table = metrics();
        let source = select(
            "\u{81ea}\u{5206}\u{7d39}\u{4ecb}$d[(#6046),]\u{602a}\u{3057}\u{3044}$d[(#6047),]\u{7b11}\u{9854}",
        );
        let mut state = State::default();
        state.set_int(6046, 0);
        state.set_int(6047, 1);

        let mut menu = SelectMenu::build_with_state(&source, &state, &table, 80, None);
        assert_eq!(menu.items.len(), 2, "the guarded choice is omitted");
        assert_eq!(menu.items[0].text, "\u{81ea}\u{5206}\u{7d39}\u{4ecb}");
        assert_eq!(menu.items[0].choice, 0);
        assert_eq!(menu.items[1].text, "\u{7b11}\u{9854}");
        assert_eq!(menu.items[1].choice, 2);
        assert!(menu.items.iter().all(|item| !item.text.contains("[(")));

        menu.handle(SelectInput::Key(SelectKey::Down));
        assert_eq!(
            menu.handle(SelectInput::Key(SelectKey::Confirm)),
            SelectOutcome::Chosen(1)
        );
        let mut written = State::default();
        assert_eq!(menu.commit(&mut written), Some(2));
        assert_eq!(
            written.int(source.variable),
            2,
            "the script index of the remaining choice is written"
        );

        // Hidden choices disappear as the flags are cleared; with every guard
        // false the menu is empty and ignores input.
        state.set_int(6046, 1);
        state.set_int(6047, 0);
        let menu = SelectMenu::build_with_state(&source, &state, &table, 80, None);
        assert_eq!(menu.items.len(), 2);
        assert_eq!(menu.items[1].choice, 1);
        state.set_int(6046, 0);
        let mut empty = SelectMenu::build_with_state(&source, &state, &table, 80, None);
        assert_eq!(empty.items.len(), 1);
        assert_eq!(empty.handle(SelectInput::Key(SelectKey::Confirm)), SelectOutcome::Chosen(0));
        assert_eq!(empty.commit(&mut State::default()), Some(0));
    }

    #[test]
    fn unresolved_guard_keeps_the_choice_visible() {
        let table = metrics();
        let source = select("A$d[(@is_RB_example),]B");
        let menu = SelectMenu::build_with_state(&source, &State::default(), &table, 80, None);
        assert_eq!(menu.items.len(), 2);
        assert_eq!(menu.items[1].text, "B");
        assert_eq!(menu.items[1].choice, 1);
    }
}
