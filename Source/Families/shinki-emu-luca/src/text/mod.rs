//! Message window text: inline tags, layout and per-glyph reveal.

pub mod layout;
pub mod markup;
pub mod render;
pub mod select;

pub use layout::{
    Document, Layout, Line, Placed, PlacedRuby, PlacedRubySegment, Rgb, Style, TextFeed, Token,
    parse, wrap, wrap_at, wrap_with_ruby_at,
};
pub use select::{
    Rect, SelectAction, SelectInput, SelectItem, SelectKey, SelectMenu, SelectOutcome,
};
