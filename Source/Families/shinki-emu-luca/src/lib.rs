//! LUCA System engine core.
//!
//! Parsing layers take `&[u8]` or `impl Read + Seek` and return [`LucaError`].
//! Presentation layers own their state and hand out frame indices instead of
//! borrows, so nothing here carries a lifetime into the host.

pub mod audio;
pub mod config;
pub mod cz;
pub mod discovery;
pub mod error;
pub mod exe;
mod extensions;
pub mod family;
#[cfg(any(test, feature = "fixtures"))]
pub mod fixtures;
pub mod font;
pub mod mvt;
pub mod native;
pub mod oracle;
pub mod pak;
pub mod param;
pub mod profile;
pub mod profile_model;
pub mod save;
pub mod scene;
pub mod script;
pub mod session;
pub mod task;
pub mod text;
pub mod ui;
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

    fn collect_repository_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == "target" || name == ".git" {
                continue;
            }
            if path.is_dir() {
                collect_repository_files(&path, out);
                continue;
            }
            let extension = path
                .extension()
                .and_then(|value| value.to_str())
                .unwrap_or_default();
            if matches!(extension, "rs" | "md" | "toml" | "py" | "json" | "yml" | "yaml") {
                out.push(path);
            }
        }
    }

    fn has_absolute_host_path(line: &str) -> bool {
        let bytes = line.as_bytes();
        for window in bytes.windows(3) {
            if window[0].is_ascii_alphabetic()
                && window[1] == b':'
                && matches!(window[2], b'\\' | b'/')
            {
                let index = window.as_ptr() as usize - bytes.as_ptr() as usize;
                if index == 0 || !bytes[index - 1].is_ascii_alphanumeric() {
                    return true;
                }
            }
        }
        false
    }

    fn fixed_colour_literal(line: &str) -> Option<&str> {
        let bytes = line.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] != b'[' {
                index += 1;
                continue;
            }
            let start = index;
            let mut cursor = index + 1;
            let mut values = Vec::new();
            let mut valid = true;
            loop {
                while cursor < bytes.len() && bytes[cursor] == b' ' {
                    cursor += 1;
                }
                let number_start = cursor;
                while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                    cursor += 1;
                }
                if number_start == cursor {
                    valid = false;
                    break;
                }
                match line[number_start..cursor].parse::<u16>() {
                    Ok(value) if value <= 255 => values.push(value),
                    _ => {
                        valid = false;
                        break;
                    }
                }
                while cursor < bytes.len() && bytes[cursor] == b' ' {
                    cursor += 1;
                }
                if cursor < bytes.len() && bytes[cursor] == b',' {
                    cursor += 1;
                    continue;
                }
                if cursor < bytes.len() && bytes[cursor] == b']' {
                    break;
                }
                valid = false;
                break;
            }
            if valid
                && matches!(values.len(), 3 | 4)
                && values.iter().any(|value| *value != 0)
            {
                return Some(&line[start..=cursor]);
            }
            index = cursor.max(index + 1);
        }
        None
    }

    /// Guards the repository against falling back to work-specific constants,
    /// fixed presentation colours or legacy asset-discovery heuristics.
    #[test]
    fn no_title_specific_constants_in_repository() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let root = workspace_root(manifest_dir)
            .expect("crate must live inside a workspace that declares itself");
        let mut files = Vec::new();
        for directory in ["Source", "docs", ".shinki", ".github"] {
            collect_repository_files(&root.join(directory), &mut files);
        }
        for name in [
            "README.md",
            "Cargo.toml",
            "ORIGINS.md",
            "THIRD_PARTY_NOTICES.md",
        ] {
            let path = root.join(name);
            if path.is_file() {
                files.push(path);
            }
        }
        files.sort();

        let forbidden = [
            ["legacy", "pt"].join("_"),
            ["BOOT", "HOLD", "MICROS"].join("_"),
            ["BOOT", "FADE", "MICROS"].join("_"),
            ["Message", "Metrics"].join(""),
            ["draw", "message", "band"].join("_"),
            ["layout", "select", "items"].join("_"),
            ["discover", "indicator"].join("_"),
            ["load", "body", "font"].join("_"),
            ["SCRIPT2", "PAK"].join("."),
            ["TITLE", "LOGO", "TOP", "FRACTION"].join("_"),
            ["TITLE", "MENU", "BAND", "FRACTION"].join("_"),
            ["TITLE", "BAR", "ALPHA"].join("_"),
            ["DEFAULT", "ANIMATION", "TICKS"].join("_"),
            ["DEFAULT", "TRANSITION", "TICKS"].join("_"),
            ["B", "BG006A"].join("_"),
            ["__sys", "day", "filter02"].join("_"),
            ["072", "9"].join(""),
            ["251", "08"].join(""),
            ["250", "01"].join(""),
            ["251", "11"].join(""),
            ["252", "14"].join(""),
            ["252", "26"].join(""),
            ["252", "27"].join(""),
            ["120", "02"].join(""),
            ["Summer", " ", "Pockets"].join(""),
            ["S", "P", "R", "B"].join(""),
            ["恋", "狱"].join(""),
            ["月", "狂", "病"].join(""),
        ];

        let mut scanned = 0usize;
        for file in &files {
            let text = std::fs::read_to_string(file)
                .unwrap_or_else(|error| panic!("{} is unreadable: {error}", file.display()));
            let relative = file
                .strip_prefix(&root)
                .unwrap_or(file)
                .display()
                .to_string()
                .replace('\\', "/");
            for token in &forbidden {
                assert!(
                    !text.contains(token),
                    "{relative} contains legacy heuristic identifier {token}"
                );
            }
            for (line_index, line) in text.lines().enumerate() {
                assert!(
                    !has_absolute_host_path(line),
                    "{relative}:{} contains an absolute host path",
                    line_index + 1
                );
            }
            let is_frontend_source = matches!(
                file.file_name().and_then(|name| name.to_str()),
                Some("ui.rs" | "session.rs")
            ) && file
                .ancestors()
                .any(|directory| directory.file_name().and_then(|name| name.to_str()) == Some("src"));
            if is_frontend_source {
                let production = text.split("#[cfg(test)]").next().unwrap_or_default();
                for (line_index, line) in production.lines().enumerate() {
                    if let Some(literal) = fixed_colour_literal(line) {
                        panic!(
                            "{relative}:{} contains fixed colour literal {literal}",
                            line_index + 1
                        );
                    }
                }
            }
            scanned += 1;
        }
        assert!(scanned > 20, "repository scan must cover the source tree");
    }

    /// Guards the packaged notice set: every embedded asset and the opcode
    /// table declaration must have a license or notice entry that packaging
    /// copies into the core ZIP.
    #[test]
    fn licenses_cover_embedded_assets() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let root = workspace_root(manifest_dir)
            .expect("crate must live inside a workspace that declares itself");

        let required = [
            "LICENSE-MIT",
            "LICENSE-APACHE",
            "ORIGINS.md",
            "THIRD_PARTY_NOTICES.md",
            "Assets/Fonts/OFL-NotoSansJP.txt",
            "Assets/Fonts/OFL-NotoSansSC.txt",
            "docs/licenses/shinki-emu-luca/SOURCE.md",
            "docs/licenses/shinki-emu-luca/aws-lc-sys-0.48.0-LICENSE.txt",
        ];
        let build_script = include_str!("../build.rs");
        for path in required {
            let file = root.join(path);
            let text = std::fs::read_to_string(&file)
                .unwrap_or_else(|error| panic!("missing license file {path}: {error}"));
            assert!(!text.trim().is_empty(), "{path} must not be empty");
            assert!(
                build_script.contains(path),
                "build.rs must package {path}"
            );
        }

        let notices = std::fs::read_to_string(root.join("THIRD_PARTY_NOTICES.md"))
            .expect("THIRD_PARTY_NOTICES.md must be readable");
        for marker in [
            "Noto Sans JP",
            "Noto Sans SC",
            "SIL Open Font License",
            "Opcode name table",
            "ShinkiEMU CoreKit",
            "aws-lc-sys",
            "MPL-2.0",
        ] {
            assert!(
                notices.contains(marker),
                "THIRD_PARTY_NOTICES.md must cover {marker}"
            );
        }

        let fonts = root.join("Assets/Fonts");
        for entry in std::fs::read_dir(&fonts).expect("Assets/Fonts must be readable") {
            let entry = entry.expect("font directory entry must be readable");
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(
                build_script.contains(&name),
                "build.rs must package embedded font asset {name}"
            );
        }

        let origins = std::fs::read_to_string(root.join("ORIGINS.md"))
            .expect("ORIGINS.md must be readable");
        assert!(
            origins.to_lowercase().contains("opcode"),
            "ORIGINS.md must record the opcode table origin"
        );

        let source =
            std::fs::read_to_string(root.join("docs/licenses/shinki-emu-luca/SOURCE.md"))
                .expect("SOURCE.md must be readable");
        for marker in ["option-ext 0.2.0", "symphonia 0.5.5", "symphonia 0.6.1"] {
            assert!(
                source.contains(marker),
                "SOURCE.md must link MPL-2.0 crate {marker}"
            );
        }
    }
}
