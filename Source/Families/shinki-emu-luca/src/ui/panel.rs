//! Input-driven script panels. A pending task is completed exactly once,
//! after its own confirmation, never by a fabricated default result.
use super::modal::{Command, Surface};
use super::shop::Shop;
use crate::error::LucaError;
use crate::profile_model::BehaviorProfile;
use crate::task::TaskRequest;
use crate::text::render::FontFace;
use crate::vm::exec::decode_signed_label;
use crate::vm::state::State;

pub(crate) enum Panel {
    Island(crate::extensions::IslandScreen),
    Shop(Shop),
    List(Selector),
    Interlude(Interlude),
}

pub(crate) struct Selector {
    labels: Vec<String>,
    selected: usize,
    accepted: bool,
}

impl Selector {
    fn new(request: &TaskRequest) -> Result<Self, LucaError> {
        let data = request
            .arguments
            .get(8..)
            .ok_or_else(|| LucaError::Invalid("selector metadata".into()))?;
        let (text, _) = decode_signed_label(data)?;
        if text.is_empty() {
            return Err(LucaError::Invalid("empty selector".into()));
        }
        Ok(Self {
            labels: text.split("$d").map(str::to_owned).collect(),
            selected: 0,
            accepted: false,
        })
    }

    fn top(&self) -> usize {
        self.selected
            .saturating_sub(7)
            .min(self.labels.len().saturating_sub(15))
    }

    fn input(&mut self, command: Command) {
        if self.accepted {
            return;
        }
        let len = self.labels.len();
        match command {
            Command::Up => self.selected = (self.selected + len - 1) % len,
            Command::Down => self.selected = (self.selected + 1) % len,
            Command::Left => self.selected = self.selected.saturating_sub(15),
            Command::Right => self.selected = (self.selected + 15).min(len - 1),
            Command::Confirm => self.accepted = true,
            Command::Cancel => {
                if let Some(index) = self
                    .labels
                    .iter()
                    .position(|s| matches!(s.trim(), "戻る" | "Back" | "返回"))
                {
                    self.selected = index;
                    self.accepted = true;
                }
            }
            Command::Point { x, y, click } => {
                if (110..1810).contains(&x) && (60..1020).contains(&y) {
                    let row = self.top() + ((y - 60) / 64) as usize;
                    if row < len {
                        self.selected = row;
                        self.accepted = click;
                    }
                }
            }
        }
    }

    fn draw(&self, surface: &mut Surface<'_>, font: Option<&FontFace>) {
        let canvas = &mut surface.canvas;
        let sx = canvas.width as f32 / 1920.;
        let sy = canvas.height as f32 / 1080.;
        canvas.fill_rect(0, 0, canvas.width, canvas.height, [9, 18, 34, 241]);
        for (index, item) in self.labels.iter().enumerate().skip(self.top()).take(15) {
            let y = ((60 + (index - self.top()) * 64) as f32 * sy) as i32;
            if index == self.selected {
                canvas.fill_rect(
                    (110. * sx) as i32,
                    y,
                    (1700. * sx) as u32,
                    (62. * sy) as u32,
                    [28, 105, 147, 255],
                );
            }
            if let Some(font) = font {
                font.draw_text(canvas, item, (158. * sx) as i32, y + 4, [240, 248, 255], 1.);
            }
        }
    }
}

pub(crate) struct Interlude {
    background: u16,
    pages: Vec<u16>,
    at: usize,
}
impl Interlude {
    fn handle(&mut self, cmd: Command) {
        if self.at >= self.pages.len() {
            return;
        }
        match cmd {
            Command::Left | Command::Up => self.at = self.at.saturating_sub(1),
            Command::Right
            | Command::Down
            | Command::Confirm
            | Command::Point { click: true, .. } => self.at += 1,
            Command::Cancel | Command::Point { .. } => {}
        }
    }
    fn draw(&self, ui: &mut Surface<'_>) {
        ui.full(self.background);
        if let Some(page) = self.pages.get(self.at) {
            ui.full(ui.localized(*page));
        }
    }
}

impl Panel {
    pub(crate) fn open(
        profile: &BehaviorProfile,
        name: &str,
        req: &TaskRequest,
        state: &State,
    ) -> Result<Option<Self>, LucaError> {
        if let Some(model) = profile.island.as_ref()
            && let Some(page) = crate::extensions::IslandScreen::open(model, name, req, state)?
        {
            return Ok(Some(Self::Island(page)));
        }
        if let Some(shop) = &profile.shop
            && name == shop.task
        {
            return Ok(Some(Self::Shop(Shop::new(shop, state))));
        }
        if name == "DebugSelect" {
            return Selector::new(req).map(Self::List).map(Some);
        }
        if let Some(model) = &profile.interlude
            && name == model.task
        {
            let payload = req.payload();
            let [lo, hi, _, _] = payload.as_slice() else {
                return Err(LucaError::Invalid("interlude argument width".into()));
            };
            let mode = usize::from(u16::from_le_bytes([*lo, *hi]));
            let Some(&group) = model.groups.get(mode) else {
                return Ok(None);
            };
            let group = usize::from(group);
            let Some((&background, _)) = model.words.split_first() else {
                return Err(LucaError::NotFound);
            };
            let start = *model.words.get(group).ok_or(LucaError::NotFound)?;
            let end = *model.words.get(group + 1).ok_or(LucaError::NotFound)?;
            let pages = (start..end)
                .step_by(usize::from(model.language_stride))
                .collect();
            return Ok(Some(Self::Interlude(Interlude {
                background,
                pages,
                at: 0,
            })));
        }
        Ok(None)
    }

    pub(crate) fn reference(&self) -> [u16; 2] {
        match self {
            Self::Shop(shop) => shop.model.reference,
            _ => [1920, 1080],
        }
    }

    pub(crate) fn resume(&mut self,previous:&Self) {
        if let (Self::Island(next),Self::Island(last))=(self,previous) {next.resume(last)}
    }

    pub(crate) fn handle(&mut self, command: Command) {
        match self {
            Self::Island(page) => page.handle(command),
            Self::Shop(shop) => shop.handle(command),
            Self::List(menu) => menu.input(command),
            Self::Interlude(card) => card.handle(command),
        }
    }

    /// Outer Option indicates completion, inner Option is an optional result.
    pub(crate) fn finish(&self, state: &mut State) -> Option<Option<i32>> {
        match self {
            Self::Island(page) => page.finish(state),
            Self::Shop(shop) if shop.accepted => {
                shop.commit(state);
                Some(None)
            }
            Self::List(menu) if menu.accepted => Some(Some(menu.selected as i32)),
            Self::Interlude(card) if card.at >= card.pages.len() => Some(None),
            _ => None,
        }
    }

    pub(crate) fn draw(&self, surface: &mut Surface<'_>, font: Option<&FontFace>) {
        match self {
            Self::Island(page) => page.draw(surface, font),
            Self::Shop(shop) => shop.draw(surface),
            Self::List(menu) => menu.draw(surface, font),
            Self::Interlude(card) => card.draw(surface),
        }
    }
    pub(crate) fn dismiss(&self) -> bool {
        matches!(self,Self::Island(screen) if screen.dismiss())
    }
    pub(crate) fn retain(&self) -> bool {
        matches!(self,Self::Island(screen) if screen.retain())
    }
}
