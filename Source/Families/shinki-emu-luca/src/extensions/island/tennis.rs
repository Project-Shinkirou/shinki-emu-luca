//! The three selectors share controls and different actor eligibility rules.
//! Match progression and outcomes remain separate from this input layer.
use super::bindings::{Data, Point};
use super::{UNLOCKED, WON, winners};
use crate::{
    extensions::{element, item, read, symbol},
    task::TaskRequest,
    text::render::FontFace,
    ui::modal::{Command, Surface, Target},
    vm::state::State,
};
use serde::Deserialize;
use std::{collections::BTreeSet, sync::Arc};

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Model {
    map_task: String,
    partner_task: String,
    free_task: String,
    background: u16,
    markers: u16,
    ring: u16,
    calendar: u16,
    digits: u16,
    help_first: u16,
    help_stride: u16,
    help_button: u16,
    places: u16,
    back: u16,
    title: u16,
    settings: u16,
    free_background: u16,
    portraits: u16,
    free_title: u16,
    partner_title: u16,
    versus: u16,
    place_candidates: [u8; 12],
    free_slots: [i8; 15],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Map,
    Partner,
    Free,
}

impl Model {
    pub(super) fn valid(&self) -> bool {
        let names = [&self.map_task, &self.partner_task, &self.free_task];
        names.iter().all(|s| !s.is_empty())
            && names.into_iter().collect::<BTreeSet<_>>().len() == 3
            && self.help_stride > 0
            && self
                .help_stride
                .checked_mul(6)
                .and_then(|n| self.help_first.checked_add(n))
                .is_some()
            && self.place_candidates.iter().all(|&v| v < 12)
            && self.free_slots.into_iter().collect::<BTreeSet<_>>() == (-1..=13).collect()
    }
    pub(super) fn mode(&self, name: &str) -> Option<Mode> {
        if name == self.map_task {
            Some(Mode::Map)
        } else if name == self.partner_task {
            Some(Mode::Partner)
        } else if name == self.free_task {
            Some(Mode::Free)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Button {
    Actor(u8),
    Level(u8),
    Difficulty(u8),
    Toggle,
    Help,
    Back,
    Start,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    Pick(u8),
    Play,
    Back,
}

pub(crate) struct Tennis {
    model: Model,
    data: Arc<Data>,
    mode: Mode,
    targets: Vec<Target<Button>>,
    eligible: Vec<u8>,
    focus: Button,
    preview: u8,
    date: [i32; 3],
    help: Option<u8>,
    level: u8,
    difficulty: u8,
    doubles: bool,
    picked: Vec<u8>,
    decision: Option<Decision>,
}

const RESULT: &str = "島ポン選択決定";
const MAP_RESULT: &str = "マップ選択決定";

fn center([x, y]: Point, [w, h]: Point) -> Point {
    [x + w / 2, y + h / 2]
}

fn button_for_slot(id: i8) -> Button {
    match id {
        -1 => Button::Toggle,
        0 => Button::Start,
        _ => Button::Actor(id as u8),
    }
}

impl Tennis {
    pub(super) fn new(
        model: &Model,
        data: Arc<Data>,
        mode: Mode,
        req: &TaskRequest,
        s: &State,
    ) -> Option<Self> {
        if !model.valid() {
            return None;
        }
        if mode == Mode::Map {
            if req.payload().len() != 16 || req.result_variable()? != symbol(s, RESULT)? {
                return None;
            }
            symbol(s, MAP_RESULT)?;
        } else if !req.payload().is_empty() {
            return None;
        }
        for k in [
            "game_level",
            "game_difficulty",
            "game_place",
            "game_match",
            "game_mode",
        ] {
            symbol(s, k)?;
        }
        for n in 0..4 {
            element(s, "player_id", n)?;
            element(s, "player_entry", n)?;
        }
        let mut targets = Vec::new();
        let eligible: Vec<u8> = match mode {
            Mode::Map => {
                for id in 2..=13 {
                    targets.push(Target::at(
                        Button::Actor(id),
                        data.map[usize::from(id - 2)],
                        [184, 184],
                    ));
                }
                targets.push(Target::at(Button::Back, data.map[14], [384, 96]));
                targets.push(Target::at(Button::Help, data.map[15], [180, 180]));
                (2..=13).collect()
            }
            Mode::Partner => {
                let allowed = winners(s, WON)?;
                for (n, &id) in data.partners.iter().enumerate() {
                    targets.push(Target::at(Button::Actor(id), data.partner[n], [224, 260]));
                }
                allowed.into_iter().map(|v| v as u8).collect()
            }
            Mode::Free => {
                for (n, &id) in model.free_slots.iter().enumerate() {
                    targets.push(Target::at(button_for_slot(id), data.free[n], [224, 260]));
                }
                winners(s, UNLOCKED)?.into_iter().map(|v| v as u8).collect()
            }
        };
        let positions = match mode {
            Mode::Map => &data.map[17..],
            Mode::Partner => &data.partner[12..],
            Mode::Free => &data.free[15..],
        };
        for i in 0..5 {
            let action = if i < 3 {
                Button::Level(i)
            } else {
                Button::Difficulty(i - 3)
            };
            targets.push(Target::at(action, positions[usize::from(i) + 2], [300, 75]));
        }
        let seat = if mode == Mode::Partner { 1 } else { 2 };
        let first = item(s, "player_id", seat)? as u8;
        let preview = if eligible.contains(&first) {
            first
        } else {
            eligible.first().copied().unwrap_or(2)
        };
        let focus = Button::Actor(preview);
        let date = [
            read(s, "map_month_no")?,
            read(s, "map_day_no")?,
            read(s, "map_time_no")?,
        ];
        Some(Self {
            model: model.clone(),
            data,
            mode,
            targets,
            eligible,
            focus,
            preview,
            date,
            help: None,
            level: read(s, "game_level")?.clamp(0, 2) as u8,
            difficulty: read(s, "game_difficulty")?.clamp(0, 1) as u8,
            doubles: false,
            picked: vec![],
            decision: None,
        })
    }

    fn ready(&self) -> bool {
        self.picked.len() == if self.doubles { 3 } else { 1 }
    }

    fn enabled(&self, b: Button) -> bool {
        match b {
            Button::Actor(id) => self.eligible.contains(&id) && !self.picked.contains(&id),
            Button::Toggle => self.eligible.len() >= 3,
            Button::Start => self.ready(),
            _ => true,
        }
    }

    fn back(&mut self) {
        if self.mode == Mode::Free
            && let Some(id) = self.picked.pop()
        {
            self.focus = Button::Actor(id);
            self.preview = id;
        } else {
            self.decision = Some(Decision::Back);
        }
    }

    fn activate(&mut self) {
        if !self.enabled(self.focus) {
            return;
        }
        match self.focus {
            Button::Back => self.back(),
            Button::Help => self.help = Some(0),
            Button::Level(i) => self.level = i,
            Button::Difficulty(i) => self.difficulty = i,
            Button::Toggle => {
                self.doubles = !self.doubles;
                self.picked.clear();
            }
            Button::Actor(id) if self.mode == Mode::Free => {
                if self.ready() {
                    self.picked.pop();
                }
                self.picked.push(id);
                if self.ready() {
                    self.focus = Button::Start;
                }
            }
            Button::Actor(id) => self.decision = Some(Decision::Pick(id)),
            Button::Start => self.decision = Some(Decision::Play),
        }
    }

    pub(super) fn handle(&mut self, cmd: Command) {
        if self.decision.is_some() {
            return;
        }
        if let Some(n) = self.help {
            self.help = match cmd {
                Command::Cancel => None,
                Command::Up
                | Command::Left
                | Command::Point {
                    x: ..=959,
                    click: true,
                    ..
                } => Some(n.saturating_sub(1)),
                Command::Confirm
                | Command::Down
                | Command::Right
                | Command::Point { click: true, .. } => (n < 6).then_some(n + 1),
                _ => Some(n),
            };
            return;
        }
        match cmd {
            Command::Confirm => self.activate(),
            Command::Cancel => self.back(),
            _ => {
                if let Some(next) = Target::focus(&self.targets, self.focus, cmd) {
                    self.focus = next;
                    if let Button::Actor(id) = next {
                        self.preview = id
                    }
                    if matches!(cmd, Command::Point { click: true, .. }) {
                        self.activate()
                    }
                }
            }
        }
    }

    pub(super) fn dismiss(&self) -> bool {
        self.decision == Some(Decision::Back)
    }

    pub(super) fn finish(&self, s: &mut State) -> Option<Option<i32>> {
        let d = self.decision?;
        if self.dismiss() {
            if self.mode == Mode::Map {
                s.set_int(symbol(s, MAP_RESULT)?, 99)
            }
            return Some(None);
        }
        let mut changes = vec![
            (symbol(s, "game_level")?, i32::from(self.level)),
            (symbol(s, "game_difficulty")?, i32::from(self.difficulty)),
        ];
        let result = match (self.mode, d) {
            (Mode::Map, Decision::Pick(id)) => {
                changes.push((element(s, "player_id", 2)?, i32::from(id)));
                changes.push((
                    symbol(s, "game_place")?,
                    i32::from(self.model.place_candidates[usize::from(id - 2)]),
                ));
                Some(i32::from(id))
            }
            (Mode::Partner, Decision::Pick(id)) => {
                changes.push((element(s, "player_id", 1)?, i32::from(id)));
                None
            }
            (Mode::Free, Decision::Play) if self.ready() => {
                let roles = if self.doubles {
                    [1, self.picked[0], self.picked[1], self.picked[2]]
                } else {
                    [1, 0, self.picked[0], 0]
                };
                for (i, v) in roles.into_iter().enumerate() {
                    changes.push((element(s, "player_id", i as i32)?, i32::from(v)));
                    changes.push((element(s, "player_entry", i as i32)?, i32::from(v == 0)));
                }
                changes.push((symbol(s, "game_match")?, 2));
                changes.push((symbol(s, "game_mode")?, i32::from(self.doubles)));
                changes.push((symbol(s, "game_place")?, 11));
                None
            }
            _ => return None,
        };
        for (key, value) in changes {
            s.set_int(key, value)
        }
        Some(result)
    }

    fn draw_map(&self, ui: &mut Surface<'_>) {
        let m = &self.model;
        let coords = &self.data.map;
        ui.full(m.background);
        let [x, y] = coords[16];
        let date_center = [x + 144, y + 144];
        for tile in [[1, 0], [0, 0], [0, 1]] {
            ui.tile(m.calendar, tile, [288, 288], date_center);
        }
        ui.tile(
            m.calendar,
            if self.date[2] == 0 { [1, 1] } else { [0, 2] },
            [288, 288],
            [x + 144, y + 106],
        );
        let (month, day) = (
            self.date[0].clamp(0, 12) as u32,
            self.date[1].clamp(0, 31) as u32,
        );
        ui.number(m.digits, [36, 39], [x + 99, y + 170], month);
        ui.tile(m.calendar, [1, 2], [288, 288], [x + 146, y + 130]);
        for (n, d) in [day / 10, day % 10].into_iter().enumerate() {
            ui.tile(
                m.digits,
                [d, 0],
                [36, 39],
                [x + 153 + 36 * n as i32, y + 170],
            );
        }
        ui.picture(
            ui.localized(m.title),
            center(coords[12], [528, 128]),
            [528, 128],
        );
        let place = self.model.place_candidates[usize::from(self.preview - 2)];
        ui.tile(
            ui.localized(m.places),
            [0, u32::from(place)],
            [664, 384],
            center(coords[13], [664, 384]),
        );
        for t in &self.targets {
            let active = u32::from(self.focus == t.action);
            match t.action {
                Button::Actor(id) => {
                    let k = u32::from(id);
                    ui.picture(m.ring, t.center, [184, 184]);
                    ui.tile(m.markers, [k % 3, k / 3], [184, 184], t.center);
                    ui.tile(m.markers, [1, 0], [184, 184], t.center);
                    if active == 1 {
                        ui.tile(m.markers, [0, 0], [184, 184], t.center)
                    }
                }
                Button::Help => ui.tile(
                    ui.localized(m.help_button),
                    [active, 0],
                    [180, 180],
                    t.center,
                ),
                Button::Back => ui.tile(ui.localized(m.back), [0, active], [384, 96], t.center),
                _ => {}
            }
        }
    }

    fn draw_lineup(&self, ui: &mut Surface<'_>, font: Option<&FontFace>) {
        let m = &self.model;
        ui.full(m.free_background);
        if self.mode == Mode::Partner {
            ui.picture(
                ui.localized(m.partner_title),
                center(self.data.partner[11], [904, 77]),
                [904, 77],
            );
        } else {
            ui.picture(ui.localized(m.free_title), [960, 162], [680, 77]);
        }
        let mut seats = vec![1];
        seats.extend(self.picked.iter().copied());
        if seats.len() < (if self.doubles { 4 } else { 2 })
            && !seats.contains(&self.preview)
            && self.enabled(Button::Actor(self.preview))
        {
            seats.push(self.preview);
        }
        let positions: &[i32] = if self.doubles {
            &[255, 635, 1285, 1665]
        } else {
            &[480, 1440]
        };
        for (j, (&id, &x)) in seats.iter().zip(positions).enumerate() {
            let idx = (id - 1) as usize;
            ui.cell(
                m.portraits,
                [224, (u32::from(id) + 1) * 260, 224, 260],
                [x, 407],
                [318, 369],
            );
            ui.picture(ui.localized(self.data.name_words[idx]), [x, 606], [168, 30]);
            if self.doubles {
                ui.label(font, &(j + 1).to_string(), [x, 220], 100, [255, 255, 255]);
            }
        }
        if self.mode == Mode::Free {
            ui.picture(m.versus, [960, 403], [250, 246]);
        }
        for t in &self.targets {
            let row = match t.action {
                Button::Actor(id) => u32::from(id) + 1,
                Button::Start => 16,
                Button::Toggle => {
                    if self.doubles {
                        15
                    } else {
                        0
                    }
                }
                _ => continue,
            };
            let col = if !self.enabled(t.action) {
                2
            } else {
                u32::from(t.action == self.focus)
            };
            ui.tile(m.portraits, [col, row], [224, 260], t.center);
        }
    }

    pub(super) fn draw(&self, ui: &mut Surface<'_>, font: Option<&FontFace>) {
        let m = &self.model;
        if let Some(page) = self.help {
            ui.full(ui.localized(m.help_first + m.help_stride * u16::from(page)));
            return;
        }
        let positions = match self.mode {
            Mode::Map => {
                self.draw_map(ui);
                &self.data.map[17..]
            }
            Mode::Partner => {
                self.draw_lineup(ui, font);
                &self.data.partner[12..]
            }
            Mode::Free => {
                self.draw_lineup(ui, font);
                &self.data.free[15..]
            }
        };
        let settings = ui.localized(m.settings);
        ui.cell(
            settings,
            [0, 450, 198, 75],
            center(positions[0], [198, 75]),
            [198, 75],
        );
        ui.cell(
            settings,
            [300, 450, 157, 75],
            center(positions[1], [157, 75]),
            [157, 75],
        );
        for target in &self.targets {
            match target.action {
                Button::Level(i) => ui.tile(
                    settings,
                    [u32::from(self.level == i), u32::from(i)],
                    [300, 75],
                    target.center,
                ),
                Button::Difficulty(i) => ui.tile(
                    settings,
                    [u32::from(self.difficulty == i), 4 - u32::from(i)],
                    [300, 75],
                    target.center,
                ),
                _ => {}
            }
            if target.action == self.focus {
                ui.outline(target.center, target.size.map(|v| v as u32))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extensions::island::scenario;

    fn fixture() -> (Model, Arc<Data>, State) {
        let model = Model {
            map_task: "map".into(),
            partner_task: "partner".into(),
            free_task: "free".into(),
            background: 1,
            markers: 2,
            ring: 3,
            calendar: 4,
            digits: 5,
            help_first: 6,
            help_stride: 1,
            help_button: 13,
            places: 14,
            back: 15,
            title: 16,
            settings: 17,
            free_background: 18,
            portraits: 19,
            free_title: 20,
            partner_title: 21,
            versus: 22,
            place_candidates: std::array::from_fn(|i| i as u8),
            free_slots: std::array::from_fn(|i| i as i8 - 1),
        };
        let data = Data {
            roster: vec![],
            partners: [2, 3, 4, 5, 6, 7, 8, 10, 11, 12, 13],
            name_words: [1; 15],
            map: std::array::from_fn(|n| [(n % 8) as i32 * 210, (n / 8) as i32 * 200]),
            free: [[0; 2]; 22],
            partner: [[0; 2]; 19],
        };
        let mut s = State::new();
        let t = Arc::make_mut(&mut s.tables);
        for k in [
            RESULT,
            MAP_RESULT,
            "game_level",
            "game_mode",
            "game_match",
            "game_place",
            "game_difficulty",
            "map_month_no",
            "map_day_no",
            "map_time_no",
            "うみ幼児化レベル",
        ] {
            t.symbols.insert(k.into(), t.symbols.len() as u16 + 1);
        }
        for name in [UNLOCKED, WON, "player_id", "player_entry"] {
            for n in 0..19 {
                t.symbols
                    .insert(format!("{name}[{n}]"), t.symbols.len() as u16 + 1);
            }
        }
        t.scenarios
            .extend([20, 65, 75, 85, 92, 103, 111, 123, 137, 159, 160]);
        (model, Arc::new(data), s)
    }

    #[test]
    fn grouped_dispatch_and_empty_phases() {
        let (_, _, mut s) = fixture();
        for age in 0..=2 {
            s.set_int(symbol(&s, "うみ幼児化レベル").unwrap(), age);
            assert_eq!(scenario(&s, 6, 5), Some(65 + age * 10));
        }
        for (id, phase, expected) in [
            (2, 0, 20),
            (7, 2, 92),
            (8, 3, 103),
            (9, 1, 111),
            (9, 8, 0),
            (10, 3, 123),
            (11, 7, 137),
            (12, 9, 159),
            (13, 0, 160),
            (13, 4, 0),
        ] {
            assert_eq!(scenario(&s, id, phase), Some(expected));
        }
        assert_eq!(scenario(&s, 14, 0), None);
    }

    #[test]
    fn free_confirmation_requires_distinct_unlocked_seats() {
        let (m, data, mut s) = fixture();
        let req = TaskRequest::from_body(&[4, 0]);
        for id in [2, 3] {
            s.set_int(element(&s, UNLOCKED, id).unwrap(), 1);
        }
        let mut p = Tennis::new(&m, data.clone(), Mode::Free, &req, &s).unwrap();
        p.focus = Button::Toggle;
        p.activate();
        assert!(!p.doubles);
        s.set_int(element(&s, UNLOCKED, 7).unwrap(), 1);
        let mut p = Tennis::new(&m, data, Mode::Free, &req, &s).unwrap();
        for b in [
            Button::Toggle,
            Button::Actor(2),
            Button::Actor(2),
            Button::Actor(3),
            Button::Actor(9),
            Button::Start,
        ] {
            p.focus = b;
            p.activate()
        }
        assert_eq!(p.picked, vec![2, 3]);
        assert_eq!(p.finish(&mut s), None);
        p.focus = Button::Actor(7);
        p.activate();
        assert_eq!(p.focus, Button::Start);
        p.handle(Command::Cancel);
        assert_eq!(p.picked, vec![2, 3]);
        p.handle(Command::Confirm);
        p.handle(Command::Confirm);
        assert_eq!(p.finish(&mut s), Some(None));
        assert_eq!(read(&s, "game_match"), Some(2));
        assert_eq!(read(&s, "game_mode"), Some(1));
        assert_eq!(
            crate::extensions::array(&s, "player_id")
                .take(4)
                .collect::<Vec<_>>(),
            [1, 2, 3, 7]
        );
    }

    #[test]
    fn map_back_never_returns_an_opponent_and_partner_requires_a_win() {
        let (m, data, mut s) = fixture();
        let mut body = [0; 18];
        body[0] = 4;
        body[2..4].copy_from_slice(&symbol(&s, RESULT).unwrap().to_le_bytes());
        let req = TaskRequest::from_body(&body);
        let mut p = Tennis::new(&m, data.clone(), Mode::Map, &req, &s).unwrap();
        p.handle(Command::Cancel);
        assert!(p.dismiss());
        assert_eq!(p.finish(&mut s), Some(None));
        assert_eq!(read(&s, MAP_RESULT), Some(99));
        assert_eq!(item(&s, "player_id", 2), Some(0));
        let mut p = Tennis::new(&m, data.clone(), Mode::Map, &req, &s).unwrap();
        p.handle(Command::Point {
            x: 502,
            y: 90,
            click: true,
        });
        assert_eq!(p.finish(&mut s), Some(Some(4)));
        assert_eq!(item(&s, "player_id", 2), Some(4));
        for id in [9, 11] {
            s.set_int(element(&s, WON, id).unwrap(), 1);
        }
        let mut p = Tennis::new(
            &m,
            data,
            Mode::Partner,
            &TaskRequest::from_body(&[3, 0]),
            &s,
        )
        .unwrap();
        assert_eq!(p.eligible, [11]);
        p.handle(Command::Confirm);
        assert_eq!(p.finish(&mut s), Some(None));
        assert_eq!(item(&s, "player_id", 1), Some(11));
    }
}
