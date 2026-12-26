//! Bait placement, independent of the unresolved capture distribution.
//! The script owns the dialogue loops, counters and decision to advance.
use crate::{
    extensions::{element, read, symbol},
    ui::modal::{Command, Surface, inside},
    vm::state::State,
};
use serde::Deserialize;

const AVAILABLE: &str = "L_SFIGHT_FEED_FLAG_INDEX";
const VISITED: &str = "L_SFIGHT_CAPTURE_SPOT_FLAG_INDEX";
const PLACED: &str = "SFIGHT_CAPTURE_SPOT_FEED_FLAG_INDEX";
const LIMIT: &str = "feed_setting_max";
const RETURN: &str = "餌設置画面戻り値";
const FULL_COUNT: &str = "餌オーバー会話回数";
const EMPTY_COUNT: &str = "餌未設置会話回数";

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Model {
    pub task: String,
    pub initial_spots: usize,
    pub initial_items: usize,
    pub default_limit: usize,
    pub thresholds: Vec<[usize; 2]>,
    pub spots: Vec<[i32; 2]>,
    pub offsets: Vec<[i32; 2]>,
    pub names_first: u16,
    pub names_stride: u16,
    pub map: u16,
    pub panel: u16,
    pub images: u16,
    pub items: u16,
    pub item_background: u16,
    pub item_focus: u16,
    pub done: u16,
    pub apply: u16,
    pub total: u16,
    pub digits: u16,
    pub special: usize,
}
impl Model {
    pub(super) fn valid(&self) -> bool {
        !self.task.is_empty()
            && (1..=self.spots.len()).contains(&self.initial_spots)
            && self.spots.len() <= 32
            && self.spots.len() == self.offsets.len()
            && self
                .spots
                .iter()
                .chain(&self.offsets)
                .flatten()
                .all(|x| x.unsigned_abs() <= 4096)
            && (1..=20).contains(&self.initial_items)
            && (1..=self.spots.len()).contains(&self.default_limit)
            && self
                .thresholds
                .iter()
                .all(|[rank, cap]| *rank > 0 && (1..=self.spots.len()).contains(cap))
            && (1..=20).contains(&self.special)
            && self
                .names_first
                .checked_add((self.spots.len() as u16).saturating_mul(self.names_stride))
                .is_some()
    }
    fn capacity(&self, rank: Option<usize>, current: usize) -> usize {
        let base = current.max(self.default_limit).min(self.spots.len());
        let Some(place) = rank.filter(|r| *r > 0) else {
            return base;
        };
        self.thresholds
            .iter()
            .filter(|[threshold, _]| place <= *threshold)
            .map(|[_, cap]| *cap)
            .fold(base, usize::max)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Initialize,
    Preview,
    Tutorial,
    Ordinary,
}
impl Phase {
    fn decode(b: &[u8]) -> Option<Self> {
        Some(match b {
            [255, 255, 255, 255] => Self::Initialize,
            [0, 0, 1, 0] => Self::Preview,
            [1, 0, 2, 0] => Self::Tutorial,
            [0, 0, 0, 0] => Self::Ordinary,
            _ => return None,
        })
    }
}

struct Spot {
    slot: usize,
    variable: u16,
    placed: usize,
}
pub(crate) struct Feeding {
    model: Model,
    phase: Phase,
    setup: Vec<(u16, i32)>,
    spots: Vec<Spot>,
    foods: Vec<usize>,
    limit: usize,
    result: u16,
    too_many: i32,
    empty: i32,
    focus: usize,
    item: Option<usize>,
    finished: Option<i32>,
}

impl Feeding {
    pub(super) fn new(model: &Model, b: &[u8], s: &State) -> Option<Self> {
        let phase = Phase::decode(b)?;
        let mut setup = Vec::new();
        let mut spots = Vec::new();
        let mut foods = vec![0];
        let init = phase == Phase::Initialize;
        let cap = symbol(s, LIMIT)?;
        let rank = super::rank(s, 1).and_then(|r| usize::try_from(r).ok());
        let limit = if init {
            model.default_limit
        } else {
            model.capacity(rank, s.int(cap).max(0) as usize)
        };
        setup.push((cap, limit as i32));
        for slot in 0..model.spots.len() {
            let key = element(s, VISITED, slot as i32)?;
            let known = element(s, "G_SFIGHT_CAPTURE_SPOT_FLAG_INDEX", slot as i32)?;
            let variable = element(s, PLACED, slot as i32)?;
            if init {
                setup.push((variable, 0));
                setup.push((
                    key,
                    i32::from(slot < model.initial_spots || s.int(known) != 0),
                ));
            }
            if s.int(key) != 0 || slot < model.initial_spots {
                spots.push(Spot {
                    slot,
                    variable,
                    placed: s.int(variable).clamp(0, 20) as usize,
                });
            }
        }
        for slot in 0..20 {
            let key = element(s, AVAILABLE, slot)?;
            if init {
                setup.push((key, i32::from((slot as usize) < model.initial_items)));
            }
            if s.int(key) != 0 || (slot as usize) < model.initial_items {
                foods.push(slot as usize + 1);
            }
        }
        if init {
            for name in [RETURN, FULL_COUNT, EMPTY_COUNT] {
                setup.push((symbol(s, name)?, 0));
            }
        }
        Some(Self {
            model: model.clone(),
            phase,
            setup,
            spots,
            foods,
            limit,
            result: symbol(s, RETURN)?,
            too_many: read(s, FULL_COUNT)?.clamp(0, 2),
            empty: read(s, EMPTY_COUNT)?.clamp(0, 2),
            focus: 0,
            item: None,
            finished: matches!(phase, Phase::Initialize | Phase::Preview).then_some(0),
        })
    }
    fn used(&self) -> usize {
        self.spots.iter().filter(|spot| spot.placed != 0).count()
    }
    fn select(&mut self) {
        if let Some(i) = self.item.take() {
            let food = self.foods[i];
            if food != 0 && self.spots[self.focus].placed == 0 && self.used() >= self.limit {
                self.finished = Some(1 + self.too_many);
                return;
            }
            let old = std::mem::replace(&mut self.spots[self.focus].placed, food);
            if self.phase == Phase::Tutorial && food == self.model.special && old != food {
                self.finished = Some(4);
            }
        } else if self.focus == self.spots.len() {
            self.finished = Some(if self.phase == Phase::Tutorial && self.used() == 0 {
                5 + self.empty
            } else {
                0
            });
        } else {
            let old = self.spots[self.focus].placed;
            self.item = Some(self.foods.iter().position(|&n| n == old).unwrap_or(0));
            if old == 0 && self.foods.len() > 1 {
                self.item = Some(1);
            }
        }
    }

    pub(super) fn handle(&mut self, command: Command) {
        if self.finished.is_some() {
            return;
        }
        match command {
            Command::Confirm => self.select(),
            Command::Cancel => {
                if self.item.take().is_none() {
                    self.focus = self.spots.len();
                    self.select();
                }
            }
            Command::Left | Command::Up | Command::Down | Command::Right => {
                let forward = matches!(command, Command::Right | Command::Down);
                let step = |n: usize, len: usize| {
                    if forward {
                        (n + 1) % len
                    } else {
                        (n + len - 1) % len
                    }
                };
                if let Some(i) = self.item.as_mut() {
                    *i = step(*i, self.foods.len());
                } else {
                    self.focus = step(self.focus, self.spots.len() + 1);
                }
            }
            Command::Point { x, y, click } => {
                if let Some(item) = self.item {
                    if inside([1590, 830], [346, 166], x, y) && click {
                        self.select();
                        return;
                    }
                    let start = self.first_food(item);
                    if let Some(i) = (start..self.foods.len().min(start + 4))
                        .find(|i| inside([600 + (*i - start) as i32 * 240, 673], [222, 222], x, y))
                    {
                        self.item = Some(i);
                        if click && i == item {
                            self.select();
                        }
                    } else if click && inside([960, 850], [1008, 70], x, y) {
                        self.item = Some(
                            (((x - 456).max(0) as usize * self.foods.len()) / 1008)
                                .min(self.foods.len() - 1),
                        );
                    } else if click && !inside([960, 556], [1116, 690], x, y) {
                        self.item = None;
                    }
                    return;
                }
                let target = if inside([1690, 948], [350, 174], x, y) {
                    Some(self.spots.len())
                } else {
                    self.spots
                        .iter()
                        .position(|s| inside(self.model.spots[s.slot], [314, 124], x, y))
                };
                if let Some(index) = target {
                    self.focus = index;
                    if click {
                        self.select();
                    }
                }
            }
        }
    }

    pub(super) fn finish(&self, s: &mut State) -> Option<Option<i32>> {
        let code = self.finished?;
        for &(id, v) in &self.setup {
            s.set_int(id, v);
        }
        if matches!(self.phase, Phase::Ordinary | Phase::Tutorial) {
            for spot in &self.spots {
                s.set_int(spot.variable, spot.placed as i32);
            }
            s.set_int(self.result, code);
        }
        // The two operands are phase and tutorial. Neither is a variable.
        Some(None)
    }

    pub(super) fn retain(&self) -> bool {
        self.phase == Phase::Preview || self.finished.is_some_and(|code| code != 0)
    }

    fn first_food(&self, i: usize) -> usize {
        i.saturating_sub(1).min(self.foods.len().saturating_sub(4))
    }
    fn item_cell(&self, ui: &mut Surface<'_>, id: usize, pos: [i32; 2], size: u32) {
        let src = [(id % 3) as u32 * 246, (id / 3) as u32 * 246, 246, 246];
        ui.cell(
            ui.localized(self.model.item_background),
            src,
            pos,
            [size; 2],
        );
        ui.cell(self.model.items, src, pos, [size; 2]);
    }
    pub(super) fn draw(&self, ui: &mut Surface<'_>) {
        let m = &self.model;
        ui.full(m.map);
        for (i, s) in self.spots.iter().enumerate() {
            let pos = m.spots[s.slot];
            let name = ui.localized(m.names_first + s.slot as u16 * m.names_stride);
            if let Some(img) = ui.index.image_by_id(name) {
                let offset = m.offsets[s.slot];
                ui.cell(
                    name,
                    [0, 0, img.width, img.height],
                    [pos[0] - offset[0], pos[1] - offset[1]],
                    [img.width, img.height],
                );
            }
            if s.placed != 0 {
                self.item_cell(ui, s.placed, [pos[0], pos[1] + 58], 106);
            }
            if self.focus == i && self.item.is_none() {
                ui.outline(pos, [310, 116]);
            }
        }
        let full = self.used() >= self.limit;
        ui.cell(
            ui.localized(m.total),
            [if full { 336 } else { 0 }, 0, 336, 72],
            [226, 72],
            [336, 72],
        );
        ui.number(
            m.digits,
            [33, 45],
            [290, 71],
            self.limit.saturating_sub(self.used()) as u32,
        );
        ui.number(m.digits, [33, 45], [360, 71], self.limit as u32);
        ui.cell(
            ui.localized(m.done),
            [
                0,
                if self.focus == self.spots.len() {
                    174
                } else {
                    0
                },
                348,
                174,
            ],
            [1690, 948],
            [348, 174],
        );
        if let Some(i) = self.item {
            let spot = self.spots[self.focus].slot as u32;
            ui.cell(
                ui.localized(m.panel),
                [0, 0, 1116, 612],
                [960, 542],
                [1116, 612],
            );
            ui.cell(
                ui.localized(m.images),
                [0, spot * 375, 1116, 375],
                [960, 370],
                [1116, 375],
            );
            let start = self.first_food(i);
            for (j, &food) in self.foods.iter().enumerate().skip(start).take(4) {
                let pos = [600 + (j - start) as i32 * 240, 673];
                self.item_cell(ui, food, pos, 220);
                if j == i {
                    ui.cell(m.item_focus, [0, 0, 246, 246], pos, [226, 226]);
                }
            }
            ui.cell(
                ui.localized(m.apply),
                [0, 0, 348, 174],
                [1590, 830],
                [348, 174],
            );
            ui.scrollbar([960, 850], 1008, self.foods.len(), i);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    fn fixture() -> (Model, State) {
        let model: Model = serde_json::from_value(serde_json::json!({
            "task":"feed","initial_spots":3,"initial_items":3,"default_limit":2,
            "thresholds":[[30,3],[15,4],[5,5]],"special":20,"spots":[[1,1],[2,2],[3,3],[4,4],[5,5]],
            "offsets":[[0,0],[0,0],[0,0],[0,0],[0,0]],"map":1,"names_first":2,"names_stride":1,
            "panel":7,"images":8,"items":9,"item_background":10,"item_focus":11,"done":12,
            "apply":13,"total":14,"digits":15
        }))
        .unwrap();
        let mut state = State::new();
        let table = Arc::make_mut(&mut state.tables);
        for name in [LIMIT, RETURN, FULL_COUNT, EMPTY_COUNT] {
            table
                .symbols
                .insert(name.into(), table.symbols.len() as u16 + 1);
        }
        for key in [
            VISITED,
            PLACED,
            "G_SFIGHT_CAPTURE_SPOT_FLAG_INDEX",
            AVAILABLE,
            crate::extensions::island::RANKS,
        ] {
            for i in 0..20 {
                table
                    .symbols
                    .insert(format!("{key}[{i}]"), table.symbols.len() as u16 + 1);
            }
        }
        (model, state)
    }
    #[test]
    fn setup_does_not_report_a_capture_and_cap_uses_positive_ranks() {
        let (model, mut s) = fixture();
        let init = Feeding::new(&model, &[255; 4], &s).unwrap();
        assert_eq!(init.finish(&mut s), Some(None));
        assert_eq!(read(&s, LIMIT), Some(2));
        assert_eq!(
            crate::extensions::array(&s, AVAILABLE)
                .filter(|v| *v != 0)
                .count(),
            3
        );
        assert_eq!(crate::extensions::array(&s, PLACED).sum::<i32>(), 0);
        for (pos, n) in [(0, 2), (31, 2), (30, 3), (16, 3), (15, 4), (6, 4), (5, 5)] {
            assert_eq!(model.capacity(Some(pos), 0), n);
        }
        assert_eq!(model.capacity(Some(31), 4), 4);
    }
    #[test]
    fn preview_returns_to_script_and_keeps_the_screen() {
        let (model, mut s) = fixture();
        let page = Feeding::new(&model, &[0, 0, 1, 0], &s).unwrap();
        assert!(page.retain());
        assert_eq!(page.finish(&mut s), Some(None));
        let mut page = Feeding::new(&model, &[1, 0, 2, 0], &s).unwrap();
        assert_eq!(page.finish(&mut s), None);
        page.handle(Command::Cancel);
        assert_eq!(page.finish(&mut s), Some(None));
        assert_eq!(read(&s, RETURN), Some(5));
    }
    #[test]
    fn over_limit_does_not_write_a_third_slot() {
        let (model, mut s) = fixture();
        let mut page = Feeding::new(&model, &[0; 4], &s).unwrap();
        for _ in 0..3 {
            page.handle(Command::Confirm);
            page.handle(Command::Confirm);
            page.handle(Command::Right);
        }
        assert_eq!(page.finish(&mut s), Some(None));
        assert_eq!(read(&s, RETURN), Some(1));
        assert_eq!(
            crate::extensions::array(&s, PLACED)
                .take(3)
                .collect::<Vec<_>>(),
            vec![1, 1, 0]
        );
    }
}
