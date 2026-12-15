//! Errors shared by every parsing layer.

use std::fmt;
use std::io;

/// Failure modes of container, image, font, script and save parsing.
#[derive(Debug)]
pub enum LucaError {
    /// The underlying reader failed.
    Io(io::Error),
    /// The bytes do not match the structure recorded for this field.
    Invalid(String),
    /// The entry exists in the index but stores no bytes.
    EmptyEntry,
    /// No entry or resource carries the requested name.
    NotFound,
    /// The container is recognised but its codec is not implemented yet.
    Unsupported(String),
}

impl fmt::Display for LucaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "i/o error: {error}"),
            Self::Invalid(reason) => write!(f, "invalid data: {reason}"),
            Self::EmptyEntry => f.write_str("entry is empty"),
            Self::NotFound => f.write_str("resource not found"),
            Self::Unsupported(what) => write!(f, "unsupported: {what}"),
        }
    }
}

impl std::error::Error for LucaError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for LucaError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}
