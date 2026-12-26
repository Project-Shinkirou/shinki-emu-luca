//! Executable-selected script extensions. The expression grammar and task
//! framing stay independent of the set of game-specific functions.
mod island;
pub use island::bindings::Layout as IslandLayout;
pub use island::panels::Model as IslandModel;
pub(crate) use island::panels::Screen as IslandScreen;

use crate::vm::state::State;
use serde::Deserialize;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Extension {
    Island,
}

impl Extension {
    /// A placeholder has no result. Only a registered handler may decide
    /// a match or write an acquisition into the script's inventory.
    pub(crate) fn placeholder(self, name: &str) -> Option<&'static str> {
        match self {
            Self::Island => island::placeholder(name),
        }
    }

    pub(crate) fn read_labels(
        self,
        tables: &mut crate::vm::tables::ScriptTables,
        resources: &crate::profile::ResourceIndex,
        profile: &crate::script::profile::ScriptProfile,
    ) -> Result<(), crate::error::LucaError> {
        match self {
            Self::Island => island::read_labels(tables, resources, profile),
        }
    }

    pub(crate) fn query(self, state: &State, name: &str, args: &[i32]) -> Option<i32> {
        match self {
            Self::Island => island::query(state, name, args),
        }
    }

    pub(crate) fn assign(self, state: &mut State, name: &str, args: &[i32]) -> Option<i32> {
        match self {
            Self::Island => island::assign(state, name, args),
        }
    }

    pub(crate) fn notify(self, state: &mut State, task: &str, body: &[u8]) -> bool {
        match self {
            Self::Island => island::notify(state, task, body),
        }
    }
}

fn symbol(state: &State, name: &str) -> Option<u16> {
    state.tables.symbols.get(name).copied()
}

fn read(state: &State, name: &str) -> Option<i32> {
    Some(state.int(symbol(state, name)?))
}

fn write(state: &mut State, name: &str, value: i32) -> Option<i32> {
    let id = symbol(state, name)?;
    state.set_int(id, value);
    Some(value)
}

/// Resolve the full name so an invalid index cannot spill into the next bank.
fn element(state: &State, bank: &str, index: i32) -> Option<u16> {
    if index < 0 {
        return None;
    }
    symbol(state, &format!("{bank}[{index}]"))
}

fn item(state: &State, bank: &str, index: i32) -> Option<i32> {
    Some(state.int(element(state, bank, index)?))
}

fn array<'a>(state: &'a State, bank: &'a str) -> impl Iterator<Item = i32> + 'a {
    (0..).map_while(move |index| item(state, bank, index))
}
