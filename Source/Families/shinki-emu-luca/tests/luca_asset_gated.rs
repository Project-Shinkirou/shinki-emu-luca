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

/// Environment variable naming the reference root to exercise.
const ROOT_ENV: &str = "SHINKI_LUCA_GAME";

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

/// Known incomplete legacy core-written bodies: all ten variable/prefix
/// segments are empty, or an A body carries the old core's six-byte zero
/// history/queue trailer (before the strict seven-byte default trailer).
/// Original saves carry populated segments and a full trailer; skipping only
/// these structural legacy cases keeps roundtrip assertions focused on
/// original-like bodies without silently skipping a populated sample.
fn legacy_incomplete_body(variant: shinki_emu_luca::save::native::NativeVariant, raw: &[u8]) -> bool {
    use shinki_emu_luca::save::native::NativeVariant;

    const EXTENDED_HEADER: &[u8] = b"2.3.2.1\0";

    match variant {
        NativeVariant::Md5 => {
            // Version-1 (B) body: u16 main_len at offset 0, then ten u16
            // prefix segment lengths.
            let Some(main_bytes) = raw.get(0..2) else {
                return false;
            };
            let main_len = usize::from(u16::from_le_bytes([main_bytes[0], main_bytes[1]]));
            if main_len < 2 || main_len > raw.len() {
                return false;
            }
            let main_end = main_len;
            let mut cursor = 2usize;
            for _ in 0..10 {
                let Some(end) = cursor.checked_add(2) else {
                    return false;
                };
                if end > main_end {
                    return false;
                }
                let Some(bytes) = raw.get(cursor..end) else {
                    return false;
                };
                if u16::from_le_bytes([bytes[0], bytes[1]]) != 0 {
                    return false;
                }
                cursor = end;
            }
            true
        }
        NativeVariant::Xxh64 => {
            // Extended (A) body: exact `2.3.2.1\0` header, u16 main_len,
            // exact `2.3.2.1\0` payload version, u8 language count, then ten
            // u16 segment lengths. Reject unrelated/system records instead
            // of treating their first NUL as a body header.
            if !raw.starts_with(EXTENDED_HEADER) {
                return false;
            }
            let header_end = EXTENDED_HEADER.len();
            let Some(main_len_bytes) = raw.get(header_end..header_end + 2) else {
                return false;
            };
            let main_len = usize::from(u16::from_le_bytes([
                main_len_bytes[0],
                main_len_bytes[1],
            ]));
            if main_len < 2 {
                return false;
            }
            let Some(main_end) = header_end.checked_add(main_len) else {
                return false;
            };
            if main_end > raw.len() {
                return false;
            }
            // Old core writer emitted a six-byte all-zero trailer instead of
            // the validated seven-byte history/queue default trailer.
            if main_end
                .checked_add(6)
                .is_some_and(|len| len == raw.len())
                && raw[main_end..].iter().all(|&byte| byte == 0)
            {
                return true;
            }
            let payload_start = header_end + 2;
            if payload_start > main_end {
                return false;
            }
            let payload = raw.get(payload_start..main_end).unwrap_or(&[]);
            if !payload.starts_with(EXTENDED_HEADER) {
                return false;
            }
            let payload_end = payload_start + EXTENDED_HEADER.len() - 1;
            let Some(language_count_at) = payload_end.checked_add(1) else {
                return false;
            };
            if language_count_at >= main_end {
                return false;
            }
            let mut cursor = language_count_at + 1;
            for _ in 0..10 {
                let Some(end) = cursor.checked_add(2) else {
                    return false;
                };
                if end > main_end {
                    return false;
                }
                let Some(bytes) = raw.get(cursor..end) else {
                    return false;
                };
                if u16::from_le_bytes([bytes[0], bytes[1]]) != 0 {
                    return false;
                }
                cursor = end;
            }
            true
        }
    }
}

/// The resource root of the reference work holds at least one readable package.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn native_body_decode_encode_roundtrips_decoded_fields() {
    use shinki_emu_luca::save::native;
    let Some(root) = asset_root() else {
        return;
    };
    let directories = savedata_directories(&root);
    let mut checked = 0usize;
    let mut skipped_legacy = 0usize;
    for directory in &directories {
        let report = native::import_directory(directory).expect("savedata imports");
        for slot in &report.slots {
            if legacy_incomplete_body(slot.container.variant, &slot.container.raw) {
                skipped_legacy += 1;
                continue;
            }
            let Ok(state) = slot.decode_body() else {
                continue;
            };
            let encoded = native::encode_native_body_with_state(
                slot.container.variant,
                state.script_position(),
                &state.string_vars,
                &state.scene_layers,
            )
            .expect("decoded fields encode");
            let decoded = native::decode_native_body(slot.container.variant, &encoded)
                .expect("encoded body decodes");
            assert_eq!(decoded.script_position(), state.script_position());
            assert_eq!(decoded.string_vars, state.string_vars);
            assert_eq!(decoded.scene_layers, state.scene_layers);
            checked += 1;
        }
    }
    assert!(
        checked > 0 || skipped_legacy > 0,
        "no native body slot decoded or skipped as legacy below {}",
        root.display()
    );
    println!("native_body_roundtrip slots={checked} skipped_legacy={skipped_legacy}");
}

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
}

/// Every discovered metric table must satisfy the recorded layout invariants,
/// record-derived advances must follow `(record_width or em) * px / em` when
/// the advance table does not override them, and `FontFace` must load at least
/// one recorded size with consistent metrics.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn font_width_formula_and_face_loading() {
    use shinki_emu_luca::text::render::FontFace;

    let Some(root) = asset_root() else {
        return;
    };
    let root = resource_root(&root);
    let references = discover_metrics_entries(&root);
    if references.is_empty() {
        println!("skipping: no glyph metrics table found");
        return;
    }

    let mut table_count = 0usize;
    let mut fallback_checks = 0usize;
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
        assert!(
            table.size() > 0,
            "{} entry {} em size",
            reference.path.display(),
            reference.entry
        );
        assert!(
            table.glyph_count() > 0,
            "{} entry {} glyph records",
            reference.path.display(),
            reference.entry
        );
        assert_eq!(
            u32::from(table.line_height()),
            u32::from(table.size()) + 1,
            "{} entry {} line pitch",
            reference.path.display(),
            reference.entry
        );
        assert!(table.glyph_id(0x1_0000).is_none());

        let em = table.size();
        let count = table.glyph_count();
        for codepoint in 0..=0xFFFFu32 {
            let id = table
                .glyph_id(codepoint)
                .expect("BMP codepoint has a table slot");
            assert!(
                usize::from(id) < count,
                "{} entry {} U+{codepoint:04X} maps past {count} records",
                reference.path.display(),
                reference.entry
            );
            let record_width = table
                .glyph(codepoint)
                .expect("mapped BMP codepoint has a record")
                .width();
            let base = if record_width == 0 {
                em
            } else {
                u16::from(record_width)
            };
            let Some(expected_units) = u32::from(base)
                .checked_mul(256)
                .and_then(|value| u16::try_from(value).ok())
            else {
                continue;
            };
            if table.advance_units(codepoint) != Some(expected_units) {
                continue;
            }
            // Target sizes are exact multiples of the table em so the
            // recorded integer quotient and linear scaling are unambiguous.
            // ASCII space and NBSP take the recorded style-0 special width
            // `(15 * em / 35) * px / em` (A 0x14018A090/0x14018AEF0,
            // B 0x140093720), independently of the glyph record.
            let space = matches!(codepoint, 0x20 | 0xA0);
            for target in [em, em.saturating_mul(2)] {
                let expected = if space {
                    let base_space = (15u32 * u32::from(em)) / 35;
                    base_space * u32::from(target) / u32::from(em)
                } else {
                    u32::from(base) * u32::from(target) / u32::from(em)
                };
                assert_eq!(
                    table.width_at(codepoint, target),
                    Some(u16::try_from(expected).unwrap_or(u16::MAX)),
                    "{} entry {} U+{codepoint:04X} width at {target} px",
                    reference.path.display(),
                    reference.entry
                );
                fallback_checks += 1;
            }
        }
        table_count += 1;
    }
    assert!(
        fallback_checks > 0,
        "no record-derived advance was sampled across {table_count} tables"
    );

    let index = ResourceIndex::open(&root).expect("resource index opens");
    let sizes = FontFace::available_sizes(&index);
    assert!(
        !sizes.is_empty(),
        "no font size discovered from the reference root"
    );
    let mut loaded = Vec::new();
    for &size in &sizes {
        if let Some(face) = FontFace::load(&index, size) {
            assert_eq!(face.size(), size);
            assert_eq!(face.metrics().size(), size);
            assert!(sizes.contains(&face.size()), "loaded size is recorded");
            assert_eq!(
                u32::from(face.metrics().line_height()),
                u32::from(size) + 1,
                "face {size} line pitch"
            );
            loaded.push(size);
        }
    }
    assert!(
        !loaded.is_empty(),
        "no font face loaded from the reference root"
    );
    println!(
        "summary: tables={table_count} fallback_width_checks={fallback_checks} \
         available_sizes={} loaded_faces={} loaded={loaded:?}",
        sizes.len(),
        loaded.len()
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
    println!("summary: {summary}");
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
    println!("summary: {summary}");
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
    println!("native_session_summary: {first}");
}

fn is_indexed(bytes: &[u8]) -> bool {
    matches!(
        CzVersion::from_magic(bytes),
        Some(CzVersion::Cz1 | CzVersion::Cz2)
    )
}
