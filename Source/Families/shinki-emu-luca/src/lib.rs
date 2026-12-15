//! LUCA System engine core.
//!
//! Parsing layers take `&[u8]` or `impl Read + Seek` and return [`LucaError`].
//! Presentation layers own their state and hand out frame indices instead of
//! borrows, so nothing here carries a lifetime into the host.

pub mod audio;
pub mod cz;
pub mod error;
pub mod family;
#[cfg(any(test, feature = "fixtures"))]
pub mod fixtures;
pub mod font;
pub mod native;
pub mod pak;
pub mod profile;
pub mod save;
pub mod scene;
pub mod script;
pub mod session;
pub mod text;
pub mod vm;

pub use error::LucaError;
pub use native::shinki_emu_query;

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    /// Guards against the engine crate drifting back into another repository or
    /// another workspace: this crate must be a member of its own standalone
    /// workspace and must not point at any foreign checkout.
    #[test]
    fn workspace_builds_standalone() {
        assert_eq!(env!("CARGO_PKG_NAME"), "shinki-emu-luca");

        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let root = workspace_root(manifest_dir)
            .expect("crate must live inside a workspace that declares itself");

        let manifest = std::fs::read_to_string(root.join("Cargo.toml"))
            .expect("workspace manifest must be readable");
        assert!(
            manifest.contains("Source/Families/shinki-emu-luca"),
            "workspace must list this crate as a member"
        );
        assert!(
            !manifest.contains("art3m1s"),
            "workspace must not depend on another project's checkout"
        );
    }

    fn workspace_root(start: &Path) -> Option<PathBuf> {
        start.ancestors().find(|dir| {
            let manifest = dir.join("Cargo.toml");
            std::fs::read_to_string(&manifest).is_ok_and(|text| text.contains("[workspace]"))
        }).map(Path::to_path_buf)
    }
}
