//! Message window text: inline tags, layout and per-glyph reveal.

pub mod layout;
pub mod select;

pub use layout::{
    Document, Layout, Line, Placed, PlacedRuby, Rgb, Style, TextFeed, Token, parse, wrap, wrap_at,
};
pub use select::{
    Rect, SelectAction, SelectInput, SelectItem, SelectKey, SelectMenu, SelectOutcome,
};
