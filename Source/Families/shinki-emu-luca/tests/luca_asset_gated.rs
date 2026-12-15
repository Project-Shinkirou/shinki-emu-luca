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
use std::path::{Path, PathBuf};

use shinki_emu_luca::LucaError;
use shinki_emu_luca::audio;
use shinki_emu_luca::cz::{self, CzVersion};
use shinki_emu_luca::font::Atlas;
use shinki_emu_luca::font::metrics::MetricsTable;
use shinki_emu_luca::pak::Pak;
use shinki_emu_luca::profile::ResourceIndex;
use shinki_emu_luca::script;
use shinki_emu_luca::vm::state::{Applied, State};

/// Root of the reference work; its packages live under `files/`.
const ROOT_ENV: &str = "SHINKI_LUCA_GAME";
/// Dimensions of the `movie/RB_OP00` sample recorded in spec §6.
const MOVIE_SAMPLE_SIZE: (u32, u32) = (1920, 1080);

fn asset_root() -> Option<PathBuf> {
    match std::env::var_os(ROOT_ENV) {
        Some(value) if !value.is_empty() => Some(PathBuf::from(value)),
        _ => {
            println!("skipping: {ROOT_ENV} is not set");
            None
        }
    }
}

/// The layout later gated tests assume: a `files` directory with at least one
/// package in it or one level below it.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn reference_layout_is_readable() {
    let Some(root) = asset_root() else {
        return;
    };

    let files = root.join("files");
    assert!(
        files.is_dir(),
        "{} must be a directory",
        files.display()
    );

    let packages = count_packages(&files, 2);
    assert!(
        packages > 0,
        "no package found below {}",
        files.display()
    );
    println!("summary: {packages} packages below {}", files.display());
}

/// Containers that index zero-length entries must still open, and reading such
/// an entry must report it as empty instead of returning another entry's bytes.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn zero_length_entries_report_empty() {
    let Some(root) = asset_root() else {
        return;
    };

    let path = root.join("files").join("image").join("EVENTCG2.PAK");
    if !path.is_file() {
        println!("skipping: {} is absent", path.display());
        return;
    }

    let pak = Pak::open(&path).expect("container opens");
    let mut empty = 0usize;
    for index in 0..pak.entry_count() {
        let Some(entry) = pak.entry_meta(index) else {
            continue;
        };
        if entry.length != 0 {
            continue;
        }
        empty += 1;
        assert!(matches!(pak.entry_bytes(index), Err(LucaError::EmptyEntry)));
    }

    println!("summary: {} entries, {empty} zero-length", pak.entry_count());
    assert!(empty > 0, "recorded container has zero-length entries");
}

/// Both indexed codecs must reproduce the header dimensions and real pixels
/// on the reference packages; a swapped palette channel or a shifted block
/// table would still decode to the right size, so the pixels are checked too.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn indexed_images_decode() {
    let Some(root) = asset_root() else {
        return;
    };
    let files = root.join("files");

    let packages = [
        files.join("image").join("MANUAL.PAK"),
        files.join("image").join("PARTS.PAK"),
        files.join("image").join("MANUAL_DECK.PAK"),
        files.join("font_win32_1920").join("FONT_GOTHIC1.PAK"),
        files.join("fontzc_win32_1920").join("FONTZC_GOTHIC1.PAK"),
    ];

    let mut decoded = 0usize;
    for package in &packages {
        if !package.is_file() {
            println!("skipping: {} is absent", package.display());
            continue;
        }
        decoded += decode_samples(package, 3, is_indexed);
    }

    println!("summary: {decoded} indexed images decoded");
    assert!(decoded >= 9, "each present package must give three samples");
}

/// The six samples recorded in spec §6 must open with the stated rate and
/// channel count and decode to real PCM. A decoder that silently produced
/// silence or mono would still return a track, so the samples are inspected.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn ogg_samples_decode_to_pcm() {
    let Some(root) = asset_root() else {
        return;
    };
    let files = root.join("files");

    // (package, entry, sample rate, channels) as recorded in the spec.
    let samples = [
        ("MUSIC.PAK", 0usize, 48_000u32, 2u32),
        ("MUSIC.PAK", 1, 48_000, 2),
        ("SE.PAK", 0, 48_000, 1),
        ("SE.PAK", 1, 48_000, 1),
        ("SYSSE.PAK", 0, 48_000, 2),
        ("SYSSE.PAK", 1, 48_000, 2),
    ];

    let mut decoded = 0usize;
    for (package, index, rate, channels) in samples {
        let path = find_package(&files, package);
        let Some(path) = path else {
            println!("skipping: {package} is absent");
            continue;
        };
        let pak = Pak::open(&path).expect("container opens");
        let bytes = pak.entry_bytes(index).expect("sample entry reads");

        let mut track = audio::open(&bytes).expect("Ogg sample opens");
        assert_eq!(track.sample_rate(), rate, "{package} entry {index}");
        assert_eq!(track.channels(), channels, "{package} entry {index}");
        assert!(
            track.total_frames().is_some_and(|frames| frames > 0),
            "{package} entry {index} states no length"
        );

        let chunk = track
            .next()
            .expect("sample yields a packet")
            .expect("sample decodes");
        assert!(!chunk.is_empty(), "{package} entry {index} decoded no samples");
        assert_eq!(
            chunk.len() % channels as usize,
            0,
            "{package} entry {index} chunk is not a whole number of frames"
        );
        assert!(
            chunk.iter().any(|sample| *sample != 0),
            "{package} entry {index} decoded to silence"
        );
        decoded += 1;
    }

    println!("summary: {decoded} Ogg samples decoded");
    assert!(decoded >= 4, "the reference work carries the recorded samples");
}

/// CZ0 stores raw pixels, CZ3 and CZ4 add line deltas; all three must decode
/// to the header dimensions on the packages that record them.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn truecolor_samples_decode() {    let Some(root) = asset_root() else {
        return;
    };
    let files = root.join("files").join("image");

    let packages = [
        files.join("BGCG.PAK"),
        files.join("CHARCG.PAK"),
        files.join("EVENTCG.PAK"),
        files.join("OTHCG.PAK"),
        files.join("MOVCG.PAK"),
    ];

    let mut decoded = 0usize;
    for package in &packages {
        if !package.is_file() {
            println!("skipping: {} is absent", package.display());
            continue;
        }
        decoded += decode_samples(package, 3, is_truecolor);
    }

    println!("summary: {decoded} true-colour images decoded");
    assert!(decoded >= 15, "each present package must give three samples");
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

    let mut packages = Vec::new();
    collect_packages(&root.join("files"), 2, &mut packages);

    let mut images = 0usize;
    let mut pixels = 0usize;
    for package in &packages {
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
        packages.len()
    );
    assert!(images > 0, "the reference work carries indexed images");
}

/// Every entry of `FONT__INFO.PAK` must parse as one metrics table whose
/// recorded size and record count match spec §5, and the advance of common
/// characters must grow with the em size.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn font_metrics_match_recorded_counts() {
    let Some(root) = asset_root() else {
        return;
    };
    let path = root
        .join("files")
        .join("font_win32_1920")
        .join("FONT__INFO.PAK");
    if !path.is_file() {
        println!("skipping: {} is absent", path.display());
        return;
    }

    // (em size, glyph record count) as recorded in the spec, in entry order.
    const RECORDED: [(u16, usize); 17] = [
        (16, 7193),
        (20, 7193),
        (24, 7193),
        (28, 7193),
        (30, 7193),
        (33, 7193),
        (35, 7193),
        (37, 1804),
        (40, 7193),
        (42, 7193),
        (44, 7193),
        (48, 7193),
        (51, 7193),
        (52, 7193),
        (56, 1804),
        (57, 7193),
        (60, 7193),
    ];

    let pak = Pak::open(&path).expect("container opens");
    assert_eq!(pak.entry_count(), RECORDED.len(), "entry count");

    let mut tables = Vec::new();
    for index in 0..pak.entry_count() {
        let bytes = pak.entry_bytes(index).expect("entry reads");
        let table = MetricsTable::parse(&bytes)
            .unwrap_or_else(|error| panic!("entry {index}: {error}"));
        assert_eq!(
            table.line_height(),
            table.size() + 1,
            "entry {index} line pitch"
        );
        assert_eq!(table.base(), 100, "entry {index} base word");
        tables.push(table);
    }

    for (index, (table, (size, count))) in tables.iter().zip(RECORDED).enumerate() {
        assert_eq!(table.size(), size, "entry {index} em size");
        assert_eq!(table.glyph_count(), count, "entry {index} record count");
    }

    for ch in ['A', 'あ', '一'] {
        let widths: Vec<u16> = tables
            .iter()
            .map(|table| table.width(ch as u32).expect("codepoint is in the BMP"))
            .collect();
        assert!(
            widths.windows(2).all(|pair| pair[0] < pair[1]),
            "{ch} must widen with the em size: {widths:?}"
        );
    }

    assert!(tables[0].width(0x1_0000).is_none(), "the table covers the BMP only");
    println!("summary: {} metrics tables", tables.len());
}

/// Wrapping must take its advances from `FONT__INFO`, not from a constant
/// width: the line count of a fixed synthetic string has to match the widths
/// the table reports, and a wider window must never need more lines.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn text_wrap_uses_reference_metrics() {
    use shinki_emu_luca::text;

    let Some(root) = asset_root() else {
        return;
    };
    let path = root
        .join("files")
        .join("font_win32_1920")
        .join("FONT__INFO.PAK");
    if !path.is_file() {
        println!("skipping: {} is absent", path.display());
        return;
    }

    let pak = Pak::open(&path).expect("container opens");
    let bytes = pak.entry_bytes(4).expect("a metrics entry reads");
    let table = MetricsTable::parse(&bytes).expect("entry 4 is a metrics table");

    // A synthetic line of kana and ASCII; the reference text is not used.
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
        "summary: {characters} characters, {advance} px, {} lines at half width",
        half.lines.len()
    );
}

/// The recorded atlas grid: every `FONT_*` atlas is 100 cells wide with one
/// cell per line pitch, and the glyph records of the matching `*_INFO` table
/// fill it row by row. A wrong cell size or column count would shift every
/// glyph, so both are asserted against the image itself.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn cz2_atlas_covers_kana() {
    let Some(root) = asset_root() else {
        return;
    };
    let files = root.join("files");

    let atlas_path = files.join("font_win32_1920").join("FONT_GOTHIC1.PAK");
    let info_path = files.join("font_win32_1920").join("FONT__INFO.PAK");
    for path in [&atlas_path, &info_path] {
        if !path.is_file() {
            println!("skipping: {} is absent", path.display());
            return;
        }
    }

    let info = Pak::open(&info_path).expect("metrics container opens");
    let glyphs = Pak::open(&atlas_path).expect("atlas container opens");

    // Three sizes, including the two that carry only 1804 records.
    const SAMPLES: [(usize, u16, u32); 3] = [(0, 16, 72), (1, 20, 72), (7, 37, 19)];

    let mut drawn = 0usize;
    for (index, size, rows) in SAMPLES {
        let metrics = MetricsTable::parse(&info.entry_bytes(index).expect("metrics read"))
            .unwrap_or_else(|error| panic!("metrics entry {index}: {error}"));
        assert_eq!(metrics.size(), size, "metrics entry {index}");

        let image = cz::decode(&glyphs.entry_bytes(index).expect("atlas read"))
            .unwrap_or_else(|error| panic!("atlas entry {index}: {error}"));
        let atlas = Atlas::new(image, metrics)
            .unwrap_or_else(|error| panic!("atlas entry {index}: {error}"));

        assert_eq!(atlas.cell(), u32::from(size) + 1, "{size}px cell is its line pitch");
        assert_eq!(atlas.columns(), 100, "recorded atlases are 100 cells wide");
        assert_eq!(atlas.rows(), rows, "{size}px records fill {rows} rows");
        assert!(
            atlas.rows() * atlas.columns() >= atlas.metrics().glyph_count() as u32,
            "{size}px grid holds every record"
        );

        for ch in "あいうえおかきくけこ".chars() {
            let glyph = atlas
                .glyph(ch as u32)
                .unwrap_or_else(|| panic!("{size}px {ch} has no cell"));
            assert_eq!(
                (glyph.width, glyph.height),
                (atlas.cell(), atlas.cell()),
                "{size}px {ch} cell size"
            );
            assert!(
                glyph
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|pixel| pixel[3] != 0 && pixel[..3] != [0, 0, 0]),
                "{size}px {ch} cell is blank"
            );
            let advance = atlas.advance(ch as u32).expect("advance is defined");
            assert!(
                advance > 0 && advance <= atlas.size(),
                "{size}px {ch} advance {advance}"
            );
            drawn += 1;
        }

        assert_eq!(atlas.missing(), 0, "{size}px no lookup missed");
        assert!(atlas.glyph(0x1_0000).is_none(), "{size}px covers the BMP only");
    }

    println!("summary: {drawn} glyphs over {} sizes", SAMPLES.len());
    assert_eq!(drawn, 10 * SAMPLES.len(), "one glyph per character per size");
}

/// Every container below the reference root must open through the index, and a
/// named script, image and loose movie must resolve both bare and
/// package-qualified. A single skipped package would already break the counts
/// recorded in spec §2.4, so the skip counter is asserted to be zero.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn resource_index_opens_reference_packages() {
    let Some(root) = asset_root() else {
        return;
    };
    let files = root.join("files");

    let index = ResourceIndex::open(&files).expect("index opens");
    println!(
        "summary: {} packages, {} movies, {} skipped",
        index.package_count(),
        index.movie_count(),
        index.skipped()
    );
    assert_eq!(index.skipped(), 0, "no recorded container may be rejected");
    assert_eq!(index.package_count(), 43, "the recorded layout holds 43 packages");
    assert!(
        index.movie_count() >= 15,
        "movie/ and movie2/ carry at least 15 files"
    );

    // Scripts are the resources addressed by name in the reference work. The
    // bare name may resolve to SCRIPT2.PAK, which stores overlapping names
    // later in the scan order, so only the qualified form is compared byte for
    // byte; `assert!` keeps a failure from dumping a whole script.
    let scripts = Pak::open(files.join("SCRIPT.PAK")).expect("script package opens");
    let (entry, name) = first_named(&scripts);
    let bytes = scripts.entry_bytes(entry).expect("script entry reads");
    let qualified = index
        .script(&format!("SCRIPT/{name}"))
        .expect("qualified script");
    assert!(
        qualified.as_slice() == bytes.as_ref(),
        "qualified script must be the entry stored in SCRIPT.PAK"
    );
    assert!(index.script(&name).is_ok(), "bare script name resolves");

    // An image package resolves the same way and decodes to its header size.
    let manual = Pak::open(files.join("image").join("MANUAL.PAK")).expect("image package opens");
    let (entry, name) = first_named(&manual);
    let size = header_size(&manual.entry_bytes(entry).expect("image entry reads"));
    let image = index
        .image(&format!("image/MANUAL/{name}"))
        .expect("qualified image decodes");
    assert_eq!((image.width, image.height), size);

    // A loose movie keeps its path so a decoder can stream it.
    let movie = index.movie("movie2/RB_OP00").expect("loose movie resolves");
    assert!(
        movie
            .path()
            .is_some_and(|path| path.ends_with(Path::new("movie2").join("RB_OP00.webm"))),
        "loose movie must keep its path"
    );
}

/// The arithmetic and string records must parse with the operand split recorded
/// in spec §4.7. A shifted split would turn nearly every record into a parse
/// error or an unknown form, so both counters are asserted, not just success.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn variable_family_applies_to_reference() {
    let Some(root) = asset_root() else {
        return;
    };
    let path = root.join("files").join("SCRIPT.PAK");
    if !path.is_file() {
        println!("skipping: {} is absent", path.display());
        return;
    }

    let pak = Pak::open(&path).expect("script package opens");
    let mut state = State::with_seed(1);
    let mut scripts = 0usize;
    let mut applied = 0usize;
    let mut unrecorded = 0usize;

    for index in 0..pak.entry_count() {
        let Ok(bytes) = pak.entry_bytes(index) else {
            continue;
        };
        let Ok(decoded) = script::decode(&bytes) else {
            continue;
        };
        scripts += 1;
        for instruction in decoded.instructions() {
            match state.apply(instruction).expect("recorded operands parse") {
                Applied::Handled => applied += 1,
                Applied::Unrecorded(_) => unrecorded += 1,
                Applied::NotHandled => {}
            }
        }
    }

    println!("summary: {scripts} scripts, {applied} applied, {unrecorded} unrecorded");
    assert!(applied > 10_000, "the reference executes these instructions constantly");
    assert!(
        unrecorded * 10 < applied,
        "the unrecorded forms must stay a small minority"
    );
}

/// Every recorded control-flow target must be a `u32` byte offset that lands on
/// an instruction start in the current entry, or in the entry named by a
/// `JUMP`/`FARCALL`. A narrower target or a misread expression field would
/// produce misses immediately.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn control_flow_targets_resolve_on_reference() {
    use std::collections::{HashMap, HashSet};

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
    let files = root.join("files");

    let mut checked = 0usize;
    let mut failures = 0usize;
    let mut packages = 0usize;

    for file in ["SCRIPT.PAK", "SCRIPT2.PAK"] {
        let path = files.join(file);
        if !path.is_file() {
            println!("skipping: {file} is absent");
            continue;
        }
        packages += 1;
        let pak = Pak::open(&path).expect("script package opens");

        let mut names: HashMap<String, usize> = HashMap::new();
        let mut scripts: Vec<Option<script::Script>> = Vec::with_capacity(pak.entry_count());
        for index in 0..pak.entry_count() {
            if let Some(name) = pak.entry_name(index).filter(|name| !name.is_empty()) {
                names.insert(name.to_owned(), index);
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
                    let hit = if local {
                        starts[entry_index].contains(&offset)
                    } else {
                        named
                            .and_then(|name| std::str::from_utf8(name).ok())
                            .and_then(|name| names.get(name))
                            .is_some_and(|index| starts[*index].contains(&offset))
                    };
                    checked += 1;
                    if !hit {
                        failures += 1;
                    }
                };

                match instruction.opcode {
                    15 => check(target(body), None, true),
                    17 => check(body.get(2..).and_then(target), None, true),
                    18 | 19 => {
                        let (_, rest) = split_expr(body).unwrap_or((&[], &[]));
                        check(target(rest), None, true);
                    }
                    21 => {
                        let (name, rest) = split_expr(body).unwrap_or((&[], &[]));
                        let offset = if rest.is_empty() {
                            Some(0)
                        } else {
                            target(rest)
                        };
                        check(offset, Some(name), false);
                    }
                    22 => {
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
        "summary: {checked} control-flow targets over {packages} packages, {failures} failures"
    );
    assert_eq!(packages, 2, "both script packages must be present");
    assert!(checked >= 19_000, "the reference carries the recorded targets");
    assert_eq!(failures, 0, "every recorded target must resolve");
}

/// Every decodable script must reach its first `MESSAGE` or `END` within a
/// bounded number of records under the injected host clock, with cross-script
/// jumps resolved inside the same package. The success rate is the regression
/// baseline; a lower rate means the VM or operand handling regressed.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn smoke_scripts() {
    use std::collections::{BTreeMap, HashMap};
    use std::rc::Rc;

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
                        && last_opcode(vm) == 23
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
    let files = root.join("files");

    let mut packages = 0usize;
    let mut undecodable = 0usize;
    let mut total = 0usize;
    let mut stopped_by_kind: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut failed_by_reason: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut failed_by_opcode: BTreeMap<u8, usize> = BTreeMap::new();

    for file in ["SCRIPT.PAK", "SCRIPT2.PAK"] {
        let path = files.join(file);
        if !path.is_file() {
            println!("skipping: {file} is absent");
            continue;
        }
        packages += 1;
        let pak = Pak::open(&path).expect("script package opens");

        let mut by_name: HashMap<String, Vec<u8>> = HashMap::new();
        for index in 0..pak.entry_count() {
            if let Some(name) = pak.entry_name(index).filter(|name| !name.is_empty())
                && let Ok(bytes) = pak.entry_bytes(index)
            {
                by_name.insert(name.to_owned(), bytes.into_owned());
            }
        }
        let loader_map = Rc::new(by_name);

        for index in 0..pak.entry_count() {
            let Ok(bytes) = pak.entry_bytes(index) else {
                continue;
            };
            let Ok(decoded) = script::decode(&bytes) else {
                undecodable += 1;
                continue;
            };
            total += 1;

            let map = Rc::clone(&loader_map);
            let mut vm = Vm::with_clock(State::with_seed(1), Immediate);
            vm.set_loader(move |wanted| map.get(wanted).cloned().ok_or(LucaError::NotFound));
            let name = pak.entry_name(index).unwrap_or_default();
            vm.begin(name, decoded);

            match run_until_stop(&mut vm, MAX_STEPS, STEP_BUDGET) {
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

    assert_eq!(packages, 2, "both script packages must be present");
    assert!(total >= 800, "the reference carries the recorded script set");
    assert!(
        succeeded * 100 >= total * 90,
        "success rate below 90%: {succeeded}/{total}; reasons {failed_by_reason:?}, opcodes {failed_by_opcode:?}"
    );
}

/// A real music stream driven through the mixer must come out stereo,
/// bounded and loop without a failed restart.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn mixed_music_loops_as_stereo_pcm() {
    use shinki_emu_luca::audio::mixer::{LoopPoint, Mixer, TrackSource};
    use std::sync::Arc;

    let Some(root) = asset_root() else {
        return;
    };
    let files = root.join("files");
    let Some(path) = find_package(&files, "MUSIC.PAK") else {
        println!("skipping: MUSIC.PAK is absent");
        return;
    };
    let pak = Pak::open(&path).expect("container opens");
    let bytes = pak
        .entry_bytes(0)
        .expect("music entry reads")
        .into_owned();

    let source = TrackSource::open(Arc::new(bytes)).expect("music entry opens at 48 kHz");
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

/// A loose WebM movie from `movie/` must decode into a frame sequence through
/// the SDK worker with the dimensions recorded in spec §6.
#[test]
#[ignore = "requires the reference work; set SHINKI_LUCA_GAME and pass --ignored"]
fn movie_sample_decodes_to_recorded_dimensions() {
    use shinki_emu_luca::scene::movie::MovieStage;
    use std::time::{Duration, Instant};

    let Some(root) = asset_root() else {
        return;
    };
    let files = root.join("files");
    let index = ResourceIndex::open(&files).expect("index opens");
    let source = match index.movie("movie/RB_OP00") {
        Ok(source) => source,
        Err(_) => {
            println!("skipping: movie/RB_OP00 is absent");
            return;
        }
    };

    let mut stage = MovieStage::new();
    stage.open("RB_OP00", Some(65_000), source);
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
    assert_eq!(
        (image.width, image.height),
        MOVIE_SAMPLE_SIZE,
        "dimensions match spec §6"
    );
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

fn first_named(pak: &Pak<std::fs::File>) -> (usize, String) {    (0..pak.entry_count())
        .find_map(|entry| {
            pak.entry_name(entry)
                .filter(|name| !name.is_empty())
                .map(|name| (entry, name.to_owned()))
        })
        .expect("the recorded packages carry entry names")
}

fn decode_samples(package: &Path, wanted: usize, accept: fn(&[u8]) -> bool) -> usize {
    let pak = Pak::open(package).expect("container opens");
    let mut decoded = 0usize;
    for index in 0..pak.entry_count() {
        if decoded == wanted {
            break;
        }
        let Ok(bytes) = pak.entry_bytes(index) else {
            continue;
        };
        if !accept(&bytes) {
            continue;
        }
        let image = cz::decode(&bytes).unwrap_or_else(|error| {
            panic!("{} entry {index}: {error}", package.display());
        });
        assert_eq!((image.width, image.height), header_size(&bytes));
        assert_eq!(
            image.pixels.len(),
            image.width as usize * image.height as usize * 4
        );
        assert!(
            image
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[..3] != [0, 0, 0]),
            "{} entry {index} decoded to a black frame",
            package.display()
        );
        decoded += 1;
    }
    assert_eq!(
        decoded,
        wanted,
        "{} carries at least {wanted} matching images",
        package.display()
    );
    decoded
}

fn is_indexed(bytes: &[u8]) -> bool {
    matches!(
        CzVersion::from_magic(bytes),
        Some(CzVersion::Cz1 | CzVersion::Cz2)
    )
}

fn is_truecolor(bytes: &[u8]) -> bool {
    matches!(
        CzVersion::from_magic(bytes),
        Some(CzVersion::Cz0 | CzVersion::Cz3 | CzVersion::Cz4)
    )
}

fn header_size(bytes: &[u8]) -> (u32, u32) {
    let header = cz::parse_header(bytes).expect("image header parses");
    (u32::from(header.width), u32::from(header.height))
}

fn collect_packages(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() && depth > 1 => collect_packages(&path, depth - 1, out),
            Ok(kind) if kind.is_file() && is_package(&path) => out.push(path),
            _ => {}
        }
    }
}

fn count_packages(dir: &Path, depth: usize) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };

    let mut count = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() && depth > 1 => count += count_packages(&path, depth - 1),
            Ok(kind) if kind.is_file() && is_package(&path) => count += 1,
            _ => {}
        }
    }
    count
}
fn is_package(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pak"))
}

/// Locate a package by file name anywhere in the first two levels below
/// `files/`, so the test does not hard-code the directory layout.
fn find_package(dir: &Path, name: &str) -> Option<PathBuf> {
    let mut packages = Vec::new();
    collect_packages(dir, 2, &mut packages);
    packages.into_iter().find(|package| {
        package
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|file| file.eq_ignore_ascii_case(name))
    })
}
