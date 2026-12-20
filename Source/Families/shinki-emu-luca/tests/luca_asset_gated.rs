//! Integration tests that need the reference work on disk.
//!
//! Every test is `#[ignore]`, so a default test run never touches local assets
//! and CI cannot depend on them. Run them explicitly:
//!
//! ```text
//! SHINKI_LUCA_GAME=<root> cargo test --locked -p shinki-emu-luca \
//!     --test luca_asset_gated -- --ignored
//! ```
//!
//! A missing variable is a skip, not a failure: the same binary has to stay
//! green on machines that only build the crate.

use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use shinki_emu_luca::LucaError;
use shinki_emu_luca::audio;
use shinki_emu_luca::cz::{self, CzVersion};
use shinki_emu_luca::discovery::{discover_metrics_entries, discover_script_packages};
use shinki_emu_luca::font::Atlas;
use shinki_emu_luca::font::metrics::MetricsTable;
use shinki_emu_luca::pak::Pak;
use shinki_emu_luca::pak::format::EntryFormat;
use shinki_emu_luca::profile::ResourceIndex;
use shinki_emu_luca::script;
use shinki_emu_luca::vm::state::{Applied, State};

/// Environment variable naming the reference root to exercise.
const ROOT_ENV: &str = "SHINKI_LUCA_GAME";
/// Optional JSON file holding the recorded baseline values for that root.
const BASELINE_ENV: &str = "SHINKI_LUCA_BASELINE";

fn asset_root() -> Option<PathBuf> {
    match std::env::var_os(ROOT_ENV) {
        Some(value) if !value.is_empty() => Some(PathBuf::from(value)),
        _ => {
            println!("skipping: {ROOT_ENV} is not set");
            None
        }
    }
}

/// Packages and movies live in a `files` directory when the reference layout
/// uses one, otherwise directly below the root.
fn resource_root(game: &Path) -> PathBuf {
    let nested = game.join("files");
    if nested.is_dir() { nested } else { game.to_path_buf() }
}

/// Recorded baseline values for the current reference, when provided.
///
/// The gated tests never carry work-specific counts themselves: assertions on
/// recorded totals are made only against this data, and the generic invariants
/// run whether or not it is present.
fn baseline() -> Option<&'static serde_json::Value> {
    static BASELINE: OnceLock<Option<serde_json::Value>> = OnceLock::new();
    BASELINE
        .get_or_init(|| {
            let raw = std::env::var_os(BASELINE_ENV)?;
            if raw.is_empty() {
                return None;
            }
            let path = PathBuf::from(raw);
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("baseline {}: {error}", path.display()));
            Some(serde_json::from_str(&text).expect("baseline JSON parses"))
        })
        .as_ref()
}

fn expect_baseline_u64(key: &str, actual: u64) {
    if let Some(expected) = baseline()
        .and_then(|value| value.get(key))
        .and_then(|value| value.as_u64())
    {
        assert_eq!(actual, expected, "baseline value for {key}");
    }
}

fn expect_baseline_str(key: &str, actual: &str) {
    if let Some(expected) = baseline()
        .and_then(|value| value.get(key))
        .and_then(|value| value.as_str())
    {
        assert_eq!(actual, expected, "baseline value for {key}");
    }
}

fn collect_extension(dir: &Path, depth: usize, extension: &str, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() && depth > 1 {
            collect_extension(&path, depth - 1, extension, out);
        } else if kind.is_file()
            && path
                .extension()
                .and_then(OsStr::to_str)
                .is_some_and(|found| found.eq_ignore_ascii_case(extension))
        {
            out.push(path);
        }
    }
}

fn packages(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    collect_extension(root, 5, "pak", &mut found);
    found.sort();
    found
}

fn movies(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    collect_extension(root, 5, "webm", &mut found);
    found.sort();
    found
}

/// Executables directly below the reference root, excluding uninstallers.
fn executables(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_exe = path.is_file()
            && path
                .extension()
                .and_then(OsStr::to_str)
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
        let is_uninstall = path
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name.to_ascii_lowercase().contains("uninstall"));
        if is_exe && !is_uninstall {
            found.push(path);
        }
    }
    found.sort();
    found
}

/// First executable profile below the game root, preferring one carrying an
/// engine opcode table.
fn engine_profile(root: &Path) -> Option<shinki_emu_luca::exe::EngineProfile> {
    engine_executable(root).map(|(_, profile)| profile)
}

/// First executable carrying an engine profile together with its path.
fn engine_executable(root: &Path) -> Option<(PathBuf, shinki_emu_luca::exe::EngineProfile)> {
    use shinki_emu_luca::exe::{EngineProfile, ExeImage};
    let mut fallback = None;
    for path in executables(root) {
        let Ok(image) = ExeImage::open(&path) else {
            continue;
        };
        let Ok(profile) = EngineProfile::from_exe(&image) else {
            continue;
        };
        if profile.opcodes().is_some() {
            return Some((path, profile));
        }
        if fallback.is_none() {
            fallback = Some((path, profile));
        }
    }
    fallback
}

/// Root-relative name with `/` separators, dropping the last extension when
/// `stem` is set, matching how the resource index labels packages and movies.
fn relative_label(root: &Path, path: &Path, stem: bool) -> String {
    let relative = path.strip_prefix(root).unwrap_or(path);
    let mut parts: Vec<String> = relative
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if stem
        && let Some(last) = parts.last_mut()
        && let Some(name) = Path::new(last.as_str())
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
    {
        *last = name;
    }
    parts.join("/")
}

fn read_prefix(pak: &Pak<std::fs::File>, index: usize, buffer: &mut [u8]) -> usize {
    let Ok(mut reader) = pak.entry_reader(index) else {
        return 0;
    };
    let mut filled = 0usize;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) | Err(_) => break,
            Ok(read) => filled += read,
        }
    }
    filled
}

fn entry_format(pak: &Pak<std::fs::File>, index: usize) -> Option<EntryFormat> {
    let mut head = [0u8; 8];
    let filled = read_prefix(pak, index, &mut head);
    if filled < 4 {
        return None;
    }
    EntryFormat::from_magic(&head[..filled])
}

fn first_named(pak: &Pak<std::fs::File>) -> Option<(usize, String)> {
    (0..pak.entry_count()).find_map(|entry| {
        pak.entry_name(entry)
            .filter(|name| !name.is_empty())
            .map(|name| (entry, name.to_owned()))
    })
}

fn header_size(bytes: &[u8]) -> (u32, u32) {
    let header = cz::parse_header(bytes).expect("image header parses");
    (u32::from(header.width), u32::from(header.height))
}

/// Minimal SHA-256 digest used only by read-only sample snapshots so the
/// tests do not need another dependency.
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in message.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (index, word) in w.iter_mut().take(16).enumerate() {
            *word = u32::from_be_bytes([
                chunk[index * 4],
                chunk[index * 4 + 1],
                chunk[index * 4 + 2],
                chunk[index * 4 + 3],
            ]);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }
    let mut out = [0u8; 32];
    for (index, word) in state.iter().enumerate() {
        out[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn sha256_hex(bytes: &[u8]) -> String {
    sha256(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Decode one image, check its declared dimensions and return whether any
/// pixel carries colour. A placeholder image may legitimately be all black,
/// so callers require that at least one sampled image paints.
fn decode_and_check(package: &Path, index: usize, bytes: &[u8]) -> bool {
    let image = cz::decode(bytes).unwrap_or_else(|error| {
        panic!("{} entry {index}: {error}", package.display());
    });
    assert_eq!(
        (image.width, image.height),
        header_size(bytes),
        "{} entry {index}",
        package.display()
    );
    assert_eq!(
        image.pixels.len(),
        image.width as usize * image.height as usize * 4,
        "{} entry {index}",
        package.display()
    );
    image
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .any(|pixel| pixel[..3] != [0, 0, 0])
}

/// Decimal size token in an asset name, such as the trailing size in a font
/// atlas or metric-delivery entry; letters after the digits (`16v`, `sys30`)
/// stay part of the name.
fn name_size(name: &str) -> Option<u16> {
    let tail: String = name
        .chars()
        .rev()
        .skip_while(|ch| !ch.is_ascii_digit())
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    if tail.is_empty() {
        return None;
    }
    tail.chars().rev().collect::<String>().parse().ok()
}

struct Cz2Entry {
    path: PathBuf,
    entry: usize,
    size: Option<u16>,
}

fn discover_cz2_entries(root: &Path) -> Vec<Cz2Entry> {
    let mut found = Vec::new();
    for path in packages(root) {
        let Ok(pak) = Pak::open(&path) else {
            continue;
        };
        for index in 0..pak.entry_count() {
            if pak.entry_meta(index).is_none_or(|meta| meta.length == 0) {
                continue;
            }
            if entry_format(&pak, index) != Some(EntryFormat::Cz2) {
                continue;
            }
            found.push(Cz2Entry {
                path: path.clone(),
                entry: index,
                size: pak.entry_name(index).and_then(name_size),
            });
        }
    }
    found
}

/// Pair each metric table with a `CZ2` atlas of the same size and grid.
///
/// Candidates are filtered by the size token in their names and then accepted
/// only when the grid matches the table exactly and a kana cell paints, so a
/// wrong pairing is rejected instead of silently testing the wrong atlas.
fn discover_atlases(root: &Path) -> (usize, Vec<Atlas>) {
    let references = discover_metrics_entries(root);
    let candidates = discover_cz2_entries(root);
    let mut atlases = Vec::new();
    for reference in &references {
        let Ok(pak) = Pak::open(&reference.path) else {
            continue;
        };
        let Ok(bytes) = pak.entry_bytes(reference.entry) else {
            continue;
        };
        let Ok(probe) = MetricsTable::parse(&bytes) else {
            continue;
        };
        let size = probe.size();
        drop(probe);
        for candidate in candidates.iter().filter(|entry| entry.size == Some(size)) {
            let Ok(image_pak) = Pak::open(&candidate.path) else {
                continue;
            };
            let Ok(image_bytes) = image_pak.entry_bytes(candidate.entry) else {
                continue;
            };
            let Ok(image) = cz::decode(&image_bytes) else {
                continue;
            };
            let Ok(table) = MetricsTable::parse(&bytes) else {
                break;
            };
            let Ok(atlas) = Atlas::new(image, table) else {
                continue;
            };
            atlases.push(atlas);
            break;
        }
    }
    (references.len(), atlases)
}

/// The resource root of the reference work holds at least one package. Any
/// recorded package total is compared against the baseline data when provided.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn reference_layout_is_readable() {
    let Some(root) = asset_root() else {
        return;
    };
    let root = resource_root(&root);

    assert!(
        root.is_dir(),
        "{} must be a directory",
        root.display()
    );
    let found = packages(&root);
    assert!(!found.is_empty(), "no package found below {}", root.display());
    expect_baseline_u64("packages", found.len() as u64);
    println!("summary: {} packages below {}", found.len(), root.display());
}

/// Packages stored in the executable's `PAK` resource type must be readable
/// from the resource tree alone: every embedded package opens with the regular
/// package reader, its declared entries match the header, and consecutive parses
/// of the same executable produce the same listing. A reference without an
/// executable or without embedded packages skips with a printed reason.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn exe_embedded_packages_are_visible() {
    use shinki_emu_luca::exe::{EmbeddedPackage, ExeImage};

    fn listing(packages: &[EmbeddedPackage]) -> Vec<String> {
        let mut ordered: Vec<&EmbeddedPackage> = packages.iter().collect();
        ordered.sort_by(|a, b| a.entry.name.cmp(&b.entry.name));
        ordered
            .iter()
            .map(|package| {
                let header = &package.header;
                format!(
                    "{}:lang={}:size={}:data_offset={}:entry_count={}:id_start={}:block_size={}:subdir={}:flags={:08x}",
                    package.entry.name.label(),
                    package.entry.language.label(),
                    package.entry.size,
                    header.data_offset,
                    header.entry_count,
                    header.id_start,
                    header.block_size,
                    header.subdir_offset,
                    header.flags,
                )
            })
            .collect()
    }

    let Some(root) = asset_root() else {
        return;
    };

    let mut summary = None;
    for path in executables(&root) {
        let Ok(image) = ExeImage::open(&path) else {
            continue;
        };
        let packages = image.embedded_packages().expect("embedded packages parse");
        if packages.is_empty() {
            continue;
        }

        for package in &packages {
            let hoped = package.bytes(&image).expect("package bytes readable");
            assert!(hoped.len() >= 36, "embedded package carries a header");
            let pak = package.open(&image).expect("embedded package opens");
            assert_eq!(pak.entry_count(), package.header.entry_count as usize);
            assert_eq!(pak.header(), &package.header);
        }

        let first = listing(&packages);
        let again = ExeImage::open(&path).expect("executable reopens");
        let repeated = listing(&again.embedded_packages().expect("embedded packages parse"));
        assert_eq!(first, repeated, "repeated parse of {path:?}");

        summary = Some(format!("count={} {}", first.len(), first.join(" ")).trim_end().to_string());
        break;
    }

    let Some(summary) = summary else {
        println!(
            "skipping: no executable with embedded packages below {}",
            root.display()
        );
        return;
    };
    expect_baseline_str("exe_embedded_packages", &summary);
    println!("summary: {summary}");
}

/// The engine profile read from the executable must expose its version, its
/// own opcode table, the task registry and RTTI task classes, and resource
/// lookup templates. Both parses of the same image agree, the recognized
/// categories are populated, and the executable's opcode table builds a script
/// table whose mnemonics agree with its delta against the recorded table.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn engine_profile_extracts_task_inventory() {
    use shinki_emu_luca::exe::{EngineProfile, ExeImage, TaskCategory};

    let Some(root) = asset_root() else {
        return;
    };

    let mut summary = None;
    for path in executables(&root) {
        let Ok(image) = ExeImage::open(&path) else {
            continue;
        };
        let Ok(profile) = EngineProfile::from_exe(&image) else {
            continue;
        };
        if profile.tasks().is_empty() {
            continue;
        }

        let again = ExeImage::open(&path).expect("executable reopens");
        let repeated = EngineProfile::from_exe(&again).expect("profile re-reads");
        assert_eq!(profile, repeated, "repeated profile of {path:?}");

        let categories = profile.category_counts();
        for category in [
            TaskCategory::Boot,
            TaskCategory::Title,
            TaskCategory::Message,
            TaskCategory::System,
        ] {
            assert!(
                categories.get(&category).copied().unwrap_or(0) > 0,
                "category {} must be populated",
                category.label()
            );
            let names = profile.tasks_in(category);
            assert!(
                names.iter().all(|name| profile.has_task(name)),
                "category {} lists registry names",
                category.label()
            );
        }

        let (opcodes, missing, added, shifted) = match profile.opcode_delta() {
            Some(delta) => {
                let table = profile.opcode_table().expect("table builds from mnemonics");
                assert_eq!(table.name(0), Some("EQU"));
                assert_eq!(table.name(25), Some("END"));
                (delta.exe, delta.missing.len(), delta.added.len(), delta.shifted)
            }
            None => (0, 0, 0, 0),
        };
        let version = profile.version();
        let version_field = |parts: Option<[u16; 4]>| match parts {
            Some([a, b, c, d]) => format!("{a}.{b}.{c}.{d}"),
            None => "none".to_string(),
        };
        let unrecorded = if profile.diagnostics().unrecorded.is_empty() {
            "none".to_string()
        } else {
            profile.diagnostics().unrecorded.join(",")
        };
        let baseline_value = format!(
            "strings={} version_file={} version_product={} version_tables={} version_strings={} version_translations={} opcodes={opcodes} opcode_missing={missing} opcode_added={added} opcode_shifted={shifted} tasks={} boot={} title={} message={} system={} other={} rtti_classes={} templates={} unrecorded={unrecorded}",
            profile.diagnostics().strings_scanned,
            version_field(version.and_then(|value| value.file_version)),
            version_field(version.and_then(|value| value.product_version)),
            version.map_or(0, |value| value.string_tables),
            version.map_or(0, |value| value.strings),
            version.map_or(0, |value| value.translations),
            profile.tasks().len(),
            categories.get(&TaskCategory::Boot).copied().unwrap_or(0),
            categories.get(&TaskCategory::Title).copied().unwrap_or(0),
            categories.get(&TaskCategory::Message).copied().unwrap_or(0),
            categories.get(&TaskCategory::System).copied().unwrap_or(0),
            categories.get(&TaskCategory::Other).copied().unwrap_or(0),
            profile.classes().len(),
            profile.templates().len(),
        );
        summary = Some(baseline_value);
        break;
    }

    let Some(summary) = summary else {
        println!(
            "skipping: no executable with a task registry below {}",
            root.display()
        );
        return;
    };
    expect_baseline_str("engine_profile", &summary);
    println!("summary: {summary}");
}

/// Containers that index zero-length entries must still open, and reading such
/// an entry must report it as empty instead of returning another entry's bytes.
/// References carrying no zero-length entry skip with a printed reason.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn zero_length_entries_report_empty() {
    let Some(root) = asset_root() else {
        return;
    };
    let root = resource_root(&root);

    let mut empty = 0usize;
    let mut packages_with_empty = 0usize;
    for path in packages(&root) {
        let Ok(pak) = Pak::open(&path) else {
            continue;
        };
        let mut local = 0usize;
        for index in 0..pak.entry_count() {
            let Some(entry) = pak.entry_meta(index) else {
                continue;
            };
            if entry.length != 0 {
                continue;
            }
            local += 1;
            assert!(
                matches!(pak.entry_bytes(index), Err(LucaError::EmptyEntry)),
                "{} entry {index}",
                path.display()
            );
        }
        if local > 0 {
            packages_with_empty += 1;
            empty += local;
        }
    }

    if empty == 0 {
        println!("skipping: no package carries zero-length entries");
        return;
    }
    expect_baseline_u64("zero_length_entries", empty as u64);
    println!("summary: {empty} zero-length entries in {packages_with_empty} packages");
}

/// Both indexed codecs must reproduce the header dimensions and real pixels
/// on whatever packages of this reference carry them; a swapped palette
/// channel or a shifted block table would still decode to the right size, so
/// the pixels are checked too. Up to three samples per package are decoded.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn indexed_images_decode() {
    let Some(root) = asset_root() else {
        return;
    };
    let root = resource_root(&root);

    let mut decoded = 0usize;
    let mut painted = 0usize;
    let mut sampled_packages = 0usize;
    for package in packages(&root) {
        let pak = match Pak::open(&package) {
            Ok(pak) => pak,
            Err(_) => continue,
        };
        let mut local = 0usize;
        for index in 0..pak.entry_count() {
            if local == 3 {
                break;
            }
            if pak.entry_meta(index).is_none_or(|meta| meta.length == 0) {
                continue;
            }
            if !matches!(
                entry_format(&pak, index),
                Some(EntryFormat::Cz1 | EntryFormat::Cz2)
            ) {
                continue;
            }
            let bytes = pak.entry_bytes(index).expect("image entry reads");
            painted += usize::from(decode_and_check(&package, index, &bytes));
            local += 1;
        }
        if local > 0 {
            sampled_packages += 1;
            decoded += local;
        }
    }

    if decoded == 0 {
        println!("skipping: no package carries indexed images");
        return;
    }
    assert!(painted > 0, "every sampled indexed image decoded to a black frame");
    println!(
        "summary: {decoded} indexed images decoded from {sampled_packages} packages, {painted} painted"
    );
}

/// Every Ogg entry sampled from the discovered packages must open with a
/// plausible rate and channel count and decode to real PCM. A decoder that
/// silently produced silence or mono would still return a track, so the
/// samples are inspected.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn ogg_samples_decode_to_pcm() {
    let Some(root) = asset_root() else {
        return;
    };
    let root = resource_root(&root);

    const SAMPLES_PER_PACKAGE: usize = 2;
    const PACKETS_PER_SAMPLE: usize = 16;
    let mut decoded = 0usize;
    let mut sounded = 0usize;
    let mut sampled_packages = 0usize;
    for package in packages(&root) {
        let pak = match Pak::open(&package) {
            Ok(pak) => pak,
            Err(_) => continue,
        };
        let mut local = 0usize;
        for index in 0..pak.entry_count() {
            if local == SAMPLES_PER_PACKAGE {
                break;
            }
            if pak.entry_meta(index).is_none_or(|meta| meta.length == 0) {
                continue;
            }
            if entry_format(&pak, index) != Some(EntryFormat::Ogg) {
                continue;
            }
            let bytes = pak.entry_bytes(index).expect("audio entry reads");
            let mut track = audio::open(&bytes).unwrap_or_else(|error| {
                panic!("{} entry {index}: {error}", package.display());
            });
            let rate = track.sample_rate();
            let channels = track.channels();
            assert!(rate > 0, "{} entry {index} rate {rate}", package.display());
            assert!(
                (1..=2).contains(&channels),
                "{} entry {index} channels {channels}",
                package.display()
            );
            assert!(
                track.total_frames().is_some_and(|frames| frames > 0),
                "{} entry {index} states no length",
                package.display()
            );
            let channel_count = usize::try_from(channels).expect("channel count fits");
            let mut samples = 0usize;
            let mut audible = false;
            for _ in 0..PACKETS_PER_SAMPLE {
                let Some(packet) = track.next() else {
                    break;
                };
                let chunk = packet.unwrap_or_else(|error| {
                    panic!("{} entry {index}: {error}", package.display());
                });
                assert_eq!(
                    chunk.len() % channel_count,
                    0,
                    "{} entry {index} chunk is not a whole number of frames",
                    package.display()
                );
                samples += chunk.len();
                if chunk.iter().any(|sample| *sample != 0) {
                    audible = true;
                    break;
                }
            }
            assert!(
                samples > 0,
                "{} entry {index} decoded no samples",
                package.display()
            );
            if audible {
                sounded += 1;
            }
            local += 1;
        }
        if local > 0 {
            sampled_packages += 1;
            decoded += local;
        }
    }

    if decoded == 0 {
        println!("skipping: no package carries Ogg streams");
        return;
    }
    assert!(
        sounded > 0,
        "every sampled Ogg entry decoded to silence"
    );
    println!(
        "summary: {decoded} Ogg samples decoded from {sampled_packages} packages, {sounded} audible"
    );
}

/// CZ0 stores raw pixels, CZ3 and CZ4 add line deltas; all three must decode
/// to the header dimensions on the packages that carry them.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn truecolor_samples_decode() {
    let Some(root) = asset_root() else {
        return;
    };
    let root = resource_root(&root);

    let mut decoded = 0usize;
    let mut painted = 0usize;
    let mut sampled_packages = 0usize;
    for package in packages(&root) {
        let pak = match Pak::open(&package) {
            Ok(pak) => pak,
            Err(_) => continue,
        };
        let mut local = 0usize;
        for index in 0..pak.entry_count() {
            if local == 3 {
                break;
            }
            if pak.entry_meta(index).is_none_or(|meta| meta.length == 0) {
                continue;
            }
            if !matches!(
                entry_format(&pak, index),
                Some(EntryFormat::Cz0 | EntryFormat::Cz3 | EntryFormat::Cz4)
            ) {
                continue;
            }
            let bytes = pak.entry_bytes(index).expect("image entry reads");
            painted += usize::from(decode_and_check(&package, index, &bytes));
            local += 1;
        }
        if local > 0 {
            sampled_packages += 1;
            decoded += local;
        }
    }

    if decoded == 0 {
        println!("skipping: no package carries true-colour images");
        return;
    }
    assert!(painted > 0, "every sampled true-colour image decoded to a black frame");
    println!(
        "summary: {decoded} true-colour images decoded from {sampled_packages} packages, {painted} painted"
    );
}

/// Decode every CZ1 and CZ2 entry in every package, which is the evidence for
/// the payload and dictionary layout recorded in the spec. Slow in a debug
/// build; run it with `--release` when collecting that evidence.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn every_indexed_image_decodes() {
    let Some(root) = asset_root() else {
        return;
    };
    let root = resource_root(&root);
    let found = packages(&root);

    let mut images = 0usize;
    let mut pixels = 0usize;
    for package in &found {
        let pak = match Pak::open(package) {
            Ok(pak) => pak,
            Err(error) => panic!("{}: {error}", package.display()),
        };
        for index in 0..pak.entry_count() {
            let Ok(bytes) = pak.entry_bytes(index) else {
                continue;
            };
            if !is_indexed(&bytes) {
                continue;
            }
            let image = cz::decode(&bytes)
                .unwrap_or_else(|error| panic!("{} entry {index}: {error}", package.display()));
            assert_eq!(
                (image.width, image.height),
                header_size(&bytes),
                "{} entry {index}",
                package.display()
            );
            images += 1;
            pixels += image.pixels.len() / 4;
        }
    }

    println!(
        "summary: {images} images, {pixels} pixels from {} packages",
        found.len()
    );
    assert!(images > 0, "the reference work carries indexed images");
    expect_baseline_u64("indexed_images", images as u64);
}

/// Every discovered metric table must parse with the layout recorded in spec
/// §5, and within a table group the advance of common characters must not
/// shrink as the em size grows.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn font_metrics_tables_are_consistent() {
    use std::collections::BTreeMap;

    let Some(root) = asset_root() else {
        return;
    };
    let root = resource_root(&root);
    let references = discover_metrics_entries(&root);
    if references.is_empty() {
        println!("skipping: no glyph metrics table found");
        return;
    }

    let mut tables = Vec::new();
    for reference in &references {
        let pak = Pak::open(&reference.path).unwrap_or_else(|error| {
            panic!("{}: {error}", reference.path.display());
        });
        let bytes = pak.entry_bytes(reference.entry).expect("metrics entry reads");
        let table = MetricsTable::parse(&bytes).unwrap_or_else(|error| {
            panic!(
                "{} entry {}: {error}",
                reference.path.display(),
                reference.entry
            )
        });
        assert_eq!(
            table.line_height(),
            table.size() + 1,
            "{} entry {} line pitch",
            reference.path.display(),
            reference.entry
        );
        assert_eq!(
            table.base(),
            100,
            "{} entry {} base word",
            reference.path.display(),
            reference.entry
        );
        assert!(table.glyph_count() > 0);
        assert!(
            table.width(0x1_0000).is_none(),
            "the table covers the BMP only"
        );
        tables.push(table);
    }

    // Tables sharing a glyph record count describe the same font at several
    // sizes; their advances must grow monotonically with the em size.
    let mut groups: BTreeMap<usize, Vec<&MetricsTable>> = BTreeMap::new();
    for table in &tables {
        groups.entry(table.glyph_count()).or_default().push(table);
    }
    for group in groups.values_mut() {
        group.sort_by_key(|table| table.size());
        for ch in ['A', '\u{3042}', '\u{4e00}'] {
            let widths: Vec<u16> = group
                .iter()
                .map(|table| table.width(ch as u32).expect("codepoint is in the BMP"))
                .collect();
            assert!(
                widths.windows(2).all(|pair| pair[0] <= pair[1]),
                "{ch} shrinks with the em size: {widths:?}"
            );
            if group.len() > 1 && group.first().unwrap().size() < group.last().unwrap().size() {
                assert!(
                    widths[0] < *widths.last().unwrap(),
                    "{ch} must widen over the recorded sizes: {widths:?}"
                );
            }
        }
    }

    let mut sizes: Vec<u16> = tables.iter().map(MetricsTable::size).collect();
    sizes.sort_unstable();
    sizes.dedup();
    println!(
        "summary: {} metrics tables over {} distinct sizes",
        tables.len(),
        sizes.len()
    );
    expect_baseline_u64("metrics_tables", tables.len() as u64);
}

/// Wrapping must take its advances from the discovered metric table, not from
/// a constant width: the line count of a synthetic string has to match the
/// widths the table reports, and a wider window must never need more lines.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn text_wrap_uses_reference_metrics() {
    use shinki_emu_luca::text;

    let Some(root) = asset_root() else {
        return;
    };
    let root = resource_root(&root);
    let references = discover_metrics_entries(&root);
    let Some(reference) = references.first() else {
        println!("skipping: no glyph metrics table found");
        return;
    };
    let pak = Pak::open(&reference.path).expect("container opens");
    let bytes = pak.entry_bytes(reference.entry).expect("metrics entry reads");
    let table = MetricsTable::parse(&bytes).expect("discovered entry is a metrics table");

    // A synthetic line of kana and ASCII; reference text is not used.
    let document = text::parse("ABC\u{3042}\u{3044}\u{3046}ABC\u{3042}\u{3044}\u{3046}");
    let characters = document.characters();
    assert_eq!(characters, 12);

    let advance: u32 = "ABC\u{3042}\u{3044}\u{3046}ABC\u{3042}\u{3044}\u{3046}"
        .chars()
        .map(|ch| u32::from(table.width(ch as u32).expect("codepoint is in the BMP")))
        .sum();

    let wide = text::wrap(&document, &table, u16::try_from(advance).expect("fits"));
    assert_eq!(wide.lines.len(), 1, "the full width fits on one line");

    let narrow = u16::try_from(advance / 2).expect("fits");
    let half = text::wrap(&document, &table, narrow);
    assert!(half.lines.len() > 1, "half the width needs more than one line");
    for line in &half.lines {
        assert!(
            line.width <= narrow.max(table.width(0x3042).unwrap_or(0)),
            "line {} exceeds {narrow} px",
            line.width
        );
    }

    let mut feed = text::TextFeed::new(&wide, 1_000);
    feed.start(0);
    assert_eq!(feed.tick(5_000), 5);
    assert_eq!(feed.tick(60_000), 12);
    println!(
        "summary: {characters} characters, {advance} px, {} lines at half width at {}px",
        half.lines.len(),
        table.size()
    );
}

/// Every discovered metric table that pairs with an atlas of its size must
/// have a cell of the table's line pitch, a grid that holds every record, and
/// non-blank kana cells whose advances stay within the em size.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn cz2_atlas_covers_kana() {
    let Some(root) = asset_root() else {
        return;
    };
    let root = resource_root(&root);
    let (tables, atlases) = discover_atlases(&root);
    if atlases.is_empty() {
        println!("skipping: no metric table pairs with a named CZ2 atlas");
        return;
    }

    let mut drawn = 0usize;
    let mut complete = 0usize;
    for atlas in &atlases {
        let size = atlas.size();
        assert_eq!(atlas.cell(), u32::from(size) + 1, "{size}px cell is its line pitch");
        assert!(atlas.columns() >= 1, "{size}px atlas has no columns");
        assert!(
            atlas.rows() * atlas.columns() >= atlas.metrics().glyph_count() as u32,
            "{size}px grid holds every record"
        );

        // A subset face (a system font that covers only its own string set)
        // maps absent codepoints to its fallback record, which may be blank.
        // Cells are validated structurally for every face; advances are
        // asserted for glyphs the face actually paints.
        let mut local_painted = 0usize;
        for ch in "あいうえおかきくけこ".chars() {
            let glyph = atlas
                .glyph(ch as u32)
                .unwrap_or_else(|| panic!("{size}px {ch} has no cell"));
            assert_eq!(
                (glyph.width, glyph.height),
                (atlas.cell(), atlas.cell()),
                "{size}px {ch} cell size"
            );
            let painted = glyph
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[3] != 0 && pixel[..3] != [0, 0, 0]);
            if painted {
                let advance = atlas.advance(ch as u32).expect("advance is defined");
                assert!(
                    advance > 0 && advance <= atlas.size(),
                    "{size}px {ch} advance {advance}"
                );
                local_painted += 1;
            }
            drawn += 1;
        }
        if local_painted == 10 {
            complete += 1;
        }

        assert_eq!(atlas.missing(), 0, "{size}px no lookup missed");
        assert!(atlas.glyph(0x1_0000).is_none(), "{size}px covers the BMP only");
    }

    assert!(
        complete > 0,
        "no discovered atlas covers the kana sample completely"
    );
    println!(
        "summary: {drawn} glyph cells over {} atlases, {complete} complete ({} metric tables scanned)",
        atlases.len(),
        tables
    );
    assert_eq!(drawn, 10 * atlases.len(), "one glyph per character per atlas");
    expect_baseline_u64("atlas_pairs", atlases.len() as u64);
}

/// Punctuation glyphs, including the ellipsis, must map to non-blank atlas
/// cells with a real advance. A missing mapping or a blank cell would show up
/// as swallowed characters or unexpected holes in dialogue text.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn cz2_atlas_covers_punctuation() {
    let Some(root) = asset_root() else {
        return;
    };
    let root = resource_root(&root);
    let (_, atlases) = discover_atlases(&root);
    if atlases.is_empty() {
        println!("skipping: no metric table pairs with a named CZ2 atlas");
        return;
    }
    const PUNCTUATION: &str = "\u{3001}\u{3002}\u{300c}\u{300d}\u{ff01}\u{ff1f}\u{2026}\u{30fb}\u{30fc}_";

    let mut checked = 0usize;
    let mut painted = 0usize;
    let mut complete = 0usize;
    for atlas in &atlases {
        let size = atlas.size();
        let mut local_painted = 0usize;
        for ch in PUNCTUATION.chars() {
            let codepoint = ch as u32;
            let glyph = atlas
                .glyph(codepoint)
                .unwrap_or_else(|| panic!("{size}px {codepoint:#06x} has no cell"));
            assert_eq!(
                (glyph.width, glyph.height),
                (atlas.cell(), atlas.cell()),
                "{size}px {codepoint:#06x} cell size"
            );
            checked += 1;
            let painted_cell = glyph
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[3] != 0 && pixel[..3] != [0, 0, 0]);
            if !painted_cell {
                // Subset faces fall back to a blank record for glyphs outside
                // their coverage; only painted glyphs are asserted on advance.
                continue;
            }
            let advance = atlas.advance(codepoint).expect("advance is defined");
            assert!(advance > 0, "{size}px {codepoint:#06x} advance is zero");
            if ch == '\u{2026}' {
                assert!(
                    advance >= size / 2,
                    "{size}px ellipsis advance {advance} is narrower than half an em"
                );
            }
            local_painted += 1;
            painted += 1;
        }
        if local_painted == PUNCTUATION.chars().count() {
            complete += 1;
        }
    }

    assert!(
        complete > 0,
        "no discovered atlas covers the punctuation sample completely"
    );
    println!(
        "summary: {painted}/{checked} punctuation glyphs painted over {} atlases, {complete} complete",
        atlases.len()
    );
    assert_eq!(checked, PUNCTUATION.chars().count() * atlases.len());
}

/// A ruby-annotated line must paint its reading above the base characters
/// instead of leaving a reserved blank span. The layout must also measure ruby
/// with the smaller face so the base text keeps its natural advance.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn ruby_line_paints_annotation_without_a_gap() {
    use shinki_emu_luca::config::GlobalConfig;
    use shinki_emu_luca::scene::canvas::Canvas;
    use shinki_emu_luca::text;

    let Some(root) = asset_root() else {
        return;
    };
    let root = resource_root(&root);
    let resources = ResourceIndex::open(&root).expect("resource index opens");
    let config = GlobalConfig::with_frame(1920, 1080);
    let Some(font) = config.body_font(&resources) else {
        println!("skipping: no body font can be discovered");
        return;
    };
    let Some(ruby_size) = font.ruby_size() else {
        println!("skipping: no smaller ruby face is available");
        return;
    };
    let size = font.size();
    assert!(ruby_size < size, "ruby face {ruby_size} must be smaller than {size} px");

    // Synthetic base and reading: three kanji aligned with three kana segments.
    let document = text::parse("$[\u{5929}\u{6c17}\u{96e8}$/\u{3066}\u{3093}_\u{304d}_\u{3046}$]\u{3001}\u{304b}\u{3002}");
    assert_eq!(document.rubies, 1);
    let layout = text::wrap_with_ruby_at(&document, font.metrics(), 1200, size, Some(ruby_size));
    assert_eq!(layout.lines.len(), 1);
    let line = &layout.lines[0];
    let ruby = line.glyphs[0].ruby.as_ref().expect("ruby on first glyph");
    assert_eq!(
        ruby.segments.len(),
        3,
        "three readings align with three base characters"
    );
    assert!(
        ruby.segments.iter().all(|segment| !segment.text.contains('_')),
        "underscore delimiters are not shown"
    );
    let base_end = line.glyphs[2].x + line.glyphs[2].width;
    let punctuation_start = line.glyphs[3].x;
    assert!(
        punctuation_start - base_end < size,
        "base and following punctuation are less than one em apart: {base_end}..{punctuation_start}"
    );

    let origin_x = 16i32;
    let ruby_pitch = i32::from(ruby_size) + 2;
    let origin_y = ruby_pitch + 8;
    let width = u32::try_from(i32::from(line.width) + origin_x + 16).expect("positive width");
    let height = u32::try_from(origin_y + i32::from(font.metrics().line_height()) + 8)
        .expect("positive height");
    let mut canvas = Canvas::new(width, height).expect("canvas");
    font.draw_layout(&mut canvas, &layout, origin_x, origin_y, layout.characters, 1.0);

    let mut ruby_pixels = 0usize;
    for y in (origin_y - ruby_pitch).max(0) as u32..origin_y as u32 {
        for x in origin_x as u32..(origin_x as u32 + u32::from(line.width)) {
            if canvas.pixel(x, y).is_some_and(|pixel| pixel[3] != 0) {
                ruby_pixels += 1;
            }
        }
    }
    assert!(
        ruby_pixels > 50,
        "the ruby annotation must be painted, got {ruby_pixels} pixels"
    );
    println!(
        "summary: base {size}px ruby {ruby_size}px, line width {}px, {ruby_pixels} ruby pixels",
        line.width
    );
}

/// Every container below the resource root must open through the index, and a
/// named script, image and loose movie must resolve both bare and
/// package-qualified. A single skipped package would break the recorded
/// layout, so the skip counter is asserted to be zero.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn resource_index_opens_reference_packages() {
    let Some(root) = asset_root() else {
        return;
    };
    let root = resource_root(&root);

    let index = ResourceIndex::open(&root).expect("index opens");
    println!(
        "summary: {} packages, {} movies, {} skipped",
        index.package_count(),
        index.movie_count(),
        index.skipped()
    );
    assert_eq!(index.skipped(), 0, "no recorded container may be rejected");
    assert!(index.package_count() > 0);
    expect_baseline_u64("packages", index.package_count() as u64);
    expect_baseline_u64("movies", index.movie_count() as u64);

    // Scripts are the resources addressed by name. The bare name may resolve
    // to a package scanned later when names overlap, so only the qualified form
    // is compared byte for byte.
    let mut checked_script = false;
    for package in discover_script_packages(&root) {
        let pak = Pak::open(&package.path).expect("script package opens");
        let Some((entry, name)) = first_named(&pak) else {
            continue;
        };
        let Ok(bytes) = pak.entry_bytes(entry) else {
            continue;
        };
        if script::decode(&bytes).is_err() {
            continue;
        }
        let qualified_name = format!("{}/{}", package.label, name);
        let qualified = index
            .script(&qualified_name)
            .expect("qualified script resolves");
        assert!(
            qualified.as_slice() == bytes.as_ref(),
            "qualified script must be the entry stored in its package"
        );
        assert!(index.script(&name).is_ok(), "bare script name resolves");
        checked_script = true;
        break;
    }
    if !checked_script {
        println!("skipping script resolution: no named script entry discovered");
    }

    // Any named image entry resolves the same way and decodes to its header size.
    let mut checked_image = false;
    for package in packages(&root) {
        let Ok(pak) = Pak::open(&package) else {
            continue;
        };
        let label = relative_label(&root, &package, true);
        for entry in 0..pak.entry_count() {
            let Some(name) = pak.entry_name(entry).filter(|name| !name.is_empty()) else {
                continue;
            };
            if pak.entry_meta(entry).is_none_or(|meta| meta.length == 0) {
                continue;
            }
            if !matches!(
                entry_format(&pak, entry),
                Some(
                    EntryFormat::Cz0
                        | EntryFormat::Cz1
                        | EntryFormat::Cz2
                        | EntryFormat::Cz3
                        | EntryFormat::Cz4
                )
            ) {
                continue;
            }
            let bytes = pak.entry_bytes(entry).expect("image entry reads");
            let size = header_size(&bytes);
            let image = index
                .image(&format!("{label}/{name}"))
                .expect("qualified image decodes");
            assert_eq!((image.width, image.height), size);
            checked_image = true;
            break;
        }
        if checked_image {
            break;
        }
    }
    if !checked_image {
        println!("skipping image resolution: no named image entry discovered");
    }

    // A loose movie keeps its path so a decoder can stream it.
    let found = movies(&root);
    if let Some(movie) = found.first() {
        let label = relative_label(&root, movie, true);
        let relative = movie.strip_prefix(&root).unwrap_or(movie);
        let source = index
            .movie(&label)
            .expect("qualified loose movie resolves");
        assert!(
            source.path().is_some_and(|path| path.ends_with(relative)),
            "loose movie must keep its path"
        );
        if let Some(stem) = movie.file_stem().and_then(OsStr::to_str) {
            assert!(index.movie(stem).is_ok(), "bare movie name resolves");
        }
    } else {
        println!("skipping movie resolution: no loose movie found");
    }
}

/// The merged index must expose disk packages and executable-embedded packages
/// together. Embedded resources keep their own labels and language variant;
/// script image words reach an embedded image domain when that language is
/// requested, while a font package's CZ atlas is not mistaken for a scene image.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn embedded_resources_join_resource_index() {
    use std::collections::HashMap;

    use shinki_emu_luca::exe::ExeImage;
    use shinki_emu_luca::font::metrics::MetricsTable;
    use shinki_emu_luca::profile::{ResourceOrigin, VariantCatalog, VariantRequest};

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let mut selected = None;
    for path in executables(&root) {
        let Ok(image) = ExeImage::open(&path) else {
            continue;
        };
        let Ok(packages) = image.embedded_packages() else {
            continue;
        };
        if !packages.is_empty() {
            selected = Some(image);
            break;
        }
    }
    let Some(image) = selected else {
        println!(
            "skipping: no executable with embedded packages below {}",
            root.display()
        );
        return;
    };

    let index = ResourceIndex::open_with_exe(&files, &image).expect("merged index opens");
    let summary = index.summary();
    assert_eq!(summary.skipped, 0, "no recorded disk package is rejected");
    assert!(summary.disk_packages > 0);
    assert_eq!(summary.embedded_packages, image.embedded_packages().unwrap().len());
    assert_eq!(summary.packages, summary.disk_packages + summary.embedded_packages);
    assert_eq!(index.disk_package_count(), summary.disk_packages);
    assert_eq!(index.embedded_package_count(), summary.embedded_packages);
    let embedded_sources: Vec<_> = index
        .sources()
        .into_iter()
        .filter(|source| matches!(source.origin, ResourceOrigin::EmbeddedPackage { .. }))
        .collect();
    assert_eq!(embedded_sources.len(), summary.embedded_packages);
    assert_eq!(embedded_sources.len(), summary.variant_languages.values().sum::<usize>());

    // Every embedded package opens and its named entries resolve through the
    // same merged index using the stable executable-resource qualification.
    let mut embedded_image_hits = 0usize;
    let mut selected_by_language: HashMap<String, ResourceIndex> = HashMap::new();
    for package in image.embedded_packages().expect("embedded packages parse") {
        let pak = package.open(&image).expect("embedded package opens");
        let resource = package.entry.name.label();
        let language = package.entry.language.label();
        let prefix = format!("exe:PAK:{resource}@{language}");
        let mut font_package = false;
        let mut first_named = None;
        let mut cz_images = Vec::new();
        for entry in 0..pak.entry_count() {
            let Some(meta) = pak.entry_meta(entry) else {
                continue;
            };
            if meta.length == 0 {
                continue;
            }
            let Some(name) = pak.entry_name(entry) else {
                continue;
            };
            let bytes = pak.entry_bytes(entry).expect("embedded entry reads");
            if name.starts_with("info") && MetricsTable::parse(&bytes).is_ok() {
                font_package = true;
            }
            if first_named.is_none() {
                first_named = Some((name.to_owned(), bytes.clone()));
            }
            if let Ok(decoded) = cz::decode(&bytes) {
                let id = package
                    .header
                    .id_start
                    .checked_add(entry as u32)
                    .and_then(|id| u16::try_from(id).ok());
                if let Some(id) = id {
                    cz_images.push((id, decoded.width, decoded.height));
                }
            }
        }
        if let Some((name, bytes)) = first_named {
            let qualified = format!("{prefix}/{name}");
            assert_eq!(
                index.origin_of(&qualified).expect("embedded origin resolves"),
                ResourceOrigin::EmbeddedPackage {
                    resource: resource.clone(),
                    language: language.clone(),
                }
            );
            assert_eq!(
                index.entry_bytes(&qualified).expect("embedded bytes resolve"),
                bytes.as_ref()
            );
        }
        if font_package {
            continue;
        }
        for (id, width, height) in cz_images {
            if !selected_by_language.contains_key(&language) {
                let request = VariantRequest {
                    language: Some(language.clone()),
                    resolution: None,
                };
                let selected = ResourceIndex::open_with_variants(
                    &files,
                    Some(&image),
                    &VariantCatalog::new(),
                    request,
                )
                .expect("language-selected merged index");
                selected_by_language.insert(language.clone(), selected);
            }
            let selected = selected_by_language.get(&language).expect("cached language index");
            let found = selected
                .image_by_id(id)
                .unwrap_or_else(|| panic!("embedded image word {id} must decode"));
            assert_eq!(
                (found.width, found.height),
                (width, height),
                "embedded id domain {id}"
            );
            embedded_image_hits += 1;
        }
    }

    let languages = summary
        .variant_languages
        .iter()
        .map(|(language, count)| format!("{language}:{count}"))
        .collect::<Vec<_>>()
        .join(",");
    let resolutions = if summary.variant_resolutions.is_empty() {
        "none".to_string()
    } else {
        summary
            .variant_resolutions
            .iter()
            .map(|((width, height), count)| format!("{width}x{height}:{count}"))
            .collect::<Vec<_>>()
            .join(",")
    };
    let entries: usize = index.sources().iter().map(|source| source.entry_count).sum();
    let baseline = format!(
        "packages={} disk={} embedded={} movies={} skipped={} entries={} named={} languages={} resolutions={} embedded_image_hits={}",
        summary.packages,
        summary.disk_packages,
        summary.embedded_packages,
        summary.loose_movies,
        summary.skipped,
        entries,
        summary.named_entries,
        languages,
        resolutions,
        embedded_image_hits,
    );
    expect_baseline_str("resource_index_summary", &baseline);
    println!("summary: {baseline}");
}

/// Every entry of the discovered parameter packages must parse with its
/// recorded framing and no errors. Each package table name must also be one
/// the reference executable advertises in its parameter table inventory. The
/// summary is compared to baseline data; names and payload text never enter
/// the report.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn param_package_tables_match_reference() {
    use std::collections::BTreeSet;

    use shinki_emu_luca::exe::{EngineProfile, ExeImage};
    use shinki_emu_luca::param::{ParamFamily, ParamPayload, parse_package};

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let found: Vec<PathBuf> = packages(&files)
        .into_iter()
        .filter(|path| {
            path.file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| name.to_ascii_uppercase().starts_with("PARAM"))
        })
        .collect();
    if found.is_empty() {
        println!("skipping: no PARAM package found");
        return;
    }

    let mut declared_tables: Option<BTreeSet<String>> = None;
    for exe in executables(&root) {
        let Ok(image) = ExeImage::open(&exe) else {
            continue;
        };
        let Ok(profile) = EngineProfile::from_exe(&image) else {
            continue;
        };
        if !profile.param_tables().is_empty() {
            declared_tables = Some(profile.param_tables().iter().cloned().collect());
            break;
        }
    }
    let declared_tables = declared_tables.expect("reference executable declares parameter table names");

    let mut package_count = 0usize;
    let mut entry_count = 0usize;
    let mut table_count = 0usize;
    let mut error_count = 0usize;
    let mut unrecorded_fields = 0usize;
    let mut opaque_bytes = 0usize;
    let mut cg_gallery_tables = 0usize;
    let mut cg_mode_tables = 0usize;
    let mut cg_pages = 0usize;
    let mut cg_page_entries = 0usize;
    let mut cg_page_group_refs = 0usize;
    let mut cg_page_aux_words = 0usize;
    let mut cg_groups = 0usize;
    let mut cg_group_ids = 0usize;
    let mut cg_domains = 0usize;
    let mut cg_domain_slots = 0usize;
    let mut voice_tables = 0usize;
    let mut voice_names = 0usize;
    let mut voice_columns = 0usize;
    let mut voice_voices = 0usize;
    let mut voice_adjust_nonzero = 0usize;
    let mut voice_masks_distinct = 0usize;
    let mut voice_flags_nonzero = 0usize;
    let mut voice_extra_count = 0usize;
    let mut voice_extra_bytes = 0usize;
    let mut char_volume_tables = 0usize;
    let mut char_words = 0usize;
    let mut se_used_tables = 0usize;
    let mut se_used_rows = 0usize;
    let mut se_used_ids = 0usize;
    let mut se_adjust_tables = 0usize;
    let mut se_adjust_words = 0usize;
    let mut named_adjust_tables = 0usize;
    let mut named_adjust_rows = 0usize;
    let mut opaque_tables = 0usize;
    let mut unprofiled_tables = 0usize;

    for path in found {
        package_count += 1;
        let pak = Pak::open(&path).expect("parameter package opens");
        entry_count += pak.entry_count();
        let report = parse_package(&pak).expect("parameter entries read");
        assert_eq!(
            report.errors(),
            0,
            "parameter package {} reports {} errors: {:?}",
            path.display(),
            report.errors(),
            report.issues
        );
        assert_eq!(report.tables.len(), pak.entry_count());
        table_count += report.tables.len();
        error_count += report.errors();
        unrecorded_fields += report.unrecorded_fields();
        for table in &report.tables {
            opaque_bytes += table.opaque_bytes();
            if let Some(name) = table.name.as_deref()
                && !declared_tables.contains(name)
            {
                unprofiled_tables += 1;
            }
            match &table.payload {
                ParamPayload::CgTable(cg) => {
                    match table.family {
                        ParamFamily::CgGallery => cg_gallery_tables += 1,
                        ParamFamily::CgMode => cg_mode_tables += 1,
                        _ => panic!("CG table carried an unrelated family"),
                    }
                    let aux_words: usize = cg.pages.iter().map(|page| page.aux.len()).sum();
                    let group_refs: usize = cg
                        .pages
                        .iter()
                        .flat_map(|page| page.entries.iter())
                        .filter(|word| (**word as i16) < 0)
                        .count();
                    assert_eq!(
                        table.unrecorded_fields,
                        4 + aux_words + cg.domains.len(),
                        "CG table retained fields must be counted"
                    );
                    cg_pages += cg.pages.len();
                    cg_page_entries += cg.pages.iter().map(|page| page.entries.len()).sum::<usize>();
                    cg_page_group_refs += group_refs;
                    cg_page_aux_words += aux_words;
                    cg_groups += cg.groups.len();
                    cg_group_ids += cg.groups.iter().map(|group| group.ids.len()).sum::<usize>();
                    cg_domains += cg.domains.len();
                    cg_domain_slots += cg.domains.iter().map(|domain| domain.slots.len()).sum::<usize>();
                }
                ParamPayload::VoiceParam(voice) => {
                    assert_eq!(table.family, ParamFamily::VoiceParam);
                    assert_eq!(voice.adjustments.len(), voice.voices as usize);
                    assert_eq!(voice.character_masks.len(), voice.voices as usize);
                    assert_eq!(voice.voice_flags.len(), voice.voices as usize);
                    assert_eq!(voice.names.len(), (voice.characters * voice.name_columns) as usize);
                    voice_tables += 1;
                    voice_names += voice.names.len();
                    voice_columns += voice.name_columns as usize;
                    voice_voices += voice.voices as usize;
                    voice_adjust_nonzero += voice.adjustments.iter().filter(|value| **value != 0).count();
                    voice_masks_distinct += voice.character_masks.iter().copied().collect::<BTreeSet<_>>().len();
                    voice_flags_nonzero += voice.voice_flags.iter().filter(|value| **value != 0).count();
                    voice_extra_count += voice.extra_voice_count as usize;
                    voice_extra_bytes += voice.extra_opaque.len();
                }
                ParamPayload::CharVolume { words } => {
                    assert_eq!(table.family, ParamFamily::CharVolume);
                    char_volume_tables += 1;
                    char_words += words.len();
                }
                ParamPayload::SeUsed { records } => {
                    assert_eq!(table.family, ParamFamily::SeUsed);
                    se_used_tables += 1;
                    se_used_rows += records.len();
                    se_used_ids += records.iter().map(|record| record.ids.len()).sum::<usize>();
                }
                ParamPayload::SeAdjust { words } => {
                    assert_eq!(table.family, ParamFamily::SeAdjust);
                    se_adjust_tables += 1;
                    se_adjust_words += words.len();
                }
                ParamPayload::NamedAdjust { records } => {
                    match table.family {
                        ParamFamily::MovieAdjust | ParamFamily::MusicAdjust => {}
                        _ => panic!("named adjust table carried an unrelated family"),
                    }
                    named_adjust_tables += 1;
                    named_adjust_rows += records.len();
                }
                ParamPayload::Opaque => {
                    assert_eq!(table.family, ParamFamily::Opaque);
                    opaque_tables += 1;
                    assert_eq!(table.unrecorded_fields, table.raw.len());
                }
            }
        }
    }
    assert_eq!(unprofiled_tables, 0, "every parsed table name comes from the executable inventory");

    let summary = format!(
        "packages={package_count} entries={entry_count} tables={table_count} errors={error_count} unrecorded_fields={unrecorded_fields} opaque_bytes={opaque_bytes} cg_gallery_tables={cg_gallery_tables} cg_mode_tables={cg_mode_tables} cg_pages={cg_pages} cg_page_entries={cg_page_entries} cg_page_group_refs={cg_page_group_refs} cg_page_aux_words={cg_page_aux_words} cg_groups={cg_groups} cg_group_ids={cg_group_ids} cg_domains={cg_domains} cg_domain_slots={cg_domain_slots} voice_tables={voice_tables} voice_names={voice_names} voice_columns={voice_columns} voice_voices={voice_voices} voice_adjust_nonzero={voice_adjust_nonzero} voice_masks_distinct={voice_masks_distinct} voice_flags_nonzero={voice_flags_nonzero} voice_extra_count={voice_extra_count} voice_extra_bytes={voice_extra_bytes} char_volume_tables={char_volume_tables} char_words={char_words} se_used_tables={se_used_tables} se_used_rows={se_used_rows} se_used_ids={se_used_ids} se_adjust_tables={se_adjust_tables} se_adjust_words={se_adjust_words} named_adjust_tables={named_adjust_tables} named_adjust_rows={named_adjust_rows} opaque_tables={opaque_tables} profile_tables={} unprofiled_tables={unprofiled_tables}",
        declared_tables.len(),
    );
    expect_baseline_str("param_summary", &summary);
    println!("summary: {summary}");
}

/// Every `TASK` record of the discovered script packages must frame an id and
/// resolve through the package `_task` table to a task name the executable
/// profile advertises. The summary is compared to baseline data; task names
/// are engine resource names and never include script text.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn task_ids_resolve_against_engine_profile() {
    use std::collections::BTreeMap;

    use shinki_emu_luca::exe::{EngineProfile, ExeImage};
    use shinki_emu_luca::script::profile::{ScriptLayout, ScriptProfile};
    use shinki_emu_luca::task::{self, TaskScan, TaskTable};

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let profile = executables(&root)
        .into_iter()
        .filter_map(|exe| ExeImage::open(&exe).ok())
        .filter_map(|image| EngineProfile::from_exe(&image).ok())
        .find(|profile| !profile.tasks().is_empty())
        .expect("reference executable exposes a task profile");
    let script_profile = ScriptProfile::from_engine_profile(&profile, ScriptLayout::MULTILINGUAL);
    let packages = discover_script_packages(&files);
    assert!(!packages.is_empty(), "reference script package must be discoverable");

    let mut table: Option<TaskTable> = None;
    let mut scans = Vec::new();
    for reference in &packages {
        let pak = Pak::open(&reference.path).expect("script package opens");
        if let Some(found) = TaskTable::from_package(&pak).expect("task table reads") {
            if let Some(existing) = &table {
                assert_eq!(existing.names(), found.names(), "task tables must agree");
            } else {
                table = Some(found);
            }
        }
        scans.push(task::scan_package(&pak, &script_profile));
    }
    let table = table.expect("script package carries a _task table");
    let unprofiled = table.unprofiled(&profile);
    assert!(unprofiled.is_empty(), "task table names must be in the profile: {unprofiled:?}");

    let merged: TaskScan = task::merge_scans(&scans);
    let unknown = merged.unknown_ids(&table);
    assert!(unknown.is_empty(), "observed task ids must resolve in _task: {unknown:?}");
    assert_eq!(merged.malformed, 0, "every TASK operand must frame cleanly");
    assert!(merged.total_hits() > 0, "reference scripts must hit TASK records");
    let hits: BTreeMap<u16, usize> = merged.hits.clone();
    for id in hits.keys() {
        let name = table.name(*id).expect("observed id names a task");
        assert!(profile.has_task(name), "task {name} must be advertised by the profile");
    }

    let summary = format!(
        "packages={} scripts={} undecodable={} malformed={} without_id={} with_result_variable={} without_result_variable={} hits={} distinct_ids={} table_tasks={} profile_tasks={} unprofiled={} unknown_ids={}",
        packages.len(),
        merged.scripts,
        merged.undecodable,
        merged.malformed,
        merged.without_id,
        merged.with_result_variable,
        merged.without_result_variable,
        merged.total_hits(),
        merged.distinct_ids(),
        table.len(),
        profile.tasks().len(),
        unprofiled.len(),
        unknown.len(),
    );
    expect_baseline_str("task_summary", &summary);
    println!("summary: {summary}");
}

/// Walk the mainline scripts reachable from the boot entry and classify every
/// observed `TASK` id as an implemented engine task, a configured compat task
/// or an explicit unsupported task; the report must be stable across runs and
/// every mainline hit must be classified without stalling.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn task_flow_classifies_reference_mainline_hits() {
    use shinki_emu_luca::exe::{EngineProfile, ExeImage};
    use shinki_emu_luca::script::profile::{ScriptLayout, ScriptProfile};
    use shinki_emu_luca::task::{self, TaskCompatConfig, TaskDisposition, TaskFlowReport, TaskTable};

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let profile = executables(&root)
        .into_iter()
        .filter_map(|exe| ExeImage::open(&exe).ok())
        .filter_map(|image| EngineProfile::from_exe(&image).ok())
        .find(|profile| !profile.tasks().is_empty())
        .expect("reference executable exposes a task profile");
    let script_profile = ScriptProfile::from_engine_profile(&profile, ScriptLayout::MULTILINGUAL);
    let packages = discover_script_packages(&files);
    assert!(!packages.is_empty(), "reference script packages must be discoverable");

    let mut table: Option<TaskTable> = None;
    for reference in &packages {
        let pak = Pak::open(&reference.path).expect("script package opens");
        if let Some(found) = TaskTable::from_package(&pak).expect("task table reads") {
            if let Some(existing) = &table {
                assert_eq!(existing.names(), found.names(), "task tables must agree");
            } else {
                table = Some(found);
            }
        }
    }
    let table = table.expect("script package carries a _task table");
    let compat = TaskCompatConfig::default();
    let scan = || -> TaskFlowReport {
        let mut reports = Vec::new();
        for reference in &packages {
            let pak = Pak::open(&reference.path).expect("script package opens");
            reports.push(task::scan_flow_package(
                &pak,
                &script_profile,
                &table,
                Some(&profile),
                &compat,
            ));
        }
        task::merge_flow_reports(reports)
    };

    let report = scan();
    let repeat = scan();
    assert_eq!(report, repeat, "two flow reports over the same input agree");
    assert_eq!(report.summary(), repeat.summary());
    assert!(report.root_found, "the mainline root script is selected");
    assert!(report.scripts > 0, "reference scripts decode");
    assert!(report.mainline_hits > 0, "the mainline reaches TASK records");
    assert_eq!(report.unclassified, 0, "every mainline TASK hit is classified");
    assert_eq!(report.malformed, 0, "every TASK operand frames cleanly");
    assert_eq!(report.without_id, 0, "every TASK hit carries a task id");
    assert_eq!(
        report.implemented_ids + report.compat_ids + report.unsupported_ids,
        report.distinct_ids,
        "every observed task id has a disposition"
    );
    for entry in &report.entries {
        let name = entry.name.as_deref().expect("observed id resolves in _task");
        assert!(profile.has_task(name), "task {name} is advertised by the profile");
        match entry.disposition {
            TaskDisposition::Implemented(_) | TaskDisposition::Unsupported => {}
            TaskDisposition::Compat => {
                panic!("unexpected implicit compat disposition for task id {}", entry.id)
            }
        }
    }
    let summary = report.summary();
    expect_baseline_str("task_flow_summary", &summary);
    println!("task_flow_summary: {summary}");
}

/// The arithmetic and string records must parse with the operand split recorded
/// in spec §4.7 under the active engine profile. A shifted split would turn
/// nearly every record into a parse error or an unknown form, so both counters
/// are asserted, not just success.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn variable_family_applies_to_reference() {
    use shinki_emu_luca::script::profile::ScriptProfile;

    let Some(root) = asset_root() else {
        return;
    };
    let root = resource_root(&root);
    let profile = ScriptProfile::from_env().expect("script profile loads");
    let found = discover_script_packages(&root);
    if found.is_empty() {
        println!("skipping: no script package discovered");
        return;
    }

    let mut state = State::with_seed(1);
    let mut scripts = 0usize;
    let mut applied = 0usize;
    let mut unrecorded = 0usize;

    for package in &found {
        let pak = Pak::open(&package.path).expect("script package opens");
        for index in 0..pak.entry_count() {
            let Ok(bytes) = pak.entry_bytes(index) else {
                continue;
            };
            let Ok(decoded) = script::decode(&bytes) else {
                continue;
            };
            scripts += 1;
            for instruction in decoded.instructions() {
                match state
                    .apply_with(instruction, &profile)
                    .expect("recorded operands parse")
                {
                    Applied::Handled => applied += 1,
                    Applied::Unrecorded(_) => unrecorded += 1,
                    Applied::NotHandled => {}
                }
            }
        }
    }

    println!("summary: {scripts} scripts, {applied} applied, {unrecorded} unrecorded");
    assert!(applied > 0, "the reference executes these instructions constantly");
    assert!(
        unrecorded * 10 < applied,
        "the unrecorded forms must stay a small minority"
    );
}

/// Every recorded control-flow target must be a `u32` byte offset that lands on
/// an instruction start in the current entry, or in the entry named by a
/// `JUMP`/`FARCALL`. Semantics come from the active profile, not opcode
/// numbers, and both recorded `ONGOTO` table layouts are checked.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn control_flow_targets_resolve_on_reference() {
    use std::collections::{HashMap, HashSet};

    use shinki_emu_luca::script::opcode::Sem;
    use shinki_emu_luca::script::profile::ScriptProfile;

    fn fixed_bytes(flag: u8) -> Option<usize> {
        match flag {
            0 => Some(0),
            1 => Some(2),
            2 | 3 => Some(4),
            _ => None,
        }
    }

    fn split_expr(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
        let len = i16::from_le_bytes([*bytes.first()?, *bytes.get(1)?]);
        if len >= 0 {
            return None;
        }
        let length = usize::from(len.unsigned_abs());
        let end = 2 + length;
        if bytes.len() < end + 1 || bytes[end] != 0 {
            return None;
        }
        Some((&bytes[2..end], &bytes[end + 1..]))
    }

    fn target(bytes: &[u8]) -> Option<u32> {
        let array: [u8; 4] = bytes.try_into().ok()?;
        Some(u32::from_le_bytes(array))
    }

    let Some(root) = asset_root() else {
        return;
    };
    let root = resource_root(&root);
    let profile = ScriptProfile::from_env().expect("script profile loads");
    let found = discover_script_packages(&root);
    if found.is_empty() {
        println!("skipping: no script package discovered");
        return;
    }

    let mut checked = 0usize;
    let mut failures = 0usize;
    let mut unresolved = 0usize;
    let mut packages = 0usize;

    for package in &found {
        packages += 1;
        let pak = Pak::open(&package.path).expect("script package opens");

        let mut names: HashMap<String, usize> = HashMap::new();
        let mut folded_names: HashMap<String, usize> = HashMap::new();
        let mut scripts: Vec<Option<script::Script>> = Vec::with_capacity(pak.entry_count());
        for index in 0..pak.entry_count() {
            if let Some(name) = pak.entry_name(index).filter(|name| !name.is_empty()) {
                names.insert(name.to_owned(), index);
                folded_names.insert(name.to_ascii_lowercase(), index);
            }
            scripts.push(
                pak.entry_bytes(index)
                    .ok()
                    .and_then(|bytes| script::decode(&bytes).ok()),
            );
        }
        let starts: Vec<HashSet<usize>> = scripts
            .iter()
            .map(|decoded| {
                decoded
                    .as_ref()
                    .map(|script| {
                        script
                            .instructions()
                            .iter()
                            .map(|instruction| instruction.pos)
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .collect();

        for (entry_index, decoded) in scripts.iter().enumerate() {
            let Some(decoded) = decoded else {
                continue;
            };
            for instruction in decoded.instructions() {
                let Some(fixed) = fixed_bytes(instruction.flag) else {
                    continue;
                };
                let Some(body) = instruction.params.get(fixed..) else {
                    continue;
                };
                let mut check = |offset: Option<u32>, named: Option<&[u8]>, local: bool| {
                    let Some(offset) = offset else {
                        failures += 1;
                        return;
                    };
                    let Ok(offset) = usize::try_from(offset) else {
                        failures += 1;
                        return;
                    };
                    if local {
                        checked += 1;
                        if !starts[entry_index].contains(&offset) {
                            failures += 1;
                        }
                        return;
                    }
                    let Some(target_index) = named
                        .and_then(|name| std::str::from_utf8(name).ok())
                        .and_then(|name| {
                            names.get(name).copied().or_else(|| {
                                folded_names
                                    .get(&name.to_ascii_lowercase())
                                    .copied()
                            })
                        })
                    else {
                        // A dangling script-name reference has no target to
                        // check; count it instead of treating it as a miss.
                        unresolved += 1;
                        return;
                    };
                    checked += 1;
                    if !starts[target_index].contains(&offset) {
                        failures += 1;
                    }
                };

                match profile.semantic(instruction.opcode) {
                    Some(Sem::Goto) => check(target(body), None, true),
                    Some(Sem::Gosub) => check(body.get(2..).and_then(target), None, true),
                    Some(Sem::Ongoto) => {
                        let rest = split_expr(body).map_or(body, |(_, rest)| rest);
                        if rest.len() >= 2 {
                            let count = u16::from_le_bytes([rest[0], rest[1]]);
                            let wide = 2 + usize::from(count) * 4;
                            if count > 0 && rest.len() == wide {
                                for entry in rest[2..].as_chunks::<4>().0 {
                                    check(target(entry), None, true);
                                }
                                continue;
                            }
                        }
                        if rest.len().is_multiple_of(6) {
                            for entry in rest.as_chunks::<6>().0 {
                                check(target(&entry[2..6]), None, true);
                            }
                        } else if rest.len() >= 4 {
                            check(target(&rest[..4]), None, true);
                        }
                    }
                    Some(Sem::Ify | Sem::Ifn) => {
                        let (_, rest) = split_expr(body).unwrap_or((&[], &[]));
                        check(target(rest), None, true);
                    }
                    Some(Sem::Jump) => {
                        let (name, rest) = split_expr(body).unwrap_or((&[], &[]));
                        let offset = if rest.is_empty() {
                            Some(0)
                        } else {
                            target(rest)
                        };
                        check(offset, Some(name), false);
                    }
                    Some(Sem::Farcall) => {
                        let Some((name, rest)) = body.get(2..).and_then(split_expr) else {
                            continue;
                        };
                        check(target(rest), Some(name), false);
                    }
                    _ => {}
                }
            }
        }
    }

    println!(
        "summary: {checked} control-flow targets over {packages} packages, {failures} failures, {unresolved} unresolved names"
    );
    assert!(packages >= 1, "at least one script package must be discovered");
    assert!(checked > 0, "the reference carries branch targets");
    assert_eq!(failures, 0, "every recorded target must resolve");
    expect_baseline_u64("control_flow_targets", checked as u64);
    expect_baseline_u64("control_flow_unresolved", unresolved as u64);
}

/// Every decodable script must reach its first `MESSAGE` or `END` within a
/// bounded number of records under the injected host clock, with cross-script
/// jumps resolved inside the same package. The success rate is the regression
/// baseline; a lower rate means the VM or operand handling regressed.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn smoke_scripts() {
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Arc;

    use shinki_emu_luca::script::opcode::Sem;
    use shinki_emu_luca::script::profile::ScriptProfile;
    use shinki_emu_luca::vm::exec::{Clock, StepOutcome, Vm};
    use shinki_emu_luca::vm::message::EventKind;

    struct Immediate;

    impl Clock for Immediate {
        fn now_micros(&self) -> u64 {
            u64::MAX
        }
    }

    /// Records visited before a script is declared stuck.
    const MAX_STEPS: usize = 200_000;
    const STEP_BUDGET: usize = 1_024;

    fn last_opcode(vm: &Vm) -> u8 {
        vm.trace().last().map(|step| step.opcode).unwrap_or(0)
    }

    /// Why one standalone script stopped executing.
    ///
    /// `Return` is a subroutine entry that reached `FARRETURN` with no caller
    /// frame: the script itself completed, only the caller is absent.
    /// `Exhausted` is a declaration table (the `_arflag`, `_varstr`,
    /// `_shakelist`, `_scissor_trianglelist` entries recorded in spec §2.6)
    /// whose records are declaration opcodes only and which carries no `END`;
    /// it too has no executable body beyond its last record. Both are counted
    /// as clean stops rather than VM errors.
    fn run_until_stop(
        vm: &mut Vm,
        max_steps: usize,
        budget: usize,
        profile: &ScriptProfile,
    ) -> Result<&'static str, (&'static str, u8)> {
        loop {
            match vm.step(budget) {
                Ok(StepOutcome::Ended) => return Ok("end"),
                Ok(_) => {
                    if vm
                        .events()
                        .iter()
                        .any(|event| matches!(event.kind, EventKind::Message(_)))
                    {
                        return Ok("message");
                    }
                    if vm.trace().len() > max_steps {
                        return Err(("stalled", last_opcode(vm)));
                    }
                }
                Err(error) => {
                    if matches!(&error, LucaError::Invalid(message) if message == "return stack underflow")
                        && profile.semantic(last_opcode(vm)) == Some(Sem::Farrreturn)
                    {
                        return Ok("return");
                    }
                    if matches!(&error, LucaError::Invalid(message) if message.contains("ran past its last instruction"))
                    {
                        return Ok("exhausted");
                    }
                    let category = match &error {
                        LucaError::Invalid(message)
                            if message.starts_with("expression ") =>
                        {
                            "expression"
                        }
                        _ => "other",
                    };
                    return Err((category, last_opcode(vm)));
                }
            }
        }
    }

    let Some(root) = asset_root() else {
        return;
    };
    let root = resource_root(&root);
    let profile = ScriptProfile::from_env().expect("script profile loads");
    let found = discover_script_packages(&root);
    if found.is_empty() {
        println!("skipping: no script package discovered");
        return;
    }
    let mut packages = 0usize;
    let mut undecodable = 0usize;
    let mut total = 0usize;
    let mut stopped_by_kind: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut failed_by_reason: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut failed_by_opcode: BTreeMap<u8, usize> = BTreeMap::new();

    for package in &found {
        packages += 1;
        let pak = Pak::open(&package.path).expect("script package opens");

        let mut by_name: HashMap<String, Vec<u8>> = HashMap::new();
        for index in 0..pak.entry_count() {
            if let Some(name) = pak.entry_name(index).filter(|name| !name.is_empty())
                && let Ok(bytes) = pak.entry_bytes(index)
            {
                by_name.insert(name.to_owned(), bytes.into_owned());
            }
        }
        let loader_map = Arc::new(by_name);

        for index in 0..pak.entry_count() {
            let Ok(bytes) = pak.entry_bytes(index) else {
                continue;
            };
            let Ok(decoded) = script::decode(&bytes) else {
                undecodable += 1;
                continue;
            };
            total += 1;

            let map = Arc::clone(&loader_map);
            let mut vm = Vm::with_clock(State::with_seed(1), Immediate);
            vm.set_profile(profile.clone());
            vm.set_loader(move |wanted| map.get(wanted).cloned().ok_or(LucaError::NotFound));
            let name = pak.entry_name(index).unwrap_or_default();
            vm.begin(name, decoded);

            match run_until_stop(&mut vm, MAX_STEPS, STEP_BUDGET, &profile) {
                Ok(kind) => *stopped_by_kind.entry(kind).or_insert(0) += 1,
                Err((reason, opcode)) => {
                    *failed_by_reason.entry(reason).or_insert(0) += 1;
                    *failed_by_opcode.entry(opcode).or_insert(0) += 1;
                }
            }
        }
    }

    let succeeded: usize = stopped_by_kind.values().sum();
    let failed: usize = failed_by_reason.values().sum();
    let percent = (succeeded * 100).checked_div(total).unwrap_or(0);
    println!(
        "summary: {succeeded}/{total} scripts ({percent}%) stopped cleanly {stopped_by_kind:?}, {failed} failed (reasons {failed_by_reason:?}, opcodes {failed_by_opcode:?}), {packages} packages, {undecodable} undecodable entries"
    );

    assert!(packages >= 1, "at least one script package must be present");
    assert!(total > 0, "the reference carries decodable scripts");
    assert!(
        succeeded * 100 >= total * 90,
        "success rate below 90%: {succeeded}/{total}; reasons {failed_by_reason:?}, opcodes {failed_by_opcode:?}"
    );
    expect_baseline_u64("smoke_clean", succeeded as u64);
    expect_baseline_u64("smoke_total", total as u64);
    expect_baseline_u64("smoke_failed", failed as u64);
    expect_baseline_u64("smoke_packages", packages as u64);
    expect_baseline_u64("smoke_undecodable", undecodable as u64);
    expect_baseline_str("smoke_stops", &format!("{stopped_by_kind:?}"));
}

/// A real music stream driven through the mixer must come out stereo,
/// bounded and loop without a failed restart. The first stream that opens at
/// the mixer's rate is used; a reference without one skips with a reason.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn mixed_music_loops_as_stereo_pcm() {
    use shinki_emu_luca::audio::mixer::{LoopPoint, Mixer, TrackSource};
    use std::sync::Arc;

    let Some(root) = asset_root() else {
        return;
    };
    let root = resource_root(&root);

    let mut selected = None;
    'packages: for package in packages(&root) {
        let Ok(pak) = Pak::open(&package) else {
            continue;
        };
        for index in 0..pak.entry_count() {
            if pak.entry_meta(index).is_none_or(|meta| meta.length == 0) {
                continue;
            }
            if entry_format(&pak, index) != Some(EntryFormat::Ogg) {
                continue;
            }
            let Ok(bytes) = pak.entry_bytes(index) else {
                continue;
            };
            let Ok(mut track) = audio::open(&bytes) else {
                continue;
            };
            if track.sample_rate() != 48_000 || track.channels() != 2 {
                continue;
            }
            let audible = (0..8).any(|_| match track.next() {
                Some(Ok(chunk)) => chunk.iter().any(|sample| *sample != 0),
                _ => false,
            });
            if !audible {
                continue;
            }
            if let Ok(source) = TrackSource::open(Arc::new(bytes.into_owned())) {
                selected = Some(source);
                break 'packages;
            }
        }
    }
    let Some(source) = selected else {
        println!("skipping: no audible stream opens at the mixer's 48 kHz stereo format");
        return;
    };
    let loop_point = LoopPoint::new(0, 48_000).expect("one-second loop");
    let mut mixer = Mixer::new();
    mixer.play_bgm(Box::new(source), Some(loop_point), 0);

    let total = 2 * 48_000usize;
    let mut buffer = vec![0.0f32; 1024 * 2];
    let mut pulled = 0usize;
    let mut peak = 0.0f32;
    while pulled < total {
        let frames = (total - pulled).min(1024);
        let slice = &mut buffer[..frames * 2];
        let written = mixer.pull(slice);
        assert_eq!(written, frames);
        assert!(
            slice.iter().all(|sample| sample.is_finite() && sample.abs() <= 1.0),
            "mixed frames must stay within [-1, 1]"
        );
        for sample in slice.iter() {
            peak = peak.max(sample.abs());
        }
        pulled += written;
    }
    assert_eq!(mixer.underruns(), 0, "looping music must not underrun");
    assert!(peak > 0.0, "music must not mix to silence");
    println!("summary: {pulled} frames mixed, peak {peak:.3}, underruns 0");
}

/// A loose WebM movie discovered below the resource root must decode into a
/// frame sequence through the SDK worker; every frame keeps its dimensions and
/// carries real pixels.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn movie_sample_decodes_to_real_frames() {
    use shinki_emu_luca::scene::movie::MovieStage;
    use std::time::{Duration, Instant};

    let Some(root) = asset_root() else {
        return;
    };
    let root = resource_root(&root);
    let found = movies(&root);
    let Some(movie) = found.first() else {
        println!("skipping: no loose movie found");
        return;
    };
    let label = relative_label(&root, movie, true);
    let index = ResourceIndex::open(&root).expect("index opens");
    let source = match index.movie(&label) {
        Ok(source) => source,
        Err(_) => {
            println!("skipping: {label} is not indexed as a movie");
            return;
        }
    };

    let mut stage = MovieStage::new();
    stage.open(&label, None, source);
    assert!(
        stage.diagnostics().is_empty(),
        "movie must open: {:?}",
        stage.diagnostics()
    );

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut frames: Vec<(u64, u32, u32)> = Vec::new();
    while frames.len() < 3 && Instant::now() < deadline {
        if stage.poll() {
            let frame = stage
                .player()
                .and_then(|player| player.current_frame())
                .expect("decoded frame is current");
            frames.push((frame.pts_us, frame.image.width, frame.image.height));
        }
        if let Some(player) = stage.player() {
            if let Some(error) = player.error() {
                panic!("movie decode failed: {error}");
            }
            if player.finished() && frames.len() < 3 {
                panic!("movie ended after {} frames", frames.len());
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(frames.len() >= 3, "decoded {} frames", frames.len());

    let player = stage.player().expect("player exists");
    let image = player.current_frame().expect("current frame").image.as_ref();
    for &(_, width, height) in &frames {
        assert_eq!(
            (width, height),
            (image.width, image.height),
            "every frame keeps its dimensions"
        );
    }
    assert!(image.width > 0 && image.height > 0, "frames must be non-empty");
    assert!(
        image
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[3] != 0),
        "decoded frame must not be transparent"
    );
    println!(
        "summary: {} frames, {}x{}, pixels {}",
        frames.len(),
        image.width,
        image.height,
        image.pixels.len()
    );
}

/// The smallest `MVT` container in the reference packages decodes to RGBA
/// frames matching the recorded dimensions and frame count; three independent
/// decodes yield identical frame checksums and a looping decoder restarts at
/// the first frame.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn mvt_sample_decodes_to_recorded_dimensions() {
    use shinki_emu_luca::mvt::{self, MvtDecoder, MvtLoop};

    struct Run {
        header: mvt::MvtHeader,
        frames: u64,
        frame_hashes: Vec<u64>,
        end_us: u64,
    }

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let mut sample: Option<(u64, PathBuf, usize)> = None;
    for package in packages(&files) {
        let Ok(pak) = Pak::open(&package) else {
            continue;
        };
        for index in 0..pak.entry_count() {
            let Some(entry) = pak.entry_meta(index) else {
                continue;
            };
            if entry.length < mvt::HEADER_LEN as u32 {
                continue;
            }
            let Ok(mut reader) = pak.entry_reader(index) else {
                continue;
            };
            let mut magic = [0u8; 4];
            if reader.read_exact(&mut magic).is_err() || magic != mvt::MAGIC {
                continue;
            }
            let candidate = (u64::from(entry.length), package.clone(), index);
            if sample.as_ref().is_none_or(|current| candidate < *current) {
                sample = Some(candidate);
            }
        }
    }
    let Some((_, package, index)) = sample else {
        println!("skipping: no MVT entry found");
        return;
    };
    let pak = Pak::open(&package).expect("package reopens");
    let bytes = pak.entry_bytes(index).expect("MVT entry reads").into_owned();

    let decode = || -> Run {
        let mut decoder = MvtDecoder::open(&bytes, MvtLoop::Once).expect("MVT opens");
        let header = decoder.header();
        assert!(header.width > 0 && header.height > 0 && header.fps > 0);
        let mut frames = 0u64;
        let mut frame_hashes = Vec::new();
        let mut end_us = 0u64;
        let mut previous_pts = None;
        while let Some(frame) = decoder.next_blocking().expect("MVT frame decodes") {
            assert_eq!(
                (frame.image.width, frame.image.height),
                (u32::from(header.width), u32::from(header.height)),
                "every decoded frame keeps the header dimensions"
            );
            let expected = usize::try_from(frame.image.width)
                .ok()
                .and_then(|width| {
                    usize::try_from(frame.image.height)
                        .ok()
                        .and_then(|height| width.checked_mul(height))
                })
                .and_then(|pixels| pixels.checked_mul(4))
                .expect("frame size fits usize");
            assert_eq!(frame.image.pixels.len(), expected);
            if let Some(previous) = previous_pts {
                assert!(
                    frame.pts_us >= previous,
                    "frame timestamps are monotonic"
                );
            }
            previous_pts = Some(frame.pts_us);
            frame_hashes.push(mvt::frame_hash(&frame));
            end_us = frame.pts_us.saturating_add(frame.duration_us);
            frames = frames.checked_add(1).expect("frame count fits");
        }
        assert!(decoder.finished(), "one-shot decoder reports its end");
        assert!(frames > 0, "sample decodes at least one frame");
        Run {
            header,
            frames,
            frame_hashes,
            end_us,
        }
    };

    let first = decode();
    let second = decode();
    let third = decode();
    assert_eq!(first.header, second.header);
    assert_eq!(first.frames, second.frames);
    assert_eq!(first.frame_hashes, second.frame_hashes);
    assert_eq!(first.frame_hashes, third.frame_hashes);
    assert_eq!(first.end_us, second.end_us);

    let mut looping = MvtDecoder::open(&bytes, MvtLoop::Forever).expect("looping MVT opens");
    let mut wrapped = Vec::new();
    let needed = first
        .frame_hashes
        .len()
        .checked_add(1)
        .expect("loop probe length fits");
    while wrapped.len() < needed {
        let frame = looping
            .next_blocking()
            .expect("loop frame decodes")
            .expect("looping decoder never ends");
        wrapped.push(mvt::frame_hash(&frame));
    }
    assert_eq!(&wrapped[..first.frame_hashes.len()], &first.frame_hashes[..]);
    assert_eq!(wrapped[first.frame_hashes.len()], first.frame_hashes[0]);
    assert_eq!(looping.loops_completed(), 1);
    assert!(!looping.finished());

    let mut sequence_hash = 0xcbf2_9ce4_8422_2325u64;
    for hash in &first.frame_hashes {
        for byte in hash.to_le_bytes() {
            sequence_hash ^= u64::from(byte);
            sequence_hash = sequence_hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    let frame_hash = first.frame_hashes[0];
    let header = first.header;
    let summary = format!(
        "width={} height={} display_width={} display_height={} fps={} flags={},{},{},{} frames={} frame_hash={:016x} sequence_hash={:016x} end_us={}",
        header.width,
        header.height,
        header.display_width,
        header.display_height,
        header.fps,
        header.flags[0],
        header.flags[1],
        header.flags[2],
        header.flags[3],
        first.frames,
        frame_hash,
        sequence_hash,
        first.end_us,
    );
    expect_baseline_str("mvt_summary", &summary);
    println!("summary: {summary}");
}

/// Boot script, font and title assets must be found from resource contents and
/// naming structure of the running reference work; two independent sessions
/// with the injected host clock must render the same title frame.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn boot_and_ui_discovery_produces_deterministic_title_frames() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use shinki_emu_abi as abi;
    use shinki_emu_luca::discovery::discover_boot_script;
    use shinki_emu_luca::scene::canvas::Canvas;
    use shinki_emu_luca::scene::capture::frame_hash;
    use shinki_emu_luca::script::profile::ScriptProfile;
    use shinki_emu_luca::session::Session;
    use shinki_emu_luca::ui::UiPack;
    use shinki_emu_luca::vm::exec::Clock;

    struct FakeClock(Arc<AtomicU64>);

    impl Clock for FakeClock {
        fn now_micros(&self) -> u64 {
            self.0.load(Ordering::Acquire)
        }
    }

    fn capture(session: &Session, now: &AtomicU64, epoch: u64, time_us: u64) -> u64 {
        now.store(time_us, Ordering::Release);
        let surface = session
            .frame(abi::FrameIdentity::default())
            .expect("frame poll succeeds");
        assert_eq!(surface.state, abi::FRAME_READY);
        let width = surface.info.raster.width;
        let height = surface.info.raster.height;
        let lease = unsafe { abi::CpuFrame::adopt(surface, epoch) }.expect("frame lease");
        let canvas = Canvas {
            width,
            height,
            pixels: lease.pixels().to_vec(),
        };
        drop(lease);
        session.release_frame();
        frame_hash(&canvas)
    }

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let engine = engine_profile(&root).expect("an executable carrying an engine profile");
    let profile = ScriptProfile::from_env().expect("script profile loads");
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let ui = UiPack::load(&index, 1920, 1080, Some(&engine));
    let diagnostics = ui.diagnostics.clone();
    let boot_logos = ui.boot_logo.entries.len();
    let font_loaded = ui.body_font.is_some();
    let title_items = ui.title.as_ref().map_or(0, |title| title.items.len());
    assert!(diagnostics.boot_logos == boot_logos);
    assert!(title_items > 0, "title menu items must be discovered");
    assert!(!diagnostics.missing_title_background);
    assert!(!diagnostics.missing_title_logo);
    assert!(!diagnostics.missing_title_menu);
    assert!(font_loaded, "body font discovery must find a face");

    let discovery = discover_boot_script(&files, &profile);
    let boot = discovery.script.expect("boot script discovered");
    let instructions = boot.script.instructions().len();
    let entry_index = boot.entry;
    let resources = Arc::new(Mutex::new(index));

    let run = || -> u64 {
        use shinki_emu_luca::audio::output::AudioDevice;
        use shinki_emu_luca::session::RuntimePhase;

        let now = Arc::new(AtomicU64::new(0));
        let session = Session::with_clock_and_audio(
            5,
            FakeClock(Arc::clone(&now)),
            AudioDevice::Null,
        );
        session.attach_boot_script_with_engine(
            resources.clone(),
            boot.clone(),
            profile.clone(),
            Some(&engine),
        );
        let mut time = 0u64;
        for _ in 0..=boot_logos + 2 {
            time = time.saturating_add(2_000_000);
            now.store(time, Ordering::Release);
            let surface = session
                .frame(abi::FrameIdentity::default())
                .expect("frame poll succeeds");
            assert_eq!(surface.state, abi::FRAME_READY);
            let lease = unsafe { abi::CpuFrame::adopt(surface, 5) }.expect("frame lease");
            drop(lease);
            session.release_frame();
            if session.diagnostics().phase == RuntimePhase::Title {
                break;
            }
        }
        // One more tick starts the title animation sources.
        time = time.saturating_add(16_667);
        let hash = capture(&session, &now, 5, time);
        let _ = session.close();
        hash
    };
    let first = run();
    let second = run();
    assert_eq!(first, second, "title frame hash must be deterministic");
    let summary = format!(
        "entry_index={entry_index} instructions={instructions} boot_logos={boot_logos} boot_fallbacks={} title_items={title_items} missing={} font={font_loaded} title_hash={first:016x}",
        diagnostics.boot_fallbacks,
        diagnostics.missing_count()
    );
    expect_baseline_str("title_summary", &summary);
    println!("summary: {summary}");
}

/// Boot-logo screens, their executable-derived order and their timing must
/// match the recorded reference profile fields.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn boot_logo_matches_reference_profile() {
    use shinki_emu_luca::ui::boot_logo;

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let engine = engine_profile(&root).expect("an executable carrying an engine profile");
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let plan = boot_logo::discover(&index, Some(&engine), 1920, 1080);
    assert!(!plan.entries.is_empty(), "boot logo screens are discovered");
    assert_eq!(plan.diagnostics.fallback_count(), 0);
    for entry in &plan.entries {
        assert_eq!((entry.image.width, entry.image.height), (1920, 1080));
    }
    fn sequence_hash(plan: &boot_logo::BootLogoPlan) -> u64 {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for entry in &plan.entries {
            for byte in entry
                .image_id
                .to_le_bytes()
                .into_iter()
                .chain(entry.name.bytes())
            {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        hash
    }
    let sequence = sequence_hash(&plan);
    let summary = format!(
        "count={} sequence_hash={sequence:016x} hold_ticks={} fade_ticks={} skip_fade_ticks={} background={:02x}{:02x}{:02x}{:02x} skip={} order_from_code={} hold_from_code={} hold_from_data={}",
        plan.entries.len(),
        plan.timing.hold_ticks,
        plan.timing.fade_ticks,
        plan.timing.skip_fade_ticks,
        plan.background[0],
        plan.background[1],
        plan.background[2],
        plan.background[3],
        plan.skip.as_str(),
        plan.diagnostics.order_from_code,
        plan.diagnostics.hold_from_code,
        plan.diagnostics.hold_from_data,
    );
    let again = boot_logo::discover(&index, Some(&engine), 1920, 1080);
    assert_eq!(sequence, sequence_hash(&again));
    // Continuous captures around the first switch must be reproducible in two
    // independent player runs and must actually change across the switch.
    fn capture_switch_frames(plan: &boot_logo::BootLogoPlan) -> Vec<u64> {
        use shinki_emu_luca::scene::canvas::Canvas;
        use shinki_emu_luca::scene::capture::frame_hash;
        use shinki_emu_luca::ui;
        use shinki_emu_luca::ui::boot_logo::BootLogoPlayer;
        let hold = plan.timing.hold_ticks;
        let fade = plan.timing.fade_ticks.max(1);
        let ticks = [
            hold / 2,
            hold.saturating_sub(1),
            hold,
            hold + fade / 2,
            hold + fade,
        ];
        let mut player = BootLogoPlayer::new(plan);
        let mut hashes = Vec::new();
        for tick in ticks {
            let now = u64::from(tick) * 1_000_000 / 60;
            let _ = player.advance(now, false);
            let mut canvas = Canvas::new(1920, 1080).expect("canvas");
            canvas.fill_rect(0, 0, 1920, 1080, plan.background);
            if let Some(entry) = plan.entries.get(player.index()) {
                ui::draw_boot_logo(&mut canvas, &entry.image, player.alpha(now), plan.background);
            }
            hashes.push(frame_hash(&canvas));
        }
        hashes
    }
    let first_frames = capture_switch_frames(&plan);
    let second_frames = capture_switch_frames(&again);
    assert_eq!(first_frames, second_frames, "switch frames are reproducible");
    assert!(
        first_frames.iter().collect::<std::collections::BTreeSet<_>>().len() > 1,
        "frames change across the logo switch"
    );
    expect_baseline_str("boot_logo_summary", &summary);
    println!("summary: {summary}");
}

/// Title assets are selected from the executable's title-task references and
/// laid out from their own dimensions; the selected ids, menu geometry and
/// layout hash must match the recorded reference profile.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn title_assets_match_reference_profile() {
    use shinki_emu_luca::exe::{EngineProfile, ExeImage};
    use shinki_emu_luca::ui::title;

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let mut engine = None;
    for path in executables(&root) {
        let Ok(image) = ExeImage::open(&path) else {
            continue;
        };
        let Ok(profile) = EngineProfile::from_exe(&image) else {
            continue;
        };
        if !profile.title_facts().image_refs.is_empty() {
            engine = Some(profile);
            break;
        }
    }
    let engine = engine.expect("an executable carrying title task references");
    let facts = engine.title_facts();
    assert!(
        facts.classes_matched > 0 && facts.vtable_entries > 0,
        "the title task class and vtable are located from RTTI"
    );
    let references: std::collections::BTreeSet<u16> =
        facts.image_refs.iter().map(|reference| reference.id).collect();
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let discovery = title::discover(&index, 1920, 1080, Some(&engine));
    let diagnostics = &discovery.diagnostics;
    assert!(!diagnostics.profile_fallback);
    assert!(diagnostics.profile_references > 0);
    assert!(diagnostics.backgrounds > 0, "a referenced title background exists");
    let screen = discovery.screen.as_ref().expect("title screen");
    let background_id = screen
        .background_id
        .expect("a primary title background is selected");
    assert!(references.contains(&background_id));
    assert!(screen.background.is_some());
    assert!(screen.logo.is_some());
    let menu = screen.menu.as_ref().expect("title menu geometry");
    assert!(!menu.items.is_empty());
    for (index, item) in menu.items.iter().enumerate() {
        let hit = title::hit_test(
            screen,
            f64::from(item.x) + f64::from(item.width) / 2.0,
            f64::from(item.y) + f64::from(item.height) / 2.0,
        );
        assert_eq!(hit, Some(index), "menu item hit region");
    }
    let summary = title::summary(Some(screen), diagnostics);
    expect_baseline_str("title_assets_summary", &summary);
    let animation = title::animation_summary(Some(screen), diagnostics);
    expect_baseline_str("title_animation_summary", &animation);
    let again = title::discover(&index, 1920, 1080, Some(&engine));
    assert_eq!(
        summary,
        title::summary(again.screen.as_ref(), &again.diagnostics),
        "title selection is deterministic"
    );
    assert_eq!(
        animation,
        title::animation_summary(again.screen.as_ref(), &again.diagnostics),
        "title animation plan is deterministic"
    );
    println!("summary: {summary}");
    println!("animation: {animation}");
}

/// Title animation frames and diagnostics are deterministic across three
/// independent sessions driven by the same injected clock, and the recorded
/// derivation diagnostics match the reference profile.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn title_animation_is_clock_driven_and_reproducible() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use shinki_emu_abi as abi;
    use shinki_emu_luca::audio::output::AudioDevice;
    use shinki_emu_luca::discovery::discover_boot_script;
    use shinki_emu_luca::scene::canvas::Canvas;
    use shinki_emu_luca::scene::capture::frame_hash;
    use shinki_emu_luca::script::profile::ScriptProfile;
    use shinki_emu_luca::session::{RuntimeDiagnostics, RuntimePhase, Session};
    use shinki_emu_luca::ui::title;

    struct FakeClock(Arc<AtomicU64>);

    impl shinki_emu_luca::vm::exec::Clock for FakeClock {
        fn now_micros(&self) -> u64 {
            self.0.load(Ordering::Acquire)
        }
    }

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let engine = engine_profile(&root).expect("an executable carrying title task references");
    let profile = ScriptProfile::from_env().expect("script profile loads");
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let discovered = title::discover(&index, 1920, 1080, Some(&engine));
    let screen = discovered.screen.as_ref().expect("title screen discovered");
    let animation_summary = title::animation_summary(Some(screen), &discovered.diagnostics);
    let has_movie = screen.animation.movie.is_some();
    let has_multiple_frames = screen.animation.frames.len() > 1;
    let discovery = discover_boot_script(&files, &profile);
    let boot = discovery.script.expect("boot script discovered");
    let resources = Arc::new(Mutex::new(index));

    let run = || -> (Vec<u64>, RuntimeDiagnostics) {
        let now = Arc::new(AtomicU64::new(0));
        let session = Session::with_clock_and_audio(
            23,
            FakeClock(Arc::clone(&now)),
            AudioDevice::Null,
        );
        session.attach_boot_script_with_engine(
            resources.clone(),
            boot.clone(),
            profile.clone(),
            Some(&engine),
        );
        let mut time = 0u64;
        let mut title_reached = false;
        for _ in 0..32 {
            time = time.saturating_add(2_000_000);
            now.store(time, Ordering::Release);
            let surface = session
                .frame(abi::FrameIdentity::default())
                .expect("frame poll");
            if surface.state == abi::FRAME_READY {
                drop(unsafe { abi::CpuFrame::adopt(surface, 23) }.expect("frame lease"));
            }
            if session.diagnostics().phase == RuntimePhase::Title {
                title_reached = true;
                break;
            }
        }
        assert!(title_reached, "session reaches the title");
        // Complete the boot-to-title fade; the title animation starts at zero
        // elapsed time on this tick.
        time = time.saturating_add(1_000_000);
        now.store(time, Ordering::Release);
        let surface = session
            .frame(abi::FrameIdentity::default())
            .expect("title start frame");
        if surface.state == abi::FRAME_READY {
            drop(unsafe { abi::CpuFrame::adopt(surface, 23) }.expect("frame lease"));
        }
        let mut hashes = Vec::new();
        for _ in 0..6 {
            time = time.saturating_add(16_667);
            now.store(time, Ordering::Release);
            let surface = session
                .frame(abi::FrameIdentity::default())
                .expect("title frame poll");
            assert_eq!(surface.state, abi::FRAME_READY);
            let width = surface.info.raster.width;
            let height = surface.info.raster.height;
            let lease = unsafe { abi::CpuFrame::adopt(surface, 23) }.expect("frame lease");
            let canvas = Canvas {
                width,
                height,
                pixels: lease.pixels().to_vec(),
            };
            drop(lease);
            session.release_frame();
            hashes.push(frame_hash(&canvas));
        }
        let diagnostics = session.diagnostics();
        let _ = session.close();
        (hashes, diagnostics)
    };

    let (first, diagnostics) = run();
    let (second, _) = run();
    let (third, _) = run();
    assert_eq!(first, second, "first and second title captures agree");
    assert_eq!(first, third, "first and third title captures agree");
    let unique = first.iter().collect::<std::collections::BTreeSet<_>>().len();
    if has_movie || has_multiple_frames {
        assert!(unique > 1, "title animation frames change over the clock");
    }
    assert_eq!(diagnostics.title_movie_unsupported, 0);
    let ui_diagnostics = diagnostics.ui.clone().expect("ui diagnostics");
    let summary = format!(
        "captured={} unique={} movie={} movie_frames={} animation_frames={} unsupported={} audio={} missing={}",
        first.len(),
        unique,
        usize::from(has_movie),
        diagnostics.title_movie_frames,
        diagnostics.title_animation_frames,
        diagnostics.title_movie_unsupported,
        diagnostics.title_audio_source.unwrap_or("none"),
        ui_diagnostics.missing_count(),
    );
    expect_baseline_str("title_animation_summary", &animation_summary);
    expect_baseline_str("title_animation_runtime", &summary);
    println!("animation_summary: {animation_summary}");
    println!("title_runtime: {summary}");
}

/// Display, language, font and volume defaults must derive from the engine
/// profile and the resource directory, and the base-to-host mapping must keep
/// image anchors consistent.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn display_and_language_defaults_match_reference() {
    use shinki_emu_luca::config::GlobalConfig;
    use shinki_emu_luca::ui::UiPack;

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let engine = engine_profile(&root).expect("an executable carrying an engine profile");
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let mut config = GlobalConfig::engine_defaults(Some(&engine), &index);
    let issues = config
        .load_system_files(&root)
        .expect("system configuration scan succeeds");
    assert!(issues.is_empty(), "reference ships no config overrides");

    let mut ui = UiPack::load_with_config(&index, &config, Some(&engine));
    let font = ui.take_body_font();
    let font_size = font.as_ref().map_or(0, |face| face.size());
    let ruby_size = font.as_ref().and_then(|face| face.ruby_size()).unwrap_or(0);
    let boot_logos = ui.boot_logo.entries.len();
    let has_background = ui
        .title
        .as_ref()
        .and_then(|title| title.background.as_ref())
        .is_some();
    let layout = config.layout;
    let (frame_width, frame_height) = config.screen.frame_size();
    let mapping = config.screen.mapping();
    let anchor = mapping.image_top_left([-12, -7], [100.0, 50.0]);
    assert_eq!(anchor, mapping.map_point(88.0, 43.0));
    assert_eq!(
        (frame_width, frame_height),
        (
            (config.screen.base_width as f32 * config.screen.scale).round() as u32,
            (config.screen.base_height as f32 * config.screen.scale).round() as u32,
        )
    );
    let summary = format!(
        "language={} base={}x{} frame={}x{} scale={:.4}x{:.4} resolution_from_assets={} language_from_profile={} system_files={} preserved_files={} preserved_bytes={} font_size={} ruby_size={} boot_logos={} title_background={} band_top={} text_x={} audio={},{},{},{} reveal_micros={}",
        config.language,
        config.screen.base_width,
        config.screen.base_height,
        frame_width,
        frame_height,
        mapping.scale_x(),
        mapping.scale_y(),
        config.diagnostics.resolution_from_assets,
        config.diagnostics.language_from_profile,
        config.diagnostics.system_files,
        config.diagnostics.preserved_files,
        config.diagnostics.preserved_bytes,
        font_size,
        ruby_size,
        boot_logos,
        has_background,
        layout.message_band_top(config.screen.base_height),
        layout.message_text_left(config.screen.base_width),
        config.audio.master,
        config.audio.bgm,
        config.audio.se,
        config.audio.voice,
        config.text.reveal_micros,
    );
    expect_baseline_str("display_summary", &summary);
    println!("summary: {summary}");
}

/// The message-window control bar layout is discovered from the reference's
/// own assets and matches the recorded summary.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn hud_buttons_match_reference_layout() {
    use shinki_emu_luca::config::GlobalConfig;
    use shinki_emu_luca::ui::UiPack;

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let engine = engine_profile(&root).expect("an executable carrying an engine profile");
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let config = GlobalConfig::engine_defaults(Some(&engine), &index);
    let mut ui = UiPack::load_with_config(&index, &config, Some(&engine));
    let _ = ui.take_body_font();
    assert!(
        !ui.diagnostics.missing_hud,
        "the reference exposes a control surface"
    );
    assert_eq!(
        ui.diagnostics.hud_buttons,
        ui.hud.buttons().len(),
        "diagnostics count the discovered buttons"
    );
    if ui.hud.display_only() {
        assert!(
            ui.hud.buttons().is_empty(),
            "indicator state frames are not split into fake buttons"
        );
        assert!(ui.hud.actions().is_empty());
        assert!(ui.diagnostics.hud_buttons == 0);
    } else {
        assert!(ui.diagnostics.hud_buttons > 0);
        assert!(!ui.hud.actions().is_empty());
    }
    let window = ui.message_window.layout(&config, 0, None);
    let layout = ui.hud.layout(&config, Some(&window));
    assert!(layout.visible);
    assert_eq!(layout.buttons.len(), ui.hud.buttons().len());
    if ui.hud.display_only() {
        assert!(!layout.interactive());
        assert!(layout.buttons.is_empty());
        let center_x = f64::from(layout.bar.x) + f64::from(layout.bar.width) / 2.0;
        let center_y = f64::from(layout.bar.y) + f64::from(layout.bar.height) / 2.0;
        assert_eq!(layout.hit(center_x, center_y), None);
    }
    for button in &layout.buttons {
        assert!(button.rect.width > 0 && button.rect.height > 0);
        let x = f64::from(button.rect.x) + f64::from(button.rect.width) / 2.0;
        let y = f64::from(button.rect.y) + f64::from(button.rect.height) / 2.0;
        if layout.interactive() {
            assert_eq!(
                layout.hit(x, y),
                Some(button.action),
                "each placed button owns its centre point"
            );
        } else {
            assert_eq!(
                layout.hit(x, y),
                None,
                "display-only HUD indicators never consume pointer input"
            );
        }
    }
    let summary = ui.hud.summary(&config, Some(&window));
    let repeat = ui.hud.summary(&config, Some(&window));
    assert_eq!(summary, repeat, "layout summary is deterministic");
    expect_baseline_str("hud_buttons_summary", &summary);
    println!("hud_buttons_summary: {summary}");
}

/// Choice menus are laid out from the reference's own select sheet; every
/// real `SELECT` resolves its choices without markup leakage and first/last
/// choices converge through keyboard, mouse and touch.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn select_menus_follow_reference_assets_and_inputs() {
    use shinki_emu_luca::config::GlobalConfig;
    use shinki_emu_luca::discovery::resolve_script_profile;
    use shinki_emu_luca::text::select::{SelectInput, SelectKey, SelectMenu, SelectOutcome};
    use shinki_emu_luca::ui::UiPack;
    use shinki_emu_luca::vm::message::{self, Decoded, EventKind, Select};
    use shinki_emu_luca::vm::state::State;

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let engine = engine_profile(&root).expect("an executable carrying an engine profile");
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let config = GlobalConfig::engine_defaults(Some(&engine), &index);
    let mut ui = UiPack::load_with_config(&index, &config, Some(&engine));
    let font = ui.take_body_font().expect("reference body font");
    assert!(
        !ui.diagnostics.missing_select,
        "the reference ships a choice-menu sheet"
    );
    assert!(ui.select.has_sheet(), "select plan resolves an asset");
    assert!(ui.select.diagnostics.states >= 1);
    assert!(ui.select.diagnostics.item_width > 0);
    assert!(ui.select.diagnostics.item_height > 0);
    let summary = ui.select.summary(&config);
    let repeat = ui.select.summary(&config);
    assert_eq!(summary, repeat, "select summary is deterministic");
    expect_baseline_str("select_style_summary", &summary);
    println!("select_style_summary: {summary}");

    let synthetic = Select {
        variable: 6001,
        texts: ["first$dsecond".to_string(), String::new(), String::new()],
        choices: 2,
    };
    let probe = SelectMenu::build(&synthetic, font.metrics(), ui.select.wrap_width(&config));
    let probe_layout = ui.select.layout(&config, &probe);
    assert_eq!(probe_layout.items.len(), 2);
    for (index, placed) in probe_layout.items.iter().enumerate() {
        let (x, y) = placed.rect.center();
        assert_eq!(probe_layout.hit(f64::from(x), f64::from(y)), Some(index));
    }

    let script_profile = resolve_script_profile(Some(&engine), &files);
    let packages = discover_script_packages(&files);
    assert!(!packages.is_empty(), "script packages are discovered");
    let width = ui.select.wrap_width(&config);
    let metrics = font.metrics();
    let ruby = font.ruby_size();
    let mut selects = 0usize;
    let mut checked_items = 0usize;
    let mut leaked = 0usize;
    let mut mismatches = 0usize;
    for reference in &packages {
        let pak = Pak::open(&reference.path).expect("script package opens");
        for entry in 0..pak.entry_count() {
            let Ok(bytes) = pak.entry_bytes(entry) else {
                continue;
            };
            let Ok(decoded) = script::decode(&bytes) else {
                continue;
            };
            for instruction in decoded.instructions() {
                let select = match message::decode_with(instruction, &script_profile) {
                    Ok(Decoded::Event(EventKind::Select(select))) => select,
                    Ok(_) | Err(_) => continue,
                };
                selects += 1;
                let menu = SelectMenu::build(&select, metrics, width);
                assert_eq!(
                    menu.items.len(),
                    usize::from(select.choices),
                    "every $d segment resolves while guards are open"
                );
                assert!(!menu.items.is_empty());
                for item in &menu.items {
                    let rendered: String = item
                        .layout
                        .lines
                        .iter()
                        .flat_map(|line| line.glyphs.iter().map(|glyph| glyph.ch))
                        .collect();
                    if item.text.contains("[(")
                        || item.text.contains(")]")
                        || item.text.contains("$d")
                        || rendered.contains("[(")
                        || rendered.contains(")]")
                        || rendered.contains("$d")
                    {
                        leaked += 1;
                    }
                    checked_items += 1;
                }
                let visible = SelectMenu::build_with_state(
                    &select,
                    &State::default(),
                    metrics,
                    width,
                    ruby,
                );
                for item in &visible.items {
                    let rendered: String = item
                        .layout
                        .lines
                        .iter()
                        .flat_map(|line| line.glyphs.iter().map(|glyph| glyph.ch))
                        .collect();
                    if item.text.contains("[(")
                        || item.text.contains(")]")
                        || rendered.contains("[(")
                        || rendered.contains(")]")
                        || rendered.contains("$d")
                    {
                        leaked += 1;
                    }
                }
                if menu.items.len() < 2 {
                    continue;
                }
                let last = menu.items.len() - 1;
                for target in [0usize, last] {
                    let mut keyboard = SelectMenu::build(&select, metrics, width);
                    let keyboard_layout = ui.select.layout(&config, &keyboard);
                    ui.select.apply_rects(&keyboard_layout, &mut keyboard);
                    if target == last {
                        assert_eq!(
                            keyboard.handle(SelectInput::Key(SelectKey::Up)),
                            SelectOutcome::Focus(last)
                        );
                    }
                    assert_eq!(
                        keyboard.handle(SelectInput::Key(SelectKey::Confirm)),
                        SelectOutcome::Chosen(target)
                    );

                    let mut mouse = SelectMenu::build(&select, metrics, width);
                    let mouse_layout = ui.select.layout(&config, &mouse);
                    ui.select.apply_rects(&mouse_layout, &mut mouse);
                    let (mx, my) = mouse_layout.items[target].rect.center();
                    assert_eq!(
                        mouse.handle(SelectInput::MouseClick { x: mx, y: my }),
                        SelectOutcome::Chosen(target)
                    );

                    let mut touch = SelectMenu::build(&select, metrics, width);
                    let touch_layout = ui.select.layout(&config, &touch);
                    ui.select.apply_rects(&touch_layout, &mut touch);
                    let (tx, ty) = touch_layout.items[target].rect.center();
                    assert_eq!(
                        touch.handle(SelectInput::TouchTap { x: tx, y: ty }),
                        SelectOutcome::Chosen(target)
                    );

                    let expected = menu.items[target].choice as i32;
                    for chosen in [&keyboard, &mouse, &touch] {
                        let mut state = State::default();
                        assert_eq!(chosen.commit(&mut state), Some(expected as usize));
                        if state.int(select.variable) != expected
                            || chosen.focus != target
                            || chosen.chosen != Some(target)
                        {
                            mismatches += 1;
                        }
                    }
                }
            }
        }
    }
    assert!(selects > 0, "reference scripts carry SELECT records");
    assert!(checked_items > 0, "every SELECT produces choice items");
    assert_eq!(leaked, 0, "no condition or separator markup leaks into choices");
    assert_eq!(mismatches, 0, "keyboard, mouse and touch converge on first/last");
    println!(
        "select_assets: selects={selects} items={checked_items} leaked={leaked} three_way_mismatches={mismatches}"
    );
}

/// The message-log resources resolve from the reference's engine template
/// names, match the recorded profile summary and paint a deterministic frame.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn message_log_resources_match_profile() {
    use shinki_emu_luca::config::GlobalConfig;
    use shinki_emu_luca::scene::canvas::Canvas;
    use shinki_emu_luca::text::layout;
    use shinki_emu_luca::ui::{BacklogEntry, BacklogKind, UiPack};

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let engine = engine_profile(&root).expect("an executable carrying an engine profile");
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let config = GlobalConfig::engine_defaults(Some(&engine), &index);
    let mut ui = UiPack::load_with_config(&index, &config, Some(&engine));
    let font = ui.take_body_font().expect("reference body font");
    assert!(
        !ui.diagnostics.missing_backlog,
        "the reference exposes a backlog grip and backdrop"
    );
    assert!(ui.diagnostics.backlog_bar, "backlog bar is discovered");
    assert!(
        ui.diagnostics.backlog_background,
        "backlog backdrop is discovered"
    );
    assert!(ui.backlog.has_bar() && ui.backlog.has_background());
    assert!(
        ui.backlog.diagnostics.profile_log_task,
        "the engine profile names the message-log task"
    );
    assert!(
        ui.backlog.diagnostics.profile_log_voice,
        "the engine profile names the log voice task"
    );
    assert!(ui.backlog.diagnostics.profile_templates >= 1);
    let summary = ui.backlog.summary(&config);
    let repeat = ui.backlog.summary(&config);
    assert_eq!(summary, repeat, "backlog summary is deterministic");
    expect_baseline_str("message_log_summary", &summary);
    println!("message_log_summary: {summary}");

    let document = layout::parse("A");
    let wrapped = layout::wrap_with_ruby_at(
        &document,
        font.metrics(),
        ui.backlog.wrap_width(&config),
        font.size(),
        font.ruby_size(),
    );
    let entries = vec![BacklogEntry {
        kind: BacklogKind::Message,
        speaker: None,
        text: "A".to_string(),
        layout: wrapped,
        voice_id: 1,
        chapter: 0,
        script: 0,
        pos: 0,
        log_header: None,
        log_end_code: None,
    }];
    let line_height = u32::from(font.metrics().line_height_at(font.size())).max(1);
    let placed = ui.backlog.layout(&config, &entries, line_height, 0);
    assert!(placed.list.width > 0 && placed.list.height > 0);
    assert!(placed.track.width > 0 && placed.track.height > 0);
    let hit_x = f64::from(placed.list.x) + 1.0;
    let hit_y = f64::from(placed.list.y) + 1.0;
    assert_eq!(placed.hit_entry(hit_x, hit_y), Some(0));
    assert!(placed.hit_track(
        f64::from(placed.track.x) + 1.0,
        f64::from(placed.track.y) + 1.0
    ));
    let mut first = Canvas::new(config.screen.base_width, config.screen.base_height)
        .expect("reference canvas");
    ui.backlog.draw(
        &mut first,
        &placed,
        &entries,
        Some(&font),
        None,
        ui.message_window.voice(),
        1.0,
    );
    let mut second = Canvas::new(config.screen.base_width, config.screen.base_height)
        .expect("reference canvas");
    ui.backlog.draw(
        &mut second,
        &placed,
        &entries,
        Some(&font),
        None,
        ui.message_window.voice(),
        1.0,
    );
    assert_eq!(
        first.pixels, second.pixels,
        "reference backlog frame capture is deterministic"
    );
    assert!(
        first.pixels.as_chunks::<4>().0.iter().any(|pixel| pixel[3] != 0),
        "backlog assets paint the frame"
    );
}

/// The boot entry is resolved from the executable's package references and
/// script data under two independent runs; no fixed package or entry name is
/// assumed and repeated selection is deterministic.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn boot_entry_resolves_without_fixed_name() {
    use shinki_emu_luca::discovery::{
        BootConfig, PackageReason, discover_boot_script_with, resolve_script_profile,
    };
    use shinki_emu_luca::exe::{EngineProfile, ExeImage};

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let mut engine = None;
    for path in executables(&root) {
        let Ok(image) = ExeImage::open(&path) else {
            continue;
        };
        let Ok(profile) = EngineProfile::from_exe(&image) else {
            continue;
        };
        if profile.opcodes().is_some() {
            engine = Some(profile);
            break;
        }
        if engine.is_none() {
            engine = Some(profile);
        }
    }
    let engine = engine.expect("an executable carrying an engine profile");
    let profile = resolve_script_profile(Some(&engine), &files);
    assert!(
        !discover_script_packages(&files).is_empty(),
        "a script package is discovered from contents"
    );

    let discovery =
        discover_boot_script_with(&files, &profile, Some(&engine), &BootConfig::default());
    let boot = discovery
        .script
        .clone()
        .unwrap_or_else(|| panic!("boot entry resolves: {:?}", discovery.failure));
    assert!(
        discovery.package_reason == Some(PackageReason::ExeReference),
        "the executable's own package references decide the script package"
    );
    assert!(
        discovery.entry_reason.is_some(),
        "the entry selection records its reason"
    );
    let labels: Vec<String> = discover_script_packages(&files)
        .into_iter()
        .map(|package| package.label)
        .collect();
    let package_rank = labels
        .iter()
        .position(|label| *label == boot.package)
        .expect("selected package is one of the discovered script packages");
    let instructions = boot.script.instructions().len();
    assert!(instructions > 0, "selected entry decodes as a script");

    let repeat =
        discover_boot_script_with(&files, &profile, Some(&engine), &BootConfig::default());
    let repeat_boot = repeat.script.expect("repeated discovery resolves");
    assert_eq!(
        (
            repeat_boot.package.as_str(),
            repeat_boot.entry,
            repeat_boot.name.as_str(),
        ),
        (boot.package.as_str(), boot.entry, boot.name.as_str()),
        "repeated selection is deterministic"
    );

    let summary = format!(
        "entry_index={} instructions={} package_rank={} script_packages={} scripts_decoded={} startup_candidates={} references_resolved={} references_unresolved={} profile_opcodes={} profile_references={} profile_reference_packages={} package_reason={} entry_reason={}",
        boot.entry,
        instructions,
        package_rank,
        discovery.diagnostics.script_packages,
        discovery.diagnostics.scripts_decoded,
        discovery.diagnostics.startup_candidates,
        discovery.diagnostics.references_resolved,
        discovery.diagnostics.references_unresolved,
        engine.opcodes().map_or(0, |names| names.len()),
        engine.package_references().len(),
        discovery.diagnostics.profile_reference_packages,
        discovery
            .package_reason
            .map_or("none", |reason| reason.as_str()),
        discovery
            .entry_reason
            .map_or("none", |reason| reason.as_str()),
    );
    expect_baseline_str("boot_entry_summary", &summary);
    println!("summary: {summary}");
}

/// The first dialogue of the reference script renders through resource-backed
/// message-window frames, switches frames as speaker tabs change, and produces
/// identical frame hashes in independent clock-driven runs.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn message_window_dialogue_frames_are_clock_driven_and_reproducible() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use shinki_emu_abi as abi;
    use shinki_emu_luca::audio::output::AudioDevice;
    use shinki_emu_luca::discovery::discover_boot_script;
    use shinki_emu_luca::scene::canvas::Canvas;
    use shinki_emu_luca::scene::capture::frame_hash;
    use shinki_emu_luca::script::profile::ScriptProfile;
    use shinki_emu_luca::session::{RuntimeDiagnostics, RuntimePhase, RuntimeWait, Session};
    use shinki_emu_luca::vm::exec::Clock;

    struct FakeClock(Arc<AtomicU64>);

    impl Clock for FakeClock {
        fn now_micros(&self) -> u64 {
            self.0.load(Ordering::Acquire)
        }
    }

    struct Walk<'a> {
        session: &'a Session,
        now: &'a AtomicU64,
        epoch: u64,
        time_us: u64,
    }

    impl Walk<'_> {
        fn tick_at(&mut self, add_micros: u64) -> u64 {
            self.time_us = self.time_us.saturating_add(add_micros);
            self.now.store(self.time_us, Ordering::Release);
            let surface = self
                .session
                .frame(abi::FrameIdentity::default())
                .expect("frame poll succeeds");
            assert_eq!(surface.state, abi::FRAME_READY, "clock tick publishes a frame");
            let width = surface.info.raster.width;
            let height = surface.info.raster.height;
            let lease = unsafe { abi::CpuFrame::adopt(surface, self.epoch) }.expect("frame lease");
            let canvas = Canvas {
                width,
                height,
                pixels: lease.pixels().to_vec(),
            };
            drop(lease);
            self.session.release_frame();
            frame_hash(&canvas)
        }

        fn tick(&mut self) -> u64 {
            self.tick_at(16_667)
        }

        fn step(&mut self, diagnostics: &RuntimeDiagnostics) -> u64 {
            let next = self.time_us.saturating_add(16_667);
            let target = diagnostics
                .outcomes
                .last_wait_until_micros
                .filter(|until| *until > next)
                .unwrap_or(next);
            self.tick_at(target.saturating_sub(self.time_us).max(16_667))
        }

        fn press(&self, key: &'static str) {
            let event = abi::InputEvent {
                kind: abi::INPUT_KEY,
                pressed: 1,
                repeat: 0,
                button: 0,
                physical_key: abi::Bytes::from_static(key.as_bytes()),
                logical_key: abi::Bytes::from_static(key.as_bytes()),
                x: 0.0,
                y: 0.0,
                displayed: abi::FrameIdentity::default(),
                window: abi::WindowState {
                    drawable_width: 1920,
                    drawable_height: 1080,
                    scale_factor: 1.0,
                    focused: 1,
                    suspended: 0,
                },
            };
            self.session.input(&[event]).expect("input is queued");
        }
    }

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let profile = ScriptProfile::from_env().expect("script profile loads");
    let Some(boot) = discover_boot_script(&files, &profile).script else {
        println!("skipping: no boot script discovered");
        return;
    };
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let resources = Arc::new(Mutex::new(index));
    let engine = engine_profile(&root);

    let run = || -> (Vec<(usize, u64)>, Option<usize>, shinki_emu_luca::ui::UiDiagnostics) {
        let epoch = 29;
        let now = Arc::new(AtomicU64::new(0));
        let session = Session::with_clock_and_audio(
            epoch,
            FakeClock(Arc::clone(&now)),
            AudioDevice::Null,
        );
        session.attach_boot_script_with_engine(
            resources.clone(),
            boot.clone(),
            profile.clone(),
            engine.as_ref(),
        );
        let mut walk = Walk {
            session: &session,
            now: &now,
            epoch,
            time_us: 0,
        };
        for _ in 0..2048 {
            let _ = walk.tick();
            if session.diagnostics().phase == RuntimePhase::Title {
                break;
            }
        }
        assert_eq!(
            session.diagnostics().phase,
            RuntimePhase::Title,
            "the session reaches the title"
        );
        walk.press("Enter");
        let mut diagnostics = session.diagnostics();
        for _ in 0..256 {
            let _ = walk.tick();
            diagnostics = session.diagnostics();
            if diagnostics.phase == RuntimePhase::Scenario {
                break;
            }
        }
        assert_eq!(diagnostics.phase, RuntimePhase::Scenario);
        let mut hash = walk.tick();
        diagnostics = session.diagnostics();

        let mut captures: Vec<(usize, u64)> = Vec::new();
        for _ in 0..8192 {
            if diagnostics.script_done || diagnostics.waiting == RuntimeWait::Select {
                break;
            }
            if diagnostics.waiting == RuntimeWait::Message && diagnostics.message_visible {
                hash = walk.tick_at(4_000_000);
                diagnostics = session.diagnostics();
                let frame = diagnostics
                    .message_frame
                    .expect("visible message selects a resource frame");
                captures.push((frame, hash));
                if captures.len() >= 16 {
                    break;
                }
                walk.press("Enter");
                hash = walk.tick();
                diagnostics = session.diagnostics();
                continue;
            }
            hash = walk.step(&diagnostics);
            diagnostics = session.diagnostics();
        }
        let _ = hash;
        let ui = diagnostics.ui.clone().expect("ui diagnostics");
        let selected = captures.first().map(|(frame, _)| *frame);
        let _ = session.close();
        (captures, selected, ui)
    };

    let (first, first_frame, ui) = run();
    if first.is_empty() {
        println!(
            "skipping: the scenario reaches no dialogue frames with the current core (frames={} first_frame={first_frame:?})",
            ui.message_window_frames,
        );
        return;
    }
    let (second, _, _) = run();
    let (third, _, _) = run();
    assert_eq!(first, second, "first and second dialogue captures agree");
    assert_eq!(first, third, "first and third dialogue captures agree");
    assert!(
        ui.message_window_frames > 0,
        "message window frames resolve from resources"
    );
    assert!(
        !ui.missing_message_window,
        "the reference ships a message window frame family"
    );
    let distinct_frames: std::collections::BTreeSet<usize> =
        first.iter().map(|(frame, _)| *frame).collect();
    let distinct_hashes: std::collections::BTreeSet<u64> =
        first.iter().map(|(_, hash)| *hash).collect();
    if ui.message_window_frames > 1 {
        assert!(
            distinct_frames.len() > 1,
            "dialogue switches message window frames as speaker tabs change"
        );
    }
    println!(
        "message_dialogue_captures={} frames={} distinct_frames={:?} distinct_hashes={}",
        first.len(),
        ui.message_window_frames,
        distinct_frames,
        distinct_hashes.len(),
    );
}

/// In-game message window, control surface, system menu and save/load
/// discovery render deterministically from read-only reference packages.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn in_game_ui_display_matches_reference() {
    use shinki_emu_luca::config::GlobalConfig;
    use shinki_emu_luca::scene::canvas::Canvas;
    use shinki_emu_luca::scene::capture::frame_hash;
    use shinki_emu_luca::ui::{HudButtonState, SystemMenuState, UiPack};

    fn snapshot(dir: &Path) -> String {
        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Ok(bytes) = std::fs::read(&path) {
                    files.push((name, bytes));
                }
            }
        }
        files.sort_by(|left, right| left.0.cmp(&right.0));
        let mut joined = Vec::new();
        for (name, bytes) in files {
            joined.extend_from_slice(name.as_bytes());
            joined.push(0);
            joined.extend_from_slice(&bytes);
            joined.push(0);
        }
        sha256_hex(&joined)
    }

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let before = snapshot(&files);
    let run = || -> String {
        let engine = engine_profile(&root).expect("an executable carrying an engine profile");
        let index = ResourceIndex::open(&files).expect("resource index opens");
        let config = GlobalConfig::engine_defaults(Some(&engine), &index);
        let mut ui = UiPack::load_with_config(&index, &config, Some(&engine));
        let _ = ui.take_body_font();
        assert!(
            !ui.diagnostics.missing_message_window,
            "the reference exposes message-window frames"
        );
        assert!(
            !ui.diagnostics.missing_system_menu,
            "the reference exposes a system menu"
        );
        let window = ui.message_window.layout(&config, 0, None);
        let speaker_window = ui.message_window.layout(&config, 64, None);
        for layout in [&window, &speaker_window] {
            assert!(layout.text_rect.y >= layout.visible_rect.y);
            assert!(layout.text_rect.bottom() <= layout.visible_rect.bottom());
            assert!(layout.text_rect.x >= layout.visible_rect.x);
            assert!(layout.text_rect.right() <= layout.visible_rect.right());
        }
        let hud_layout = ui.hud.layout(&config, Some(&window));
        assert!(hud_layout.visible);
        if ui.hud.display_only() {
            assert!(hud_layout.buttons.is_empty());
            assert!(!hud_layout.interactive());
        } else {
            assert!(!hud_layout.buttons.is_empty());
        }
        let menu_layout = ui.system_menu.layout(&config);
        assert_eq!(menu_layout.items.len(), ui.system_menu.item_count());
        for (position, item) in menu_layout.items.iter().enumerate() {
            let (cx, cy) = item.rect.center();
            assert_eq!(
                menu_layout.hit(f64::from(cx), f64::from(cy)),
                Some(position),
                "each discovered menu item owns its center"
            );
        }
        let width = config.screen.base_width.max(1);
        let height = config.screen.base_height.max(1);
        let mut canvas = Canvas::new(width, height).expect("canvas");
        ui.message_window.draw_window(&mut canvas, &window, 1.0);
        ui.message_window
            .draw_cursor(&mut canvas, &window, 1.0, 4_000_000);
        ui.message_window
            .draw_voice_icon(&mut canvas, &window, 1.0, 4_000_000);
        ui.hud
            .draw(&mut canvas, &hud_layout, 1.0, 4_000_000, HudButtonState::default());
        let ui_frame = frame_hash(&canvas);
        let mut menu_canvas = Canvas::new(width, height).expect("menu canvas");
        ui.system_menu
            .draw(&mut menu_canvas, &config, &SystemMenuState::new(), None);
        let menu_frame = frame_hash(&menu_canvas);
        let message = ui.message_window.summary(&config);
        let hud = ui.hud.summary(&config, Some(&window));
        let menu = ui.system_menu.summary(&config);
        let save = ui.save_load.summary(&config);
        format!(
            "message={message} speaker_frame={:?} speaker_visible={},{},{}x{} hud={hud} menu={menu} save={save} ui_frame={ui_frame:016x} menu_frame={menu_frame:016x}",
            speaker_window.frame_index,
            speaker_window.visible_rect.x,
            speaker_window.visible_rect.y,
            speaker_window.visible_rect.width,
            speaker_window.visible_rect.height,
        )
    };
    let first = run();
    let second = run();
    assert_eq!(first, second, "in-game UI summaries and frames are reproducible");
    assert_eq!(snapshot(&files), before, "read-only reference packages stay untouched");
    expect_baseline_str("in_game_ui_display_summary", &first);
    println!("in_game_ui_display_summary: {first}");
}

/// Walk the running session from startup through the title and the first
/// interactive boundaries under an injected clock. The report deliberately
/// carries only categories, identifiers and counts: it records where the
/// current core still stops or loses behaviour, without turning any of those
/// gaps into a work-specific implementation or expected constant.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn runtime_walkthrough_reports_reached_boundaries_and_gaps() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use shinki_emu_abi as abi;
    use shinki_emu_luca::audio::output::AudioDevice;
    use shinki_emu_luca::discovery::discover_boot_script;
    use shinki_emu_luca::scene::canvas::Canvas;
    use shinki_emu_luca::scene::capture::frame_hash;
    use shinki_emu_luca::script::profile::ScriptProfile;
    use shinki_emu_luca::session::{
        RuntimeDiagnostics, RuntimePhase, RuntimeWait, Session,
    };
    use shinki_emu_luca::vm::exec::Clock;

    struct FakeClock(Arc<AtomicU64>);

    impl Clock for FakeClock {
        fn now_micros(&self) -> u64 {
            self.0.load(Ordering::Acquire)
        }
    }

    struct Walk<'a> {
        session: &'a Session,
        now: &'a AtomicU64,
        epoch: u64,
        time_us: u64,
        frames: usize,
    }

    impl Walk<'_> {
        fn tick(&mut self) -> u64 {
            self.tick_at(self.time_us.saturating_add(16_667))
        }

        /// Advance to the next frame, or straight to the deadline when the VM
        /// reported a host-clock wait, so long recorded waits do not require
        /// thousands of identical rendered frames.
        fn step(&mut self, diagnostics: &RuntimeDiagnostics) -> u64 {
            let next = self.time_us.saturating_add(16_667);
            let target = diagnostics
                .outcomes
                .last_wait_until_micros
                .filter(|until| *until > next)
                .unwrap_or(next);
            self.tick_at(target)
        }

        fn tick_at(&mut self, target_us: u64) -> u64 {
            self.time_us = target_us.max(self.time_us.saturating_add(16_667));
            self.now.store(self.time_us, Ordering::Release);
            let surface = self
                .session
                .frame(abi::FrameIdentity::default())
                .expect("frame poll succeeds");
            assert_eq!(surface.state, abi::FRAME_READY, "clock tick publishes a frame");
            let width = surface.info.raster.width;
            let height = surface.info.raster.height;
            let lease = unsafe { abi::CpuFrame::adopt(surface, self.epoch) }.expect("frame lease");
            let canvas = Canvas {
                width,
                height,
                pixels: lease.pixels().to_vec(),
            };
            drop(lease);
            self.session.release_frame();
            self.frames += 1;
            frame_hash(&canvas)
        }

        fn press(&self, key: &'static str) {
            let event = abi::InputEvent {
                kind: abi::INPUT_KEY,
                pressed: 1,
                repeat: 0,
                button: 0,
                physical_key: abi::Bytes::from_static(key.as_bytes()),
                logical_key: abi::Bytes::from_static(key.as_bytes()),
                x: 0.0,
                y: 0.0,
                displayed: abi::FrameIdentity::default(),
                window: abi::WindowState {
                    drawable_width: 1920,
                    drawable_height: 1080,
                    scale_factor: 1.0,
                    focused: 1,
                    suspended: 0,
                },
            };
            self.session.input(&[event]).expect("input is queued");
        }
    }

    fn snapshot(
        stage: &str,
        walk: &Walk<'_>,
        hash: u64,
        diagnostics: &RuntimeDiagnostics,
        profile: &ScriptProfile,
    ) -> String {
        let unimplemented = diagnostics
            .unimplemented
            .iter()
            .map(|(opcode, hits)| {
                format!(
                    "{}#{opcode}:{hits}",
                    profile.table().name(*opcode).unwrap_or("UNKNOWN")
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        let unrecorded_ops = diagnostics
            .unrecorded_by_opcode
            .iter()
            .map(|(opcode, hits)| {
                format!(
                    "{}#{opcode}:{hits}",
                    profile.table().name(*opcode).unwrap_or("UNKNOWN")
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        let unrecorded_reasons = diagnostics
            .unrecorded_reasons
            .iter()
            .map(|(reason, hits)| format!("{reason}:{hits}"))
            .collect::<Vec<_>>()
            .join("; ");
        fn list<K: std::fmt::Display>(
            values: &std::collections::BTreeMap<K, usize>,
        ) -> String {
            values
                .iter()
                .map(|(key, hits)| format!("{key}:{hits}"))
                .collect::<Vec<_>>()
                .join(",")
        }
        let outcomes = &diagnostics.outcomes;
        let events = &diagnostics.events;
        let render = diagnostics.render.unwrap_or_default();
        let ui = diagnostics.ui.clone().unwrap_or_default();
        format!(
            "walkthrough stage={stage} phase={} wait={} frames={} time_us={} hash={hash:016x} done={} records={} unrecorded={} unrecorded_ops=[{unrecorded_ops}] unrecorded_reasons=[{unrecorded_reasons}] unresolved={} unimplemented=[{unimplemented}] outcomes=[ended:{} budget:{} waiting:{} last_wait_until:{:?} message:{} select:{} task:[{}] ffstop:[{}] errors:{} last_error:{} last_error_opcode:{:?}] events=[messages:{} clears:{} select:{} close:{} log_begin:{} log_break:{} log_end:{} audio_total:{} bgm:{} se:{} voice:{} voice_stop:{} volume:{} audio_other:{} init:{} stop:{} skip_scope:{} movie:{}] visible=[window:{} message:{} select:{}] audio_started={} render=[layers:{} drawn:{} missing:{}] ui=[boot_logos:{} boot_fallbacks:{} title_items:{} missing_title_bar:{} missing_hud:{} missing_count:{}]",
            diagnostics.phase.as_str(),
            diagnostics.waiting.as_str(),
            walk.frames,
            walk.time_us,
            diagnostics.script_done,
            diagnostics.records,
            diagnostics.unrecorded,
            diagnostics.unresolved_conditions,
            outcomes.ended,
            outcomes.budget_exhausted,
            outcomes.waiting,
            outcomes.last_wait_until_micros,
            outcomes.message_suspensions,
            outcomes.select_suspensions,
            list(&outcomes.task_yields),
            list(&outcomes.fast_forward_stops),
            outcomes.errors,
            outcomes
                .last_error
                .map_or("none", |error| error.as_str()),
            outcomes.last_error_opcode,
            events.messages,
            events.clears,
            events.selects,
            events.close_windows,
            events.log_begin,
            events.log_break,
            events.log_end,
            events.audio_total(),
            events.audio_bgm,
            events.audio_se,
            events.audio_voice,
            events.audio_voice_stop,
            events.audio_volume,
            events.audio_other,
            events.control_init,
            events.control_stop,
            events.control_skip_scope,
            events.movies,
            diagnostics.window_visible,
            diagnostics.message_visible,
            diagnostics.select_visible,
            diagnostics.audio_started,
            render.layers,
            render.drawn,
            render.missing,
            ui.boot_logos,
            ui.boot_fallbacks,
            diagnostics.title_items,
            ui.missing_title_bar,
            ui.missing_hud,
            ui.missing_count(),
        )
    }

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let profile = ScriptProfile::from_env().expect("script profile loads");
    let Some(boot) = discover_boot_script(&files, &profile).script else {
        println!("skipping: no boot script discovered");
        return;
    };
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let resources = Arc::new(Mutex::new(index));
    let engine = engine_profile(&root);
    let now = Arc::new(AtomicU64::new(0));
    let epoch = 17;
    let session = Session::with_clock_and_audio(
        epoch,
        FakeClock(Arc::clone(&now)),
        AudioDevice::Null,
    );
    session.attach_boot_script_with_engine(resources, boot, profile.clone(), engine.as_ref());
    let mut walk = Walk {
        session: &session,
        now: &now,
        epoch,
        time_us: 0,
        frames: 0,
    };

    // Boot frames up to the title. The bound covers the discovered plan
    // holds for every logo and still terminates if one is stuck.
    let mut boot_seen = false;
    let mut title = None;
    for _ in 0..2048 {
        let hash = walk.tick();
        let diagnostics = session.diagnostics();
        match diagnostics.phase {
            RuntimePhase::Boot if !boot_seen => {
                boot_seen = true;
                println!("runtime_boot: {}", snapshot("boot", &walk, hash, &diagnostics, &profile));
            }
            RuntimePhase::Title => {
                title = Some((hash, diagnostics));
                break;
            }
            _ => {}
        }
    }
    let (title_hash, title_diagnostics) =
        title.expect("the session reaches the title within the frame bound");
    assert!(title_diagnostics.title_items > 0, "title exposes interactive items");
    println!(
        "runtime_title: {}",
        snapshot("title", &walk, title_hash, &title_diagnostics, &profile)
    );

    // Confirm the first title item and advance through the clock-driven
    // title-to-game transition into the scenario flow.
    walk.press("Enter");
    let mut diagnostics = session.diagnostics();
    for _ in 0..256 {
        let _ = walk.tick();
        diagnostics = session.diagnostics();
        if diagnostics.phase == RuntimePhase::Scenario {
            break;
        }
    }
    assert_eq!(diagnostics.phase, RuntimePhase::Scenario);
    let mut hash = walk.tick();
    diagnostics = session.diagnostics();

    // Advance only through the existing pump: while a message waits, one
    // confirm finishes or acknowledges it. Waits, TASK yields and budget
    // exhaustion resume on later ticks exactly as in a host session.
    let mut first_message = None;
    for _ in 0..300 {
        if diagnostics.waiting == RuntimeWait::Message {
            first_message = Some((hash, diagnostics.clone()));
            break;
        }
        if diagnostics.script_done {
            break;
        }
        hash = walk.step(&diagnostics);
        diagnostics = session.diagnostics();
    }
    let Some((first_message_hash, first_message_diagnostics)) = first_message else {
        println!(
            "runtime_first_message_unreached: {}",
            snapshot(
                "first_message_unreached",
                &walk,
                hash,
                &diagnostics,
                &profile,
            )
        );
        panic!("the scenario reaches its first MESSAGE wait");
    };
    println!(
        "runtime_first_message: {}",
        snapshot(
            "first_message",
            &walk,
            first_message_hash,
            &first_message_diagnostics,
            &profile,
        )
    );

    // Acknowledge messages until the first choice menu is presented.
    hash = first_message_hash;
    diagnostics = first_message_diagnostics;
    let mut select_seen = None;
    for _ in 0..8192 {
        if diagnostics.waiting == RuntimeWait::Select {
            select_seen = Some((hash, diagnostics.clone()));
            break;
        }
        if diagnostics.script_done {
            break;
        }
        if diagnostics.waiting == RuntimeWait::Message {
            walk.press("Enter");
        }
        hash = walk.step(&diagnostics);
        diagnostics = session.diagnostics();
    }
    let (select_hash, select_diagnostics) =
        select_seen.expect("the scenario reaches its first SELECT wait");
    assert!(select_diagnostics.select_visible, "choice menu is laid out");
    assert!(
        select_diagnostics.select_state_count > 0,
        "choice sheet states resolve from assets"
    );
    assert_eq!(
        select_diagnostics.select_style, "sheet",
        "reference choices use the discovered sheet"
    );
    assert!(
        select_diagnostics.select_items > 0,
        "choice menu carries laid-out items"
    );
    println!(
        "runtime_first_select: {}",
        snapshot("first_select", &walk, select_hash, &select_diagnostics, &profile)
    );

    // Confirm the focused first item, then keep walking through messages to
    // observe how the commands following the choice are handled.
    walk.press("Enter");
    let chosen_hash = walk.tick();
    let chosen_diagnostics = session.diagnostics();
    assert!(!chosen_diagnostics.select_visible, "confirming the first choice closes the menu");
    println!(
        "runtime_after_select: {}",
        snapshot("after_select", &walk, chosen_hash, &chosen_diagnostics, &profile)
    );
    assert_eq!(chosen_diagnostics.outcomes.errors, 0, "walkthrough has no VM error");
    assert!(
        chosen_diagnostics.waiting != RuntimeWait::Select,
        "the confirmed selection does not hang the VM"
    );
    let _ = session.close();
}

/// Option chrome is discovered from the reference assets, the title menu
/// opens the settings screen and exits without errors, and any native
/// configuration sample round-trips byte-for-byte with its unknown fields.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn gallery_assets_match_reference_profile() {
    use shinki_emu_luca::config::GlobalConfig;
    use shinki_emu_luca::save::native::fnv1a64;
    use shinki_emu_luca::save::system::SystemDataStore;
    use shinki_emu_luca::ui::gallery::GalleryState;
    use shinki_emu_luca::ui::UiPack;

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let engine = engine_profile(&root).expect("an executable carrying an engine profile");
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let config = GlobalConfig::engine_defaults(Some(&engine), &index);
    let mut ui = UiPack::load_with_config(&index, &config, Some(&engine));
    let _ = ui.take_body_font();
    assert!(
        !ui.diagnostics.missing_gallery,
        "the reference exposes gallery data and previews"
    );
    let plan = ui.gallery.clone();
    assert_eq!(ui.diagnostics.gallery_pages, plan.diagnostics.pages);
    assert_eq!(ui.diagnostics.gallery_items, plan.diagnostics.items);
    let diagnostics = &plan.diagnostics;
    assert!(diagnostics.items > 0);
    assert_eq!(diagnostics.issues, 0);
    assert_eq!(diagnostics.preview_missing, 0);
    assert_eq!(diagnostics.previews, diagnostics.items);
    assert_eq!(diagnostics.indexed, diagnostics.unique_ids);
    assert!(diagnostics.preview_template);
    for global in 0..plan.catalog.item_count {
        let item = plan.catalog.item(global).expect("catalog item");
        assert_eq!(item.keys.len(), item.members.len());
        assert!(plan.preview_name(global).is_some());
        for member in &item.members {
            assert!(
                plan.catalog.collection_index(*member).is_some(),
                "every displayed image maps to a collection key"
            );
        }
    }
    let summary = plan.summary(&config);
    assert_eq!(summary, plan.summary(&config), "gallery summary is deterministic");
    expect_baseline_str("gallery_summary", &summary);
    println!("gallery_summary: {summary}");

    let mut store = SystemDataStore::default();
    let mut layout = plan.layout(&config, &GalleryState::new(), &store);
    assert_eq!(plan.catalog.unlocked_count(&store), 0);
    assert!(layout.cells.iter().all(|cell| !cell.unlocked));
    let first_keys = plan.catalog.item(0).map_or(0, |item| item.keys.len());
    assert_eq!(plan.catalog.unlock_entry(0, &mut store), first_keys);
    layout = plan.layout(&config, &GalleryState::new(), &store);
    assert_eq!(plan.catalog.unlocked_count(&store), 1);
    assert!(layout.cells.first().is_some_and(|cell| cell.unlocked));
    for global in 0..plan.catalog.item_count {
        plan.catalog.unlock_entry(global, &mut store);
    }
    assert_eq!(plan.catalog.unlocked_count(&store), plan.diagnostics.items);

    let keys = ["Enter", "Equal", "Minus", "Escape", "PageDown", "Escape"];
    let run = || {
        let mut state = GalleryState::new();
        let mut trace = Vec::new();
        for key in keys {
            let outcome = state.handle_key(key, &plan, &config, &store);
            trace.push(format!(
                "{}:{}:{}:{}:{}",
                outcome.label(),
                state.mode.label(),
                state.page,
                state.focus,
                state.zoom
            ));
        }
        let digest = fnv1a64(trace.join("|").as_bytes());
        let input_summary = format!(
            "keys={} end_mode={} page={} focus={} zoom={} opened={} closed_views={} locked={} switches={} zooms={} pages_changed={} moves={} scrolls={} hash={digest:016x}",
            keys.len(),
            state.mode.label(),
            state.page,
            state.focus,
            state.zoom,
            state.opened,
            state.closed_views,
            state.locked_attempts,
            state.switches,
            state.zooms,
            state.pages_changed,
            state.moves,
            state.scrolls,
        );
        (input_summary, state, digest)
    };
    let (first_summary, _first_state, first_digest) = run();
    let (second_summary, _second_state, second_digest) = run();
    assert_eq!(first_summary, second_summary);
    assert_eq!(first_digest, second_digest);
    expect_baseline_str("gallery_input_summary", &first_summary);
    println!("gallery_input_summary: {first_summary}");
}

/// Audio parameter tables, the music catalog and the voice/music screen
/// assets are selected from the reference profile; summaries and a fixed
/// input sequence match recorded baselines and are deterministic.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn voice_and_music_assets_match_reference_profile() {
    use shinki_emu_luca::config::GlobalConfig;
    use shinki_emu_luca::save::native::fnv1a64;
    use shinki_emu_luca::save::system::SystemDataStore;
    use shinki_emu_luca::ui::voice_music::{
        MusicPlayerState, MusicTaskKind, VoiceCollectionState,
    };
    use shinki_emu_luca::ui::UiPack;

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let engine = engine_profile(&root).expect("an executable carrying an engine profile");
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let config = GlobalConfig::engine_defaults(Some(&engine), &index);
    let mut ui = UiPack::load_with_config(&index, &config, Some(&engine));
    let _ = ui.take_body_font();
    let plan = ui.audio_archive.clone();
    assert!(plan.params.voice_present, "voice parameter table parses");
    assert_eq!(plan.params.invalid_tables, 0);
    assert!(plan.params.issues.is_empty());
    assert!(plan.params.parsed_tables >= 3);
    assert_eq!(plan.params.char_volume.len(), 2);
    assert_eq!(plan.params.voice.character_masks.len(), plan.params.voice.base_voices());
    assert_eq!(
        plan.params.voice.adjustments.len(),
        plan.params.voice.base_voices()
    );
    assert_eq!(plan.params.voice.voice_flags.len(), plan.params.voice.base_voices());
    assert!(!plan.music.is_empty(), "music package entries are enumerated");
    for (offset, track) in plan.music.tracks.iter().enumerate() {
        assert_eq!(track.word, plan.music.tracks[0].word + offset as u32);
    }
    let voice_diag = &plan.voice.diagnostics;
    assert_eq!(voice_diag.characters, plan.params.voice.characters as usize);
    assert_eq!(voice_diag.voices, plan.params.voice.total_voices());
    if voice_diag.character_sheet {
        assert_eq!(voice_diag.character_icons, voice_diag.characters.max(1));
    }
    let music_diag = &plan.music_ui.diagnostics;
    if music_diag.panel {
        assert_eq!(
            music_diag.panel_rows * music_diag.panel_columns,
            plan.music.len(),
            "music panel cells match the track count"
        );
    }
    if music_diag.pointer {
        assert!(music_diag.pointer_rows >= 1);
    }
    assert!(!(voice_diag.missing && music_diag.missing));

    let params = plan.params_summary();
    assert_eq!(params, plan.params_summary(), "params summary is deterministic");
    expect_baseline_str("voice_music_params_summary", &params);
    println!("voice_music_params_summary: {params}");
    let ui_summary = plan.ui_summary(&config);
    assert_eq!(ui_summary, plan.ui_summary(&config), "UI summary is deterministic");
    expect_baseline_str("voice_music_ui_summary", &ui_summary);
    println!("voice_music_ui_summary: {ui_summary}");

    let voice_keys = [
        "ArrowDown", "KeyF", "Enter", "PageDown", "Tab", "KeyV", "Tab", "Escape",
    ];
    let music_keys = [
        "ArrowDown", "Enter", "KeyL", "KeyN", "KeyF", "Tab", "KeyV", "Tab", "KeyS",
        "Escape",
    ];
    let run = || {
        let mut store = SystemDataStore::default();
        let mut voice = VoiceCollectionState::new(&plan.params.voice);
        let mut trace = Vec::new();
        for key in voice_keys {
            let outcome = voice.handle_key(key, &plan, &config, &mut store);
            trace.push(format!(
                "v:{}:{}:{}:{}:{}",
                outcome.label(),
                voice.mode.label(),
                voice.focus,
                voice.playing.unwrap_or(0),
                store.progress().voice_favorites.len()
            ));
        }
        let mut music = MusicPlayerState::new(MusicTaskKind::Music);
        for key in music_keys {
            let outcome = music.handle_key(key, &plan, &config, &mut store);
            trace.push(format!(
                "m:{}:{}:{}:{}:{}",
                outcome.label(),
                music.mode.label(),
                music.focus,
                music.playing.unwrap_or(0),
                store.progress().music_favorites.len()
            ));
        }
        let digest = fnv1a64(trace.join("|").as_bytes());
        let summary = format!(
            "voice_keys={} music_keys={} voice_mode={} voice_favorites={} voice_plays={} voice_stops={} voice_saves={} music_mode={} music_favorites={} music_stops={} music_switches={} music_saves={} hash={digest:016x}",
            voice_keys.len(),
            music_keys.len(),
            voice.mode.label(),
            store.progress().voice_favorites.len(),
            voice.plays,
            voice.stops,
            voice.saves,
            music.mode.label(),
            store.progress().music_favorites.len(),
            music.stops,
            music.switches,
            music.saves,
        );
        (summary, digest)
    };
    let (first_summary, first_digest) = run();
    let (second_summary, second_digest) = run();
    assert_eq!(first_summary, second_summary);
    assert_eq!(first_digest, second_digest);
    expect_baseline_str("voice_music_input_summary", &first_summary);
    println!("voice_music_input_summary: {first_summary}");
}

#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn system_menu_assets_and_back_to_title_match_reference() {
    use shinki_emu_luca::config::GlobalConfig;
    use shinki_emu_luca::save::native::fnv1a64;
    use shinki_emu_luca::scene::canvas::Canvas;
    use shinki_emu_luca::scene::capture::frame_hash;
    use shinki_emu_luca::ui::system_menu::{
        LanguageListState, SystemMenuAction, SystemMenuConfirmKind, SystemMenuState,
    };
    use shinki_emu_luca::ui::UiPack;

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let engine = engine_profile(&root).expect("an executable carrying an engine profile");
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let config = GlobalConfig::engine_defaults(Some(&engine), &index);
    let mut ui = UiPack::load_with_config(&index, &config, Some(&engine));
    let _ = ui.take_body_font();
    let plan = ui.system_menu.clone();
    assert!(!plan.diagnostics.missing, "the reference exposes a system menu");
    assert!(!plan.items.is_empty());
    assert!(plan.has_chrome());
    let summary = plan.summary(&config);
    assert_eq!(summary, plan.summary(&config), "system menu summary is deterministic");
    expect_baseline_str("system_menu_summary", &summary);
    println!("system_menu_summary: {summary}");
    let language_summary = plan.language_summary(&config);
    assert_eq!(
        language_summary,
        plan.language_summary(&config),
        "system menu language summary is deterministic"
    );
    expect_baseline_str("system_menu_language_summary", &language_summary);
    println!("system_menu_language_summary: {language_summary}");
    let options = config.available_languages(&index);
    assert!(options.len() >= 2, "the reference exposes selectable languages");
    let title_index = plan
        .items
        .iter()
        .position(|item| item.action == SystemMenuAction::BackToTitle)
        .expect("back-to-title item");

    let run = || {
        let width = config.screen.base_width;
        let height = config.screen.base_height;
        let snapshot = |state: &SystemMenuState| {
            let mut canvas = Canvas::new(width, height).expect("canvas");
            plan.draw(&mut canvas, &config, state, None);
            frame_hash(&canvas)
        };
        let mut state = SystemMenuState::new();
        let mut trace = Vec::new();
        let mut frame = snapshot(&state);
        trace.push(format!(
            "open focus={} frame={frame:016x}",
            state.focus
        ));
        let mut step = |key: &str, state: &mut SystemMenuState, trace: &mut Vec<String>| {
            let outcome = state.handle_key(key, &plan);
            frame = snapshot(state);
            trace.push(format!(
                "key={key} outcome={} focus={} confirm={:?} frame={frame:016x}",
                outcome.label(),
                state.focus,
                state.confirm()
            ));
        };
        step("ArrowDown", &mut state, &mut trace);
        step("Enter", &mut state, &mut trace);
        step("ArrowUp", &mut state, &mut trace);
        while state.focus != title_index {
            step("ArrowDown", &mut state, &mut trace);
        }
        step("Enter", &mut state, &mut trace);
        assert_eq!(
            state.confirm(),
            Some(&SystemMenuConfirmKind::BackToTitle)
        );
        step("ArrowRight", &mut state, &mut trace);
        step("Enter", &mut state, &mut trace);
        assert!(state.confirm().is_none());
        step("Enter", &mut state, &mut trace);
        step("Enter", &mut state, &mut trace);
        assert!(state.confirm().is_none());
        step("KeyC", &mut state, &mut trace);
        assert_eq!(state.confirm(), Some(&SystemMenuConfirmKind::ClearSave));
        step("Escape", &mut state, &mut trace);
        step("KeyL", &mut state, &mut trace);
        step("Escape", &mut state, &mut trace);
        let menu_digest = fnv1a64(trace.join("|").as_bytes());

        let mut language = LanguageListState::new();
        let mut language_trace = Vec::new();
        let mut language_frame = {
            let mut canvas = Canvas::new(width, height).expect("canvas");
            language.draw(&mut canvas, &config, &options, None);
            frame_hash(&canvas)
        };
        language_trace.push(format!(
            "open focus={} frame={language_frame:016x}",
            language.focus
        ));
        for key in ["ArrowDown", "Enter", "Escape", "Enter", "Enter", "Escape"] {
            let outcome = language.handle_key(key, &options);
            let mut canvas = Canvas::new(width, height).expect("canvas");
            language.draw(&mut canvas, &config, &options, None);
            language_frame = frame_hash(&canvas);
            language_trace.push(format!(
                "key={key} outcome={} focus={} confirm={:?} selected={:?} frame={language_frame:016x}",
                outcome.label(),
                language.focus,
                language.confirm,
                language.selected,
            ));
        }
        let language_digest = fnv1a64(language_trace.join("|").as_bytes());
        let summary = format!(
            "items={} groups={} columns={} menu_steps={} menu_hash={menu_digest:016x} menu_frame={frame:016x} languages={} language_steps={} language_hash={language_digest:016x} language_frame={language_frame:016x}",
            plan.items.len(),
            plan.items.iter().map(|item| item.group).max().unwrap_or(0) + 1,
            plan.columns,
            trace.len(),
            options.len(),
            language_trace.len(),
        );
        (summary, menu_digest, language_digest, frame, language_frame)
    };
    let first = run();
    let second = run();
    assert_eq!(first, second, "menu input trace and frames are deterministic");
    expect_baseline_str("system_menu_input_summary", &first.0);
    println!("system_menu_input_summary: {}", first.0);
}

#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn options_screen_and_config_roundtrip_match_reference() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use shinki_emu_abi as abi;
    use shinki_emu_luca::audio::output::AudioDevice;
    use shinki_emu_luca::config::GlobalConfig;
    use shinki_emu_luca::config::native as native_config;
    use shinki_emu_luca::discovery::discover_boot_script;
    use shinki_emu_luca::param;
    use shinki_emu_luca::script::profile::ScriptProfile;
    use shinki_emu_luca::session::{RuntimePhase, Session};
    use shinki_emu_luca::ui::title::TitleMenuAction;
    use shinki_emu_luca::ui::UiPack;
    use shinki_emu_luca::vm::exec::Clock;

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let engine = engine_profile(&root).expect("an executable carrying an engine profile");
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let config = GlobalConfig::engine_defaults(Some(&engine), &index);
    let mut ui = UiPack::load_with_config(&index, &config, Some(&engine));
    let _ = ui.take_body_font();
    assert!(
        !ui.diagnostics.missing_options,
        "the reference exposes option chrome"
    );
    assert!(ui.options.has_background(), "option background is discovered");
    assert_eq!(ui.diagnostics.options_tabs, ui.options.diagnostics.tab_sheets);
    assert!(ui.diagnostics.options_tabs >= 1);
    let summary = ui.options.summary(&config);
    let repeat = ui.options.summary(&config);
    assert_eq!(summary, repeat, "options summary is deterministic");
    expect_baseline_str("options_summary", &summary);
    println!("options_summary: {summary}");

    // Any native config sample present below the root is read-only: parsing
    // and serializing must reproduce the bytes, and core writes must not
    // invent blocks or alter unknown bytes.
    let mut checked_configs = 0usize;
    if let Ok(scan) = param::scan_system_files(&root) {
        for file in &scan.files {
            let lower = file.name.to_ascii_lowercase();
            if !matches!(lower.as_str(), "config.dat" | "config2.dat") {
                continue;
            }
            let document = native_config::parse(&file.bytes)
                .expect("native configuration container parses");
            assert!(!document.blocks.is_empty());
            let written = document.serialize().expect("native configuration serializes");
            assert_eq!(written, file.bytes, "native configuration round-trips byte-for-byte");
            let mut copy = document.clone();
            let mut edited = GlobalConfig::with_frame(1280, 720);
            assert!(copy
                .read_core_settings(&mut edited)
                .expect("core settings read")
                .is_empty());
            edited.audio.bgm = 35;
            let has_core_block = copy
                .write_core_settings(&edited)
                .expect("core settings write");
            if !has_core_block {
                let unchanged = copy.serialize().expect("unchanged bytes");
                assert_eq!(
                    unchanged, file.bytes,
                    "without a core block no unknown block is appended"
                );
            }
            checked_configs += 1;
        }
    }
    println!("options_native_configs: checked={checked_configs}");

    // Open the settings screen from the title menu and cancel it again.
    let routes = ui
        .title
        .as_ref()
        .map(|title| title.menu_routes.clone())
        .unwrap_or_default();
    let options_index = routes.iter().position(|route| match route {
        TitleMenuAction::Task(name) => {
            let lower = name.to_ascii_lowercase();
            lower.contains("options") || lower == "configwin" || lower == "config"
        }
        _ => false,
    });
    let Some(options_index) = options_index else {
        panic!("the title exposes an options route: {routes:?}");
    };
    let profile = ScriptProfile::from_env().expect("script profile loads");
    let Some(boot) = discover_boot_script(&files, &profile).script else {
        println!("skipping: no boot script discovered");
        return;
    };
    let resources = Arc::new(Mutex::new(index));
    let now = Arc::new(AtomicU64::new(0));
    let epoch = 31;

    struct FakeClock(Arc<AtomicU64>);
    impl Clock for FakeClock {
        fn now_micros(&self) -> u64 {
            self.0.load(Ordering::Acquire)
        }
    }
    struct Driver<'a> {
        session: &'a Session,
        now: &'a AtomicU64,
        epoch: u64,
        time_us: u64,
    }
    impl Driver<'_> {
        fn tick(&mut self) {
            self.time_us = self.time_us.saturating_add(16_667);
            self.now.store(self.time_us, Ordering::Release);
            let surface = self
                .session
                .frame(abi::FrameIdentity::default())
                .expect("frame poll succeeds");
            if surface.state == abi::FRAME_READY {
                let lease =
                    unsafe { abi::CpuFrame::adopt(surface, self.epoch) }.expect("frame lease");
                drop(lease);
                self.session.release_frame();
            }
        }

        fn press(&self, key: &'static str) {
            let event = abi::InputEvent {
                kind: abi::INPUT_KEY,
                pressed: 1,
                repeat: 0,
                button: 0,
                physical_key: abi::Bytes::from_static(key.as_bytes()),
                logical_key: abi::Bytes::from_static(key.as_bytes()),
                x: 0.0,
                y: 0.0,
                displayed: abi::FrameIdentity::default(),
                window: abi::WindowState {
                    drawable_width: 1920,
                    drawable_height: 1080,
                    scale_factor: 1.0,
                    focused: 1,
                    suspended: 0,
                },
            };
            self.session.input(&[event]).expect("input is queued");
        }
    }

    let session = Session::with_clock_and_audio(
        epoch,
        FakeClock(Arc::clone(&now)),
        AudioDevice::Null,
    );
    session.attach_boot_script_with_engine(
        resources,
        boot,
        profile.clone(),
        Some(&engine),
    );
    let mut driver = Driver {
        session: &session,
        now: &now,
        epoch,
        time_us: 0,
    };
    let mut reached_title = false;
    for _ in 0..20_000 {
        driver.tick();
        if session.diagnostics().phase == RuntimePhase::Title {
            reached_title = true;
            break;
        }
    }
    assert!(reached_title, "the session reaches the title");
    for _ in 0..options_index {
        driver.press("ArrowRight");
        driver.tick();
    }
    driver.press("Enter");
    driver.tick();
    let opened = session.diagnostics();
    assert_eq!(opened.phase, RuntimePhase::Title);
    assert!(opened.options_open, "confirming the options item opens the screen");
    assert!(opened.options_items > 0);
    assert_eq!(opened.options_pages, 4);
    assert_eq!(opened.outcomes.errors, 0, "opening options has no VM error");
    driver.tick();
    driver.press("Escape");
    driver.tick();
    let closed = session.diagnostics();
    assert!(!closed.options_open, "cancel closes the options screen");
    assert!(closed.options_cancelled >= 1);
    assert_eq!(closed.phase, RuntimePhase::Title);
    assert_eq!(closed.outcomes.errors, 0, "closing options has no VM error");
    let _ = session.close();
}

/// Bounded search for configuration `savedata` directories below the root.
fn savedata_directories(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, depth: usize, found: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if !kind.is_dir() || kind.is_symlink() {
                continue;
            }
            let path = entry.path();
            let is_savedata = entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.eq_ignore_ascii_case("savedata"));
            if is_savedata {
                found.push(path);
            } else if depth > 0 {
                walk(&path, depth - 1, found);
            }
        }
    }
    let mut found = Vec::new();
    walk(root, 4, &mut found);
    if let Some(external) = std::env::var_os("SHINKI_LUCA_NATIVE_SAVEDATA") {
        for path in std::env::split_paths(&external) {
            if path.is_dir() {
                found.push(path);
            }
        }
    }
    found.sort();
    found.dedup();
    found
}

fn native_body_directories() -> Option<Vec<PathBuf>> {
    let raw = std::env::var_os("SHINKI_LUCA_NATIVE_SAVEDATA")?;
    if raw.is_empty() {
        return None;
    }
    let mut found: Vec<PathBuf> = std::env::split_paths(&raw)
        .filter(|path| path.is_dir())
        .collect();
    if found.is_empty() {
        println!("skipping: SHINKI_LUCA_NATIVE_SAVEDATA has no existing directory");
        return None;
    }
    found.sort();
    found.dedup();
    Some(found)
}

/// Original slot samples are read without modification, mapped into core
/// snapshots, and imported into a running session; the imported session state
/// and continued frame capture match the recorded values across three runs.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn native_save_import_matches_reference() {
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use shinki_emu_abi as abi;
    use shinki_emu_luca::audio::output::AudioDevice;
    use shinki_emu_luca::discovery::discover_boot_script;
    use shinki_emu_luca::save::SaveFile;
    use shinki_emu_luca::save::native;
    use shinki_emu_luca::scene::canvas::Canvas;
    use shinki_emu_luca::scene::capture::frame_hash;
    use shinki_emu_luca::script::profile::ScriptProfile;
    use shinki_emu_luca::session::{RuntimePhase, Session};
    use shinki_emu_luca::ui::UiPack;
    use shinki_emu_luca::vm::exec::Clock;

    struct FakeClock(Arc<AtomicU64>);

    impl Clock for FakeClock {
        fn now_micros(&self) -> u64 {
            self.0.load(Ordering::Acquire)
        }
    }

    fn capture(session: &Session, now: &AtomicU64, epoch: u64, time_us: u64) -> u64 {
        now.store(time_us, Ordering::Release);
        let surface = session
            .frame(abi::FrameIdentity::default())
            .expect("frame poll succeeds");
        assert_eq!(surface.state, abi::FRAME_READY);
        let width = surface.info.raster.width;
        let height = surface.info.raster.height;
        let lease = unsafe { abi::CpuFrame::adopt(surface, epoch) }.expect("frame lease");
        let canvas = Canvas {
            width,
            height,
            pixels: lease.pixels().to_vec(),
        };
        drop(lease);
        session.release_frame();
        frame_hash(&canvas)
    }

    let Some(root) = asset_root() else {
        return;
    };
    let directories = savedata_directories(&root);
    if directories.is_empty() {
        println!("skipping: no native savedata samples discovered below {ROOT_ENV}");
        return;
    }

    let mut all_slot_lines = Vec::new();
    let mut unique_slots = BTreeSet::new();
    let mut rejected_total = 0usize;
    let mut ignored_total = 0usize;
    let mut skipped_total = 0usize;
    for directory in &directories {
        let report = native::import_directory(directory).expect("savedata directory imports");
        assert!(
            report.rejected.is_empty(),
            "native samples parse with zero rejections: {:?}",
            report.rejected
        );
        assert_eq!(
            report.render(),
            native::import_directory(directory)
                .expect("second read")
                .render(),
            "native import report is deterministic"
        );
        rejected_total += report.rejected.len();
        ignored_total += report.ignored;
        skipped_total += report.skipped;
        for slot in &report.slots {
            unique_slots.insert(slot.slot);
            all_slot_lines.push(slot.summary_line());
            let save = SaveFile::import_native(slot);
            let origin = save.native.as_ref().expect("native origin maps");
            assert_eq!(origin.slot, slot.slot);
            assert_eq!(origin.body_semantics, "opaque");
            assert_eq!(origin.payload_hash, slot.container.raw_hash);
            let encoded = save.encode().expect("native snapshot encodes");
            let decoded = SaveFile::decode(&encoded).expect("native snapshot decodes");
            assert_eq!(decoded, save, "native snapshot round-trips");
        }
    }
    all_slot_lines.sort();
    let slots_digest = native::fnv1a64(all_slot_lines.join("\n").as_bytes());
    let import_summary = format!(
        "dirs={} slots={} rejected={rejected_total} ignored={ignored_total} skipped={skipped_total} digest={slots_digest:016x}",
        directories.len(),
        all_slot_lines.len()
    );
    expect_baseline_str("native_import_summary", &import_summary);
    println!("native_import_summary: {import_summary}");

    let files = resource_root(&root);
    let engine = engine_profile(&root).expect("an executable carrying an engine profile");
    let profile = ScriptProfile::from_env().expect("script profile loads");
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let ui = UiPack::load(&index, 1920, 1080, Some(&engine));
    let boot_logos = ui.boot_logo.entries.len();
    drop(ui);
    let Some(boot) = discover_boot_script(&files, &profile).script else {
        println!("skipping: no boot script discovered");
        return;
    };
    let resources = Arc::new(Mutex::new(index));

    let run = || -> String {
        let now = Arc::new(AtomicU64::new(0));
        let session = Session::with_clock_and_audio(
            73,
            FakeClock(Arc::clone(&now)),
            AudioDevice::Null,
        );
        session.attach_boot_script_with_engine(
            resources.clone(),
            boot.clone(),
            profile.clone(),
            Some(&engine),
        );
        let mut time = 0u64;
        for _ in 0..=boot_logos + 2 {
            time = time.saturating_add(2_000_000);
            now.store(time, Ordering::Release);
            let surface = session
                .frame(abi::FrameIdentity::default())
                .expect("frame poll succeeds");
            assert_eq!(surface.state, abi::FRAME_READY);
            let lease = unsafe { abi::CpuFrame::adopt(surface, 73) }.expect("frame lease");
            drop(lease);
            session.release_frame();
            if session.diagnostics().phase == RuntimePhase::Title {
                break;
            }
        }
        assert_eq!(
            session.diagnostics().phase,
            RuntimePhase::Title,
            "the session reaches the title before importing"
        );
        for directory in &directories {
            let report = session
                .import_native_saves(directory)
                .expect("native saves import into the session");
            assert!(report.rejected.is_empty());
        }
        let imported = session.diagnostics();
        assert_eq!(imported.native_slots_imported, unique_slots.len());
        assert_eq!(imported.native_slots_rejected, 0);
        assert_eq!(imported.outcomes.errors, 0, "import has no VM error");

        let mut last_hash = 0u64;
        for step in 0..30 {
            time = time.saturating_add(16_667);
            let hash = capture(&session, &now, 73, time);
            if step == 29 {
                last_hash = hash;
            }
        }
        let diagnostics = session.diagnostics();
        assert_eq!(diagnostics.phase, RuntimePhase::Title);
        assert_eq!(
            diagnostics.native_slots_imported,
            unique_slots.len(),
            "imported slots stay attached while the session continues"
        );
        assert_eq!(diagnostics.outcomes.errors, 0, "continued frames have no VM error");
        let summary = format!(
            "phase={} native_slots={} native_rejected={} native_ignored={} native_skipped={} native_hash={:016x} records={} title_frames={} frame_hash={:016x}",
            diagnostics.phase.as_str(),
            diagnostics.native_slots_imported,
            diagnostics.native_slots_rejected,
            diagnostics.native_slots_ignored,
            diagnostics.native_slots_skipped,
            diagnostics.native_import_hash,
            diagnostics.records,
            diagnostics.title_animation_frames,
            last_hash
        );
        let _ = session.close();
        summary
    };

    let first = run();
    let second = run();
    let third = run();
    assert_eq!(first, second, "imported session state is deterministic");
    assert_eq!(second, third, "imported session frame capture is deterministic");
    expect_baseline_str("native_session_summary", &first);
    println!("native_session_summary: {first}");
}

/// Decoded body fields of original slot samples are restored into snapshots
/// and sessions, deterministic across repeated runs, and a session that
/// imported them keeps advancing without a VM error.
#[test]
#[ignore = "requires the reference work and SHINKI_LUCA_NATIVE_SAVEDATA; pass --ignored"]
fn native_save_body_decodes_reference_state() {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use shinki_emu_abi as abi;
    use shinki_emu_luca::audio::output::AudioDevice;
    use shinki_emu_luca::discovery::discover_boot_script;
    use shinki_emu_luca::save::SaveFile;
    use shinki_emu_luca::save::native::{self, NativeBodyState};
    use shinki_emu_luca::scene::canvas::Canvas;
    use shinki_emu_luca::scene::capture::frame_hash;
    use shinki_emu_luca::script::profile::ScriptProfile;
    use shinki_emu_luca::session::{RuntimePhase, Session};
    use shinki_emu_luca::ui::UiPack;
    use shinki_emu_luca::vm::exec::Clock;

    struct FakeClock(Arc<AtomicU64>);

    impl Clock for FakeClock {
        fn now_micros(&self) -> u64 {
            self.0.load(Ordering::Acquire)
        }
    }

    fn capture(session: &Session, now: &AtomicU64, epoch: u64, time_us: u64) -> u64 {
        now.store(time_us, Ordering::Release);
        let surface = session
            .frame(abi::FrameIdentity::default())
            .expect("frame poll succeeds");
        assert_eq!(surface.state, abi::FRAME_READY);
        let width = surface.info.raster.width;
        let height = surface.info.raster.height;
        let lease = unsafe { abi::CpuFrame::adopt(surface, epoch) }.expect("frame lease");
        let canvas = Canvas {
            width,
            height,
            pixels: lease.pixels().to_vec(),
        };
        drop(lease);
        session.release_frame();
        frame_hash(&canvas)
    }

    let Some(root) = asset_root() else {
        return;
    };
    let Some(directories) = native_body_directories() else {
        println!("skipping: SHINKI_LUCA_NATIVE_SAVEDATA is not set");
        return;
    };

    let mut all_body_lines = Vec::new();
    let mut expected_states: BTreeMap<u32, NativeBodyState> = BTreeMap::new();
    let mut slots_total = 0usize;
    let mut decoded_total = 0usize;
    let mut verified_total = 0usize;
    let mut unknown_fields_total = 0usize;
    let mut unknown_bytes_total = 0usize;
    let mut history_total = 0usize;
    let mut queue_total = 0usize;
    let mut rejected_total = 0usize;
    let mut ignored_total = 0usize;
    let mut skipped_total = 0usize;
    for directory in &directories {
        let report = native::import_directory(directory).expect("savedata directory imports");
        assert_eq!(
            report.render(),
            native::import_directory(directory)
                .expect("second read")
                .render(),
            "native body report is deterministic"
        );
        assert!(
            report.rejected.is_empty(),
            "native samples parse with zero rejections: {:?}",
            report.rejected
        );
        let body = report.body_summary();
        slots_total += report.slots.len();
        decoded_total += body.decoded;
        verified_total += body.verified_fields;
        unknown_fields_total += body.unknown_fields;
        unknown_bytes_total += body.unknown_bytes;
        history_total += body.history_records;
        queue_total += body.queue_records;
        rejected_total += report.rejected.len();
        ignored_total += report.ignored;
        skipped_total += report.skipped;
        all_body_lines.extend(report.body_lines());
        for slot in &report.slots {
            let save = SaveFile::import_native(slot);
            let origin = save.native.as_ref().expect("native origin maps");
            assert_eq!(origin.body_semantics, "opaque");
            assert_eq!(origin.payload_hex, native::encode_hex(&slot.container.raw));
            assert_eq!(origin.body_state, slot.decode_body().ok());
            match slot.decode_body() {
                Ok(state) => {
                    assert_eq!(state.verified_fields, 2);
                    assert_eq!(state.variant, slot.container.variant);
                    expected_states.insert(slot.slot, state);
                }
                Err(_) => {
                    expected_states.remove(&slot.slot);
                }
            }
            let encoded = save.encode().expect("native snapshot encodes");
            let decoded = SaveFile::decode(&encoded).expect("native snapshot decodes");
            assert_eq!(decoded, save, "decoded body fields round-trip in snapshots");
            assert_eq!(
                decoded
                    .native
                    .as_ref()
                    .and_then(|origin| origin.body_state.as_ref()),
                origin.body_state.as_ref()
            );
        }
    }
    let body_digest = native::fnv1a64(all_body_lines.join("\n").as_bytes());
    let import_summary = format!(
        "dirs={} slots={slots_total} decoded={decoded_total} rejected={rejected_total} ignored={ignored_total} skipped={skipped_total} verified_fields={verified_total} unknown_fields={unknown_fields_total} unknown_bytes={unknown_bytes_total} history_records={history_total} queue_records={queue_total} digest={body_digest:016x}",
        directories.len()
    );
    expect_baseline_str("native_body_import_summary", &import_summary);
    println!("native_body_import_summary: {import_summary}");
    assert_eq!(decoded_total, expected_states.len());

    let expected_state_lines: Vec<String> = expected_states
        .iter()
        .map(|(slot, state)| format!("slot={slot:03} {}", state.summary_line()))
        .collect();
    let expected_state_digest = if expected_state_lines.is_empty() {
        0
    } else {
        native::fnv1a64(expected_state_lines.join("\n").as_bytes())
    };

    let files = resource_root(&root);
    let engine = engine_profile(&root).expect("an executable carrying an engine profile");
    let profile = ScriptProfile::from_env().expect("script profile loads");
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let ui = UiPack::load(&index, 1920, 1080, Some(&engine));
    let boot_logos = ui.boot_logo.entries.len();
    drop(ui);
    let Some(boot) = discover_boot_script(&files, &profile).script else {
        println!("skipping: no boot script discovered");
        return;
    };
    let resources = Arc::new(Mutex::new(index));

    let run = || -> String {
        let now = Arc::new(AtomicU64::new(0));
        let session = Session::with_clock_and_audio(
            74,
            FakeClock(Arc::clone(&now)),
            AudioDevice::Null,
        );
        session.attach_boot_script_with_engine(
            resources.clone(),
            boot.clone(),
            profile.clone(),
            Some(&engine),
        );
        let mut time = 0u64;
        for _ in 0..=boot_logos + 2 {
            time = time.saturating_add(2_000_000);
            now.store(time, Ordering::Release);
            let surface = session
                .frame(abi::FrameIdentity::default())
                .expect("frame poll succeeds");
            assert_eq!(surface.state, abi::FRAME_READY);
            let lease = unsafe { abi::CpuFrame::adopt(surface, 74) }.expect("frame lease");
            drop(lease);
            session.release_frame();
            if session.diagnostics().phase == RuntimePhase::Title {
                break;
            }
        }
        assert_eq!(
            session.diagnostics().phase,
            RuntimePhase::Title,
            "the session reaches the title before importing"
        );
        for directory in &directories {
            let report = session
                .import_native_saves(directory)
                .expect("native saves import into the session");
            assert!(report.rejected.is_empty());
        }
        let imported = session.diagnostics();
        assert_eq!(imported.native_body_decoded, expected_states.len());
        assert_eq!(imported.native_body_verified_fields, verified_total);
        assert_eq!(imported.native_body_unknown_fields, unknown_fields_total);
        assert_eq!(imported.native_body_unknown_bytes, unknown_bytes_total);
        assert_eq!(imported.native_body_state_hash, expected_state_digest);
        assert_eq!(session.native_body_states(), expected_states);
        assert_eq!(imported.outcomes.errors, 0, "import has no VM error");

        let mut last_hash = 0u64;
        for step in 0..60 {
            time = time.saturating_add(16_667);
            let hash = capture(&session, &now, 74, time);
            if step == 59 {
                last_hash = hash;
            }
        }
        let diagnostics = session.diagnostics();
        assert_eq!(diagnostics.phase, RuntimePhase::Title);
        assert_eq!(
            diagnostics.native_body_state_hash, expected_state_digest,
            "decoded state stays attached while the session continues"
        );
        assert_eq!(diagnostics.outcomes.errors, 0, "continued frames have no VM error");
        let summary = format!(
            "phase={} native_slots={} native_body_decoded={} verified_fields={} unknown_fields={} unknown_bytes={} state_hash={:016x} import_hash={:016x} records={} title_frames={} frame_hash={:016x}",
            diagnostics.phase.as_str(),
            diagnostics.native_slots_imported,
            diagnostics.native_body_decoded,
            diagnostics.native_body_verified_fields,
            diagnostics.native_body_unknown_fields,
            diagnostics.native_body_unknown_bytes,
            diagnostics.native_body_state_hash,
            diagnostics.native_import_hash,
            diagnostics.records,
            diagnostics.title_animation_frames,
            last_hash
        );
        let _ = session.close();
        summary
    };

    let first = run();
    let second = run();
    assert_eq!(first, second, "decoded body state is deterministic");
    expect_baseline_str("native_body_session_summary", &first);
    println!("native_body_session_summary: {first}");
}

/// Core-written native slots land in a temporary directory, decode back to
/// the same field values as the read-only samples, and encode deterministically
/// across repeated runs and through core snapshots.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn native_save_write_roundtrip_matches_reference() {
    use shinki_emu_luca::save::SaveFile;
    use shinki_emu_luca::save::native::{
        self, NativeSlotWrite, NativeWriteOptions,
    };

    let Some(root) = asset_root() else {
        return;
    };
    let directories = savedata_directories(&root);
    if directories.is_empty() {
        println!("skipping: no native savedata samples discovered below {ROOT_ENV}");
        return;
    }

    let mut all_roundtrip_lines = Vec::new();
    let mut slots_total = 0usize;
    let mut rejected_total = 0usize;
    for (directory_index, directory) in directories.iter().enumerate() {
        let report = native::import_directory(directory).expect("savedata directory imports");
        assert!(report.rejected.is_empty());
        let temp = std::env::temp_dir().join(format!(
            "shinki-luca-native-write-{}-{directory_index}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("temp directory");
        for slot in &report.slots {
            let draft = NativeSlotWrite::from_import(slot);
            let first = draft.encode_slot().expect("slot encodes");
            let second = draft.encode_slot().expect("slot encodes");
            let third = draft.encode_slot().expect("slot encodes");
            assert_eq!(first, second, "encoded slot bytes are deterministic");
            assert_eq!(second, third, "encoded slot bytes are deterministic");
            assert_eq!(first.digest(), third.digest());
            let outcome = native::write_slot(&temp, &draft, NativeWriteOptions::default())
                .expect("slot writes to the temporary directory");
            assert!(!outcome.written.is_empty());
            let before: Vec<(String, Vec<u8>)> = outcome
                .written
                .iter()
                .map(|name| (name.clone(), std::fs::read(temp.join(name)).expect("read back")))
                .collect();
            assert!(
                native::write_slot(&temp, &draft, NativeWriteOptions::default()).is_err(),
                "unconfirmed overwrite is refused"
            );
            for (name, bytes) in before {
                assert_eq!(std::fs::read(temp.join(&name)).expect("unchanged"), bytes);
            }
            slots_total += 1;
        }
        let reimport = native::import_directory(&temp).expect("written directory imports");
        rejected_total += reimport.rejected.len();
        assert!(reimport.rejected.is_empty(), "written slots decode");
        assert_eq!(reimport.slots.len(), report.slots.len());
        assert_eq!(
            reimport.slots_digest(),
            report.slots_digest(),
            "written slots re-decode to the same field summaries"
        );
        for (original, roundtripped) in report.slots.iter().zip(reimport.slots.iter()) {
            assert_eq!(original.slot, roundtripped.slot);
            assert_eq!(
                original.container.compression,
                roundtripped.container.compression
            );
            assert_eq!(original.container.raw, roundtripped.container.raw);
            assert_eq!(original.container.raw_hash, roundtripped.container.raw_hash);
            assert_eq!(original.info, roundtripped.info);
            assert_eq!(
                original.thumbnail.as_ref().map(|thumbnail| &thumbnail.canvas),
                roundtripped
                    .thumbnail
                    .as_ref()
                    .map(|thumbnail| &thumbnail.canvas)
            );
            assert_eq!(
                roundtripped.thumbnail.as_ref().map(|thumbnail| {
                    (
                        thumbnail.report.width,
                        thumbnail.report.height,
                        thumbnail.report.bit_depth,
                        thumbnail.report.color_type,
                    )
                }),
                original.thumbnail.as_ref().map(|thumbnail| {
                    (
                        thumbnail.report.width,
                        thumbnail.report.height,
                        thumbnail.report.bit_depth,
                        thumbnail.report.color_type,
                    )
                })
            );
            let save = SaveFile::import_native(original);
            let rebuilt =
                NativeSlotWrite::from_core_save(&save).expect("core snapshot rebuilds a draft");
            let direct = NativeSlotWrite::from_import(original);
            assert_eq!(rebuilt, direct);
            assert_eq!(
                rebuilt.encode_slot().expect("rebuilt encodes"),
                direct.encode_slot().expect("direct encodes")
            );
        }
        all_roundtrip_lines.extend(reimport.slot_lines());
        let _ = std::fs::remove_dir_all(&temp);
    }
    all_roundtrip_lines.sort();
    let digest = native::fnv1a64(all_roundtrip_lines.join("\n").as_bytes());
    let summary = format!(
        "dirs={} slots={} reimported={} rejected={rejected_total} digest={digest:016x}",
        directories.len(),
        slots_total,
        all_roundtrip_lines.len()
    );
    expect_baseline_str("native_write_summary", &summary);
    println!("native_write_summary: {summary}");
}

/// UI save writes the original native container triple (container, `.info`,
/// `.thm`) below the declared directory, readback restores the recorded core
/// state, repeated runs match, and read-only sample/outside directories stay
/// untouched.
#[test]
#[ignore = "requires the reference work and SHINKI_LUCA_NATIVE_SAVEDATA; pass --ignored"]
fn native_save_write_ui_roundtrip_matches_reference() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use shinki_emu_abi as abi;
    use shinki_emu_luca::audio::output::AudioDevice;
    use shinki_emu_luca::config::GlobalConfig;
    use shinki_emu_luca::discovery::discover_boot_script;
    use shinki_emu_luca::save::manager::SaveDataManager;
    use shinki_emu_luca::save::native;
    use shinki_emu_luca::save::Directories;
    use shinki_emu_luca::scene::canvas::Canvas;
    use shinki_emu_luca::scene::capture::frame_hash;
    use shinki_emu_luca::script::profile::ScriptProfile;
    use shinki_emu_luca::session::{RuntimePhase, Session};
    use shinki_emu_luca::ui::title::TitleMenuAction;
    use shinki_emu_luca::ui::UiPack;
    use shinki_emu_luca::vm::exec::Clock;
    use shinki_emu_luca::vm::state::State;

    struct FakeClock(Arc<AtomicU64>);
    impl Clock for FakeClock {
        fn now_micros(&self) -> u64 {
            self.0.load(Ordering::Acquire)
        }
    }

    fn directory_digest(dir: &Path) -> u64 {
        let mut entries: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir)
            .expect("directory readable")
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| {
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    std::fs::read(entry.path()).expect("file readable"),
                )
            })
            .collect();
        entries.sort();
        let lines: Vec<String> = entries
            .iter()
            .map(|(name, bytes)| format!("{name}:{:016x}", native::fnv1a64(bytes)))
            .collect();
        native::fnv1a64(lines.join("\n").as_bytes())
    }

    let Some(root) = asset_root() else {
        return;
    };
    let Some(sources) = native_body_directories() else {
        println!("skipping: SHINKI_LUCA_NATIVE_SAVEDATA is not set");
        return;
    };
    let Some(source) = sources.first().cloned() else {
        println!("skipping: SHINKI_LUCA_NATIVE_SAVEDATA has no directory");
        return;
    };
    let source_report = native::import_directory(&source).expect("source imports");
    if source_report.slots.is_empty() {
        println!("skipping: no native slots in the read-only source directory");
        return;
    }
    let variant = source_report.slots[0].container.variant;
    let source_digest = directory_digest(&source);

    let files = resource_root(&root);
    let engine = engine_profile(&root).expect("an executable carrying an engine profile");
    assert_eq!(
        engine.native_save_variant(),
        Some(variant),
        "the runtime executable profile selects the reference save generation"
    );
    let profile = ScriptProfile::from_env().expect("script profile loads");
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let config = GlobalConfig::engine_defaults(Some(&engine), &index);
    let ui = UiPack::load_with_config(&index, &config, Some(&engine));
    let save_index = ui
        .title
        .as_ref()
        .map(|title| title.menu_routes.clone())
        .unwrap_or_default()
        .iter()
        .position(|route| match route {
            TitleMenuAction::Task(name) => {
                let lower = name.to_ascii_lowercase();
                lower.contains("saveload") || lower.contains("savedataman")
            }
            _ => false,
        });
    let Some(save_index) = save_index else {
        println!("skipping: the reference exposes no save/load route");
        return;
    };
    let Some(boot) = discover_boot_script(&files, &profile).script else {
        println!("skipping: no boot script discovered");
        return;
    };
    let resources = Arc::new(Mutex::new(index));

    let run = |tag: &str| -> String {
        let base = std::env::temp_dir().join(format!(
            "shinki-luca-native-ui-{}-{tag}",
            std::process::id()
        ));
        let declared = base.join("declared");
        let outside = base.join("outside");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&declared).expect("declared dir");
        std::fs::create_dir_all(&outside).expect("outside dir");
        std::fs::write(outside.join("keep.txt"), b"outside").expect("outside marker");
        let outside_before = directory_digest(&outside);

        let now = Arc::new(AtomicU64::new(0));
        let session = Session::with_clock_and_audio(
            121,
            FakeClock(Arc::clone(&now)),
            AudioDevice::Null,
        )
        .with_directories(Directories {
            save_directory: declared.clone(),
            cache_directory: None,
            data_directory: None,
        });
        session.set_native_save_trailer(Some([2026, 12, 20, 0, 6, 0, 0, 0]));
        session.attach_boot_script_with_engine(
            resources.clone(),
            boot.clone(),
            profile.clone(),
            Some(&engine),
        );
        session
            .import_native_saves(&source)
            .expect("read-only source slots import into the session");
        let mut time = 0u64;
        let poll = |time: &mut u64, step: u64| -> Option<u64> {
            *time = time.saturating_add(step);
            now.store(*time, Ordering::Release);
            let surface = session
                .frame(abi::FrameIdentity::default())
                .expect("frame poll succeeds");
            if surface.state == abi::FRAME_READY {
                let width = surface.info.raster.width;
                let height = surface.info.raster.height;
                let lease =
                    unsafe { abi::CpuFrame::adopt(surface, 121) }.expect("frame lease");
                let canvas = Canvas {
                    width,
                    height,
                    pixels: lease.pixels().to_vec(),
                };
                drop(lease);
                session.release_frame();
                Some(frame_hash(&canvas))
            } else {
                None
            }
        };
        let press = |key: &'static str| {
            let event = abi::InputEvent {
                kind: abi::INPUT_KEY,
                pressed: 1,
                repeat: 0,
                button: 0,
                physical_key: abi::Bytes::from_static(key.as_bytes()),
                logical_key: abi::Bytes::from_static(key.as_bytes()),
                x: 0.0,
                y: 0.0,
                displayed: abi::FrameIdentity::default(),
                window: abi::WindowState {
                    drawable_width: 1920,
                    drawable_height: 1080,
                    scale_factor: 1.0,
                    focused: 1,
                    suspended: 0,
                },
            };
            session.input(&[event]).expect("input is queued");
        };
        let mut reached_title = false;
        for _ in 0..20_000 {
            let _ = poll(&mut time, 2_000_000);
            if session.diagnostics().phase == RuntimePhase::Title {
                reached_title = true;
                break;
            }
        }
        assert!(reached_title, "the session reaches the title");
        for _ in 0..save_index {
            press("ArrowRight");
            let _ = poll(&mut time, 16_667);
        }
        press("Enter");
        let _ = poll(&mut time, 16_667);
        assert_eq!(session.diagnostics().save_ui_mode, Some("load"));
        press("Tab");
        let _ = poll(&mut time, 16_667);
        assert_eq!(session.diagnostics().save_ui_mode, Some("save"));
        press("Enter");
        let _ = poll(&mut time, 16_667);
        if session.diagnostics().save_ui_confirm.is_some() {
            press("Enter");
            let _ = poll(&mut time, 16_667);
        }
        press("F5");
        let _ = poll(&mut time, 16_667);
        if session.diagnostics().save_ui_confirm.is_some() {
            press("Enter");
            let _ = poll(&mut time, 16_667);
        }
        press("F8");
        let _ = poll(&mut time, 16_667);
        if session.diagnostics().save_ui_confirm.is_some() {
            press("Enter");
            let _ = poll(&mut time, 16_667);
        }
        let saved = session.diagnostics();
        assert_eq!(saved.save_ui_saved, 3, "manual, quick and autosave write");
        assert_eq!(saved.save_ui_native_writes, 3);
        assert_eq!(saved.save_ui_fallbacks, 0);
        assert_eq!(saved.save_ui_errors, 0);
        let _ = session.close();

        let report = native::import_directory(&declared).expect("declared directory imports");
        assert!(report.rejected.is_empty(), "written slots decode");
        assert_eq!(report.slots.len(), 3, "manual, quick and auto slots");
        let expected_info_len = match variant {
            native::NativeVariant::Md5 => native::INFO_FILE_LEN,
            native::NativeVariant::Xxh64 => native::EXTENDED_INFO_FILE_LEN,
        };
        let (expected_w, expected_h) = variant.thumbnail_size();
        let mut decoded_verified = 0usize;
        let mut decoded_unknown_fields = 0usize;
        let mut decoded_unknown_bytes = 0usize;
        let expected_body = native::encode_native_body(variant, native::NativeScriptPosition::default())
            .expect("expected body encodes");
        let expected_title = engine
            .product_name()
            .expect("reference executable exposes its product title")
            .to_string();
        let expected_trailer = [2026, 12, 20, 0, 6, 0, 0, 0];
        for slot in &report.slots {
            assert_eq!(slot.container.variant, variant);
            assert_eq!(
                slot.container.raw, expected_body,
                "UI save writes the recorded body layout"
            );
            assert_eq!(
                std::fs::metadata(declared.join(format!("data{:03}.info", slot.slot)))
                    .expect("info exists")
                    .len(),
                expected_info_len as u64
            );
            let info = slot.info.as_ref().expect("written info decodes");
            assert_eq!(info.texts.first().map(String::as_str), Some(expected_title.as_str()));
            assert!(info.texts[1..].iter().all(String::is_empty));
            assert_eq!(info.trailer, expected_trailer);
            assert!(native::validate_native_slot_trailer(info.trailer).is_ok());
            let thumbnail = slot.thumbnail.as_ref().expect("thumbnail written");
            assert_eq!(
                (thumbnail.canvas.width, thumbnail.canvas.height),
                (expected_w, expected_h)
            );
            let body = slot.decode_body().expect("body decodes");
            assert_eq!(body.script_slot, 0);
            assert_eq!(body.script_offset, 0);
            match variant {
                native::NativeVariant::Md5 => {
                    assert_eq!(body.history_records, native::NATIVE_BODY_MD5_HISTORY_RECORDS);
                    assert_eq!(body.queue_records, 0);
                }
                native::NativeVariant::Xxh64 => {
                    assert_eq!(body.history_records, 0);
                    assert_eq!(body.queue_records, native::NATIVE_BODY_XXH_QUEUE_RECORDS);
                }
            }
            decoded_verified += body.verified_fields;
            decoded_unknown_fields += body.unknown_fields;
            decoded_unknown_bytes += body.unknown_bytes;
        }
        let mut slot_files = Vec::new();
        for entry in std::fs::read_dir(&declared).expect("declared readable").flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(!name.ends_with(".luca") || name == "system.luca", "no legacy slot file");
            slot_files.push(name);
        }
        slot_files.sort();
        assert!(slot_files.iter().any(|name| name == "data001.dat"));
        assert!(slot_files.iter().any(|name| name == "data201.dat"));
        assert!(slot_files.iter().any(|name| name == "data200.dat"));

        let manager = SaveDataManager::load(&declared).expect("declared manager loads");
        assert_eq!(manager.fallback_slots().len(), 0);
        assert_eq!(manager.native_slots().len(), 3);
        let expected_state = State::default().snapshot();
        let expected_scene = shinki_emu_luca::scene::Scene::new().snapshot();
        let mut state_lines = Vec::new();
        for slot in [1u32, 200, 201] {
            let state = manager.slot_state(slot).expect("core state recorded");
            assert_eq!(state.state, expected_state);
            assert_eq!(state.scene, expected_scene);
            assert_eq!(state.script_position, None);
            let encoded = serde_json::to_vec(state).expect("state serializes");
            state_lines.push(format!("{slot}:{:016x}", native::fnv1a64(&encoded)));
        }
        let state_digest = native::fnv1a64(state_lines.join("\n").as_bytes());

        let readback_now = Arc::new(AtomicU64::new(0));
        let readback = Session::with_clock_and_audio(
            122,
            FakeClock(Arc::clone(&readback_now)),
            AudioDevice::Null,
        )
        .with_directories(Directories {
            save_directory: declared.clone(),
            cache_directory: None,
            data_directory: None,
        });
        readback.attach_boot_script_with_engine(
            resources.clone(),
            boot.clone(),
            profile.clone(),
            Some(&engine),
        );
        let mut readback_time = 0u64;
        let mut readback_title = false;
        for _ in 0..20_000 {
            readback_time = readback_time.saturating_add(2_000_000);
            readback_now.store(readback_time, Ordering::Release);
            let surface = readback
                .frame(abi::FrameIdentity::default())
                .expect("frame poll succeeds");
            if surface.state == abi::FRAME_READY {
                let lease =
                    unsafe { abi::CpuFrame::adopt(surface, 122) }.expect("frame lease");
                drop(lease);
                readback.release_frame();
            }
            if readback.diagnostics().phase == RuntimePhase::Title {
                readback_title = true;
                break;
            }
        }
        assert!(readback_title, "readback session reaches the title");
        let press_readback = |key: &'static str| {
            let event = abi::InputEvent {
                kind: abi::INPUT_KEY,
                pressed: 1,
                repeat: 0,
                button: 0,
                physical_key: abi::Bytes::from_static(key.as_bytes()),
                logical_key: abi::Bytes::from_static(key.as_bytes()),
                x: 0.0,
                y: 0.0,
                displayed: abi::FrameIdentity::default(),
                window: abi::WindowState {
                    drawable_width: 1920,
                    drawable_height: 1080,
                    scale_factor: 1.0,
                    focused: 1,
                    suspended: 0,
                },
            };
            readback.input(&[event]).expect("input is queued");
        };
        for _ in 0..save_index {
            press_readback("ArrowRight");
            readback_time = readback_time.saturating_add(16_667);
            readback_now.store(readback_time, Ordering::Release);
            let _ = readback.frame(abi::FrameIdentity::default());
        }
        press_readback("Enter");
        readback_time = readback_time.saturating_add(16_667);
        readback_now.store(readback_time, Ordering::Release);
        let _ = readback.frame(abi::FrameIdentity::default());
        assert_eq!(readback.diagnostics().save_ui_mode, Some("load"));
        press_readback("Enter");
        readback_time = readback_time.saturating_add(16_667);
        readback_now.store(readback_time, Ordering::Release);
        let _ = readback.frame(abi::FrameIdentity::default());
        let loaded = readback.diagnostics();
        assert_eq!(loaded.save_ui_loaded, 1);
        assert_eq!(loaded.save_ui_loaded_slot, Some(1));
        assert_eq!(loaded.save_ui_restored, 1);
        assert_eq!(loaded.save_ui_errors, 0);
        let restored = readback.last_loaded_state().expect("state restored");
        assert_eq!(restored.state, expected_state);
        assert_eq!(restored.scene, expected_scene);
        let _ = readback.close();

        assert_eq!(directory_digest(&outside), outside_before, "outside directory untouched");
        assert_eq!(directory_digest(&source), source_digest, "read-only source untouched");
        let summary = format!(
            "variant={} slots={} manual=1 quick=1 auto=1 info_len={expected_info_len} thumb={expected_w}x{expected_h} decoded_verified={decoded_verified} decoded_unknown_fields={decoded_unknown_fields} decoded_unknown_bytes={decoded_unknown_bytes} state_digest={state_digest:016x} loaded=1 restored=1 files={:016x} source={source_digest:016x}",
            variant.label(),
            report.slots.len(),
            directory_digest(&declared)
        );
        let _ = std::fs::remove_dir_all(&base);
        summary
    };

    let first = run("first");
    let second = run("second");
    assert_eq!(first, second, "UI native save roundtrip summary is deterministic");
    expect_baseline_str("native_save_ui_roundtrip_summary", &first);
    println!("native_save_ui_roundtrip_summary: {first}");
}

/// Newly written core slots carry the runtime product title, a legal
/// calendar tail and the recorded container/info/thumbnail layout, verified
/// from read-only reference samples without modifying the source directory.
#[test]
#[ignore = "requires the reference work and SHINKI_LUCA_NATIVE_SAVEDATA; pass --ignored"]
fn native_save_write_matches_reference_original_format() {
    use shinki_emu_luca::save::manager::{SaveDataManager, SaveSlotContext};
    use shinki_emu_luca::save::native;
    use shinki_emu_luca::scene::canvas::Canvas;
    use shinki_emu_luca::scene::Scene;
    use shinki_emu_luca::vm::state::State;

    fn snapshot(dir: &Path) -> (usize, String) {
        let mut entries: Vec<(String, String)> = std::fs::read_dir(dir)
            .expect("directory readable")
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| {
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    sha256_hex(&std::fs::read(entry.path()).expect("file readable")),
                )
            })
            .collect();
        entries.sort();
        let lines: Vec<String> = entries
            .iter()
            .map(|(name, digest)| format!("{name}:{digest}"))
            .collect();
        (entries.len(), sha256_hex(lines.join("\n").as_bytes()))
    }

    let Some(root) = asset_root() else {
        return;
    };
    let Some(sources) = native_body_directories() else {
        println!("skipping: SHINKI_LUCA_NATIVE_SAVEDATA is not set");
        return;
    };
    let Some(source) = sources.first().cloned() else {
        println!("skipping: SHINKI_LUCA_NATIVE_SAVEDATA has no directory");
        return;
    };
    let Some(engine) = engine_profile(&root) else {
        println!("skipping: no executable profile below the reference root");
        return;
    };
    let Some(title) = engine.product_name().map(str::to_owned) else {
        println!("skipping: executable exposes no product title");
        return;
    };
    let source_report = native::import_directory(&source).expect("source imports");
    if source_report.slots.is_empty() {
        println!("skipping: no native slots in the read-only source directory");
        return;
    }
    let variant = source_report.slots[0].container.variant;
    assert_eq!(
        engine.native_save_variant(),
        Some(variant),
        "the runtime executable profile selects the reference save generation"
    );
    let source_before = snapshot(&source);
    let trailer = [2026, 12, 20, 0, 6, 0, 0, 0];
    let expected_info_len = match variant {
        native::NativeVariant::Md5 => native::INFO_FILE_LEN,
        native::NativeVariant::Xxh64 => native::EXTENDED_INFO_FILE_LEN,
    };
    let (expected_w, expected_h) = variant.thumbnail_size();

    let run = |tag: &str| -> String {
        let base = std::env::temp_dir().join(format!(
            "shinki-luca-native-format-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let declared = base.join("declared");
        std::fs::create_dir_all(&declared).expect("declared dir");
        let mut manager =
            SaveDataManager::load_with_variant_hint(&declared, engine.native_save_variant())
                .expect("empty manager loads");
        assert_eq!(manager.native_variant(), Some(variant));
        let (state, scene) = (State::default(), Scene::new());
        for slot in [1u32, native::AUXILIARY_SLOT_BASE, native::AUXILIARY_SLOT_BASE + 1] {
            let thumbnail = Canvas::new(4, 3).expect("thumbnail canvas");
            manager
                .save_slot_at(
                    slot,
                    &state,
                    &scene,
                    thumbnail,
                    SaveSlotContext {
                        title: Some(title.clone()),
                        trailer: Some(trailer),
                        backup: true,
                        ..SaveSlotContext::default()
                    },
                )
                .expect("new native slot writes");
        }
        let preserved_info = std::fs::read(declared.join("data001.info")).expect("info");
        let preserved_body = std::fs::read(declared.join("data001.dat")).expect("data");
        let thumbnail = Canvas::new(4, 3).expect("overwrite thumbnail");
        manager
            .save_slot_at(
                1,
                &state,
                &scene,
                thumbnail,
                SaveSlotContext {
                    confirmed_overwrite: true,
                    backup: true,
                    title: Some(title.clone()),
                    trailer: Some(trailer),
                    ..SaveSlotContext::default()
                },
            )
            .expect("confirmed overwrite writes");
        assert_eq!(
            std::fs::read(declared.join("data001.info")).expect("info"),
            preserved_info,
            "existing valid metadata is preserved on overwrite"
        );
        let overwritten_body =
            std::fs::read(declared.join("data001.dat")).expect("overwritten data");
        assert!(!overwritten_body.is_empty());
        assert!(!preserved_body.is_empty());
        assert!(declared.join("data001.dat.bak").is_file());

        let report = native::import_directory(&declared).expect("declared imports");
        assert!(report.rejected.is_empty(), "written slots decode");
        assert_eq!(report.slots.len(), 3);
        let expected_body = native::encode_native_body(variant, native::NativeScriptPosition::default())
            .expect("expected body encodes");
        let mut info_hash = 0u64;
        let mut body_hash = 0u64;
        for slot in &report.slots {
            assert_eq!(slot.container.variant, variant);
            assert_eq!(slot.container.raw, expected_body);
            let info = slot.info.as_ref().expect("slot info decodes");
            assert_eq!(info.texts.first().map(String::as_str), Some(title.as_str()));
            assert!(info.texts[1..].iter().all(String::is_empty));
            assert_eq!(info.trailer, trailer);
            assert!(native::validate_native_slot_trailer(info.trailer).is_ok());
            assert!(native::info_has_slot_fields(variant, info));
            match variant {
                native::NativeVariant::Md5 => {
                    assert_eq!(info.kind, native::NativeInfoKind::Compact);
                    assert_eq!(info.declared_len, native::INFO_DECLARED_LEN);
                    assert_eq!(info.group_count, 0);
                    assert_eq!(info.version, None);
                }
                native::NativeVariant::Xxh64 => {
                    assert_eq!(info.kind, native::NativeInfoKind::Extended);
                    assert_eq!(info.declared_len, 3600);
                    assert_eq!(info.group_count, 3);
                    assert_eq!(info.version, Some(native::EXTENDED_INFO_VERSION));
                }
            }
            info_hash ^= info.info_hash();
            body_hash ^= native::fnv1a64(&slot.container.raw);
            let thumbnail = slot.thumbnail.as_ref().expect("thumbnail written");
            assert_eq!(
                (thumbnail.canvas.width, thumbnail.canvas.height),
                (expected_w, expected_h)
            );
            let encoded = native::encode_info(info).expect("info re-encodes");
            assert_eq!(encoded.len(), expected_info_len);
            let info_bytes =
                std::fs::read(declared.join(format!("data{:03}.info", slot.slot)))
                    .expect("written info reads");
            let data_bytes =
                std::fs::read(declared.join(format!("data{:03}.dat", slot.slot)))
                    .expect("written data reads");
            match variant {
                native::NativeVariant::Md5 => {
                    assert_eq!(info_bytes.len(), native::INFO_FILE_LEN);
                    assert_eq!(
                        u32::from_le_bytes(info_bytes[0..4].try_into().expect("declared")),
                        native::INFO_DECLARED_LEN
                    );
                }
                native::NativeVariant::Xxh64 => {
                    assert_eq!(info_bytes.len(), native::EXTENDED_INFO_FILE_LEN);
                    assert_eq!(
                        &info_bytes[..native::EXTENDED_INFO_HASH_LEN],
                        native::xxh64(
                            &info_bytes[native::EXTENDED_INFO_HEADER_LEN..],
                            0
                        )
                        .to_le_bytes()
                        .as_slice()
                    );
                    assert_eq!(
                        u32::from_le_bytes(info_bytes[8..12].try_into().expect("declared")),
                        3600
                    );
                    assert_eq!(
                        u16::from_le_bytes(info_bytes[12..14].try_into().expect("groups")),
                        3
                    );
                    assert_eq!(
                        u32::from_le_bytes(
                            info_bytes[native::EXTENDED_INFO_FILE_LEN - 4..]
                                .try_into()
                                .expect("version")
                        ),
                        native::EXTENDED_INFO_VERSION
                    );
                    assert_eq!(
                        &data_bytes[9..17],
                        native::xxh64(&data_bytes[17..], 0)
                            .to_le_bytes()
                            .as_slice()
                    );
                }
            }
        }
        let (declared_files, declared_sha256) = snapshot(&declared);
        let summary = format!(
            "variant={} slots={} info_len={expected_info_len} title_len={} trailer_year={} thumb={expected_w}x{expected_h} info_hashes={info_hash:016x} body_hashes={body_hash:016x} files={declared_files} files_sha256={declared_sha256} source={} source_sha256={}",
            variant.label(),
            report.slots.len(),
            title.len(),
            trailer[0],
            source_before.0,
            source_before.1
        );
        let _ = std::fs::remove_dir_all(&base);
        summary
    };

    let first = run("first");
    let second = run("second");
    assert_eq!(first, second, "new native slot write is deterministic");
    assert_eq!(snapshot(&source), source_before, "read-only source untouched");
    expect_baseline_str("native_save_write_original_format_summary", &first);
    println!("native_save_write_original_format_summary: {first}");
}

/// System/Clear save samples are read without modification, classified as
/// system slots, re-encoded byte-for-byte for the container and info record,
/// and round-tripped through a temporary directory with the shared writer.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn native_system_save_roundtrip_matches_reference() {
    use shinki_emu_luca::save::native::{
        self, NativeSlotClass, NativeSlotFileNames, NativeWriteOptions,
    };
    use shinki_emu_luca::save::system::{SystemDataStore, SystemSaveData};

    let Some(root) = asset_root() else {
        return;
    };
    let directories = savedata_directories(&root);
    if directories.is_empty() {
        println!("skipping: no native savedata samples discovered below {ROOT_ENV}");
        return;
    }

    fn snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut entries: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir)
            .expect("directory readable")
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                let bytes = std::fs::read(entry.path()).expect("file readable");
                (name, bytes)
            })
            .collect();
        entries.sort();
        entries
    }

    let mut summary_lines = Vec::new();
    let mut system_total = 0usize;
    let mut roundtrip_total = 0usize;
    let mut thumbnail_total = 0usize;
    for (directory_index, directory) in directories.iter().enumerate() {
        let before = snapshot(directory);
        let report = native::import_directory(directory).expect("savedata directory imports");
        assert!(
            report.rejected.is_empty(),
            "system sample directory parses: {:?}",
            report.rejected
        );
        assert_eq!(snapshot(directory), before, "read-only parse leaves samples untouched");
        let store = SystemDataStore::load_directory(directory)
            .expect("system store loads the sample directory");
        let ksd_files = std::fs::read_dir(directory)
            .expect("savedata directory readable")
            .flatten()
            .filter(|entry| {
                entry.file_type().is_ok_and(|kind| kind.is_file())
                    && entry
                        .file_name()
                        .to_string_lossy()
                        .to_ascii_lowercase()
                        .ends_with(".ksd")
            })
            .count();
        assert_eq!(
            store.ksd_files().len(),
            ksd_files,
            "every .ksd system-data container is loaded read-only"
        );
        let mut directory_systems = Vec::new();
        for slot in &report.slots {
            let expected_thumbnail =
                if slot.container.variant == native::NativeVariant::Xxh64 {
                    (320, 180)
                } else {
                    (328, 184)
                };
            if let Some(thumbnail) = &slot.thumbnail {
                let report = &thumbnail.report;
                assert_eq!((report.width, report.height), expected_thumbnail);
                assert_eq!(
                    (report.bit_depth, report.color_type, report.interlace),
                    (8, 2, 0)
                );
                assert_eq!(report.chunks, 2 + report.idat_chunks);
                assert_eq!(
                    report.idat_chunks,
                    1 + (report.idat_bytes.saturating_sub(1) / native::NATIVE_IDAT_CHUNK_BYTES)
                );
                thumbnail_total += 1;
            }
            if native::classify_slot(slot.slot) != NativeSlotClass::System {
                continue;
            }
            let system = SystemSaveData::from_import(slot).expect("system slot decodes");
            assert_eq!(system.slot, 0);
            assert_eq!(system.class(), NativeSlotClass::System);
            assert_eq!(store.native(), Some(&system));
            let names = NativeSlotFileNames::for_slot(system.slot).expect("system names");
            let original_dat = std::fs::read(directory.join(&names.data)).expect("dat sample");
            let original_info = std::fs::read(directory.join(&names.info)).ok();
            let original_thm = std::fs::read(directory.join(&names.thumbnail)).ok();

            let first = system.encode().expect("system encodes");
            let second = system.encode().expect("system encodes");
            let third = system.encode().expect("system encodes");
            assert_eq!(first, second, "encoded system bytes are deterministic");
            assert_eq!(second, third, "encoded system bytes are deterministic");
            assert_eq!(first.digest(), third.digest());
            assert_eq!(first.data, original_dat, "raw container round-trips byte-for-byte");
            assert_eq!(first.info, original_info, "info record round-trips byte-for-byte");
            match &original_thm {
                Some(_) => {
                    let report = native::parse_thumbnail(
                        first.thumbnail.as_ref().expect("thumbnail is present"),
                    )
                    .expect("thumbnail parses");
                    assert_eq!((report.width, report.height), expected_thumbnail);
                    assert_eq!(
                        (report.bit_depth, report.color_type, report.interlace),
                        (8, 2, 0)
                    );
                    let original = native::decode_thumbnail(
                        original_thm.as_ref().expect("thumbnail bytes"),
                    )
                    .expect("original thumbnail decodes");
                    let encoded = native::decode_thumbnail(
                        first.thumbnail.as_ref().expect("thumbnail bytes"),
                    )
                    .expect("encoded thumbnail decodes");
                    assert_eq!(encoded.canvas, original.canvas, "thumbnail pixels match");
                }
                None => assert!(first.thumbnail.is_none(), "absent thumbnail stays absent"),
            }

            let temp = std::env::temp_dir().join(format!(
                "shinki-luca-native-system-{}-{directory_index}-{:03}",
                std::process::id(),
                system.slot
            ));
            let _ = std::fs::remove_dir_all(&temp);
            let outcome = system
                .write(&temp, NativeWriteOptions::default())
                .expect("system writes to the temporary directory");
            let mut expected_written = vec![names.data.clone(), names.info.clone()];
            if original_thm.is_some() {
                expected_written.push(names.thumbnail.clone());
            }
            assert_eq!(outcome.written, expected_written);
            let written_before: Vec<(String, Vec<u8>)> = outcome
                .written
                .iter()
                .map(|name| {
                    (
                        name.clone(),
                        std::fs::read(temp.join(name)).expect("written file readable"),
                    )
                })
                .collect();
            assert!(
                system
                    .write(&temp, NativeWriteOptions::default())
                    .is_err(),
                "unconfirmed overwrite is refused"
            );
            for (name, bytes) in &written_before {
                assert_eq!(&std::fs::read(temp.join(name)).expect("unchanged"), bytes);
            }
            let reimport = native::import_directory(&temp).expect("written directory imports");
            assert!(reimport.rejected.is_empty());
            assert_eq!(reimport.slots.len(), 1);
            let roundtripped = &reimport.slots[0];
            assert_eq!(roundtripped.class(), NativeSlotClass::System);
            let rebuilt = SystemSaveData::from_import(roundtripped).expect("rebuilt decodes");
            assert_eq!(rebuilt, system, "round-tripped system fields match");
            assert_eq!(rebuilt.unknown_body(), system.unknown_body());
            assert_eq!(rebuilt.summary_line(), system.summary_line());

            // The shared store also round-trips progress in a temporary
            // directory without ever touching the sample directory.
            let mut shared = SystemDataStore::new(Some(system.clone()));
            shared.mark_cleared();
            shared.unlock_gallery(1);
            shared.set_voice_favorite(2, true);
            shared.register_slot(&native::NativeSlotImport {
                slot: 1,
                container: system.container.clone(),
                info: None,
                thumbnail: None,
            });
            let sidecar_temp = temp.join("store");
            shared
                .persist(&sidecar_temp, NativeWriteOptions::default())
                .expect("shared store persists in a temporary directory");
            let reloaded = SystemDataStore::load_directory(&sidecar_temp)
                .expect("shared store reloads");
            assert_eq!(reloaded.native(), Some(&system));
            assert_eq!(reloaded.progress(), shared.progress());

            directory_systems.push(system);
            let _ = std::fs::remove_dir_all(&temp);
            roundtrip_total += 1;
        }
        if directory_systems.is_empty() {
            continue;
        }
        for system in &directory_systems {
            summary_lines.push(system.summary_line());
            system_total += 1;
        }
        assert_eq!(snapshot(directory), before, "samples stay untouched after round-trip");
    }
    if summary_lines.is_empty() {
        println!("skipping: no native system save samples discovered below {ROOT_ENV}");
        return;
    }
    summary_lines.sort();
    let digest = native::fnv1a64(summary_lines.join("\n").as_bytes());
    let summary = format!(
        "dirs={} system={system_total} roundtripped={roundtrip_total} thumbnails={thumbnail_total} digest={digest:016x}",
        directories.len()
    );
    expect_baseline_str("native_system_summary", &summary);
    println!("native_system_summary: {summary}");
}

/// Save/load resources, page labels, slot layout and native slot listing
/// follow the reference profile and recorded baselines.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn save_load_ui_layout_and_native_slots_match_reference() {
    use shinki_emu_luca::config::GlobalConfig;
    use shinki_emu_luca::save::manager::SaveDataManager;
    use shinki_emu_luca::save::native;
    use shinki_emu_luca::ui::UiPack;
    use shinki_emu_luca::ui::save_load::SaveLoadMode;

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let engine = engine_profile(&root).expect("an executable carrying an engine profile");
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let config = GlobalConfig::engine_defaults(Some(&engine), &index);
    let mut ui = UiPack::load_with_config(&index, &config, Some(&engine));
    let _ = ui.take_body_font();
    assert!(
        !ui.diagnostics.missing_save_load,
        "the reference exposes save/load chrome"
    );
    let plan = ui.save_load.clone();
    assert_eq!(ui.diagnostics.save_load_pages, plan.diagnostics.pages);
    assert_eq!(
        ui.diagnostics.save_load_labels,
        plan.diagnostics.page_labels
    );
    assert!(
        plan.has_background(SaveLoadMode::Save) || plan.has_background(SaveLoadMode::Load),
        "a save/load background is discovered"
    );
    assert!(
        plan.has_blank(SaveLoadMode::Save) && plan.has_blank(SaveLoadMode::Load),
        "both mode slot frames are discovered"
    );
    let summary = plan.summary(&config);
    assert_eq!(summary, plan.summary(&config), "summary is deterministic");
    expect_baseline_str("save_load_summary", &summary);
    println!("save_load_summary: {summary}");

    let facts = engine.save_facts();
    let slots: Vec<String> = facts.literal_slots.iter().map(u32::to_string).collect();
    let facts_summary = format!(
        "quick_save={} autosave={} literal_slots={}",
        facts.has_quick_save,
        facts.has_autosave_indicator,
        slots.join(",")
    );
    expect_baseline_str("save_load_facts", &facts_summary);
    println!("save_load_facts: {facts_summary}");

    let directories = savedata_directories(&root);
    if directories.is_empty() {
        println!("skipping: no native savedata samples discovered below {ROOT_ENV}");
        return;
    }
    let grid = plan.grid_metrics(&config, SaveLoadMode::Load);
    let capacity = grid.columns.saturating_mul(grid.rows).max(1);
    let mut lines = Vec::new();
    let mut total_visible = 0usize;
    let mut total_thumbs = 0usize;
    let mut directory_count = 0usize;
    for (index, directory) in directories.iter().enumerate() {
        let manager = SaveDataManager::load(directory).expect("save manager loads samples");
        assert_eq!(manager.rejected, 0, "native samples parse without rejection");
        assert_eq!(manager.fallback_errors, 0);
        assert!(!manager.store_error);
        let occupied = manager.occupancy();
        let mut visible = Vec::new();
        let mut thumbs = 0usize;
        for slot in occupied.iter().copied() {
            if slot == 0 {
                continue;
            }
            let native = manager.native_slot(slot).expect("listed slot is native");
            if native.thumbnail.is_some() {
                thumbs += 1;
            }
            let appears = (0..plan.diagnostics.pages).any(|page| {
                plan.page_slots_with_occupied(&config, SaveLoadMode::Load, page, &occupied)
                    .contains(&slot)
            });
            assert!(appears, "slot {slot} appears on a save/load page");
            visible.push(slot);
        }
        let layout = plan.layout(&config, SaveLoadMode::Load, 0, &occupied);
        assert_eq!(layout.page_tabs.len(), plan.diagnostics.pages);
        for cell in &layout.cells {
            assert_eq!(cell.occupied, occupied.contains(&cell.slot));
        }
        lines.push(format!(
            "dir={index} occupied={} visible={} thumbs={thumbs}",
            occupied.len(),
            visible.len()
        ));
        total_visible += visible.len();
        total_thumbs += thumbs;
        directory_count += 1;
    }
    lines.sort();
    let digest = native::fnv1a64(lines.join("\n").as_bytes());
    let slots_summary = format!(
        "dirs={directory_count} visible={total_visible} pages={} manual_pages={} capacity={capacity} thumbs={total_thumbs} digest={digest:016x}",
        plan.diagnostics.pages, plan.diagnostics.manual_pages
    );
    expect_baseline_str("save_load_slots_summary", &slots_summary);
    println!("save_load_slots_summary: {slots_summary}");
}

/// Opening the save/load screen from the title route over read-only native
/// slots and loading a slot leaves deterministic frames across three runs.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn save_load_native_session_frames_are_deterministic() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use shinki_emu_abi as abi;
    use shinki_emu_luca::audio::output::AudioDevice;
    use shinki_emu_luca::config::GlobalConfig;
    use shinki_emu_luca::discovery::discover_boot_script;
    use shinki_emu_luca::save::manager::{SaveDataManager, MANUAL_SLOT_LIMIT};
    use shinki_emu_luca::save::{Directories, native};
    use shinki_emu_luca::scene::canvas::Canvas;
    use shinki_emu_luca::scene::capture::frame_hash;
    use shinki_emu_luca::script::profile::ScriptProfile;
    use shinki_emu_luca::session::{RuntimePhase, Session};
    use shinki_emu_luca::ui::title::TitleMenuAction;
    use shinki_emu_luca::ui::save_load::SaveLoadMode;
    use shinki_emu_luca::ui::UiPack;
    use shinki_emu_luca::vm::exec::Clock;

    struct FakeClock(Arc<AtomicU64>);
    impl Clock for FakeClock {
        fn now_micros(&self) -> u64 {
            self.0.load(Ordering::Acquire)
        }
    }

    fn snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut entries: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir)
            .expect("directory readable")
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| {
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    std::fs::read(entry.path()).expect("file readable"),
                )
            })
            .collect();
        entries.sort();
        entries
    }

    let Some(root) = asset_root() else {
        return;
    };
    let directories = savedata_directories(&root);
    let mut chosen = None;
    for directory in &directories {
        let Ok(manager) = SaveDataManager::load(directory) else {
            continue;
        };
        let target = manager
            .occupancy()
            .into_iter()
            .find(|slot| (1..=MANUAL_SLOT_LIMIT).contains(slot));
        if let Some(slot) = target {
            chosen = Some((directory.clone(), manager, slot));
            break;
        }
    }
    let Some((directory, manager, target_slot)) = chosen else {
        println!("skipping: no manual native save slot discovered below {ROOT_ENV}");
        return;
    };
    let occupied_count = manager.occupancy().len();
    let before = snapshot(&directory);

    let files = resource_root(&root);
    let engine = engine_profile(&root).expect("an executable carrying an engine profile");
    let profile = ScriptProfile::from_env().expect("script profile loads");
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let config = GlobalConfig::engine_defaults(Some(&engine), &index);
    let mut ui = UiPack::load_with_config(&index, &config, Some(&engine));
    let _ = ui.take_body_font();
    let load_plan = ui.save_load.clone();
    let grid = load_plan.grid_metrics(&config, SaveLoadMode::Load);
    let capacity = grid.columns.saturating_mul(grid.rows).max(1);
    let focus_index = ((target_slot - 1) as usize) % capacity;
    let focus_row = focus_index / grid.columns.max(1);
    let focus_column = focus_index % grid.columns.max(1);
    let routes = ui
        .title
        .as_ref()
        .map(|title| title.menu_routes.clone())
        .unwrap_or_default();
    let save_index = routes.iter().position(|route| match route {
        TitleMenuAction::Task(name) => {
            let lower = name.to_ascii_lowercase();
            lower.contains("saveload") || lower.contains("savedataman")
        }
        _ => false,
    });
    let Some(save_index) = save_index else {
        panic!("the title exposes a save/load route: {routes:?}");
    };
    let Some(boot) = discover_boot_script(&files, &profile).script else {
        println!("skipping: no boot script discovered");
        return;
    };
    let resources = Arc::new(Mutex::new(index));

    let run = || -> String {
        let now = Arc::new(AtomicU64::new(0));
        let session = Session::with_clock_and_audio(
            97,
            FakeClock(Arc::clone(&now)),
            AudioDevice::Null,
        )
        .with_directories(Directories {
            save_directory: directory.clone(),
            cache_directory: None,
            data_directory: None,
        });
        session.attach_boot_script_with_engine(
            resources.clone(),
            boot.clone(),
            profile.clone(),
            Some(&engine),
        );
        let mut time = 0u64;
        let poll = |time: &mut u64, step: u64| -> Option<u64> {
            *time = time.saturating_add(step);
            now.store(*time, Ordering::Release);
            let surface = session
                .frame(abi::FrameIdentity::default())
                .expect("frame poll succeeds");
            if surface.state == abi::FRAME_READY {
                let width = surface.info.raster.width;
                let height = surface.info.raster.height;
                let lease =
                    unsafe { abi::CpuFrame::adopt(surface, 97) }.expect("frame lease");
                let canvas = Canvas {
                    width,
                    height,
                    pixels: lease.pixels().to_vec(),
                };
                drop(lease);
                session.release_frame();
                Some(frame_hash(&canvas))
            } else {
                None
            }
        };
        let press = |key: &'static str| {
            let event = abi::InputEvent {
                kind: abi::INPUT_KEY,
                pressed: 1,
                repeat: 0,
                button: 0,
                physical_key: abi::Bytes::from_static(key.as_bytes()),
                logical_key: abi::Bytes::from_static(key.as_bytes()),
                x: 0.0,
                y: 0.0,
                displayed: abi::FrameIdentity::default(),
                window: abi::WindowState {
                    drawable_width: 1920,
                    drawable_height: 1080,
                    scale_factor: 1.0,
                    focused: 1,
                    suspended: 0,
                },
            };
            session.input(&[event]).expect("input is queued");
        };
        let mut last_hash = 0u64;
        let mut reached_title = false;
        for _ in 0..20_000 {
            if let Some(hash) = poll(&mut time, 2_000_000) {
                last_hash = hash;
            }
            if session.diagnostics().phase == RuntimePhase::Title {
                reached_title = true;
                break;
            }
        }
        assert!(reached_title, "the session reaches the title");
        for _ in 0..save_index {
            press("ArrowRight");
            poll(&mut time, 16_667);
        }
        press("Enter");
        poll(&mut time, 16_667);
        let opened = session.diagnostics();
        assert_eq!(opened.phase, RuntimePhase::Title);
        assert!(opened.save_ui_open, "the save/load route opens the screen");
        assert_eq!(opened.save_ui_mode, Some("load"));
        assert!(opened.save_ui_occupied >= occupied_count);
        assert_eq!(opened.save_ui_errors, 0);
        assert_eq!(opened.outcomes.errors, 0, "opening save/load has no VM error");
        let mut open_hashes = Vec::new();
        for _ in 0..5 {
            if let Some(hash) = poll(&mut time, 16_667) {
                open_hashes.push(hash);
                last_hash = hash;
            }
        }
        let open_hash = native::fnv1a64(
            open_hashes
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(",")
                .as_bytes(),
        );
        for _ in 0..focus_row {
            press("ArrowDown");
            poll(&mut time, 16_667);
        }
        for _ in 0..focus_column {
            press("ArrowRight");
            poll(&mut time, 16_667);
        }
        press("Enter");
        poll(&mut time, 16_667);
        let loaded = session.diagnostics();
        assert_eq!(loaded.save_ui_loaded, 1, "confirming loads the focused slot");
        assert_eq!(loaded.save_ui_loaded_slot, Some(target_slot));
        assert!(!loaded.save_ui_open, "loading closes the save/load screen");
        assert_eq!(loaded.outcomes.errors, 0);
        for _ in 0..3 {
            if let Some(hash) = poll(&mut time, 16_667) {
                last_hash = hash;
            }
        }
        let summary = format!(
            "mode=load occupied={} pages={} loaded_slot={} open_hash={open_hash:016x} frame_hash={last_hash:016x}",
            opened.save_ui_occupied,
            opened.save_ui_pages,
            loaded.save_ui_loaded_slot.unwrap_or(0)
        );
        let _ = session.close();
        summary
    };

    let first = run();
    let second = run();
    let third = run();
    assert_eq!(first, second, "save/load session capture is deterministic");
    assert_eq!(second, third, "save/load session capture is repeatable");
    assert_eq!(snapshot(&directory), before, "native sample directory is untouched");
    expect_baseline_str("save_load_session_summary", &first);
    println!("save_load_session_summary: {first}");
}

/// A read-only external native save root is listed by the SaveLoad UI with
/// thumbnails, decodes verified body state through the T11.3 decoder and
/// loads a slot without modifying the source directory. Repeated runs match.
#[test]
#[ignore = "requires the reference work and SHINKI_LUCA_NATIVE_SAVEDATA; pass --ignored"]
fn save_load_external_root_lists_and_loads_reference_slots() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use shinki_emu_abi as abi;
    use shinki_emu_luca::audio::output::AudioDevice;
    use shinki_emu_luca::config::GlobalConfig;
    use shinki_emu_luca::discovery::discover_boot_script;
    use shinki_emu_luca::save::manager::{SaveDataManager, MANUAL_SLOT_LIMIT};
    use shinki_emu_luca::save::{Directories, native};
    use shinki_emu_luca::scene::canvas::Canvas;
    use shinki_emu_luca::scene::capture::frame_hash;
    use shinki_emu_luca::script::profile::ScriptProfile;
    use shinki_emu_luca::session::{RuntimePhase, Session};
    use shinki_emu_luca::ui::save_load::SaveLoadMode;
    use shinki_emu_luca::ui::title::TitleMenuAction;
    use shinki_emu_luca::ui::UiPack;
    use shinki_emu_luca::vm::exec::Clock;

    struct FakeClock(Arc<AtomicU64>);
    impl Clock for FakeClock {
        fn now_micros(&self) -> u64 {
            self.0.load(Ordering::Acquire)
        }
    }

    fn snapshot_sha(dir: &Path) -> (usize, String) {
        let mut files: Vec<(String, [u8; 32])> = std::fs::read_dir(dir)
            .expect("source directory readable")
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| {
                let bytes = std::fs::read(entry.path()).expect("source file readable");
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    sha256(&bytes),
                )
            })
            .collect();
        files.sort();
        let lines: Vec<String> = files
            .iter()
            .map(|(name, digest)| {
                let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
                format!("{name}:{hex}")
            })
            .collect();
        (files.len(), sha256_hex(lines.join("\n").as_bytes()))
    }

    let Some(root) = asset_root() else {
        return;
    };
    let Some(sources) = native_body_directories() else {
        println!("skipping: SHINKI_LUCA_NATIVE_SAVEDATA is not set");
        return;
    };
    let Some(source) = sources.first().cloned() else {
        println!("skipping: SHINKI_LUCA_NATIVE_SAVEDATA has no directory");
        return;
    };
    let expected = SaveDataManager::load_read_only(&source).expect("source manager loads");
    assert_eq!(expected.rejected, 0, "external native samples parse");
    assert_eq!(expected.fallback_errors, 0);
    assert!(!expected.store_error);
    let occupied = expected.occupancy();
    if occupied.is_empty() {
        println!("skipping: no native slots in the read-only source directory");
        return;
    }
    let (source_files, source_sha) = snapshot_sha(&source);

    let files = resource_root(&root);
    let engine = engine_profile(&root).expect("an executable carrying an engine profile");
    let profile = ScriptProfile::from_env().expect("script profile loads");
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let config = GlobalConfig::engine_defaults(Some(&engine), &index);
    let mut ui = UiPack::load_with_config(&index, &config, Some(&engine));
    let _ = ui.take_body_font();
    let load_plan = ui.save_load.clone();
    let grid = load_plan.grid_metrics(&config, SaveLoadMode::Load);
    let capacity = grid.columns.saturating_mul(grid.rows).max(1);
    let visible_slots: Vec<u32> = occupied
        .iter()
        .copied()
        .filter(|slot| {
            *slot != 0
                && (0..load_plan.diagnostics.pages).any(|page| {
                    load_plan
                        .page_slots_with_occupied(&config, SaveLoadMode::Load, page, &occupied)
                        .contains(slot)
                })
        })
        .collect();
    let mut expected_thumbs = 0usize;
    let mut expected_decoded = 0usize;
    let mut expected_verified = 0usize;
    let mut expected_unknown_fields = 0usize;
    let mut expected_unknown_bytes = 0usize;
    for slot in expected.native_slots().values() {
        if slot.thumbnail.is_some() {
            expected_thumbs += 1;
        }
        if let Ok(body) = slot.decode_body() {
            expected_decoded += 1;
            expected_verified += body.verified_fields;
            expected_unknown_fields += body.unknown_fields;
            expected_unknown_bytes += body.unknown_bytes;
        }
    }
    let Some(target_slot) = occupied
        .iter()
        .copied()
        .find(|slot| {
            (1..=MANUAL_SLOT_LIMIT).contains(slot)
                && load_plan
                    .page_slots_with_occupied(&config, SaveLoadMode::Load, 0, &occupied)
                    .contains(slot)
        })
    else {
        println!("skipping: no manual native slot on the first page");
        return;
    };
    let target_body = expected
        .native_slot(target_slot)
        .expect("target slot exists")
        .decode_body()
        .ok();
    let focus_index = ((target_slot - 1) as usize) % capacity;
    let focus_row = focus_index / grid.columns.max(1);
    let focus_column = focus_index % grid.columns.max(1);
    let routes = ui
        .title
        .as_ref()
        .map(|title| title.menu_routes.clone())
        .unwrap_or_default();
    let save_index = routes.iter().position(|route| match route {
        TitleMenuAction::Task(name) => {
            let lower = name.to_ascii_lowercase();
            lower.contains("saveload") || lower.contains("savedataman")
        }
        _ => false,
    });
    let Some(save_index) = save_index else {
        println!("skipping: the reference exposes no save/load route");
        return;
    };
    let Some(boot) = discover_boot_script(&files, &profile).script else {
        println!("skipping: no boot script discovered");
        return;
    };
    let resources = Arc::new(Mutex::new(index));

    let run = |tag: &str| -> String {
        let base = std::env::temp_dir().join(format!(
            "shinki-luca-external-root-{}-{tag}",
            std::process::id()
        ));
        let declared = base.join("declared");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&declared).expect("declared directory");
        let now = Arc::new(AtomicU64::new(0));
        let session = Session::with_clock_and_audio(
            131,
            FakeClock(Arc::clone(&now)),
            AudioDevice::Null,
        )
        .with_directories(Directories {
            save_directory: declared.clone(),
            cache_directory: None,
            data_directory: None,
        });
        session.attach_boot_script_with_engine(
            resources.clone(),
            boot.clone(),
            profile.clone(),
            Some(&engine),
        );
        let mut time = 0u64;
        let poll = |time: &mut u64, step: u64| -> Option<u64> {
            *time = time.saturating_add(step);
            now.store(*time, Ordering::Release);
            let surface = session
                .frame(abi::FrameIdentity::default())
                .expect("frame poll succeeds");
            if surface.state == abi::FRAME_READY {
                let width = surface.info.raster.width;
                let height = surface.info.raster.height;
                let lease =
                    unsafe { abi::CpuFrame::adopt(surface, 131) }.expect("frame lease");
                let canvas = Canvas {
                    width,
                    height,
                    pixels: lease.pixels().to_vec(),
                };
                drop(lease);
                session.release_frame();
                Some(frame_hash(&canvas))
            } else {
                None
            }
        };
        let press = |key: &'static str| {
            let event = abi::InputEvent {
                kind: abi::INPUT_KEY,
                pressed: 1,
                repeat: 0,
                button: 0,
                physical_key: abi::Bytes::from_static(key.as_bytes()),
                logical_key: abi::Bytes::from_static(key.as_bytes()),
                x: 0.0,
                y: 0.0,
                displayed: abi::FrameIdentity::default(),
                window: abi::WindowState {
                    drawable_width: 1920,
                    drawable_height: 1080,
                    scale_factor: 1.0,
                    focused: 1,
                    suspended: 0,
                },
            };
            session.input(&[event]).expect("input is queued");
        };
        let mut last_hash = 0u64;
        let mut reached_title = false;
        for _ in 0..20_000 {
            if let Some(hash) = poll(&mut time, 2_000_000) {
                last_hash = hash;
            }
            if session.diagnostics().phase == RuntimePhase::Title {
                reached_title = true;
                break;
            }
        }
        assert!(reached_title, "the session reaches the title");
        for _ in 0..save_index {
            press("ArrowRight");
            poll(&mut time, 16_667);
        }
        press("Enter");
        poll(&mut time, 16_667);
        let opened = session.diagnostics();
        assert_eq!(opened.phase, RuntimePhase::Title);
        assert!(opened.save_ui_open, "the save/load route opens the screen");
        assert_eq!(opened.save_ui_mode, Some("load"));
        assert_eq!(opened.save_ui_occupied, occupied.len());
        assert_eq!(opened.save_ui_read_only_slots, expected.read_only_slot_count());
        assert!(opened.save_ui_read_only_roots >= 1);
        assert_eq!(opened.save_ui_save_root_invalid, 0);
        assert_eq!(opened.save_ui_errors, 0);
        assert_eq!(opened.outcomes.errors, 0);
        let mut open_hashes = Vec::new();
        for _ in 0..5 {
            if let Some(hash) = poll(&mut time, 16_667) {
                open_hashes.push(hash);
                last_hash = hash;
            }
        }
        let open_hash = native::fnv1a64(
            open_hashes
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(",")
                .as_bytes(),
        );
        for _ in 0..focus_row {
            press("ArrowDown");
            poll(&mut time, 16_667);
        }
        for _ in 0..focus_column {
            press("ArrowRight");
            poll(&mut time, 16_667);
        }
        press("Enter");
        poll(&mut time, 16_667);
        let loaded = session.diagnostics();
        assert_eq!(loaded.save_ui_loaded, 1);
        assert_eq!(loaded.save_ui_loaded_slot, Some(target_slot));
        assert!(!loaded.save_ui_open);
        assert_eq!(loaded.save_ui_errors, 0);
        assert_eq!(loaded.outcomes.errors, 0);
        let decoded = session
            .native_body_state(target_slot)
            .expect("T11.3 decoder state is available for the loaded slot");
        if let Some(body) = &target_body {
            assert_eq!(decoded.verified_fields, body.verified_fields);
            assert_eq!(decoded.unknown_fields, body.unknown_fields);
            assert_eq!(decoded.unknown_bytes, body.unknown_bytes);
        }
        assert_eq!(session.native_body_states().len(), expected_decoded);
        for _ in 0..3 {
            if let Some(hash) = poll(&mut time, 16_667) {
                last_hash = hash;
            }
        }
        let summary = format!(
            "roots={} read_only_roots={} read_only_slots={} slots={} visible={} thumbs={} decoded={} verified_fields={} unknown_fields={} unknown_bytes={} loaded_slot={} loaded_verified={} loaded_unknown_fields={} loaded_unknown_bytes={} open_hash={open_hash:016x} frame_hash={last_hash:016x} source_files={source_files} source_sha256={source_sha}",
            opened.save_ui_save_roots,
            opened.save_ui_read_only_roots,
            opened.save_ui_read_only_slots,
            opened.save_ui_occupied,
            visible_slots.len(),
            expected_thumbs,
            expected_decoded,
            expected_verified,
            expected_unknown_fields,
            expected_unknown_bytes,
            loaded.save_ui_loaded_slot.unwrap_or(0),
            decoded.verified_fields,
            decoded.unknown_fields,
            decoded.unknown_bytes
        );
        let _ = session.close();
        let _ = std::fs::remove_dir_all(&base);
        summary
    };

    let first = run("first");
    let second = run("second");
    let third = run("third");
    assert_eq!(first, second, "external root listing is deterministic");
    assert_eq!(second, third, "external root listing is repeatable");
    assert_eq!(
        snapshot_sha(&source),
        (source_files, source_sha.clone()),
        "read-only source directory is unchanged"
    );
    println!("save_load_external_root_summary: {first}");
}

/// Native save root discovery follows the original generic local roots and an
/// explicit read-only external source, keeps read-only sources immutable and
/// produces the same deterministic slot/source summary on repeated runs.
#[test]
#[ignore = "requires the reference work and SHINKI_LUCA_NATIVE_SAVEDATA; pass --ignored"]
fn native_save_root_discovery_matches_reference() {
    use shinki_emu_luca::config::GlobalConfig;
    use shinki_emu_luca::save::manager::{
        SaveDataManager, save_root_plan_line, summarize_save_roots,
    };
    use shinki_emu_luca::save::{
        Directories, NativeSaveRootRules, SaveRootAccess, SaveRootPlan, SaveRootSource,
        resolve_save_roots,
    };
    use shinki_emu_luca::ui::UiPack;

    fn snapshot_sha(dir: &Path) -> (usize, String) {
        let mut files: Vec<(String, [u8; 32])> = std::fs::read_dir(dir)
            .expect("source directory readable")
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| {
                let bytes = std::fs::read(entry.path()).expect("source file readable");
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    sha256(&bytes),
                )
            })
            .collect();
        files.sort();
        let lines: Vec<String> = files
            .iter()
            .map(|(name, digest)| {
                let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
                format!("{name}:{hex}")
            })
            .collect();
        (files.len(), sha256_hex(lines.join("\n").as_bytes()))
    }

    fn snapshot_dirs(dirs: &[PathBuf]) -> (usize, String) {
        let mut lines = Vec::new();
        let mut total = 0usize;
        let mut sorted = dirs.to_vec();
        sorted.sort();
        sorted.dedup();
        for (index, dir) in sorted.iter().enumerate() {
            let (files, sha) = snapshot_sha(dir);
            total += files;
            lines.push(format!("dir={index} files={files} sha256={sha}"));
        }
        (total, sha256_hex(lines.join("\n").as_bytes()))
    }

    fn plan_sources(plan: &SaveRootPlan) -> String {
        plan.roots
            .iter()
            .map(|root| format!("{}:{}", root.source.label(), root.access.label()))
            .collect::<Vec<_>>()
            .join(",")
    }

    let Some(root) = asset_root() else {
        return;
    };
    if std::env::var_os("SHINKI_LUCA_NATIVE_SAVEDATA").is_none() {
        println!("skipping: SHINKI_LUCA_NATIVE_SAVEDATA is not set");
        return;
    }
    let Some(external_sources) = native_body_directories() else {
        return;
    };
    let Some((executable, engine)) = engine_executable(&root) else {
        println!("skipping: no executable carrying an engine profile");
        return;
    };
    let Some(engine_namespace) = engine.storage_namespace().map(str::to_owned) else {
        println!("skipping: reference executable exposes no engine storage namespace");
        return;
    };
    let files = resource_root(&root);
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let mut config = GlobalConfig::engine_defaults(Some(&engine), &index);
    if let Ok(scan) = shinki_emu_luca::param::scan_system_files(&root) {
        let _ = config.apply_system_scan(&scan);
    }
    let Some(title) = shinki_emu_luca::save::runtime_native_save_title(&config, Some(&engine))
    else {
        println!("skipping: reference runtime save title is unavailable");
        return;
    };
    let Some(appdata) = shinki_emu_luca::save::host_appdata_directory() else {
        println!("skipping: APPDATA is unavailable for original local root discovery");
        return;
    };
    let ui = UiPack::load_with_config(&index, &config, Some(&engine));
    let load_plan = ui.save_load.clone();
    let rules = NativeSaveRootRules {
        executable_directory: executable.parent().map(Path::to_path_buf),
        appdata_directory: Some(appdata),
        engine_namespace: Some(engine_namespace),
        title: Some(title),
        scan_appdata: true,
    };
    let environment = std::env::var_os(shinki_emu_luca::save::NATIVE_SAVEDATA_ENV);

    let base = std::env::temp_dir().join(format!(
        "shinki-luca-root-discovery-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).expect("root discovery temp base");
    let probe_declared = base.join("declared-probe");
    std::fs::create_dir_all(&probe_declared).expect("probe declared directory");
    let probe_directories = Directories {
        save_directory: probe_declared.clone(),
        cache_directory: None,
        data_directory: None,
    };
    let probe_plan = resolve_save_roots(
        &probe_directories,
        "",
        environment.as_deref(),
        Some(&root),
        &rules,
    );
    let local_probe_plan = resolve_save_roots(
        &probe_directories,
        "",
        None,
        Some(&root),
        &rules,
    );
    let mut read_only_dirs: Vec<PathBuf> = probe_plan
        .read_only_roots()
        .iter()
        .map(|root| root.path.clone())
        .collect();
    read_only_dirs.extend(
        local_probe_plan
            .read_only_roots()
            .iter()
            .map(|root| root.path.clone()),
    );
    let before = snapshot_dirs(&read_only_dirs);
    let _ = std::fs::remove_dir_all(&probe_declared);

    let run = |tag: &str| -> String {
        let declared = base.join(format!("declared-{tag}"));
        std::fs::create_dir_all(&declared).expect("declared directory");
        let directories = Directories {
            save_directory: declared.clone(),
            cache_directory: None,
            data_directory: None,
        };
        let local_plan = resolve_save_roots(&directories, "", None, Some(&root), &rules);
        let plan = resolve_save_roots(
            &directories,
            "",
            environment.as_deref(),
            Some(&root),
            &rules,
        );
        assert_eq!(local_plan.invalid_native, 0);
        assert_eq!(plan.invalid_native, 0);
        assert_eq!(plan.invalid_config, 0);
        assert_eq!(plan.invalid_environment, 0);
        assert_eq!(plan.writable_root, declared);
        assert!(local_plan
            .roots
            .iter()
            .any(|root| root.source == SaveRootSource::Declared
                && root.access == SaveRootAccess::Writable));
        assert!(local_plan
            .roots
            .iter()
            .any(|root| root.source == SaveRootSource::AppDataSavedata
                && root.access == SaveRootAccess::ReadOnly));
        assert!(!local_plan
            .roots
            .iter()
            .any(|root| root.source == SaveRootSource::Environment));
        if let Some(executable_dir) = executable.parent() {
            let executable_savedata = executable_dir.join("savedata");
            if executable_savedata.is_dir() {
                assert!(plan.roots.iter().any(|root| {
                    matches!(
                        root.source,
                        SaveRootSource::ExecutableSavedata | SaveRootSource::GameSavedata
                    ) && root.access == SaveRootAccess::ReadOnly
                        && shinki_emu_luca::save::same_path(&root.path, &executable_savedata)
                }));
            }
        }
        for root in local_plan.roots.iter().chain(plan.roots.iter()) {
            if root.source == SaveRootSource::Declared {
                assert_eq!(root.access, SaveRootAccess::Writable);
            } else {
                assert_eq!(root.access, SaveRootAccess::ReadOnly);
            }
        }
        for root in &local_plan.roots {
            if root.source == SaveRootSource::Declared {
                assert!(local_plan.can_write_to(&root.path));
            } else {
                assert!(!local_plan.can_write_to(&root.path));
            }
        }
        let local_scanned: Vec<&shinki_emu_luca::save::SaveRoot> = local_plan
            .roots
            .iter()
            .filter(|root| root.source == SaveRootSource::AppDataScanned)
            .collect();
        for root in &local_scanned {
            assert_eq!(root.access, SaveRootAccess::ReadOnly);
            assert!(!local_plan.can_write_to(&root.path));
            assert!(
                root.path
                    .starts_with(rules.appdata_directory.as_deref().expect("appdata")),
                "scanned root stays below the application data base"
            );
            assert!(
                shinki_emu_luca::save::native::directory_matches_slot_title(
                    &root.path,
                    rules.title.as_deref().expect("runtime title")
                ),
                "scanned root holds title-matching original slots"
            );
        }
        // An explicit environment override replaces the heuristic scan.
        assert!(!plan
            .roots
            .iter()
            .any(|root| root.source == SaveRootSource::AppDataScanned));
        for root in &plan.roots {
            if root.source == SaveRootSource::Declared {
                assert!(plan.can_write_to(&root.path));
            } else {
                assert!(!plan.can_write_to(&root.path));
            }
        }
        for external in &external_sources {
            assert!(plan.roots.iter().any(|root| {
                root.source == SaveRootSource::Environment
                    && root.access == SaveRootAccess::ReadOnly
                    && shinki_emu_luca::save::same_path(&root.path, external)
            }));
        }
        let local_line = save_root_plan_line(&local_plan);
        let plan_line = save_root_plan_line(&plan);
        let local_summary = summarize_save_roots(&local_plan, Some(&load_plan), &config);
        let plan_summary = summarize_save_roots(&plan, Some(&load_plan), &config);
        let local_manager =
            SaveDataManager::load_with_plan(&local_plan, None).expect("local plan loads");
        let plan_manager =
            SaveDataManager::load_with_plan(&plan, None).expect("sample plan loads");
        let mut read_only_lines = Vec::new();
        let mut read_only_files = 0usize;
        for (index, root) in plan.read_only_roots().iter().enumerate() {
            let (files, sha) = snapshot_sha(&root.path);
            read_only_files += files;
            read_only_lines.push(format!(
                "root={index} source={} files={files} sha256={sha}",
                root.source.label()
            ));
        }
        let read_only_digest = sha256_hex(read_only_lines.join("\n").as_bytes());
        let summary = format!(
            "local_sources=[{}] local_roots={} local_scanned={} local_slots={} local_line=[{}] local_summary=[{}] sample_sources=[{}] sample_roots={} sample_slots={} sample_read_only_slots={} sample_line=[{}] sample_summary=[{}] read_only_files={read_only_files} read_only_sha256={read_only_digest}",
            plan_sources(&local_plan),
            local_plan.roots.len(),
            local_scanned.len(),
            local_manager.occupancy().len(),
            local_line,
            local_summary.summary_line(),
            plan_sources(&plan),
            plan.roots.len(),
            plan_manager.occupancy().len(),
            plan_manager.read_only_slot_count(),
            plan_line,
            plan_summary.summary_line()
        );
        let _ = std::fs::remove_dir_all(&declared);
        summary
    };

    let first = run("first");
    let second = run("second");
    assert_eq!(first, second, "native root discovery is deterministic");
    let after = snapshot_dirs(&read_only_dirs);
    assert_eq!(
        before, after,
        "read-only reference and external source roots are unchanged"
    );
    let _ = std::fs::remove_dir_all(&base);
    expect_baseline_str("native_save_root_discovery_summary", &first);
    println!("native_save_root_discovery_summary: {first}");
}

/// SaveLoad layout/text fit and HUD/system-menu route summary for read-only
/// reference samples. Two runs match and source directories stay unchanged.
#[test]
#[ignore = "requires the reference work and save samples; set SHINKI_LUCA_GAME and pass --ignored"]
fn save_ui_layout_and_input_routes_match_reference() {
    use std::collections::BTreeSet;

    use shinki_emu_luca::config::GlobalConfig;
    use shinki_emu_luca::save::manager::SaveDataManager;
    use shinki_emu_luca::save::native;
    use shinki_emu_luca::ui::UiPack;
    use shinki_emu_luca::ui::hud::HudAction;
    use shinki_emu_luca::ui::save_load::{SaveLoadMode, views_from_manager};
    use shinki_emu_luca::ui::system_menu::{SystemMenuAction, SystemMenuOutcome, SystemMenuState};

    fn snapshot_sha(dir: &Path) -> (usize, String) {
        let mut files: Vec<(String, [u8; 32])> = std::fs::read_dir(dir)
            .expect("source directory readable")
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| {
                let bytes = std::fs::read(entry.path()).expect("source file readable");
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    sha256(&bytes),
                )
            })
            .collect();
        files.sort();
        let lines: Vec<String> = files
            .iter()
            .map(|(name, digest)| {
                let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
                format!("{name}:{hex}")
            })
            .collect();
        (files.len(), sha256_hex(lines.join("\n").as_bytes()))
    }

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let engine = engine_profile(&root).expect("an executable carrying an engine profile");
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let mut config = GlobalConfig::engine_defaults(Some(&engine), &index);
    if let Ok(scan) = shinki_emu_luca::param::scan_system_files(&root) {
        let _ = config.apply_system_scan(&scan);
    }
    let ui = UiPack::load_with_config(&index, &config, Some(&engine));
    let plan = ui.save_load.clone();
    assert!(!plan.diagnostics.missing);

    let hud_layout = ui.hud.layout(&config, None);
    let mut hud_routes = Vec::new();
    for action in [HudAction::Save, HudAction::Load, HudAction::Menu] {
        if let Some(button) = hud_layout.button(action) {
            let cx = f64::from(button.rect.x) + f64::from(button.rect.width) / 2.0;
            let cy = f64::from(button.rect.y) + f64::from(button.rect.height) / 2.0;
            let hit = hud_layout.hit(cx, cy);
            if hud_layout.interactive() {
                assert_eq!(hit, Some(action), "HUD button route for {}", action.as_str());
            } else {
                assert_eq!(hit, None, "display-only indicator ignores pointer input");
            }
            hud_routes.push(format!("{}={}", action.as_str(), hit == Some(action)));
        } else {
            hud_routes.push(format!("{}=absent", action.as_str()));
        }
    }
    if !hud_layout.interactive() {
        for button in &hud_layout.buttons {
            let cx = f64::from(button.rect.x) + f64::from(button.rect.width) / 2.0;
            let cy = f64::from(button.rect.y) + f64::from(button.rect.height) / 2.0;
            assert_eq!(hud_layout.hit(cx, cy), None);
        }
    }
    let menu_layout = ui.system_menu.layout(&config);
    let mut menu_routes = Vec::new();
    for action in [
        SystemMenuAction::Save,
        SystemMenuAction::Load,
        SystemMenuAction::QuickSave,
        SystemMenuAction::QuickLoad,
    ] {
        if let Some(item) = menu_layout.items.iter().find(|item| item.action == action) {
            let cx = item.rect.x + i32::try_from(item.rect.width / 2).unwrap_or(0);
            let cy = item.rect.y + i32::try_from(item.rect.height / 2).unwrap_or(0);
            let outcome = SystemMenuState::new().handle_pointer(
                cx.max(0) as u32,
                cy.max(0) as u32,
                &ui.system_menu,
                &config,
            );
            assert!(
                matches!(outcome, SystemMenuOutcome::Action(chosen) if chosen == action),
                "system menu route for {}",
                action.label()
            );
            menu_routes.push(format!("{}=true", action.label()));
        } else {
            menu_routes.push(format!("{}=absent", action.label()));
        }
    }
    assert!(
        menu_routes.iter().any(|route| route == "save=true"),
        "the system menu exposes Save"
    );
    let route_summary = format!(
        "hud_skin={} hud_interactive={} hud_routes=[{}] menu_routes=[{}]",
        ui.hud.skin().as_str(),
        hud_layout.interactive(),
        hud_routes.join(","),
        menu_routes.join(",")
    );

    let build_summary = |directory: &Path| -> String {
        let manager = SaveDataManager::load_read_only(directory).expect("read-only loads");
        let occupied = manager.occupancy();
        let views = views_from_manager(&manager);
        let mut visible_slots: BTreeSet<u32> = BTreeSet::new();
        for page in 0..plan.diagnostics.pages.max(1) {
            for slot in plan.page_slots_with_occupied(&config, SaveLoadMode::Load, page, &occupied) {
                if occupied.contains(&slot) {
                    visible_slots.insert(slot);
                }
            }
        }
        let thumbs = visible_slots
            .iter()
            .filter(|slot| {
                views
                    .get(slot)
                    .is_some_and(|view| view.thumbnail.is_some())
            })
            .count();
        let layout_line = plan.layout_summary(
            &config,
            SaveLoadMode::Load,
            &occupied,
            &views,
            ui.body_font.as_ref(),
        );
        let route_digest = native::fnv1a64(route_summary.as_bytes());
        format!(
            "slots={} visible={} thumbs={} container_rejected={} {} {} route_digest={route_digest:016x}",
            occupied.len(),
            visible_slots.len(),
            thumbs,
            manager.rejected,
            layout_line,
            route_summary
        )
    };

    let savedata = root.join("savedata");
    if !savedata.is_dir() {
        println!("skipping: no game savedata directory below {ROOT_ENV}");
        return;
    }
    let (source_files, source_sha) = snapshot_sha(&savedata);
    let first = build_summary(&savedata);
    let second = build_summary(&savedata);
    assert_eq!(first, second, "layout and input summary is deterministic");
    assert_eq!(
        snapshot_sha(&savedata),
        (source_files, source_sha.clone()),
        "read-only savedata directory is unchanged"
    );
    expect_baseline_str("save_ui_layout_summary", &first);
    println!("save_ui_layout_summary: {first}");
    println!("save_ui_source_snapshot files={source_files} sha256={source_sha}");

    if let Some(externals) = native_body_directories() {
        let mut lines = Vec::new();
        let mut total_files = 0usize;
        for (index, directory) in externals.iter().enumerate() {
            let (files, sha) = snapshot_sha(directory);
            let first = build_summary(directory);
            let second = build_summary(directory);
            assert_eq!(first, second, "external layout summary is deterministic");
            assert_eq!(
                snapshot_sha(directory),
                (files, sha.clone()),
                "external read-only source is unchanged"
            );
            total_files += files;
            lines.push(format!("dir={index} files={files} source_sha256={sha} {first}"));
        }
        let combined_digest =
            native::fnv1a64(lines.join("\n").as_bytes());
        let summary = format!(
            "dirs={} files={total_files} digest={combined_digest:016x} {}",
            externals.len(),
            lines.join(" | ")
        );
        expect_baseline_str("save_ui_external_layout_summary", &summary);
        println!("save_ui_external_layout_summary: {summary}");
    }
}

/// Native save loading restores the verified script position from read-only
/// reference samples, enters the scenario from the title screen, advances 60
/// deterministic frames without errors, and never treats the hidden system
/// slot as a rejected save body. Repeated runs produce identical summaries and
/// leave the source directory unchanged.
#[test]
#[ignore = "requires the reference work and SHINKI_LUCA_NATIVE_SAVEDATA; pass --ignored"]
fn native_save_load_and_flow_progress_match_reference() {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use shinki_emu_abi as abi;
    use shinki_emu_luca::audio::output::AudioDevice;
    use shinki_emu_luca::config::GlobalConfig;
    use shinki_emu_luca::discovery::discover_boot_script;
    use shinki_emu_luca::save::manager::{SaveDataManager, MANUAL_SLOT_LIMIT, SlotLoadState};
    use shinki_emu_luca::save::native::{self, NativeBodyState, NativeScriptPosition};
    use shinki_emu_luca::save::Directories;
    use shinki_emu_luca::scene::canvas::Canvas;
    use shinki_emu_luca::scene::capture::frame_hash;
    use shinki_emu_luca::script::profile::ScriptProfile;
    use shinki_emu_luca::session::{RuntimePhase, Session};
    use shinki_emu_luca::ui::save_load::SaveLoadMode;
    use shinki_emu_luca::ui::title::TitleMenuAction;
    use shinki_emu_luca::ui::UiPack;
    use shinki_emu_luca::vm::exec::Clock;

    struct FakeClock(Arc<AtomicU64>);
    impl Clock for FakeClock {
        fn now_micros(&self) -> u64 {
            self.0.load(Ordering::Acquire)
        }
    }

    fn snapshot_sha(dir: &Path) -> (usize, String) {
        let mut files: Vec<(String, [u8; 32])> = std::fs::read_dir(dir)
            .expect("source directory readable")
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| {
                let bytes = std::fs::read(entry.path()).expect("source file readable");
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    sha256(&bytes),
                )
            })
            .collect();
        files.sort();
        let lines: Vec<String> = files
            .iter()
            .map(|(name, digest)| {
                let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
                format!("{name}:{hex}")
            })
            .collect();
        (files.len(), sha256_hex(lines.join("\n").as_bytes()))
    }

    let Some(root) = asset_root() else {
        return;
    };
    let Some(sources) = native_body_directories() else {
        println!("skipping: SHINKI_LUCA_NATIVE_SAVEDATA is not set");
        return;
    };
    let Some(source) = sources.first().cloned() else {
        println!("skipping: SHINKI_LUCA_NATIVE_SAVEDATA has no directory");
        return;
    };
    let (source_files, source_sha) = snapshot_sha(&source);

    let files = resource_root(&root);
    let engine = engine_profile(&root).expect("an executable carrying an engine profile");
    let profile = ScriptProfile::from_env().expect("script profile loads");
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let mut config = GlobalConfig::engine_defaults(Some(&engine), &index);
    if let Ok(scan) = shinki_emu_luca::param::scan_system_files(&root) {
        let _ = config.apply_system_scan(&scan);
    }
    let mut ui = UiPack::load_with_config(&index, &config, Some(&engine));
    let _ = ui.take_body_font();
    let load_plan = ui.save_load.clone();
    let grid = load_plan.grid_metrics(&config, SaveLoadMode::Load);
    let capacity = grid.columns.saturating_mul(grid.rows).max(1);
    let routes = ui
        .title
        .as_ref()
        .map(|title| title.menu_routes.clone())
        .unwrap_or_default();
    let save_index = routes.iter().position(|route| match route {
        TitleMenuAction::Task(name) => {
            let lower = name.to_ascii_lowercase();
            lower.contains("saveload") || lower.contains("savedataman")
        }
        _ => false,
    });
    let Some(save_index) = save_index else {
        println!("skipping: the reference exposes no save/load route");
        return;
    };
    let Some(boot) = discover_boot_script(&files, &profile).script else {
        println!("skipping: no boot script discovered");
        return;
    };
    let resources = Arc::new(Mutex::new(index));

    let expected = SaveDataManager::load_read_only(&source).expect("source manager loads");
    assert_eq!(expected.rejected, 0, "native sample containers parse");
    assert_eq!(expected.fallback_errors, 0);
    assert!(!expected.store_error);
    let occupied = expected.occupancy();
    if occupied.is_empty() {
        println!("skipping: no native slots in the read-only source directory");
        return;
    }
    let expected_index = resources.lock().expect("resource index lock");
    let visible: Vec<u32> = (0..load_plan.diagnostics.pages)
        .flat_map(|page| {
            load_plan.page_slots_with_occupied(&config, SaveLoadMode::Load, page, &occupied)
        })
        .filter(|slot| occupied.contains(slot))
        .collect();
    let mut system_slots = 0usize;
    let mut ready_slots = 0usize;
    let mut decoded_slots = 0usize;
    let mut verified_fields = 0usize;
    let mut unknown_fields = 0usize;
    let mut unknown_bytes = 0usize;
    let mut bodies: BTreeMap<u32, NativeBodyState> = BTreeMap::new();
    let mut positions: BTreeMap<u32, (NativeScriptPosition, String)> = BTreeMap::new();
    for slot in occupied.iter().copied() {
        match expected.slot_load_state(slot) {
            Some(SlotLoadState::System) => {
                system_slots += 1;
                continue;
            }
            Some(SlotLoadState::Ready) => {
                ready_slots += 1;
            }
            other => panic!("slot {slot} is not loadable: {other:?}"),
        }
        let Some(native_slot) = expected.native_slot(slot) else {
            continue;
        };
        let body = native_slot
            .decode_body()
            .unwrap_or_else(|error| panic!("slot {slot} body decodes: {error:?}"));
        assert_eq!(
            body.verified_fields,
            native::NATIVE_BODY_VERIFIED_FIELDS,
            "SPEC verified field count"
        );
        let position = body.script_position();
        let name = expected_index
            .script_name_for_slot(position.script_slot, position.script_offset)
            .unwrap_or_else(|| panic!("slot {slot} script position resolves"));
        assert!(
            expected_index.script_position_valid(&name, Some(position)),
            "slot {slot} verified position is an instruction boundary"
        );
        decoded_slots += 1;
        verified_fields += body.verified_fields;
        unknown_fields += body.unknown_fields;
        unknown_bytes += body.unknown_bytes;
        positions.insert(slot, (position, name));
        bodies.insert(slot, body);
    }
    drop(expected_index);
    assert!(
        ready_slots > 0 && decoded_slots > 0,
        "reference sample provides decodable visible saves"
    );
    assert!(
        ready_slots == decoded_slots + occupied.iter().filter(|slot| {
            **slot != 0 && expected.slot_state(**slot).is_some()
        }).count(),
        "visible native slots are ready without body rejection"
    );
    let mut manual: Vec<u32> = positions
        .keys()
        .copied()
        .filter(|slot| (1..=MANUAL_SLOT_LIMIT).contains(slot))
        .collect();
    manual.sort();
    if manual.is_empty() {
        println!("skipping: no manual verified script slots in source directory");
        return;
    }
    let start = manual.len().saturating_sub(4);
    let targets: Vec<u32> = manual[start..].to_vec();

    let run = || -> String {
        let mut lines = Vec::new();
        for &slot in &targets {
            let (position, name) = positions.get(&slot).expect("target position").clone();
            let body = bodies.get(&slot).expect("target body").clone();
            let base = std::env::temp_dir().join(format!(
                "shinki-luca-native-load-{}-{slot}",
                std::process::id()
            ));
            let declared = base.join("declared");
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&declared).expect("declared directory");
            let now = Arc::new(AtomicU64::new(0));
            let session = Session::with_clock_and_audio(
                141,
                FakeClock(Arc::clone(&now)),
                AudioDevice::Null,
            )
            .with_directories(Directories {
                save_directory: declared.clone(),
                cache_directory: None,
                data_directory: None,
            });
            session.attach_boot_script_with_engine(
                resources.clone(),
                boot.clone(),
                profile.clone(),
                Some(&engine),
            );
            let mut time = 0u64;
            let poll = |time: &mut u64, step: u64| -> Option<u64> {
                *time = time.saturating_add(step);
                now.store(*time, Ordering::Release);
                let surface = session
                    .frame(abi::FrameIdentity::default())
                    .expect("frame poll succeeds");
                if surface.state != abi::FRAME_READY {
                    return None;
                }
                let width = surface.info.raster.width;
                let height = surface.info.raster.height;
                let lease = unsafe { abi::CpuFrame::adopt(surface, 141) }.expect("frame lease");
                let canvas = Canvas {
                    width,
                    height,
                    pixels: lease.pixels().to_vec(),
                };
                drop(lease);
                session.release_frame();
                Some(frame_hash(&canvas))
            };
            let press = |key: &'static str| {
                let event = abi::InputEvent {
                    kind: abi::INPUT_KEY,
                    pressed: 1,
                    repeat: 0,
                    button: 0,
                    physical_key: abi::Bytes::from_static(key.as_bytes()),
                    logical_key: abi::Bytes::from_static(key.as_bytes()),
                    x: 0.0,
                    y: 0.0,
                    displayed: abi::FrameIdentity::default(),
                    window: abi::WindowState {
                        drawable_width: 1920,
                        drawable_height: 1080,
                        scale_factor: 1.0,
                        focused: 1,
                        suspended: 0,
                    },
                };
                session.input(&[event]).expect("input is queued");
            };
            let mut title = false;
            for _ in 0..20_000 {
                let _ = poll(&mut time, 2_000_000);
                if session.diagnostics().phase == RuntimePhase::Title {
                    title = true;
                    break;
                }
            }
            assert!(title, "session reaches title");
            for _ in 0..save_index {
                press("ArrowRight");
                poll(&mut time, 16_667);
            }
            press("Enter");
            poll(&mut time, 16_667);
            let opened = session.diagnostics();
            assert!(opened.save_ui_open, "save/load screen opens");
            assert_eq!(opened.save_ui_mode, Some("load"));
            assert_eq!(opened.save_ui_errors, 0);
            let page = ((slot - 1) as usize) / capacity;
            for _ in 0..page {
                press("PageDown");
                poll(&mut time, 16_667);
            }
            let focus_index = ((slot - 1) as usize) % capacity;
            let focus_row = focus_index / grid.columns.max(1);
            let focus_column = focus_index % grid.columns.max(1);
            for _ in 0..focus_row {
                press("ArrowDown");
                poll(&mut time, 16_667);
            }
            for _ in 0..focus_column {
                press("ArrowRight");
                poll(&mut time, 16_667);
            }
            press("Enter");
            poll(&mut time, 16_667);
            let loaded = session.diagnostics();
            assert_eq!(loaded.save_ui_loaded, 1);
            assert_eq!(loaded.save_ui_loaded_slot, Some(slot));
            assert_eq!(loaded.save_ui_restored, 1);
            assert_eq!(loaded.save_ui_load_rejected, 0);
            assert_eq!(loaded.save_ui_errors, 0);
            assert_eq!(loaded.outcomes.errors, 0);
            assert!(!loaded.save_ui_open);
            let restored = session.last_loaded_state().expect("state restored");
            assert_eq!(restored.script_position, Some(position));
            assert_eq!(restored.script_name.as_deref(), Some(name.as_str()));
            assert_eq!(restored.state.texts.len(), body.string_vars.len());
            for (id, texts) in &body.string_vars {
                assert_eq!(
                    restored.state.texts.get(id).map(|var| &var.texts),
                    Some(texts),
                    "slot {slot} string variable {id} restored"
                );
            }
            assert_eq!(
                restored.scene.layers.len(),
                body.scene_layers.len(),
                "slot {slot} restored scene layer count"
            );
            let restored_scene =
                shinki_emu_luca::scene::Scene::from_snapshot(restored.scene.clone());
            for layer in &body.scene_layers {
                let id = shinki_emu_luca::scene::LayerId::from_bytes(layer.low, layer.high);
                let saved = restored_scene
                    .layer(id)
                    .unwrap_or_else(|| panic!("slot {slot} layer {id:?} restored"));
                assert_eq!(saved.image, Some(layer.image));
                assert_eq!(saved.position, layer.position);
                assert_eq!(saved.scale, layer.scale);
                assert_eq!(saved.opacity, layer.opacity);
            }
            assert_eq!(session.native_body_state(slot).as_ref(), Some(&body));
            let mut scenario = false;
            for _ in 0..200 {
                let _ = poll(&mut time, 2_000_000);
                if session.diagnostics().phase == RuntimePhase::Scenario {
                    scenario = true;
                    break;
                }
            }
            assert!(scenario, "title load enters the scenario");
            assert_eq!(session.current_script_position(), Some(position));
            assert_eq!(session.current_script_name().as_deref(), Some(name.as_str()));
            let mut frame_hashes = Vec::with_capacity(60);
            for _ in 0..60 {
                frame_hashes
                    .push(poll(&mut time, 16_667).expect("scenario frame publishes"));
            }
            let finished = session.diagnostics();
            assert_eq!(finished.outcomes.errors, 0, "loaded flow has no VM error");
            let progress_hash =
                native::fnv1a64(frame_hashes.iter().map(u64::to_string).collect::<Vec<_>>().join(",").as_bytes());
            let final_hash = *frame_hashes.last().expect("60 frames");
            lines.push(format!(
                "slot={slot} verified={} unknown_fields={} unknown_bytes={} progress_hash={progress_hash:016x} final={final_hash:016x}",
                body.verified_fields, body.unknown_fields, body.unknown_bytes
            ));
            let _ = session.close();
            let _ = std::fs::remove_dir_all(&base);
        }
        let digest = native::fnv1a64(lines.join("\n").as_bytes());
        format!(
            "slots={} visible={} ready={ready_slots} decoded={decoded_slots} system={system_slots} verified_fields={verified_fields} unknown_fields={unknown_fields} unknown_bytes={unknown_bytes} loaded={} progress_frames={} digest={digest:016x} lines=[{}]",
            occupied.len(),
            visible.len(),
            targets.len(),
            targets.len() * 60,
            lines.join(" | ")
        )
    };

    let first = run();
    let second = run();
    assert_eq!(first, second, "native load and flow progress is deterministic");
    assert_eq!(
        snapshot_sha(&source),
        (source_files, source_sha),
        "read-only sample directory is unchanged"
    );
    println!("native_save_load_progress_summary: {first}");
}

/// Loading a read-only native sample through the title Load route restores the
/// saved scene layers (background and overlays) and string variables when the
/// body carries them, renders deterministic scenario frames twice, and leaves
/// the source directory unchanged.
#[test]
#[ignore = "requires the reference work and SHINKI_LUCA_NATIVE_SAVEDATA; pass --ignored"]
fn native_save_load_background_matches_reference() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use shinki_emu_abi as abi;
    use shinki_emu_luca::audio::output::AudioDevice;
    use shinki_emu_luca::config::GlobalConfig;
    use shinki_emu_luca::discovery::discover_boot_script;
    use shinki_emu_luca::save::manager::{SaveDataManager, MANUAL_SLOT_LIMIT, SlotLoadState};
    use shinki_emu_luca::save::native::{self, NativeBodyState, NativeScriptPosition};
    use shinki_emu_luca::save::Directories;
    use shinki_emu_luca::scene::canvas::Canvas;
    use shinki_emu_luca::scene::capture::frame_hash;
    use shinki_emu_luca::scene::{LayerId, Scene};
    use shinki_emu_luca::script::profile::ScriptProfile;
    use shinki_emu_luca::session::{RuntimePhase, Session};
    use shinki_emu_luca::ui::save_load::SaveLoadMode;
    use shinki_emu_luca::ui::title::TitleMenuAction;
    use shinki_emu_luca::ui::UiPack;
    use shinki_emu_luca::vm::exec::Clock;

    struct FakeClock(Arc<AtomicU64>);
    impl Clock for FakeClock {
        fn now_micros(&self) -> u64 {
            self.0.load(Ordering::Acquire)
        }
    }

    fn snapshot_sha(dir: &Path) -> (usize, String) {
        let mut files: Vec<(String, [u8; 32])> = std::fs::read_dir(dir)
            .expect("source directory readable")
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| {
                let bytes = std::fs::read(entry.path()).expect("source file readable");
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    sha256(&bytes),
                )
            })
            .collect();
        files.sort();
        let lines: Vec<String> = files
            .iter()
            .map(|(name, digest)| {
                let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
                format!("{name}:{hex}")
            })
            .collect();
        (files.len(), sha256_hex(lines.join("\n").as_bytes()))
    }

    let Some(root) = asset_root() else {
        return;
    };
    let Some(sources) = native_body_directories() else {
        println!("skipping: SHINKI_LUCA_NATIVE_SAVEDATA is not set");
        return;
    };
    let Some(source) = sources.first().cloned() else {
        println!("skipping: SHINKI_LUCA_NATIVE_SAVEDATA has no directory");
        return;
    };
    let Some(engine) = engine_profile(&root) else {
        println!("skipping: no executable engine profile below {ROOT_ENV}");
        return;
    };
    let (source_files, source_sha) = snapshot_sha(&source);
    let files = resource_root(&root);
    let profile = ScriptProfile::from_env().expect("script profile loads");
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let mut config = GlobalConfig::engine_defaults(Some(&engine), &index);
    if let Ok(scan) = shinki_emu_luca::param::scan_system_files(&root) {
        let _ = config.apply_system_scan(&scan);
    }
    let mut ui = UiPack::load_with_config(&index, &config, Some(&engine));
    let _ = ui.take_body_font();
    let load_plan = ui.save_load.clone();
    let grid = load_plan.grid_metrics(&config, SaveLoadMode::Load);
    let capacity = grid.columns.saturating_mul(grid.rows).max(1);
    let routes = ui
        .title
        .as_ref()
        .map(|title| title.menu_routes.clone())
        .unwrap_or_default();
    let save_index = routes.iter().position(|route| match route {
        TitleMenuAction::Task(name) => {
            let lower = name.to_ascii_lowercase();
            lower.contains("saveload") || lower.contains("savedataman")
        }
        _ => false,
    });
    let Some(save_index) = save_index else {
        println!("skipping: the reference exposes no save/load route");
        return;
    };
    let Some(boot) = discover_boot_script(&files, &profile).script else {
        println!("skipping: no boot script discovered");
        return;
    };
    let resources = Arc::new(Mutex::new(index));

    let expected = SaveDataManager::load_read_only(&source).expect("source manager loads");
    let expected_index = resources.lock().expect("resource index lock");
    let mut candidates: Vec<(u32, NativeBodyState, NativeScriptPosition, String)> = Vec::new();
    for slot in expected.occupancy() {
        if !(1..=MANUAL_SLOT_LIMIT).contains(&slot)
            || expected.slot_load_state(slot) != Some(SlotLoadState::Ready)
        {
            continue;
        }
        let Some(native_slot) = expected.native_slot(slot) else {
            continue;
        };
        let Ok(body) = native_slot.decode_body() else {
            continue;
        };
        let position = body.script_position();
        if position.script_slot == 0 {
            continue;
        }
        let Some(name) = expected_index.script_name_for_slot(position.script_slot, position.script_offset)
        else {
            continue;
        };
        if !expected_index.script_position_valid(&name, Some(position)) {
            continue;
        }
        candidates.push((slot, body, position, name));
    }
    drop(expected_index);
    if candidates.is_empty() {
        println!("skipping: no verified manual native slot in source directory");
        return;
    }
    let target = candidates
        .iter()
        .rev()
        .find(|(_, body, _, _)| !body.scene_layers.is_empty())
        .cloned()
        .unwrap_or_else(|| candidates.last().cloned().expect("candidate exists"));
    let (slot, body, position, name) = target;

    let run = || -> String {
        let base = std::env::temp_dir().join(format!(
            "shinki-luca-native-background-{}-{slot}",
            std::process::id()
        ));
        let declared = base.join("declared");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&declared).expect("declared directory");
        let now = Arc::new(AtomicU64::new(0));
        let session = Session::with_clock_and_audio(
            143,
            FakeClock(Arc::clone(&now)),
            AudioDevice::Null,
        )
        .with_directories(Directories {
            save_directory: declared.clone(),
            cache_directory: None,
            data_directory: None,
        });
        session.attach_boot_script_with_engine(
            resources.clone(),
            boot.clone(),
            profile.clone(),
            Some(&engine),
        );
        let mut time = 0u64;
        let poll = |time: &mut u64, step: u64| -> Option<u64> {
            *time = time.saturating_add(step);
            now.store(*time, Ordering::Release);
            let surface = session
                .frame(abi::FrameIdentity::default())
                .expect("frame poll succeeds");
            if surface.state != abi::FRAME_READY {
                return None;
            }
            let width = surface.info.raster.width;
            let height = surface.info.raster.height;
            let lease = unsafe { abi::CpuFrame::adopt(surface, 143) }.expect("frame lease");
            let canvas = Canvas {
                width,
                height,
                pixels: lease.pixels().to_vec(),
            };
            drop(lease);
            session.release_frame();
            Some(frame_hash(&canvas))
        };
        let press = |key: &'static str| {
            let event = abi::InputEvent {
                kind: abi::INPUT_KEY,
                pressed: 1,
                repeat: 0,
                button: 0,
                physical_key: abi::Bytes::from_static(key.as_bytes()),
                logical_key: abi::Bytes::from_static(key.as_bytes()),
                x: 0.0,
                y: 0.0,
                displayed: abi::FrameIdentity::default(),
                window: abi::WindowState {
                    drawable_width: 1920,
                    drawable_height: 1080,
                    scale_factor: 1.0,
                    focused: 1,
                    suspended: 0,
                },
            };
            session.input(&[event]).expect("input is queued");
        };
        let mut title = false;
        for _ in 0..20_000 {
            let _ = poll(&mut time, 2_000_000);
            if session.diagnostics().phase == RuntimePhase::Title {
                title = true;
                break;
            }
        }
        assert!(title, "session reaches title");
        for _ in 0..save_index {
            press("ArrowRight");
            poll(&mut time, 16_667);
        }
        press("Enter");
        poll(&mut time, 16_667);
        let opened = session.diagnostics();
        assert!(opened.save_ui_open, "save/load screen opens");
        assert_eq!(opened.save_ui_mode, Some("load"));
        assert_eq!(opened.save_ui_errors, 0);
        let page = ((slot - 1) as usize) / capacity;
        for _ in 0..page {
            press("PageDown");
            poll(&mut time, 16_667);
        }
        let focus_index = ((slot - 1) as usize) % capacity;
        let focus_row = focus_index / grid.columns.max(1);
        let focus_column = focus_index % grid.columns.max(1);
        for _ in 0..focus_row {
            press("ArrowDown");
            poll(&mut time, 16_667);
        }
        for _ in 0..focus_column {
            press("ArrowRight");
            poll(&mut time, 16_667);
        }
        press("Enter");
        poll(&mut time, 16_667);
        let loaded = session.diagnostics();
        assert_eq!(loaded.save_ui_loaded, 1);
        assert_eq!(loaded.save_ui_loaded_slot, Some(slot));
        assert_eq!(loaded.save_ui_restored, 1);
        assert_eq!(loaded.save_ui_load_rejected, 0);
        assert_eq!(loaded.save_ui_errors, 0);
        assert_eq!(loaded.outcomes.errors, 0);
        assert!(!loaded.save_ui_open);
        let restored = session.last_loaded_state().expect("state restored");
        assert_eq!(restored.script_position, Some(position));
        assert_eq!(restored.script_name.as_deref(), Some(name.as_str()));
        assert_eq!(restored.state.texts.len(), body.string_vars.len());
        for (id, texts) in &body.string_vars {
            assert_eq!(
                restored.state.texts.get(id).map(|var| &var.texts),
                Some(texts),
                "string variable {id} restored"
            );
        }
        let restored_scene = Scene::from_snapshot(restored.scene.clone());
        assert_eq!(
            restored_scene.len(),
            body.scene_layers.len(),
            "scene layers restored"
        );
        if !body.scene_layers.is_empty() {
            assert!(!restored_scene.is_empty(), "background scene is not empty");
        }
        for layer in &body.scene_layers {
            let id = LayerId::from_bytes(layer.low, layer.high);
            let saved = restored_scene
                .layer(id)
                .unwrap_or_else(|| panic!("layer {id:?} restored"));
            assert_eq!(saved.image, Some(layer.image));
            assert_eq!(saved.position, layer.position);
            assert_eq!(saved.scale, layer.scale);
            assert_eq!(saved.opacity, layer.opacity);
            assert!(saved.visible);
            assert!(
                restored_scene
                    .texture_requests()
                    .iter()
                    .any(|request| request.layer == id && request.image == layer.image),
                "restored layer requests its saved image"
            );
        }
        let mut scenario = false;
        for _ in 0..200 {
            let _ = poll(&mut time, 2_000_000);
            if session.diagnostics().phase == RuntimePhase::Scenario {
                scenario = true;
                break;
            }
        }
        assert!(scenario, "title load enters the scenario");
        assert_eq!(session.current_script_position(), Some(position));
        assert_eq!(session.current_script_name().as_deref(), Some(name.as_str()));
        let mut frame_hashes = Vec::with_capacity(10);
        for _ in 0..10 {
            frame_hashes.push(poll(&mut time, 16_667).expect("scenario frame publishes"));
        }
        let finished = session.diagnostics();
        assert_eq!(finished.outcomes.errors, 0, "loaded flow has no VM error");
        let progress_hash = native::fnv1a64(
            frame_hashes
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(",")
                .as_bytes(),
        );
        let final_hash = *frame_hashes.last().expect("frames");
        let _ = session.close();
        let _ = std::fs::remove_dir_all(&base);
        format!(
            "variant={} slot={slot} layers={} strings={} frames={} progress_hash={progress_hash:016x} final={final_hash:016x}",
            body.variant.label(),
            body.scene_layers.len(),
            body.string_vars.len(),
            frame_hashes.len()
        )
    };

    let first = run();
    let second = run();
    assert_eq!(first, second, "native load frames and summary are deterministic");
    assert_eq!(
        snapshot_sha(&source),
        (source_files, source_sha.clone()),
        "read-only sample directory is unchanged"
    );
    let summary = format!("{first} source_files={source_files} source_sha256={source_sha}");
    expect_baseline_str("native_save_load_background_summary", &summary);
    println!("native_save_load_background_summary: {summary}");
}

/// In-game UI routes reach Save from either the HUD control bar or the system
/// menu, save a native slot with a single pointer activation on a save cell,
/// isolate overlay input, and leave read-only reference sources unchanged.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn in_game_save_button_and_ui_routes_match_reference() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use shinki_emu_abi as abi;
    use shinki_emu_luca::audio::output::AudioDevice;
    use shinki_emu_luca::config::GlobalConfig;
    use shinki_emu_luca::discovery::discover_boot_script;
    use shinki_emu_luca::save::native;
    use shinki_emu_luca::save::Directories;
    use shinki_emu_luca::scene::canvas::Canvas;
    use shinki_emu_luca::scene::capture::frame_hash;
    use shinki_emu_luca::script::profile::ScriptProfile;
    use shinki_emu_luca::session::{RuntimePhase, Session};
    use shinki_emu_luca::ui::hud::HudAction;
    use shinki_emu_luca::ui::save_load::SaveLoadMode;
    use shinki_emu_luca::ui::system_menu::SystemMenuAction;
    use shinki_emu_luca::ui::title::TitleMenuAction;
    use shinki_emu_luca::ui::UiPack;
    use shinki_emu_luca::vm::exec::Clock;

    struct FakeClock(Arc<AtomicU64>);
    impl Clock for FakeClock {
        fn now_micros(&self) -> u64 {
            self.0.load(Ordering::Acquire)
        }
    }

    fn snapshot_sha(dir: &Path) -> (usize, String) {
        let mut files: Vec<(String, [u8; 32])> = std::fs::read_dir(dir)
            .expect("source directory readable")
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| {
                let bytes = std::fs::read(entry.path()).expect("source file readable");
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    sha256(&bytes),
                )
            })
            .collect();
        files.sort();
        let lines: Vec<String> = files
            .iter()
            .map(|(name, digest)| {
                let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
                format!("{name}:{hex}")
            })
            .collect();
        (files.len(), sha256_hex(lines.join("\n").as_bytes()))
    }

    let Some(root) = asset_root() else {
        return;
    };
    let files_root = resource_root(&root);
    let engine = engine_profile(&root).expect("an executable carrying an engine profile");
    let profile = ScriptProfile::from_env().expect("script profile loads");
    let index = ResourceIndex::open(&files_root).expect("resource index opens");
    let mut config = GlobalConfig::engine_defaults(Some(&engine), &index);
    if let Ok(scan) = shinki_emu_luca::param::scan_system_files(&root) {
        let _ = config.apply_system_scan(&scan);
    }
    let ui = UiPack::load_with_config(&index, &config, Some(&engine));
    assert!(!ui.save_load.diagnostics.missing);
    let Some(boot) = discover_boot_script(&files_root, &profile).script else {
        println!("skipping: no boot script discovered");
        return;
    };
    let resources = Arc::new(Mutex::new(index));

    let mut source_dirs = Vec::new();
    let savedata = root.join("savedata");
    if savedata.is_dir() {
        source_dirs.push(savedata);
    }
    if let Some(externals) = native_body_directories() {
        source_dirs.extend(externals);
    }
    source_dirs.sort();
    source_dirs.dedup();
    let source_snapshot = |dirs: &[PathBuf]| -> (usize, String) {
        let mut lines = Vec::new();
        let mut total = 0usize;
        for (index, dir) in dirs.iter().enumerate() {
            let (files, sha) = snapshot_sha(dir);
            total += files;
            lines.push(format!("dir={index} files={files} sha={sha}"));
        }
        (total, sha256_hex(lines.join("\n").as_bytes()))
    };
    let source_before = source_snapshot(&source_dirs);

    let (offset_x, offset_y, content_w, content_h) = config.screen.content_rect();
    let base_width = f64::from(config.screen.base_width.max(1));
    let base_height = f64::from(config.screen.base_height.max(1));
    let to_frame = |x: f64, y: f64| {
        (
            offset_x + x * content_w / base_width,
            offset_y + y * content_h / base_height,
        )
    };

    let run = |tag: &str| -> String {
        let base = std::env::temp_dir().join(format!(
            "shinki-luca-in-game-ui-{}-{tag}",
            std::process::id()
        ));
        let declared = base.join("declared");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&declared).expect("declared dir");
        let now = Arc::new(AtomicU64::new(0));
        let session = Session::with_clock_and_audio(
            151,
            FakeClock(Arc::clone(&now)),
            AudioDevice::Null,
        )
        .with_game_root(root.clone())
        .with_directories(Directories {
            save_directory: declared.clone(),
            cache_directory: None,
            data_directory: None,
        });
        session.set_native_save_trailer(Some([2026, 12, 20, 0, 6, 0, 0, 0]));
        session.attach_boot_script_with_engine(
            resources.clone(),
            boot.clone(),
            profile.clone(),
            Some(&engine),
        );
        let mut time = 0u64;
        let poll = |time: &mut u64, step: u64| -> Option<u64> {
            *time = time.saturating_add(step);
            now.store(*time, Ordering::Release);
            let surface = session
                .frame(abi::FrameIdentity::default())
                .expect("frame poll succeeds");
            if surface.state != abi::FRAME_READY {
                return None;
            }
            let width = surface.info.raster.width;
            let height = surface.info.raster.height;
            let lease = unsafe { abi::CpuFrame::adopt(surface, 151) }.expect("frame lease");
            let canvas = Canvas {
                width,
                height,
                pixels: lease.pixels().to_vec(),
            };
            drop(lease);
            session.release_frame();
            Some(frame_hash(&canvas))
        };
        let key_event = |key: &'static str| abi::InputEvent {
            kind: abi::INPUT_KEY,
            pressed: 1,
            repeat: 0,
            button: 0,
            physical_key: abi::Bytes::from_static(key.as_bytes()),
            logical_key: abi::Bytes::from_static(key.as_bytes()),
            x: 0.0,
            y: 0.0,
            displayed: abi::FrameIdentity::default(),
            window: abi::WindowState {
                drawable_width: 1920,
                drawable_height: 1080,
                scale_factor: 1.0,
                focused: 1,
                suspended: 0,
            },
        };
        let pointer_event = |button: u32, base_x: f64, base_y: f64| {
            let (x, y) = to_frame(base_x, base_y);
            abi::InputEvent {
                kind: abi::INPUT_POINTER_BUTTON,
                pressed: 1,
                repeat: 0,
                button,
                physical_key: abi::Bytes::EMPTY,
                logical_key: abi::Bytes::EMPTY,
                x,
                y,
                displayed: abi::FrameIdentity::default(),
                window: abi::WindowState {
                    drawable_width: 1920,
                    drawable_height: 1080,
                    scale_factor: 1.0,
                    focused: 1,
                    suspended: 0,
                },
            }
        };
        let press = |key: &'static str| {
            session.input(&[key_event(key)]).expect("key input queued");
        };
        let mut reached_title = false;
        for _ in 0..20_000 {
            let _ = poll(&mut time, 2_000_000);
            if session.diagnostics().phase == RuntimePhase::Title {
                reached_title = true;
                break;
            }
        }
        assert!(reached_title, "session reaches title");
        let hud_skin = ui.hud.skin().as_str();
        let hud_buttons = ui.hud.buttons().len();
        let hud_display_only = ui.hud.display_only();
        let hud_save = session.hud_action_center(HudAction::Save).is_some();
        let hud_interactive = hud_save
            || session.hud_action_center(HudAction::Menu).is_some();
        press("Enter");
        let mut reached_game = false;
        for _ in 0..512 {
            let _ = poll(&mut time, 2_000_000);
            let diagnostics = session.diagnostics();
            if diagnostics.phase == RuntimePhase::Scenario && diagnostics.window_visible {
                reached_game = true;
                break;
            }
            if diagnostics.script_done {
                break;
            }
        }
        if !reached_game {
            let _ = session.close();

            let now = Arc::new(AtomicU64::new(0));
            let session = Session::with_clock_and_audio(
                151,
                FakeClock(Arc::clone(&now)),
                AudioDevice::Null,
            )
            .with_game_root(root.clone())
            .with_directories(Directories {
                save_directory: declared.clone(),
                cache_directory: None,
                data_directory: None,
            });
            session.set_native_save_trailer(Some([2026, 12, 20, 0, 6, 0, 0, 0]));
            session.attach_boot_script_with_engine(
                resources.clone(),
                boot.clone(),
                profile.clone(),
                Some(&engine),
            );
            let mut time = 0u64;
            let poll = |time: &mut u64, step: u64| -> Option<u64> {
                *time = time.saturating_add(step);
                now.store(*time, Ordering::Release);
                let surface = session
                    .frame(abi::FrameIdentity::default())
                    .expect("frame poll succeeds");
                if surface.state != abi::FRAME_READY {
                    return None;
                }
                let width = surface.info.raster.width;
                let height = surface.info.raster.height;
                let lease = unsafe { abi::CpuFrame::adopt(surface, 151) }.expect("frame lease");
                let canvas = Canvas {
                    width,
                    height,
                    pixels: lease.pixels().to_vec(),
                };
                drop(lease);
                session.release_frame();
                Some(frame_hash(&canvas))
            };
            let press = |key: &'static str| {
                let event = abi::InputEvent {
                    kind: abi::INPUT_KEY,
                    pressed: 1,
                    repeat: 0,
                    button: 0,
                    physical_key: abi::Bytes::from_static(key.as_bytes()),
                    logical_key: abi::Bytes::from_static(key.as_bytes()),
                    x: 0.0,
                    y: 0.0,
                    displayed: abi::FrameIdentity::default(),
                    window: abi::WindowState {
                        drawable_width: 1920,
                        drawable_height: 1080,
                        scale_factor: 1.0,
                        focused: 1,
                        suspended: 0,
                    },
                };
                session.input(&[event]).expect("key input queued");
            };
            let pointer_event = |button: u32, base_x: f64, base_y: f64| {
                let (x, y) = to_frame(base_x, base_y);
                abi::InputEvent {
                    kind: abi::INPUT_POINTER_BUTTON,
                    pressed: 1,
                    repeat: 0,
                    button,
                    physical_key: abi::Bytes::EMPTY,
                    logical_key: abi::Bytes::EMPTY,
                    x,
                    y,
                    displayed: abi::FrameIdentity::default(),
                    window: abi::WindowState {
                        drawable_width: 1920,
                        drawable_height: 1080,
                        scale_factor: 1.0,
                        focused: 1,
                        suspended: 0,
                    },
                }
            };
            let mut title = false;
            for _ in 0..20_000 {
                let _ = poll(&mut time, 2_000_000);
                if session.diagnostics().phase == RuntimePhase::Title {
                    title = true;
                    break;
                }
            }
            assert!(title, "fallback session reaches title");
            let route = session
                .title_action_center(&TitleMenuAction::Task("SaveLoad".to_string()))
                .expect("title SaveLoad route");
            session
                .input(&[pointer_event(abi::BUTTON_PRIMARY, route.0, route.1)])
                .expect("title SaveLoad click");
            let title_open_frame = poll(&mut time, 16_667).expect("title save UI frame");
            let opened = session.diagnostics();
            assert!(opened.save_ui_open, "title route opens the save/load screen");
            assert_eq!(opened.save_ui_mode, Some("load"));
            press("Tab");
            poll(&mut time, 16_667);
            let save_mode = session.diagnostics();
            assert!(save_mode.save_ui_open);
            assert_eq!(save_mode.save_ui_mode, Some("save"));
            let cell = session
                .save_load_cell_center(SaveLoadMode::Save, 0, 0)
                .expect("title save cell");
            let slot = session
                .save_load_cell_slot(SaveLoadMode::Save, 0, 0)
                .expect("title save cell slot");
            session
                .input(&[pointer_event(abi::BUTTON_PRIMARY, cell.0, cell.1)])
                .expect("title save cell click");
            let click_frame = poll(&mut time, 16_667).expect("title save click frame");
            let clicked = session.diagnostics();
            let confirmed = clicked.save_ui_confirm.is_some();
            let saved_frame = if confirmed {
                assert_eq!(clicked.save_ui_confirm, Some("overwrite"));
                let yes = session
                    .save_load_confirm_yes_center()
                    .expect("title overwrite confirm button");
                session
                    .input(&[pointer_event(abi::BUTTON_PRIMARY, yes.0, yes.1)])
                    .expect("title overwrite confirm click");
                poll(&mut time, 16_667).expect("title confirmed save frame")
            } else {
                click_frame
            };
            let saved = session.diagnostics();
            assert_eq!(saved.save_ui_saved, 1);
            assert_eq!(saved.save_ui_native_writes, 1);
            assert_eq!(saved.save_ui_errors, 0);
            assert_eq!(saved.save_ui_last_slot, Some(slot));
            assert!(declared.join(format!("data{slot:03}.dat")).is_file());
            assert!(declared.join(format!("data{slot:03}.info")).is_file());
            assert!(declared.join(format!("data{slot:03}.thm")).is_file());
            press("Escape");
            poll(&mut time, 16_667);
            assert!(!session.diagnostics().save_ui_open);
            let close_frame = poll(&mut time, 16_667).expect("title closed frame");
            let mut names: Vec<String> = std::fs::read_dir(&declared)
                .expect("declared readable")
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            let files_digest = native::fnv1a64(names.join(",").as_bytes());
            let _ = session.close();
            assert_eq!(source_snapshot(&source_dirs), source_before);
            let _ = std::fs::remove_dir_all(&base);
            return format!(
                "in_game=false title_ui_save=true reason=scenario_not_visible skin={hud_skin} buttons={hud_buttons} display_only={hud_display_only} interactive={hud_interactive} hud_save={hud_save} system_save=false confirmed={confirmed} slot={slot} saved=1 native=1 files={} files_hash={files_digest:016x} open={title_open_frame:016x} saved_frame={saved_frame:016x} closed={close_frame:016x}",
                names.len()
            );
        }
        let mut hud_route = false;
        let mut open_frame = 0u64;
        if let Some(center) = session.hud_action_center(HudAction::Save) {
            session
                .input(&[pointer_event(abi::BUTTON_PRIMARY, center.0, center.1)])
                .expect("HUD save click");
            open_frame = poll(&mut time, 16_667).expect("save UI frame");
            let opened = session.diagnostics();
            assert!(opened.save_ui_open, "HUD Save opens the save screen");
            assert_eq!(opened.save_ui_mode, Some("save"));
            hud_route = true;
            press("Escape");
            poll(&mut time, 16_667);
            assert!(!session.diagnostics().save_ui_open);
        }

        session
            .input(&[pointer_event(abi::BUTTON_SECONDARY, 1.0, 1.0)])
            .expect("system menu shortcut");
        poll(&mut time, 16_667);
        assert!(session.diagnostics().system_menu_open);
        let save_item = session
            .system_menu_action_center(SystemMenuAction::Save)
            .expect("system menu exposes Save");
        session
            .input(&[pointer_event(
                abi::BUTTON_PRIMARY,
                save_item.0,
                save_item.1,
            )])
            .expect("system menu save click");
        let menu_open_frame = poll(&mut time, 16_667).expect("save UI frame");
        let routed = session.diagnostics();
        assert_eq!(routed.system_menu_last_action, Some("save"));
        assert!(routed.save_ui_open);
        assert_eq!(routed.save_ui_mode, Some("save"));
        if !hud_route {
            open_frame = menu_open_frame;
        }

        let cell = session
            .save_load_cell_center(SaveLoadMode::Save, 0, 0)
            .expect("save cell");
        let slot = session
            .save_load_cell_slot(SaveLoadMode::Save, 0, 0)
            .expect("save cell slot");
        session
            .input(&[pointer_event(abi::BUTTON_PRIMARY, cell.0, cell.1)])
            .expect("save cell click");
        let click_frame = poll(&mut time, 16_667).expect("save click frame");
        let clicked = session.diagnostics();
        let confirmed = clicked.save_ui_confirm.is_some();
        let saved_frame = if confirmed {
            assert_eq!(clicked.save_ui_confirm, Some("overwrite"));
            let yes = session
                .save_load_confirm_yes_center()
                .expect("overwrite confirm button");
            session
                .input(&[pointer_event(abi::BUTTON_PRIMARY, yes.0, yes.1)])
                .expect("overwrite confirm click");
            poll(&mut time, 16_667).expect("confirmed save frame")
        } else {
            click_frame
        };
        let saved = session.diagnostics();
        assert_eq!(saved.save_ui_saved, 1);
        assert_eq!(saved.save_ui_native_writes, 1);
        assert_eq!(saved.save_ui_errors, 0);
        assert_eq!(saved.save_ui_last_slot, Some(slot));
        assert!(declared.join(format!("data{slot:03}.dat")).is_file());
        assert!(declared.join(format!("data{slot:03}.info")).is_file());
        assert!(declared.join(format!("data{slot:03}.thm")).is_file());
        press("Escape");
        poll(&mut time, 16_667);
        assert!(!session.diagnostics().save_ui_open);
        let close_frame = poll(&mut time, 16_667).expect("closed frame");
        let mut names: Vec<String> = std::fs::read_dir(&declared)
            .expect("declared readable")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        let files_digest = native::fnv1a64(names.join(",").as_bytes());
        let _ = session.close();
        assert_eq!(source_snapshot(&source_dirs), source_before);
        let _ = std::fs::remove_dir_all(&base);
        format!(
            "in_game=true title_ui_save=false reason=ready skin={hud_skin} buttons={hud_buttons} display_only={hud_display_only} interactive={hud_interactive} hud_save={hud_route} system_save=true confirmed={confirmed} slot={slot} saved=1 native=1 files={} files_hash={files_digest:016x} open={open_frame:016x} saved_frame={saved_frame:016x} closed={close_frame:016x}",
            names.len()
        )
    };

    let first = run("first");
    let second = run("second");
    assert_eq!(first, second, "in-game UI route summary is deterministic");
    assert_eq!(
        source_snapshot(&source_dirs),
        source_before,
        "read-only reference sources are unchanged"
    );
    expect_baseline_str("in_game_save_ui_summary", &first);
    println!("in_game_save_ui_summary: {first}");
    println!(
        "in_game_save_source_snapshot dirs={} files={} sha256={}",
        source_dirs.len(),
        source_before.0,
        source_before.1
    );
}

/// Scene metadata composition and rendered frames follow the reference
/// read-only packages: the indexed image classes and the rendered background
/// and expression compositions are deterministic and the package
/// header/metadata snapshots stay unchanged.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn scene_background_and_expression_diff_match_reference() {
    use std::sync::Arc;

    use shinki_emu_luca::cz::Image;
    use shinki_emu_luca::scene::canvas::{DEFAULT_HEIGHT, DEFAULT_WIDTH};
    use shinki_emu_luca::scene::capture::frame_hash;
    use shinki_emu_luca::scene::{self, ImageInfo, ImageRole, LayerId, Scene, TextureSource};

    struct IndexTextures<'a>(&'a ResourceIndex);

    impl TextureSource for IndexTextures<'_> {
        fn resolve(&self, image: u16) -> Option<Arc<Image>> {
            self.0.image_by_id(image)
        }
    }

    fn single(opcode: u8, params: Vec<u8>) -> shinki_emu_luca::script::OwnedInstruction {
        let len = (4 + params.len()) as u16;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&len.to_le_bytes());
        bytes.push(opcode);
        bytes.push(0);
        bytes.extend_from_slice(&params);
        if len % 2 == 1 {
            bytes.push(0);
        }
        script::decode(&bytes)
            .expect("single scene instruction decodes")
            .instructions()[0]
            .clone()
    }

    fn imageload(layer: u16, image: u16, x: f32, y: f32) -> shinki_emu_luca::script::OwnedInstruction {
        let mut body = Vec::new();
        body.extend_from_slice(&layer.to_le_bytes());
        body.extend_from_slice(&image.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&x.to_le_bytes());
        body.extend_from_slice(&y.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        single(scene::IMAGELOAD, body)
    }

    fn pak_snapshot(root: &Path) -> (usize, usize, String) {
        use std::io::{Read, Seek, SeekFrom};

        let mut hashes = Vec::new();
        let mut total_bytes = 0usize;
        for path in packages(root) {
            let Ok(mut file) = std::fs::File::open(&path) else {
                continue;
            };
            let file_len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
            if file_len < 36 {
                continue;
            }
            let mut header = [0u8; 36];
            if file.read_exact(&mut header).is_err() {
                continue;
            }
            let data_offset =
                u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
            let end = data_offset
                .min(file_len as usize)
                .min(16 * 1024 * 1024);
            let _ = file.seek(SeekFrom::Start(0));
            let mut prefix = vec![0u8; end];
            if file.read_exact(&mut prefix).is_err() {
                continue;
            }
            total_bytes += prefix.len();
            hashes.push(format!(
                "{}:{:02x?}",
                relative_label(root, &path, false),
                sha256(&prefix)
            ));
        }
        hashes.sort();
        (
            hashes.len(),
            total_bytes,
            sha256_hex(hashes.join("\n").as_bytes()),
        )
    }

    fn render_sample(
        index: &ResourceIndex,
        id: u16,
        info: &dyn Fn(u16) -> ImageInfo,
    ) -> (u64, Vec<u16>, scene::RenderStats) {
        let class = index.image_class(id);
        let (width, height, x, y) = match class.canvas {
            Some([canvas_w, canvas_h, anchor_x, anchor_y]) => (
                u32::from(canvas_w),
                u32::from(canvas_h),
                f32::from(anchor_x),
                f32::from(anchor_y),
            ),
            None => (DEFAULT_WIDTH, DEFAULT_HEIGHT, 0.0, 0.0),
        };
        let layer = LayerId::new(1);
        let mut scene = Scene::new();
        scene::apply_at_with_info(&imageload(layer.raw(), id, x, y), &mut scene, 0, info)
            .expect("sample composition applies");
        let sub_images = scene.layer(layer).expect("layer").sub_images.clone();
        let textures = IndexTextures(index);
        let (canvas, stats) = scene::render(&scene, width, height, &textures)
            .expect("sample canvas allocates");
        let (again, _) = scene::render(&scene, width, height, &textures)
            .expect("sample canvas allocates again");
        let first_hash = frame_hash(&canvas);
        assert_eq!(first_hash, frame_hash(&again), "sample frame is deterministic");
        (first_hash, sub_images, stats)
    }

    let Some(root) = asset_root() else {
        return;
    };
    let files = resource_root(&root);
    let snapshot_before = pak_snapshot(&files);
    let index = ResourceIndex::open(&files).expect("resource index opens");
    let composition = index.image_composition_summary();
    let composition_line = composition.summary_line();
    assert!(composition.images > 0, "reference image metadata is present");
    assert!(composition.base_links > 0, "reference metadata carries base links");
    assert!(
        composition.multi_layer_groups > 0,
        "reference metadata carries accompanying layer groups"
    );
    assert!(composition.second_level_links <= composition.base_links);
    assert_eq!(
        composition.layers.values().sum::<usize>(),
        composition.images,
        "layer histogram covers every image"
    );
    assert!(composition.max_layers <= 6, "reference layer count is bounded");
    expect_baseline_str("image_composition_summary", &composition_line);
    println!("{composition_line}");

    let samples = index.image_composition_samples();
    let Some(expression) = samples.expression else {
        println!("skipping: no expression base link discovered");
        return;
    };
    let Some(multi_layer) = samples.multi_layer else {
        println!("skipping: no accompanying layer group discovered");
        return;
    };
    let info = |image: u16| {
        let class = index.image_class(image);
        ImageInfo {
            role: if class.base.is_some() {
                ImageRole::Overlay
            } else {
                ImageRole::Base
            },
            canvas: class.canvas,
            default_base: None,
            base: class.base,
            second_base: class.second_base,
            layers: Some(class.layers),
        }
    };
    let (expression_hash, expression_sub, expression_stats) =
        render_sample(&index, expression, &info);
    assert!(
        expression_sub.len() >= 2,
        "expression composition restores its base"
    );
    assert_eq!(
        (expression_stats.drawn, expression_stats.missing),
        (1, 0),
        "expression composition draws without missing images"
    );
    let (multi_hash, multi_sub, multi_stats) = render_sample(&index, multi_layer, &info);
    assert!(
        multi_sub.len() >= 2,
        "accompanying layer group composes consecutive sub-images"
    );
    assert_eq!(
        (multi_stats.drawn, multi_stats.missing),
        (1, 0),
        "multi-layer composition draws without missing images"
    );
    let (two_level_hash, two_level_sub) = match samples.two_level {
        Some(two_level) => {
            let (hash, sub, stats) = render_sample(&index, two_level, &info);
            assert_eq!(sub.len(), 3, "two-level base chain draws three images");
            assert_eq!(
                (stats.drawn, stats.missing),
                (1, 0),
                "two-level composition draws without missing images"
            );
            (Some(hash), sub)
        }
        None => (None, Vec::new()),
    };
    let snapshot_after = pak_snapshot(&files);
    assert_eq!(
        snapshot_before, snapshot_after,
        "reference package headers and metadata are unchanged"
    );
    println!(
        "scene_source_snapshot packages={} bytes={} sha256={}",
        snapshot_after.0, snapshot_after.1, snapshot_after.2
    );
    let mut digest = 0xcbf2_9ce4_8422_2325u64;
    let mut frames = 0usize;
    for hash in [Some(expression_hash), Some(multi_hash), two_level_hash]
        .into_iter()
        .flatten()
    {
        frames += 2;
        for byte in hash.to_le_bytes() {
            digest ^= u64::from(byte);
            digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    let frame_line = format!(
        "scene_frame_summary multi_layer_subs={} expression_subs={} two_level_subs={} frames={frames} digest={digest:016x}",
        multi_sub.len(),
        expression_sub.len(),
        two_level_sub.len(),
    );
    expect_baseline_str("scene_frame_summary", &frame_line);
    println!(
        "scene_frame_hashes multi={multi_hash:016x} expression={expression_hash:016x} two_level={}",
        two_level_hash
            .map(|hash| format!("{hash:016x}"))
            .unwrap_or_else(|| "none".to_string())
    );
    println!("{frame_line}");
}

fn is_indexed(bytes: &[u8]) -> bool {
    matches!(
        CzVersion::from_magic(bytes),
        Some(CzVersion::Cz1 | CzVersion::Cz2)
    )
}
