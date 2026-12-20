//! Emits the core build manifest consumed by CoreKit packaging.

use shinki_emu_build::{BuildAsset, CoreBuildManifest, write_core_build_manifest};
use std::path::Path;

const LICENSES: &[(&str, &str)] = &[
    ("LICENSE-MIT", "LICENSE-MIT"),
    ("LICENSE-APACHE", "LICENSE-APACHE"),
    ("ORIGINS.md", "ORIGINS.md"),
    ("THIRD_PARTY_NOTICES.md", "THIRD_PARTY_NOTICES.md"),
    ("Assets/Fonts/OFL-NotoSansJP.txt", "OFL-NotoSansJP.txt"),
    ("Assets/Fonts/OFL-NotoSansSC.txt", "OFL-NotoSansSC.txt"),
    ("docs/licenses/shinki-emu-luca/SOURCE.md", "SOURCE.md"),
    (
        "docs/licenses/shinki-emu-luca/aws-lc-sys-0.48.0-LICENSE.txt",
        "aws-lc-sys-0.48.0-LICENSE.txt",
    ),
];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()?;
    let id = "shinki.emu.luca";
    let mut manifest = CoreBuildManifest::new(id, "rust-cdylib")?;
    for (source, dest) in LICENSES {
        let path = root.join(source);
        println!("cargo:rerun-if-changed={}", path.display());
        manifest.licenses.push(BuildAsset {
            source: path,
            dest: format!("licenses/{id}/{dest}"),
        });
    }
    write_core_build_manifest(&manifest)?;
    Ok(())
}
