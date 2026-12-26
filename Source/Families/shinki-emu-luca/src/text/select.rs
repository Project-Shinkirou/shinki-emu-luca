//! Choice menus: `SELECT` item layout, hit testing and input normalisation.
//!
//! `tasks/LUCA-SPEC.md` §4.9.5 records the `SELECT` payload: a destination
//! variable, three text slots and a declared choice count. The slots carry
//! parallel choices separated by `$d`. This module preserves the original
//! script indices while localizing labels and wraps each choice with the same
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
        Self::assemble(select, metrics, width, ruby_size, |_, segment| {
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
        Self::localized(select, &select.texts[0], state, metrics, width, ruby_size)
    }

    /// The primary slot defines the original indices and guards. A partial
    /// translation cannot drop or reorder a branch.
    pub fn localized(
        select: &Select,
        labels: &str,
        state: &State,
        metrics: &MetricsTable,
        width: u16,
        ruby_size: Option<u16>,
    ) -> Self {
        let translated: Vec<_> = labels.split("$d").collect();
        let aligned = translated.len() == select.texts[0].split("$d").count();
        Self::assemble(select, metrics, width, ruby_size, |choice, segment| {
            let original = markup::resolve_choice(segment, state)?;
            let translated = translated.get(choice)
                .filter(|s| aligned && !s.trim().is_empty())
                .and_then(|s| markup::resolve_choice(s, state));
            Some(translated.unwrap_or(original))
        })
    }

    /// Headless input and logical selection must not depend on font discovery.
    pub(crate) fn without_metrics(select:&Select, labels:&str, state:&State) -> Self {
        let translation:Vec<_>=labels.split("$d").collect();
        let aligned=translation.len()==select.texts[0].split("$d").count();
        let items=select.texts[0].split("$d").enumerate().filter_map(|(i,line)| {
            let original=markup::resolve_choice(line,state)?;
            let text=translation.get(i)
                .filter(|t|aligned && !t.trim().is_empty())
                .and_then(|t|markup::resolve_choice(t,state))
                .unwrap_or(original);
            Some(SelectItem{choice:i+usize::from(select.result_base),text,
                layout:Default::default(),rect:Rect::default()})
        }).collect();
        Self{variable:select.variable,items,chosen:None,focus:0}
    }

    fn assemble(
        select: &Select,
        metrics: &MetricsTable,
        width: u16,
        ruby_size: Option<u16>,
        mut resolve: impl FnMut(usize, &str) -> Option<String>,
    ) -> Self {
        let mut items = Vec::new();
        for (choice, segment) in select.texts[0].split("$d").enumerate() {
            let Some(text) = resolve(choice, segment) else {
                continue;
            };
            let document = layout::parse(&text);
            let layout =
                layout::wrap_with_ruby_at(&document, metrics, width, metrics.size(), ruby_size);
            items.push(SelectItem {
                text,
                choice: choice + usize::from(select.result_base),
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

    /// Write the original result id, including the dialog's numbering base.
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
    use crate::ui::select::{SelectItemLayout, SelectLayout, SelectState};

    fn select_item(choice: usize, rect: Rect) -> SelectItem {
        SelectItem {
            text: format!("choice {choice}"),
            choice,
            layout: Layout::default(),
            rect,
        }
    }

    fn stacked_menu(count: usize) -> SelectMenu {
        SelectMenu {
            variable: 7,
            items: (0..count)
                .map(|choice| {
                    select_item(
                        choice,
                        Rect {
                            x: 0,
                            y: (choice as u32) * 20,
                            width: 100,
                            height: 20,
                        },
                    )
                })
                .collect(),
            focus: 0,
            chosen: None,
        }
    }

    fn layout_item(rect: Rect) -> SelectItemLayout {
        SelectItemLayout {
            rect,
            state: SelectState::Normal,
            text_x: 0,
            text_y: 0,
            text_color: [0, 0, 0],
        }
    }

    #[test]
    fn rect_contains_uses_half_open_bounds() {
        let rect = Rect {
            x: 10,
            y: 20,
            width: 5,
            height: 3,
        };
        assert!(rect.contains(10, 20));
        assert!(rect.contains(14, 22));
        assert!(!rect.contains(9, 20));
        assert!(!rect.contains(10, 19));
        assert!(!rect.contains(15, 20));
        assert!(!rect.contains(10, 23));

        let zero_width = Rect {
            x: 10,
            y: 20,
            width: 0,
            height: 3,
        };
        assert!(!zero_width.contains(10, 20));
        assert!(!zero_width.contains(11, 21));

        let zero_height = Rect {
            x: 10,
            y: 20,
            width: 5,
            height: 0,
        };
        assert!(!zero_height.contains(10, 20));
        assert!(!zero_height.contains(11, 21));
        assert!(!Rect::default().contains(0, 0));
    }

    #[test]
    fn select_layout_hit_rounds_and_rejects_invalid_points() {
        let layout = SelectLayout {
            items: vec![
                layout_item(Rect {
                    x: 10,
                    y: 20,
                    width: 5,
                    height: 5,
                }),
                layout_item(Rect {
                    x: 12,
                    y: 22,
                    width: 10,
                    height: 10,
                }),
            ],
        };

        assert_eq!(layout.hit(10.0, 20.0), Some(0));
        assert_eq!(layout.hit(9.5, 20.0), Some(0));
        assert_eq!(layout.hit(9.4, 20.0), None);
        assert_eq!(layout.hit(10.0, 19.5), Some(0));
        assert_eq!(layout.hit(10.0, 19.4), None);
        // Both rectangles match (12, 22); the later topmost item wins.
        assert_eq!(layout.hit(12.0, 22.0), Some(1));
        assert_eq!(layout.hit(14.4, 24.0), Some(1));
        // 14.5 rounds to 15, which is outside item 0 and inside item 1.
        assert_eq!(layout.hit(14.5, 24.0), Some(1));
        assert_eq!(layout.hit(14.5, 20.0), None);
        assert_eq!(layout.hit(21.4, 31.4), Some(1));
        assert_eq!(layout.hit(22.0, 31.0), None);
        assert_eq!(layout.hit(21.0, 32.0), None);
        assert_eq!(layout.hit(0.0, 0.0), None);

        for (x, y) in [
            (f64::NAN, 20.0),
            (10.0, f64::NAN),
            (f64::INFINITY, 20.0),
            (10.0, f64::NEG_INFINITY),
            (-0.1, 20.0),
            (10.0, -0.1),
            (f64::from(u32::MAX) + 1.0, 20.0),
            (10.0, 5.0e9),
        ] {
            assert_eq!(layout.hit(x, y), None, "({x}, {y}) should miss");
        }

        assert_eq!(SelectLayout::default().hit(0.0, 0.0), None);
    }

    #[test]
    fn select_menu_keyboard_navigation_and_confirm_cancel() {
        let mut menu = stacked_menu(3);

        assert_eq!(menu.apply(SelectAction::MoveUp), SelectOutcome::Focus(2));
        assert_eq!(menu.focus, 2);
        assert_eq!(menu.apply(SelectAction::MoveDown), SelectOutcome::Focus(0));
        assert_eq!(menu.focus, 0);
        assert_eq!(menu.apply(SelectAction::MoveDown), SelectOutcome::Focus(1));
        assert_eq!(menu.focus, 1);
        assert_eq!(menu.apply(SelectAction::MoveUp), SelectOutcome::Focus(0));
        assert_eq!(menu.focus, 0);

        menu.focus = 1;
        assert_eq!(menu.apply(SelectAction::Cancel), SelectOutcome::Cancelled);
        assert_eq!(menu.focus, 1);
        assert_eq!(menu.chosen, None);

        assert_eq!(menu.apply(SelectAction::Confirm), SelectOutcome::Chosen(1));
        assert_eq!(menu.focus, 1);
        assert_eq!(menu.chosen, Some(1));

        let mut clamped = stacked_menu(3);
        clamped.focus = 99;
        assert_eq!(clamped.apply(SelectAction::Confirm), SelectOutcome::Chosen(2));
        assert_eq!(clamped.focus, 99);
        assert_eq!(clamped.chosen, Some(2));
    }

    #[test]
    fn select_menu_pointer_hits_first_matching_item_and_ignores_misses() {
        let mut menu = stacked_menu(3);
        menu.focus = 2;
        assert_eq!(
            menu.apply(SelectAction::Pointer { x: 200, y: 25 }),
            SelectOutcome::Ignored
        );
        assert_eq!(menu.focus, 2);
        assert_eq!(menu.chosen, None);

        assert_eq!(
            menu.apply(SelectAction::Pointer { x: 100, y: 25 }),
            SelectOutcome::Ignored
        );
        assert_eq!(menu.focus, 2);
        assert_eq!(menu.chosen, None);

        assert_eq!(
            menu.apply(SelectAction::Pointer { x: 99, y: 39 }),
            SelectOutcome::Chosen(1)
        );
        assert_eq!(menu.focus, 1);
        assert_eq!(menu.chosen, Some(1));

        let mut overlapping = SelectMenu {
            variable: 7,
            items: vec![
                select_item(
                    0,
                    Rect {
                        x: 0,
                        y: 0,
                        width: 50,
                        height: 50,
                    },
                ),
                select_item(
                    1,
                    Rect {
                        x: 10,
                        y: 10,
                        width: 50,
                        height: 50,
                    },
                ),
            ],
            focus: 0,
            chosen: None,
        };
        assert_eq!(overlapping.hit_test(20, 20), Some(0));
        assert_eq!(
            overlapping.apply(SelectAction::Pointer { x: 20, y: 20 }),
            SelectOutcome::Chosen(0)
        );
        assert_eq!(overlapping.focus, 0);
        assert_eq!(overlapping.chosen, Some(0));
    }

    #[test]
    fn select_menu_ignores_empty_and_chosen_states() {
        let actions = [
            SelectAction::MoveUp,
            SelectAction::MoveDown,
            SelectAction::Confirm,
            SelectAction::Cancel,
            SelectAction::Pointer { x: 0, y: 0 },
        ];
        let mut empty = SelectMenu {
            variable: 7,
            items: Vec::new(),
            focus: 0,
            chosen: None,
        };
        for action in actions {
            assert_eq!(empty.apply(action), SelectOutcome::Ignored, "{action:?}");
        }
        assert_eq!(empty.focus, 0);
        assert_eq!(empty.chosen, None);

        let mut chosen = stacked_menu(2);
        chosen.focus = 1;
        chosen.chosen = Some(0);
        for action in actions {
            assert_eq!(chosen.apply(action), SelectOutcome::Ignored, "{action:?}");
        }
        assert_eq!(chosen.focus, 1);
        assert_eq!(chosen.chosen, Some(0));
    }
}



