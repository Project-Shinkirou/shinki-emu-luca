//! The selection map, deck editor and encyclopedia operate on the same
//! script banks. Never manufacture entries for an empty roster or deck.
mod render;
#[cfg(test)]
mod tests;
use super::{
    ACQUISITIONS, CAPTURE_LIST, RANKS,
    bindings::{Data, Point},
    deck_name,
};
use crate::{
    extensions::{array, element, item, read, symbol},
    task::TaskRequest,
    ui::modal::{Command, Target},
    vm::state::State,
};
use serde::Deserialize;
use std::{collections::BTreeSet, sync::Arc};

const OPPONENT: &str = "島モンファイトバトルの相手";
const ENEMY: &str = "enemy_id";
const MAP_RESULT: &str = "マップ選択決定";
const EVENT: &str = "イベント戻り値";
const DECK_INDEX: &str = "player_select_deck_index";
const MAP_LIST: &str = "map_character_list";
const TUTORIAL: &str = "SFIGHT_TUTORIAL_BATTLE";
const SORT: &str = "shimamon_editdeck_sorttype";
const OWNED: &str = "SFIGHT_LIBRARY_FLAG_STATE_GET";
const VIEWED: &str = "SFIGHT_LIBRARY_FLAG_STATE_SHOW";
const BAITS: &str = "SFIGHT_LIBRARY_FEED_FLAG_INDEX";
const SEEN_BAITS: &str = "SFIGHT_LIBRARY_FEED_STATE_SHOW";

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Model {
    map_task: String,
    versus_task: String,
    deck_task: String,
    rank_task: String,
    field: u16,
    roster: u16,
    map_buttons: [u16; 5],
    common: u16,
    return_button: u16,
    help_button: u16,
    help_sheets: [u16; 6],
    help_counts: [u8; 6],
    settings: u16,
    fight: u16,
    edit: u16,
    apply: u16,
    sort: u16,
    slots: u16,
    decks: u16,
    chosen: u16,
    card_base: u16,
    card_stride: u16,
    card_count: u16,
    empty: u16,
    ranking: u16,
    line: u16,
    mine: u16,
    rank_digits: u16,
    library_tabs: u16,
    library_new: u16,
    baits: u16,
    bait_bg: u16,
    versus: u16,
    splash: u16,
    versus_names: u16,
    roster_grid: [Point; 10],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Map,
    Versus,
    Deck,
    Rank,
}

impl Model {
    pub(super) fn valid(&self) -> bool {
        let names = [
            &self.map_task,
            &self.deck_task,
            &self.rank_task,
            &self.versus_task,
        ];
        names.iter().all(|n| !n.is_empty())
            && names.into_iter().collect::<BTreeSet<_>>().len() == 4
            && self.help_counts.iter().all(|&n| (1..=16).contains(&n))
            && (1..=512).contains(&self.card_count)
            && self.card_stride == 4
            && self
                .card_stride
                .checked_mul(self.card_count)
                .and_then(|n| self.card_base.checked_add(n))
                .is_some()
            && self
                .roster_grid
                .iter()
                .all(|&[x, y]| (0..1920).contains(&x) && (0..1080).contains(&y))
    }

    pub(super) fn mode(&self, name: &str) -> Option<Mode> {
        [
            (Mode::Map, &self.map_task),
            (Mode::Versus, &self.versus_task),
            (Mode::Deck, &self.deck_task),
            (Mode::Rank, &self.rank_task),
        ]
        .into_iter()
        .find_map(|(mode, key)| (name == key).then_some(mode))
    }

    fn card(&self, id: u16, icon: bool) -> Option<u16> {
        if id == 0 && icon {
            return Some(self.empty);
        }
        if !(1..=self.card_count).contains(&id) {
            return None;
        }
        Some(self.card_base + (id - 1) * self.card_stride + if icon { 3 } else { 0 })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Page {
    Field,
    Versus,
    Deck,
    Edit,
    Ranks,
    Library(bool),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Button {
    Enemy(i32),
    Deck,
    Library(bool),
    Ranks,
    Help,
    Back,
    Prev,
    Next,
    Pick(usize),
    Edit,
    Start,
    Save,
    Sort,
    Slot(usize),
    Card(u16),
    Entry(u16),
    Mine,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Exit {
    Close,
    Back,
    Enemy(i32),
    Dialogue(i32),
    Start,
}

#[derive(Clone)]
struct Editor {
    deck: usize,
    slot: usize,
    saved: [[u16; 3]; 3],
    draft: [u16; 3],
    sort: i32,
    dirty: bool,
}

impl Editor {
    fn load(s: &State, limit: u16) -> Option<Self> {
        let deck = usize::try_from(read(s, DECK_INDEX)?)
            .ok()
            .filter(|&n| n < 3)
            .unwrap_or(0);
        let mut saved = [[0; 3]; 3];
        for (i, row) in saved.iter_mut().enumerate() {
            for (j, entry) in row.iter_mut().enumerate() {
                let v = read(s, &deck_name(i as i32 + 1, j as i32 + 1))?;
                *entry = u16::try_from(v).ok().filter(|&x| x <= limit).unwrap_or(0);
            }
        }
        Some(Self {
            deck,
            slot: 0,
            draft: saved[deck],
            saved,
            sort: read(s, SORT)?,
            dirty: false,
        })
    }

    fn select(&mut self, n: usize) {
        self.deck = n;
        self.draft = self.saved[n];
        self.slot = 0;
        self.dirty = true;
    }

    fn put(&mut self, id: u16) {
        if id != 0
            && let Some(other) = self.draft.iter().position(|&v| v == id)
        {
            self.draft.swap(other, self.slot);
        } else {
            self.draft[self.slot] = id;
        }
        self.slot = (self.slot + 1) % 3;
    }

    fn commit(&self, changes: &mut Vec<(u16, i32)>, s: &State) -> Option<()> {
        if self.dirty {
            changes.push((symbol(s, DECK_INDEX)?, self.deck as i32));
            changes.push((symbol(s, SORT)?, self.sort));
            for (i, row) in self.saved.iter().enumerate() {
                for (j, &id) in row.iter().enumerate() {
                    changes.push((
                        symbol(s, &deck_name(i as i32 + 1, j as i32 + 1))?,
                        i32::from(id),
                    ));
                }
            }
        }
        Some(())
    }
}

pub(crate) struct Collection {
    model: Model,
    data: Arc<Data>,
    mode: Mode,
    page: Page,
    tutorial: bool,
    editor: Editor,
    focus: Button,
    help: Option<(usize, u8)>,
    offset: usize,
    exit: Option<Exit>,
    enemies: Vec<i32>,
    ranks: Vec<i32>,
    owned: Vec<u16>,
    encountered: BTreeSet<(bool, u16)>,
    viewed: BTreeSet<(bool, u16)>,
    fresh: BTreeSet<(bool, u16)>,
    enemy: i32,
    detail: Option<u16>,
}

fn cards(s: &State, max: u16) -> Option<Vec<u16>> {
    let mut result = Vec::new();
    element(s, CAPTURE_LIST, 0)?;
    let found: BTreeSet<_> = array(s, CAPTURE_LIST)
        .filter_map(|v| u16::try_from(v).ok())
        .filter(|id| (1..=max).contains(id))
        .collect();
    for id in array(s, ACQUISITIONS)
        .filter_map(|v| u16::try_from(v).ok())
        .chain(found.iter().copied())
    {
        if found.contains(&id) && !result.contains(&id) {
            result.push(id)
        }
    }
    Some(result)
}

impl Collection {
    pub(super) fn new(
        model: &Model,
        data: Arc<Data>,
        mode: Mode,
        req: &TaskRequest,
        s: &State,
    ) -> Option<Self> {
        let payload = req.payload();
        let tutorial = mode == Mode::Deck && payload == [2, 0];
        let (page, focus, exit) = match (mode, payload.as_slice()) {
            (Mode::Map, body)
                if body.len() == 16 && req.result_variable()? == symbol(s, MAP_RESULT)? =>
            {
                (Page::Field, Button::Deck, None)
            }
            (Mode::Versus, [0, 0, 0, 0, 0, 0]) => (Page::Versus, Button::Back, Some(Exit::Close)),
            (Mode::Rank, [10, 0]) => (Page::Ranks, Button::Back, None),
            (Mode::Deck, [0 | 2, 0]) => (
                Page::Deck,
                Button::Edit,
                tutorial.then_some(Exit::Dialogue(32)),
            ),
            _ => return None,
        };
        for key in [ENEMY, OPPONENT, MAP_RESULT, EVENT, TUTORIAL] {
            symbol(s, key)?;
        }
        let roster_len = data.roster.len() as i32;
        let mut enemies = Vec::new();
        if read(s, TUTORIAL)? != 0 {
            enemies.push(6);
        } else {
            element(s, MAP_LIST, 0)?;
            for id in array(s, MAP_LIST).filter(|n| (2..=roster_len).contains(n)) {
                if !enemies.contains(&id) {
                    enemies.push(id)
                }
            }
        }
        let ranks = array(s, RANKS)
            .map(|n| if (1..=roster_len).contains(&n) { n } else { 0 })
            .collect();
        let mut encountered = BTreeSet::new();
        let mut viewed = BTreeSet::new();
        for (bait, bank, seen, count) in [
            (false, OWNED, VIEWED, model.card_count),
            (true, BAITS, SEEN_BAITS, 20),
        ] {
            for n in 1..=count {
                let idx = i32::from(n) - 1;
                if item(s, bank, idx)? != 0 {
                    encountered.insert((bait, n));
                }
                if item(s, seen, idx)? != 0 {
                    viewed.insert((bait, n));
                }
            }
        }
        let focus = if page == Page::Field {
            enemies.first().copied().map_or(focus, Button::Enemy)
        } else {
            focus
        };
        let editor = Editor::load(s, model.card_count)?;
        Some(Self {
            model: model.clone(),
            data,
            mode,
            page,
            tutorial,
            editor,
            focus,
            help: None,
            offset: 0,
            exit,
            enemies,
            ranks,
            owned: cards(s, model.card_count)?,
            encountered,
            viewed,
            fresh: BTreeSet::new(),
            enemy: read(s, ENEMY)?,
            detail: None,
        })
    }

    pub(super) fn resume(&mut self, previous: &Self) {
        if !self.tutorial || !previous.tutorial || !matches!(previous.exit, Some(Exit::Dialogue(_)))
        {
            return;
        }
        self.page = previous.page;
        self.focus = previous.focus;
        self.editor = previous.editor.clone();
        self.offset = previous.offset;
        self.exit = None;
    }
    fn inventory(&self) -> Vec<u16> {
        let mut values = self.owned.clone();
        match self.editor.sort {
            1 => values.sort_unstable(),
            2 => values.sort_unstable_by(|x, y| y.cmp(x)),
            _ => {}
        }
        values.insert(0, 0);
        values
    }

    fn paging(&self) -> (usize, usize) {
        match self.page {
            Page::Field => (self.enemies.len(), self.model.roster_grid.len()),
            Page::Edit => (self.owned.len() + 1, 6),
            Page::Ranks => (self.ranks.len(), 6),
            Page::Library(b) => (
                if b {
                    20
                } else {
                    usize::from(self.model.card_count)
                },
                10,
            ),
            _ => (0, 1),
        }
    }
    fn targets(&self) -> Vec<Target<Button>> {
        let mut list = Vec::new();
        let mut add = |action, center, size| {
            list.push(Target {
                action,
                center,
                size,
            })
        };
        let (n, page) = self.paging();
        let small = [220, 187];
        match self.page {
            Page::Field => {
                for (i, &id) in self.enemies.iter().skip(self.offset).take(page).enumerate() {
                    add(Button::Enemy(id), self.model.roster_grid[i], [290, 244]);
                }
                for (i, key) in [
                    Button::Deck,
                    Button::Library(false),
                    Button::Ranks,
                    Button::Help,
                    Button::Back,
                ]
                .into_iter()
                .enumerate()
                {
                    add(
                        key,
                        [[136, 969], [386, 969], [637, 969], [1540, 969], [1797, 969]][i],
                        small,
                    )
                }
            }
            Page::Deck => {
                for i in 0..3 {
                    add(Button::Pick(i), [960, 165 + 335 * i as i32], [1008, 334])
                }
                add(Button::Edit, [1797, 489], small);
                add(Button::Start, [1714, 898], [360, 264]);
                add(Button::Help, [134, 969], small);
                add(Button::Back, [1797, 100], small);
            }
            Page::Edit => {
                for i in 0..3 {
                    add(Button::Slot(i), [335 + 505 * i as i32, 449], [483, 640])
                }
                for (i, &id) in self
                    .inventory()
                    .iter()
                    .skip(self.offset)
                    .take(page)
                    .enumerate()
                {
                    add(Button::Card(id), [247 + 285 * i as i32, 929], [280, 186])
                }
                add(Button::Help, [1750, 120], small);
                add(Button::Sort, [1811, 385], [192, 215]);
                add(Button::Save, [1786, 687], small);
                add(Button::Back, [140, 60], [180, 110]);
            }
            Page::Ranks => {
                add(Button::Mine, [190, 312], [352, 174]);
                add(Button::Back, [1791, 976], small);
                add(Button::Help, [1788, 115], small);
            }
            Page::Library(b) => {
                for j in 0..page {
                    let id = (j + self.offset + 1) as u16;
                    if id as usize > n {
                        break;
                    }
                    add(
                        Button::Entry(id),
                        [212 + 307 * (j % 5) as i32, 320 + 348 * (j / 5) as i32],
                        [289, 312],
                    );
                }
                add(Button::Library(false), [1728, 360], [352, 174]);
                add(Button::Library(true), [1728, 550], [352, 174]);
                add(Button::Back, [1797, 965], small);
                if !b {
                    add(Button::Help, [1797, 115], small);
                }
            }
            Page::Versus => {}
        }
        if n > page {
            let (left, right, y) = match self.page {
                Page::Field => (860, 1100, 976),
                Page::Edit => (47, 1870, 924),
                Page::Library(_) => (609, 927, 965),
                _ => (1708, 1855, 551),
            };
            add(Button::Prev, [left, y], [92, 122]);
            add(Button::Next, [right, y], [92, 122]);
        }
        list
    }

    fn change(&mut self, page: Page, focus: Button) {
        self.page = page;
        self.focus = focus;
        self.offset = 0;
        self.detail = None;
    }

    fn back(&mut self) {
        if self.detail.take().is_some() {
            return;
        }
        match self.page {
            Page::Edit => {
                self.editor.draft = self.editor.saved[self.editor.deck];
                self.change(Page::Deck, Button::Edit)
            }
            Page::Ranks if self.mode == Mode::Map => self.change(Page::Field, Button::Ranks),
            Page::Deck if self.mode == Mode::Map => self.change(Page::Field, Button::Deck),
            Page::Library(_) => self.change(Page::Field, Button::Library(false)),
            Page::Ranks => self.exit = Some(Exit::Close),
            _ => self.exit = Some(Exit::Back),
        }
    }

    fn dialogue(&mut self, code: i32) {
        if self.tutorial {
            self.exit = Some(Exit::Dialogue(code))
        }
    }

    fn activate(&mut self) {
        match self.focus {
            Button::Help => {
                let sheet = match self.page {
                    Page::Field => 0,
                    Page::Deck => 1,
                    Page::Edit => 2,
                    Page::Ranks => 3,
                    Page::Library(_) => 4,
                    Page::Versus => return,
                };
                self.help = Some((sheet, 0));
            }
            Button::Prev | Button::Next => {
                let (n, size) = self.paging();
                let pages = n.div_ceil(size).max(1);
                let delta = if self.focus == Button::Next {
                    1
                } else {
                    pages - 1
                };
                self.offset = (self.offset / size + delta) % pages * size;
            }
            Button::Back => self.back(),
            Button::Deck => self.change(Page::Deck, Button::Edit),
            Button::Ranks => self.change(Page::Ranks, Button::Mine),
            Button::Mine => {
                if let Some(pos) = self.ranks.iter().position(|&n| n == 1) {
                    self.offset = pos / 6 * 6;
                }
            }
            Button::Library(b) => self.change(Page::Library(b), Button::Entry(1)),
            Button::Entry(id) => {
                let Page::Library(b) = self.page else { return };
                if self.encountered.contains(&(b, id)) {
                    self.detail = Some(id);
                    if !self.viewed.contains(&(b, id)) {
                        self.fresh.insert((b, id));
                    }
                }
            }
            Button::Enemy(id) => {
                if self.enemies.contains(&id) {
                    self.exit = Some(Exit::Enemy(id));
                }
            }
            Button::Pick(i) => self.editor.select(i),
            Button::Edit => {
                self.change(Page::Edit, Button::Slot(0));
                self.editor.slot = 0;
                self.dialogue(36);
            }
            Button::Sort => {
                self.editor.sort = (self.editor.sort.rem_euclid(3) + 1) % 3;
                self.offset = 0;
            }
            Button::Slot(i) => {
                self.editor.slot = i;
                self.focus = Button::Card(self.inventory()[self.offset]);
                self.dialogue(37);
            }
            Button::Card(id) => {
                if id == 0 || self.owned.contains(&id) {
                    self.editor.put(id);
                    self.focus = Button::Slot(self.editor.slot);
                }
            }
            Button::Save => {
                self.editor.saved[self.editor.deck] = self.editor.draft;
                self.editor.dirty = true;
                let filled = self.editor.draft.iter().any(|v| *v != 0);
                self.change(
                    Page::Deck,
                    if filled { Button::Start } else { Button::Edit },
                );
                if filled {
                    self.dialogue(38)
                }
            }
            Button::Start => {
                let usable = self.editor.saved[self.editor.deck]
                    .iter()
                    .any(|id| self.owned.contains(id));
                if !usable {
                    self.focus = Button::Edit;
                    self.dialogue(33);
                } else if self.mode == Mode::Map {
                    self.back()
                } else {
                    self.editor.dirty = true;
                    self.exit = Some(Exit::Start)
                }
            }
        }
    }

    pub(super) fn handle(&mut self, c: Command) {
        if self.exit.is_some() {
            return;
        }
        if let Some((k, i)) = self.help {
            self.help = match c {
                Command::Cancel => None,
                Command::Left
                | Command::Up
                | Command::Point {
                    x: ..=959,
                    click: true,
                    ..
                } => Some((k, i.saturating_sub(1))),
                Command::Right
                | Command::Down
                | Command::Confirm
                | Command::Point { click: true, .. } => {
                    (i + 1 < self.model.help_counts[k]).then_some((k, i + 1))
                }
                _ => self.help,
            };
            return;
        }
        if self.detail.is_some() {
            if matches!(
                c,
                Command::Cancel | Command::Confirm | Command::Point { click: true, .. }
            ) {
                self.detail = None
            }
            return;
        }
        if self.page == Page::Ranks
            && matches!(c, Command::Left | Command::Right)
            && self.ranks.len() > 6
        {
            self.focus = if c == Command::Left {
                Button::Prev
            } else {
                Button::Next
            };
            self.activate();
            return;
        }
        match c {
            Command::Cancel => self.back(),
            Command::Confirm => self.activate(),
            _ => {
                if let Some(next) = Target::focus(&self.targets(), self.focus, c) {
                    self.focus = next;
                    if matches!(c, Command::Point { click: true, .. }) {
                        self.activate()
                    }
                }
            }
        }
    }

    pub(super) fn dismiss(&self) -> bool {
        self.mode == Mode::Deck && self.exit == Some(Exit::Back)
    }
    pub(super) fn retain(&self) -> bool {
        self.mode == Mode::Versus || matches!(self.exit, Some(Exit::Dialogue(_)))
    }

    pub(super) fn finish(&self, s: &mut State) -> Option<Option<i32>> {
        let decision = self.exit?;
        let mut changes = Vec::new();
        self.editor.commit(&mut changes, s)?;
        for &(bait, id) in &self.fresh {
            changes.push((
                element(s, if bait { SEEN_BAITS } else { VIEWED }, i32::from(id) - 1)?,
                1,
            ))
        }
        let result = match decision {
            Exit::Close => None,
            Exit::Back if self.mode == Mode::Map => Some(99),
            Exit::Back => {
                changes.push((symbol(s, MAP_RESULT)?, 99));
                None
            }
            Exit::Enemy(id) => {
                for name in [ENEMY, OPPONENT] {
                    changes.push((symbol(s, name)?, id))
                }
                Some(98)
            }
            Exit::Dialogue(code) => {
                changes.push((symbol(s, EVENT)?, code));
                None
            }
            Exit::Start => {
                changes.push((symbol(s, EVENT)?, 0));
                None
            }
        };
        for (key, value) in changes {
            s.set_int(key, value);
        }
        Some(result)
    }
}
