use super::{Button, Collection, Page, Point};
use crate::{text::render::FontFace, ui::modal::Surface};

fn portrait(id: i32, full: bool) -> Option<u32> {
    Some(match id {
        1..=12 => id as u32 - 1,
        13 if full => 22,
        14 if full => 21,
        13 | 14 => return None,
        15 | 16 | 26..=28 => 13,
        20..=22 => 14,
        23..=25 => 15,
        17..=19 | 29..=34 => 12,
        35 => 20,
        36 => 19,
        37 => 18,
        38 => {
            if full {
                23
            } else {
                21
            }
        }
        _ => return None,
    })
}

fn strip(ui: &mut Surface<'_>, word: u16, focus: bool, center: Point) {
    ui.tile(
        ui.localized(word),
        [u32::from(focus), 0],
        [220, 187],
        center,
    );
}

impl Collection {
    fn name(&self, id: i32) -> &str {
        id.checked_sub(1)
            .and_then(|i| usize::try_from(i).ok())
            .and_then(|j| self.data.roster.get(j))
            .map_or("", String::as_str)
    }
    fn face(&self, ui: &mut Surface<'_>, id: i32, center: Point, width: u32) {
        let Some(tile) = portrait(id, true) else {
            return;
        };
        ui.cell(
            self.model.ranking,
            [tile % 4 * 130, tile / 4 * 129, 130, 129],
            center,
            [width, width],
        );
    }
    fn card(&self, ui: &mut Surface<'_>, id: u16, center: Point, size: [u32; 2], icon: bool) {
        if let Some(word) = self.model.card(id, icon) {
            ui.picture(ui.localized(word), center, size)
        }
    }
    fn food(&self, ui: &mut Surface<'_>, id: u16, center: Point, width: u32) {
        let k = u32::from(id);
        for sheet in [self.model.bait_bg, self.model.baits] {
            ui.cell(
                ui.localized(sheet),
                [(k % 3) * 248, (k / 3) * 246, 248, 246],
                center,
                [width, width],
            )
        }
    }

    fn field(&self, ui: &mut Surface<'_>, font: Option<&FontFace>) {
        let m = &self.model;
        ui.full(m.field);
        for target in self.targets() {
            if let Button::Enemy(id) = target.action {
                let [x, y] = target.center;
                if let Some(cell) = portrait(id, false) {
                    ui.tile(m.roster, [cell % 4, cell / 4], [136, 199], [x, y - 17]);
                }
                ui.label(font, self.name(id), [x, y + 104], 286, [14, 32, 54]);
                continue;
            }
            let index = match target.action {
                Button::Deck => 0,
                Button::Library(_) => 1,
                Button::Ranks => 2,
                Button::Help => 3,
                Button::Back => 4,
                _ => continue,
            };
            strip(
                ui,
                m.map_buttons[index],
                target.action == self.focus,
                target.center,
            )
        }
    }

    fn versus(&self, ui: &mut Surface<'_>, font: Option<&FontFace>) {
        ui.full(self.model.splash);
        for (id, x, y) in [(1, 520, 293), (self.enemy, 1400, 781)] {
            self.face(ui, id, [x, y - 60], 308);
            ui.picture(self.model.versus_names, [x, y + 152], [520, 112]);
            ui.label(font, self.name(id), [x, y + 152], 460, [255, 255, 255]);
        }
        ui.picture(self.model.versus, [960, 540], [344, 600]);
    }

    fn ranks(&self, ui: &mut Surface<'_>, font: Option<&FontFace>) {
        let m = &self.model;
        ui.full(m.common);
        for (i, &id) in self.ranks.iter().skip(self.offset).take(6).enumerate() {
            let n = self.offset + i;
            let y = 101 + i as i32 * 174;
            ui.picture(m.line, [960, y], [1120, 174]);
            if id == 0 {
                continue;
            }
            ui.number(m.rank_digits, [48, 60], [510, y], n as u32 + 1);
            self.face(ui, id, [742, y], 128);
            ui.label(font, self.name(id), [1160, y], 640, [34, 30, 20]);
            if id == 1 {
                ui.outline([960, y], [1115, 166]);
            }
        }
        ui.tile(
            ui.localized(m.mine),
            [0, u32::from(self.focus == Button::Mine)],
            [352, 174],
            [190, 312],
        );
    }

    fn library(&self, ui: &mut Surface<'_>, font: Option<&FontFace>, bait: bool) {
        let m = &self.model;
        ui.full(m.common);
        for target in self.targets() {
            let [x, y] = target.center;
            match target.action {
                Button::Library(tab) => {
                    let row = u32::from(tab) * 2 + u32::from(tab == bait);
                    ui.tile(ui.localized(m.library_tabs), [0, row], [352, 174], [x, y]);
                }
                Button::Entry(id) => {
                    let key = (bait, id);
                    if !self.encountered.contains(&key) {
                        ui.label(font, "?", [x, y], 260, [255, 255, 255]);
                        continue;
                    }
                    if bait {
                        self.food(ui, id, [x, y], 247)
                    } else {
                        self.card(ui, id, [x, y], [208, 306], false)
                    }
                    if !self.viewed.contains(&key) && !self.fresh.contains(&key) {
                        ui.picture(m.library_new, [x + 96, y - 110], [88, 61]);
                    }
                }
                _ => {}
            }
        }
        ui.scrollbar([768, 888], 1000, self.paging().0, self.offset);
    }

    fn deck(&self, ui: &mut Surface<'_>, font: Option<&FontFace>) {
        let m = &self.model;
        ui.full(m.common);
        for (i, row) in self.editor.saved.iter().enumerate() {
            let chosen = i == self.editor.deck;
            let selected = self.focus == Button::Pick(i);
            let y = 165 + (i as i32) * 335;
            let frame = if chosen {
                1
            } else if selected {
                2
            } else {
                0
            };
            ui.tile(m.decks, [0, frame], [1008, 336], [960, y]);
            ui.label(font, &(i + 1).to_string(), [516, y], 80, [58, 53, 32]);
            for (j, &id) in row.iter().enumerate() {
                self.card(ui, id, [695 + 285 * j as i32, y], [274, 180], true);
            }
            if chosen {
                ui.picture(m.chosen, [1474, y], [120, 96]);
            }
        }
        strip(ui, m.edit, self.focus == Button::Edit, [1797, 489]);
        ui.tile(
            ui.localized(m.fight),
            [0, u32::from(self.focus == Button::Start)],
            [360, 264],
            [1714, 898],
        );
    }

    fn edit(&self, ui: &mut Surface<'_>) {
        let m = &self.model;
        ui.full(m.common);
        ui.picture(m.slots, [838, 457], [1600, 720]);
        ui.picture(m.settings, [960, 937], [1920, 286]);
        for (slot, &id) in self.editor.draft.iter().enumerate() {
            let p = [335 + 505 * (slot as i32), 449];
            self.card(ui, id, p, [424, 625], false);
            if slot == self.editor.slot {
                ui.outline(p, [441, 632]);
            }
        }
        for (i, id) in self
            .inventory()
            .into_iter()
            .skip(self.offset)
            .take(6)
            .enumerate()
        {
            let x = 247 + i as i32 * 285;
            self.card(ui, id, [x, 929], [280, 186], true);
            if id != 0 && self.editor.draft.contains(&id) {
                ui.picture(m.chosen, [x + 86, 868], [76, 61]);
            }
        }
        ui.picture(ui.localized(m.sort), [1811, 385], [177, 215]);
        strip(ui, m.apply, self.focus == Button::Save, [1786, 687]);
        ui.scrollbar([960, 1050], 1556, self.owned.len() + 1, self.offset);
    }

    pub(in crate::extensions::island) fn draw(
        &self,
        ui: &mut Surface<'_>,
        font: Option<&FontFace>,
    ) {
        match self.page {
            Page::Field => self.field(ui, font),
            Page::Versus => self.versus(ui, font),
            Page::Ranks => self.ranks(ui, font),
            Page::Library(bait) => self.library(ui, font, bait),
            Page::Deck => self.deck(ui, font),
            Page::Edit => self.edit(ui),
        }
        let m = &self.model;
        for t in self.targets() {
            let active = t.action == self.focus;
            match t.action {
                Button::Back if self.page == Page::Edit => {
                    ui.cell(
                        ui.localized(m.return_button),
                        [220 * u32::from(active), 0, 220, 187],
                        t.center,
                        [130, 110],
                    );
                }
                Button::Back if self.page != Page::Field => {
                    strip(ui, m.return_button, active, t.center)
                }
                Button::Help if self.page != Page::Field => {
                    strip(ui, m.help_button, active, t.center)
                }
                Button::Prev | Button::Next => ui.label(
                    font,
                    if t.action == Button::Prev { "<" } else { ">" },
                    t.center,
                    88,
                    [255, 251, 220],
                ),
                _ => {}
            }
            if active {
                ui.outline(t.center, t.size.map(|v| v as u32))
            }
        }
        if let Some(id) = self.detail {
            ui.full(m.common);
            if self.page == Page::Library(true) {
                self.food(ui, id, [960, 540], 584)
            } else {
                self.card(ui, id, [960, 540], [606, 893], false)
            }
        }
        if let Some((k, n)) = self.help {
            ui.tile(
                ui.localized(m.help_sheets[k]),
                [0, u32::from(n)],
                [1920, 1080],
                [960, 540],
            );
        }
    }
}
