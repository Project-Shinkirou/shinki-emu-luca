//! The island edition's own data contracts. Shared session code deals only
//! in semantic UI commands, completed tasks and ordinary visual surfaces.
use super::bindings::{Data, Layout};
use super::collection::{self, Collection};
use super::feed::{self, Feeding};
use super::tennis::{self, Tennis};
use crate::{
    LucaError,
    task::TaskRequest,
    text::render::FontFace,
    ui::modal::{Command, Surface},
    vm::state::State,
};
use serde::Deserialize;

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Model {
    pub collection: collection::Model,
    pub layout: Layout,
    pub tennis: tennis::Model,
    #[serde(skip)]
    pub(super) data: Option<std::sync::Arc<Data>>,
    pub feed: feed::Model,
}

impl Model {
    pub(crate) fn valid(&self) -> bool {
        self.feed.valid() && self.layout.valid() && self.tennis.valid() && self.collection.valid()
    }

    pub(crate) fn bind(&mut self, image: &crate::exe::ExeImage) -> Option<()> {
        self.data = Some(std::sync::Arc::new(self.layout.read(image)?));
        Some(())
    }
}

pub(crate) enum Screen {
    Collection(Box<Collection>),
    Feed(Box<Feeding>),
    Tennis(Box<Tennis>),
}

impl Screen {
    pub(crate) fn open(
        model: &Model,
        name: &str,
        req: &TaskRequest,
        s: &State,
    ) -> Result<Option<Self>, LucaError> {
        let unsupported =
            || LucaError::Invalid("missing island screen declaration or malformed operands".into());
        if let Some(mode) = model.collection.mode(name) {
            return Collection::new(
                &model.collection,
                model.data.as_ref().ok_or_else(unsupported)?.clone(),
                mode,
                req,
                s,
            )
            .map(Box::new)
            .map(Self::Collection)
            .map(Some)
            .ok_or_else(unsupported);
        }
        if name == model.feed.task {
            return Feeding::new(&model.feed, &req.payload(), s)
                .map(Box::new)
                .map(Self::Feed)
                .map(Some)
                .ok_or_else(unsupported);
        }
        if let Some(mode) = model.tennis.mode(name) {
            return Tennis::new(
                &model.tennis,
                model.data.as_ref().ok_or_else(unsupported)?.clone(),
                mode,
                req,
                s,
            )
            .map(Box::new)
            .map(Self::Tennis)
            .map(Some)
            .ok_or_else(unsupported);
        }
        Ok(None)
    }

    pub(crate) fn handle(&mut self, c: Command) {
        match self {
            Self::Collection(page) => page.handle(c),
            Self::Feed(page) => page.handle(c),
            Self::Tennis(page) => page.handle(c),
        }
    }

    pub(crate) fn dismiss(&self) -> bool {
        if let Self::Collection(page) = self {
            return page.dismiss();
        }
        matches!(self,Self::Tennis(page) if page.dismiss())
    }
    pub(crate) fn retain(&self) -> bool {
        match self {
            Self::Collection(page) => page.retain(),
            Self::Feed(page) => page.retain(),
            Self::Tennis(_) => false,
        }
    }

    pub(crate) fn finish(&self, s: &mut State) -> Option<Option<i32>> {
        match self {
            Self::Collection(page) => page.finish(s),
            Self::Feed(page) => page.finish(s),
            Self::Tennis(page) => page.finish(s),
        }
    }

    pub(crate) fn draw(&self, ui: &mut Surface<'_>, font: Option<&FontFace>) {
        match self {
            Self::Collection(page) => page.draw(ui, font),
            Self::Feed(page) => page.draw(ui),
            Self::Tennis(page) => page.draw(ui, font),
        }
    }

    pub(crate) fn resume(&mut self, previous: &Self) {
        if let (Self::Collection(next), Self::Collection(last)) = (self, previous) {
            next.resume(last);
        }
    }
}
