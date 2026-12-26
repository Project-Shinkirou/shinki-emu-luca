//! Quantity selection. Keep edits local until the confirmation dialog
//! commits them. The following script condition decides whether to retry.
use super::modal::{Command, Surface, inside};
use crate::profile_model::ShopModel;
use crate::vm::state::State;

pub(crate) struct Shop {
    pub model: ShopModel,
    quantities: Vec<u16>,
    focus: usize,
    answer: Option<usize>,
    pub accepted: bool,
}

impl Shop {
    pub fn new(model: &ShopModel, state: &State) -> Self {
        let mut result = Self {
            model: model.clone(),
            quantities: vec![0; model.prices.len()],
            focus: 0,
            answer: None,
            accepted: false,
        };
        for (i, slot) in result.quantities.iter_mut().enumerate() {
            *slot = u16::try_from(state.int(model.quantity_base + i as u16)).unwrap_or(0);
        }
        if result.total() > u32::from(model.limit) {
            result.quantities.fill(0);
        }
        result
    }

    fn total(&self) -> u32 {
        self.quantities
            .iter()
            .zip(&self.model.prices)
            .fold(0u32, |sum, (&count, &price)| {
                sum.saturating_add(u32::from(count) * u32::from(price))
            })
    }

    pub fn commit(&self, state: &mut State) {
        if !self.accepted {
            return;
        }
        for (i, &count) in self.quantities.iter().enumerate() {
            state.set_int(self.model.quantity_base + i as u16, i32::from(count));
        }
        state.set_int(self.model.total_variable, self.total() as i32);
    }

    fn can_add(&self, i: usize) -> bool {
        self.total() + u32::from(self.model.prices[i]) <= u32::from(self.model.limit)
    }

    fn edit(&mut self, add: bool) {
        if self.focus >= self.quantities.len() {
            return;
        }
        if add && self.can_add(self.focus) {
            self.quantities[self.focus] += 1;
        } else if !add {
            self.quantities[self.focus] = self.quantities[self.focus].saturating_sub(1);
        }
    }

    fn choose(&mut self) {
        match self.focus.checked_sub(self.quantities.len()) {
            Some(0) => self.answer = Some(0),
            Some(1) => self.quantities.fill(0),
            _ => self.edit(true),
        }
    }

    fn row_y(&self, i: usize) -> i32 {
        i32::from(self.model.row_top) + (2 * i as i32 + 1) * i32::from(self.model.row_height) / 2
    }

    pub fn handle(&mut self, cmd: Command) {
        if self.accepted {
            return;
        }
        if let Some(selected) = self.answer {
            match cmd {
                Command::Left | Command::Right | Command::Up | Command::Down => {
                    self.answer = Some(1 - selected)
                }
                Command::Cancel => self.answer = None,
                Command::Confirm => {
                    self.accepted = selected == 0;
                    self.answer = None;
                }
                Command::Point { x, y, click } => {
                    for (i, &center) in self.model.answer_centers.iter().enumerate() {
                        if inside(center.map(i32::from), [258, 69], x, y) {
                            self.answer = Some(i);
                            if click {
                                self.accepted = i == 0;
                                self.answer = None;
                            }
                            break;
                        }
                    }
                }
            }
            return;
        }
        let len = self.quantities.len();
        match cmd {
            Command::Up => self.focus = (self.focus + len + 1) % (len + 2),
            Command::Down => self.focus = (self.focus + 1) % (len + 2),
            Command::Left | Command::Right if self.focus >= len => {
                self.focus = len + usize::from(self.focus == len)
            }
            Command::Left => self.edit(false),
            Command::Right => self.edit(true),
            Command::Confirm => self.choose(),
            Command::Cancel => self.focus = len,
            Command::Point { x, y, click } => {
                if let Some(i) = self
                    .model
                    .control_centers
                    .iter()
                    .position(|c| inside(c.map(i32::from), [258, 69], x, y))
                {
                    self.focus = len + i;
                    if click {
                        self.choose();
                    }
                    return;
                }
                let cx = i32::from(self.model.quantity_x);
                for i in 0..len {
                    let row = self.row_y(i);
                    if inside([cx, row], [400, i32::from(self.model.row_height)], x, y) {
                        self.focus = i;
                        if click {
                            for (a, dx) in [-110, 110].into_iter().enumerate() {
                                if inside([cx + dx, row], [54, 66], x, y) {
                                    self.edit(a == 1);
                                }
                            }
                        }
                        break;
                    }
                }
            }
        }
    }

    pub fn draw(&self, ui: &mut Surface<'_>) {
        let m = &self.model;
        ui.full(ui.localized(m.background));
        for (i, &n) in self.quantities.iter().enumerate() {
            let (cx, y) = (i32::from(m.quantity_x), self.row_y(i));
            if i == self.focus {
                ui.cell(
                    m.cursor,
                    [0, 0, 39, 45],
                    [i32::from(m.cursor_x), y],
                    [39, 45],
                );
            }
            for (j, dx) in [-110, 110].into_iter().enumerate() {
                let enabled = if j == 0 { n > 0 } else { self.can_add(i) };
                ui.cell(
                    m.arrows[j],
                    [if enabled { 0 } else { 54 }, 0, 54, 66],
                    [cx + dx, y],
                    [54, 66],
                );
            }
            ui.number(m.digits[0], [31, 45], [cx, y], u32::from(n));
        }
        ui.number(
            m.digits[1],
            [33, 48],
            m.total_center.map(i32::from),
            self.total(),
        );
        for i in 0..2 {
            let y = if self.focus == i + self.quantities.len() {
                69
            } else {
                0
            };
            ui.cell(
                m.controls[i],
                [0, y, 258, 69],
                m.control_centers[i].map(i32::from),
                [258, 69],
            );
        }
        if let Some(selected) = self.answer {
            ui.full(m.filter);
            ui.full(ui.localized(m.prompt));
            for i in 0..2 {
                let y = if selected == i { 103 } else { 0 };
                ui.cell(
                    m.answers[i],
                    [0, y, 387, 103],
                    m.answer_centers[i].map(i32::from),
                    [258, 69],
                );
            }
        }
    }
}
