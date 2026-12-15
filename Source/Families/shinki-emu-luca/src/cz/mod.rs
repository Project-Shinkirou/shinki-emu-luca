//! `CZ#` image containers: header parsing, version dispatch and the bounded
//! cache of decoded results.

pub mod cache;
pub mod decode;
pub mod header;
mod palette;

pub use cache::{CacheStats, ImageCache, ImageKey};
pub use decode::{Image, decode};
pub use header::{CzHeader, CzVersion, parse_header};
