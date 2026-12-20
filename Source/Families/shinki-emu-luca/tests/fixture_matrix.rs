//! Synthetic multi-profile regression matrix for the generic engine path.
//!
//! Every profile builds a self-contained archive whose dimensions vary across
//! boot-logo counts, title assets and menu shapes, choice-branch styles,
//! resolutions and languages, entry script names and package positions, and
//! the presence of native system data. Each profile is driven through the same
//! injected-clock session flow and records deterministic frame hashes and an
//! interaction trace, so a layout or dispatch regression fails this test
//! instead of silently drifting.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use shinki_emu_abi as abi;
use shinki_emu_luca::audio::output::AudioDevice;
use shinki_emu_luca::config::GlobalConfig;
use shinki_emu_luca::discovery::{
    BootConfig, EntryReason, discover_boot_script_with,
};
use shinki_emu_luca::exe::EngineProfile;
use shinki_emu_luca::fixtures::{
    Instr, PakEntry, PakPlan, build_pak, cz0_pixels, message_instruction, rects_cz0,
    script as encode_script, select_instruction,
};
use shinki_emu_luca::profile::ResourceIndex;
use shinki_emu_luca::save::Directories;
use shinki_emu_luca::save::manager::SaveDataManager;
use shinki_emu_luca::save::native::{
    self as native_save, CompressionKind, NATIVE_THUMBNAIL_HEIGHT, NATIVE_THUMBNAIL_WIDTH,
    NativeInfo, NativeSlotImport, NativeSlotWrite, NativeWriteOptions,
};
use shinki_emu_luca::save::system::{SystemDataStore, SystemSaveData};
use shinki_emu_luca::scene::canvas::Canvas;
use shinki_emu_luca::scene::capture::frame_hash;
use shinki_emu_luca::script::profile::ScriptProfile;
use shinki_emu_luca::session::{RuntimePhase, RuntimeWait, Session};
use shinki_emu_luca::ui::{HudAction, UiPack};
use shinki_emu_luca::vm::exec::Clock;

const PACKAGE_FLAGS: u32 = 0x0103_0603;
const PACKAGE_BLOCK: u32 = 256;
const MATRIX_TASKS: [&str; 7] = [
    "TitleMenu",
    "MessageLog",
    "LogVoice",
    "SystemMenu",
    "SaveLoad",
    "CGGallery",
    "VoiceCollection",
];
const GALLERY_TEMPLATES: [&str; 1] = ["cgtest_ch%02d_%03d"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum MenuStyle {
    Horizontal,
    Grid,
}

struct Profile {
    tag: &'static str,
    width: u32,
    height: u32,
    language: &'static str,
    logos: usize,
    menu_style: MenuStyle,
    routes: &'static [&'static str],
    select_states: usize,
    package: &'static str,
    entry_name: &'static str,
    entry_index: usize,
    with_system_data: bool,
    gallery_assets: bool,
    audio_assets: bool,
}

const PROFILES: [Profile; 6] = [
    Profile {
        tag: "zero-ja-h",
        width: 640,
        height: 360,
        language: "ja",
        logos: 0,
        menu_style: MenuStyle::Horizontal,
        routes: &["SaveLoad"],
        select_states: 2,
        package: "story/opening.PAK",
        entry_name: "boot_main",
        entry_index: 0,
        with_system_data: false,
        gallery_assets: false,
        audio_assets: false,
    },
    Profile {
        tag: "two-en-grid",
        width: 1280,
        height: 720,
        language: "en",
        logos: 2,
        menu_style: MenuStyle::Grid,
        routes: &["SaveLoad", "Options", "CGGallery"],
        select_states: 3,
        package: "flow/first.PAK",
        entry_name: "main",
        entry_index: 1,
        with_system_data: true,
        gallery_assets: true,
        audio_assets: false,
    },
    Profile {
        tag: "three-zc-h",
        width: 640,
        height: 360,
        language: "zc",
        logos: 3,
        menu_style: MenuStyle::Horizontal,
        routes: &["SaveLoad", "Options", "VoiceCollection"],
        select_states: 4,
        package: "nested/deep/chapter.PAK",
        entry_name: "entry",
        entry_index: 2,
        with_system_data: true,
        gallery_assets: false,
        audio_assets: true,
    },
    Profile {
        tag: "two-ja-grid",
        width: 1280,
        height: 720,
        language: "ja",
        logos: 2,
        menu_style: MenuStyle::Grid,
        routes: &["SaveLoad", "VoiceCollection"],
        select_states: 4,
        package: "story/start.PAK",
        entry_name: "opening",
        entry_index: 0,
        with_system_data: false,
        gallery_assets: false,
        audio_assets: true,
    },
    Profile {
        tag: "zero-zc-grid",
        width: 1280,
        height: 720,
        language: "zc",
        logos: 0,
        menu_style: MenuStyle::Grid,
        routes: &["Options", "CGGallery", "VoiceCollection"],
        select_states: 2,
        package: "flow/second.PAK",
        entry_name: "start",
        entry_index: 1,
        with_system_data: true,
        gallery_assets: true,
        audio_assets: true,
    },
    Profile {
        tag: "three-en-h",
        width: 640,
        height: 360,
        language: "en",
        logos: 3,
        menu_style: MenuStyle::Horizontal,
        routes: &["Options", "CGGallery"],
        select_states: 3,
        package: "entry/main.PAK",
        entry_name: "boot0",
        entry_index: 0,
        with_system_data: false,
        gallery_assets: true,
        audio_assets: false,
    },
];

struct Golden {
    tag: &'static str,
    frames: u64,
    trace: u64,
}

const GOLDENS: [Golden; 6] = [
    Golden { tag: "zero-ja-h", frames: 0x2b51_f28c_6105_2a07, trace: 0x3db7_f629_faad_b2f7 },
    Golden { tag: "two-en-grid", frames: 0x8ad4_1ee0_94b0_46e9, trace: 0x6ec4_2b2c_2059_929e },
    Golden { tag: "three-zc-h", frames: 0xbb18_da99_b694_140d, trace: 0xcb61_1f75_af7d_47e5 },
    Golden { tag: "two-ja-grid", frames: 0x01d1_b2ee_8cbd_5c65, trace: 0x9b7f_24ea_7401_f511 },
    Golden { tag: "zero-zc-grid", frames: 0xa531_aae2_7266_0962, trace: 0x9b21_caf3_0f98_5759 },
    Golden { tag: "three-en-h", frames: 0xfec7_6c8b_71af_0db7, trace: 0xf172_3e1b_c0bb_9608 },
];

const GOLDEN_MATRIX_DIGEST: u64 = 0x55b6_656f_872d_7cae;

struct FakeClock(Arc<AtomicU64>);

impl Clock for FakeClock {
    fn now_micros(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn fnv1a_lines(lines: &[String]) -> u64 {
    let joined = lines.join("\n");
    fnv1a(joined.as_bytes())
}

fn fnv1a_u64s(values: &[u64]) -> u64 {
    let mut bytes = Vec::with_capacity(values.len() * 8);
    for value in values {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    fnv1a(&bytes)
}

fn temp_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "shinki-luca-matrix-{}-{}-{tag}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |value| value.as_nanos())
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("matrix root");
    root
}

fn write_package(root: &Path, relative: &str, id_start: u32, entries: Vec<PakEntry>) {
    let bytes = build_pak(&PakPlan {
        flags: PACKAGE_FLAGS,
        block_size: PACKAGE_BLOCK,
        id_start,
        subdir: None,
        entries,
    });
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("package parent");
    }
    fs::write(path, bytes).expect("package written");
}

fn solid(width: u16, height: u16, rgba: [u8; 4]) -> Vec<u8> {
    cz0_pixels(width, height, move |_, _| rgba)
}

fn menu_sheet(style: MenuStyle, items: usize, unit: u16, seed: u16) -> Vec<u8> {
    match style {
        MenuStyle::Horizontal => {
            let width = 320 * unit;
            let height = 40 * unit;
            let mut rects = Vec::with_capacity(items);
            for item in 0..items {
                let x0 = (10 + item as u16 * 70) * unit;
                let x1 = x0 + 40 * unit;
                let color = [
                    230u8.saturating_sub((seed * 17) as u8),
                    236,
                    248,
                    255,
                ];
                rects.push((x0, x1, 8 * unit, 20 * unit, color));
            }
            rects_cz0(width, height, &rects)
        }
        MenuStyle::Grid => {
            let width = 160 * unit;
            let height = (10 + items as u16 * 30) * unit;
            let mut rects = Vec::with_capacity(items * 2);
            for row in 0..items {
                let y0 = (10 + row as u16 * 30) * unit;
                let y1 = y0 + 12 * unit;
                rects.push((
                    10 * unit,
                    40 * unit,
                    y0,
                    y1,
                    [220u8, 225, 240, 255],
                ));
                rects.push((
                    70 * unit,
                    140 * unit,
                    y0,
                    y1,
                    [110u8.saturating_add((seed * 11) as u8), 150, 210, 255],
                ));
            }
            rects_cz0(width, height, &rects)
        }
    }
}

fn select_sheet(states: usize, unit: u16, seed: u16) -> Vec<u8> {
    let palette = [
        [220u8, 220, 240, 255],
        [20u8, 40, 90, 255],
        [240u8, 200, 60, 255],
        [120u8, 150, 180, 255],
    ];
    let sheet_width = 320 * unit;
    let sheet_height = (states as u16 * 50) * unit;
    let mut rects = Vec::with_capacity(states);
    for state in 0..states {
        let y0 = (5 + state as u16 * 50) * unit;
        let y1 = y0 + 40 * unit;
        let mut color = palette[state % palette.len()];
        color[0] = color[0].saturating_add((seed * 9) as u8);
        color[2] = color[2].saturating_sub((seed * 7) as u8);
        rects.push((20 * unit, sheet_width - 20 * unit, y0, y1, color));
    }
    rects_cz0(sheet_width, sheet_height, &rects)
}

fn system_menu_grid(cell: u16, shade: u8) -> Vec<u8> {
    let columns = 5u16;
    let counts = [5u16, 4u16];
    let width = columns * cell;
    let height = 4 * cell;
    let mut pixels = vec![[0u8; 4]; usize::from(width) * usize::from(height)];
    for (group, count) in counts.iter().enumerate() {
        for state in 0..2u16 {
            let row = group as u16 * 2 + state;
            for column in 0..*count {
                let color = if state == 0 {
                    [70 + shade, 80, 100, 255]
                } else {
                    [210, 110 + shade, 60, 255]
                };
                let x0 = column * cell + 4;
                let y0 = row * cell + 4;
                for y in y0..y0 + cell - 8 {
                    for x in x0..x0 + cell - 8 {
                        pixels[usize::from(y) * usize::from(width) + usize::from(x)] = color;
                    }
                }
            }
        }
    }
    cz0_pixels(width, height, move |x, y| {
        pixels[usize::from(y) * usize::from(width) + usize::from(x)]
    })
}

fn gallery_table_bytes() -> Vec<u8> {
    let words: Vec<u16> = vec![
        0, 0, 0, 2, 2, 3, 100, 0xFFFF, 102, 0, 0, 0, 2, 103, 104, 0, 0, 1, 2, 101, 105, 100,
        0, 6, 0, 1, 2, 3, 4, 5,
    ];
    let mut out = Vec::with_capacity(words.len() * 2);
    for word in words {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out
}

fn voice_param_bytes() -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    for name in ["Alpha", "Beta"] {
        out.extend_from_slice(name.as_bytes());
        out.push(0);
    }
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&4u32.to_le_bytes());
    out.extend_from_slice(&[0u8, 1, 0, 0]);
    out.extend_from_slice(&4u32.to_le_bytes());
    out.extend_from_slice(&[1u8, 2, 1, 2]);
    out.extend_from_slice(&8u32.to_le_bytes());
    for _ in 0..4 {
        out.extend_from_slice(&0u16.to_le_bytes());
    }
    out.extend_from_slice(&55001u32.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&[0xAA, 0xBB]);
    out
}

fn voice_sheet() -> Vec<u8> {
    cz0_pixels(64, 16, |x, _| {
        if x < 28 || (36..64).contains(&x) {
            [200, 200, 200, 255]
        } else {
            [0, 0, 0, 0]
        }
    })
}

fn thumbnail_canvas() -> Canvas {
    let mut canvas = Canvas::new(NATIVE_THUMBNAIL_WIDTH, NATIVE_THUMBNAIL_HEIGHT)
        .expect("thumbnail canvas");
    for (index, pixel) in canvas.pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let value = (index % 251) as u8;
        pixel[0] = value;
        pixel[1] = value.wrapping_add(17);
        pixel[2] = value.wrapping_mul(3);
        pixel[3] = 255;
    }
    canvas
}

fn populate_system_data(savedata: &Path) {
    fs::create_dir_all(savedata).expect("savedata directory");
    let manual_body = b"MATRIX-MANUAL-SLOT-ONE\x00\x01\x02";
    let encoded = native_save::encode_savedata(manual_body, CompressionKind::Lzw)
        .expect("manual container");
    let container = native_save::parse_savedata(&encoded).expect("manual report");
    let manual = NativeSlotImport {
        slot: 1,
        container,
        info: Some(NativeInfo {
            kind: native_save::NativeInfoKind::Compact,
            texts: vec![
                "SLOT ONE".to_string(),
                "CHAPTER 1".to_string(),
                "PREVIEW".to_string(),
            ],
            capacities: vec![128, 128, 1024],
            trailer: [2026, 12, 18, 1, 2, 3, 4, 0],
            padding_nonzero: 0,
            declared_len: 1296,
            group_count: 0,
            version: None,
        }),
        thumbnail: None,
    };
    let draft = NativeSlotWrite::from_import(&manual);
    native_save::write_slot(savedata, &draft, NativeWriteOptions::default())
        .expect("manual slot written");

    let system_body = b"MATRIX-SYSTEM-SLOT-ZERO\x00\xaa\xbb";
    let encoded = native_save::encode_savedata(system_body, CompressionKind::Raw)
        .expect("system container");
    let container = native_save::parse_savedata(&encoded).expect("system report");
    let png = native_save::encode_thumbnail(&thumbnail_canvas()).expect("thumbnail encode");
    let thumbnail = native_save::decode_thumbnail(&png).expect("thumbnail decode");
    let system = SystemSaveData {
        slot: 0,
        container,
        info: Some(NativeInfo {
            kind: native_save::NativeInfoKind::Compact,
            texts: vec![
                "SYSTEM".to_string(),
                "SYSTEM LABEL".to_string(),
                String::new(),
            ],
            capacities: vec![128, 128, 1024],
            trailer: [2026, 12, 18, 0, 0, 0, 0, 1],
            padding_nonzero: 0,
            declared_len: 1296,
            group_count: 0,
            version: None,
        }),
        thumbnail: Some(thumbnail),
    };
    let mut store = SystemDataStore::new(Some(system));
    assert!(store.mark_cleared());
    assert!(store.unlock_gallery(101));
    assert!(store.set_voice_favorite(99999, true));
    store
        .persist(savedata, NativeWriteOptions::default())
        .expect("system data written");
}

fn build_profile_archive(profile: &Profile, index: usize, root: &Path) {
    let unit = u16::try_from(profile.width / 640).expect("matrix unit fits u16");
    let width = u16::try_from(profile.width).expect("matrix width fits u16");
    let height = u16::try_from(profile.height).expect("matrix height fits u16");
    let base = index as u8 * 13;
    let background = [20 + base, 40 + base / 2, 80 + base / 3, 255];
    let background_en = [30 + base, 75, 110, 255];
    let background_zc = [60 + base, 50, 140, 255];

    let menu_items = 1 + profile.routes.len();
    let mut title_entries = vec![
        PakEntry::new("title_bg", solid(width, height, background)),
        PakEntry::new("title_bg_en", solid(width, height, background_en)),
        PakEntry::new("title_bg_zc", solid(width, height, background_zc)),
        PakEntry::new("title_logo", solid(80 * unit, 32 * unit, [230, 230, 230, 255])),
        PakEntry::new(
            "title_menu",
            menu_sheet(profile.menu_style, menu_items, unit, 0),
        ),
        PakEntry::new(
            "title_menu_en",
            menu_sheet(profile.menu_style, menu_items, unit, 1),
        ),
        PakEntry::new(
            "title_menu_zc",
            menu_sheet(profile.menu_style, menu_items, unit, 2),
        ),
    ];
    for logo in 0..profile.logos {
        let color = [
            12 + (logo as u8 * 40),
            44 + (logo as u8 * 30),
            88 + (logo as u8 * 20),
            255,
        ];
        title_entries.push(PakEntry::new(
            format!("logo{logo}"),
            solid(width, height, color),
        ));
    }
    write_package(root, "ui/title.PAK", 10 + index as u32 * 10, title_entries);

    let select_entries = vec![
        PakEntry::new(
            format!("SELECT_{}", profile.width),
            select_sheet(profile.select_states, unit, 0),
        ),
        PakEntry::new(
            format!("SELECT_{}_en", profile.width),
            select_sheet(profile.select_states, unit, 1),
        ),
        PakEntry::new(
            format!("SELECT_{}_zc", profile.width),
            select_sheet(profile.select_states, unit, 2),
        ),
    ];
    write_package(root, "parts/select.PAK", 1000, select_entries);

    let button_size = (20 * unit, 10 * unit);
    let button_colors = [
        ("hud_skip", [200, 40, 40, 255]),
        ("hud_auto", [40, 200, 40, 255]),
        ("hud_voice", [40, 40, 200, 255]),
        ("hud_system", [200, 200, 40, 255]),
        ("hud_backlog", [40, 200, 200, 255]),
        ("hud_save", [200, 40, 200, 255]),
        ("hud_load", [200, 120, 40, 255]),
        ("hud_close", [120, 120, 120, 255]),
    ];
    let mut hud_entries = Vec::new();
    for (name, color) in button_colors {
        hud_entries.push(PakEntry::new(
            format!("{name}_{}", profile.width),
            solid(button_size.0, button_size.1, color),
        ));
    }
    write_package(root, "parts/hud.PAK", 2000, hud_entries);
    write_package(
        root,
        "parts/system.PAK",
        3000,
        vec![
            PakEntry::new("systemmenu", system_menu_grid(64 * unit, 0)),
            PakEntry::new("systemmenuen", system_menu_grid(72 * unit, 30)),
            PakEntry::new("manual01", solid(160 * unit, 90 * unit, [90, 100, 120, 255])),
        ],
    );
    write_package(
        root,
        "parts/backlog.PAK",
        4000,
        vec![
            PakEntry::new(
                format!("BackLogBar_{}", profile.width),
                solid(32 * unit, 40 * unit, [180, 180, 180, 255]),
            ),
            PakEntry::new("backlog_texture", solid(width, height, [18, 22, 30, 255])),
        ],
    );
    write_package(
        root,
        "font/font.PAK",
        4500,
        vec![
            PakEntry::new(
                "info16",
                shinki_emu_luca::fixtures::metrics_table(16, &[[0, 16, 0]; 4], &[], &[]),
            ),
            PakEntry::new(
                "gothic16",
                cz0_pixels(34, 35, |x, y| {
                    if (x + y) % 5 == 0 {
                        [250, 250, 250, 255]
                    } else {
                        [250, 250, 250, 0]
                    }
                }),
            ),
        ],
    );

    if profile.audio_assets {
        write_package(
            root,
            "audio/skin.PAK",
            5000,
            vec![
                PakEntry::new("_voice_param", voice_param_bytes()),
                PakEntry::new("_char_volume", vec![1, 0, 0, 0, 0, 0, 0, 0]),
                PakEntry::new("record_bg", solid(320, 180, [25, 30, 40, 255])),
                PakEntry::new("record_frame1", solid(272, 12, [40, 50, 60, 255])),
                PakEntry::new("record_frame2", solid(272, 12, [60, 70, 80, 255])),
                PakEntry::new("record_number1", solid(30, 12, [90, 90, 90, 255])),
                PakEntry::new("record_number2", solid(30, 12, [150, 150, 150, 255])),
                PakEntry::new("voice_icon", voice_sheet()),
                PakEntry::new("speaker", solid(24, 24, [240, 240, 240, 255])),
                PakEntry::new("music_icon", solid(8, 8, [200, 100, 50, 255])),
                PakEntry::new("music_shadow", solid(40, 8, [10, 10, 10, 255])),
            ],
        );
        let music = build_pak(&PakPlan {
            flags: PACKAGE_FLAGS,
            block_size: PACKAGE_BLOCK,
            id_start: 100001,
            subdir: None,
            entries: vec![
                PakEntry::new("first", b"OggS-first".to_vec()),
                PakEntry::new("second", b"OggS-second".to_vec()),
            ],
        });
        let music_path = root.join("music").join("MUSIC.PAK");
        fs::create_dir_all(music_path.parent().expect("music parent")).expect("music dir");
        fs::write(music_path, music).expect("music package");
    }

    if profile.gallery_assets {
        write_package(
            root,
            "image/gallery.PAK",
            6000,
            vec![
                PakEntry::new("_cggallery", gallery_table_bytes()),
                PakEntry::new("CGTEST_CH01_001", solid(48, 27, [10, 20, 30, 255])),
                PakEntry::new("CGTEST_CH01_002", solid(48, 27, [20, 20, 30, 255])),
                PakEntry::new("CGTEST_CH01_003", solid(48, 27, [30, 20, 30, 255])),
                PakEntry::new("CGTEST_CH02_001", solid(48, 27, [40, 20, 30, 255])),
                PakEntry::new("CGTEST_CH02_002", solid(48, 27, [50, 20, 30, 255])),
                PakEntry::new("extra_bg", solid(320, 180, [8, 12, 20, 255])),
                PakEntry::new("extra_closed", solid(80, 50, [70, 30, 30, 255])),
                PakEntry::new("extra_cursor", solid(84, 54, [240, 240, 240, 255])),
            ],
        );
    }

    let script_bytes = encode_script(&[
        message_instruction(["こんにちは", "Hello", "你好"], 1),
        select_instruction(6001, ["はい$dいいえ", "Yes$dNo", "是$d否"]),
        Instr::new(25, 0, Vec::new()),
    ]);
    let entry_count = 4usize;
    let mut script_entries = Vec::with_capacity(entry_count);
    for entry in 0..entry_count {
        if entry == profile.entry_index {
            script_entries.push(PakEntry::new(profile.entry_name, script_bytes.clone()));
        } else {
            script_entries.push(PakEntry::new(
                format!("fill_{entry}"),
                format!("filler-metadata-{entry}").into_bytes(),
            ));
        }
    }
    write_package(root, profile.package, 7000 + index as u32, script_entries);

    if profile.with_system_data {
        populate_system_data(&root.join("savedata"));
    }
}

fn poll_frame(
    session: &Session,
    now: &Arc<AtomicU64>,
    time: &mut u64,
    epoch: u64,
) -> u64 {
    *time = time.saturating_add(16_667);
    now.store(*time, Ordering::Release);
    let surface = session
        .frame(abi::FrameIdentity::default())
        .expect("frame poll succeeds");
    assert_eq!(surface.state, abi::FRAME_READY);
    let width = surface.info.raster.width;
    let height = surface.info.raster.height;
    let lease = unsafe { abi::CpuFrame::adopt(surface, epoch) }.expect("lease is valid");
    let canvas = Canvas {
        width,
        height,
        pixels: lease.pixels().to_vec(),
    };
    drop(lease);
    session.release_frame();
    frame_hash(&canvas)
}

fn key_event(name: &'static str) -> abi::InputEvent {
    abi::InputEvent {
        kind: abi::INPUT_KEY,
        pressed: 1,
        repeat: 0,
        button: 0,
        physical_key: abi::Bytes::from_static(name.as_bytes()),
        logical_key: abi::Bytes::from_static(name.as_bytes()),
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
    }
}

fn pointer_event(x: f64, y: f64) -> abi::InputEvent {
    abi::InputEvent {
        kind: abi::INPUT_POINTER_BUTTON,
        pressed: 1,
        repeat: 0,
        button: abi::BUTTON_PRIMARY,
        physical_key: abi::Bytes::from_static(b""),
        logical_key: abi::Bytes::from_static(b""),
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
}

fn run_profile(profile: &Profile, index: usize) -> (u64, u64, Vec<String>) {
    let root = temp_root(profile.tag);
    build_profile_archive(profile, index, &root);

    let mut config = GlobalConfig::with_frame(profile.width, profile.height)
        .with_language(profile.language);
    config.text.font_size = Some(16);
    let templates: &[&str] = if profile.gallery_assets {
        &GALLERY_TEMPLATES
    } else {
        &[]
    };
    let engine = EngineProfile::fixture_title_audio_profile(
        &[],
        profile.routes,
        &MATRIX_TASKS,
        &["Vendor"],
        templates,
    );

    let disk_index = ResourceIndex::open(&root).expect("resource index opens");
    let pack = UiPack::load_with_config(&disk_index, &config, Some(&engine));
    assert_eq!(
        pack.boot_logo.entries.len(),
        profile.logos,
        "{} boot logo count",
        profile.tag
    );
    let title = pack.title.as_ref().expect("title screen discovered");
    let menu_items = 1 + profile.routes.len();
    assert_eq!(title.items.len(), menu_items, "{} title items", profile.tag);
    let menu = title.menu.as_ref().expect("title menu sheet");
    match profile.menu_style {
        MenuStyle::Horizontal => {
            assert!(menu.selection_box, "{} horizontal menu", profile.tag);
            assert!(menu.items.iter().all(|item| item.selected.is_none()));
        }
        MenuStyle::Grid => {
            assert!(!menu.selection_box, "{} grid menu", profile.tag);
            assert!(menu.items.iter().all(|item| item.selected.is_some()));
        }
    }
    let expected_background = match profile.language {
        "en" => "title_bg_en",
        "zc" => "title_bg_zc",
        _ => "title_bg",
    };
    assert_eq!(
        title.background_name.as_deref(),
        Some(expected_background),
        "{} localized title background",
        profile.tag
    );
    let route_labels: Vec<String> = title.menu_routes.iter().map(|route| route.label()).collect();
    let mut expected_routes = vec!["start".to_string()];
    expected_routes.extend(profile.routes.iter().map(|route| (*route).to_string()));
    assert_eq!(route_labels, expected_routes, "{} route mapping", profile.tag);
    assert!(pack.select.has_sheet(), "{} select sheet", profile.tag);
    assert_eq!(
        pack.select.diagnostics.states, profile.select_states,
        "{} select states",
        profile.tag
    );

    let savedata = root.join("savedata");
    if profile.with_system_data {
        let manager = SaveDataManager::load(&savedata).expect("system data loads");
        assert!(manager.native_slots().contains_key(&0), "system slot 000");
        assert!(manager.native_slots().contains_key(&1), "manual slot 001");
        assert!(manager.store().is_cleared());
        assert!(manager.store().gallery_unlocked(101));
        assert!(manager.store().voice_favorite(99999));
    } else {
        assert!(
            !savedata.exists(),
            "{} profile starts without system data",
            profile.tag
        );
    }

    let script_profile = ScriptProfile::default();
    let discovery = discover_boot_script_with(
        &root,
        &script_profile,
        Some(&engine),
        &BootConfig::default(),
    );
    let boot = discovery.script.clone().expect("boot script discovered");
    let package_label = profile
        .package
        .rsplit_once('.')
        .map_or(profile.package, |(stem, _)| stem);
    assert_eq!(boot.package, package_label, "{} script package", profile.tag);
    assert_eq!(boot.name, profile.entry_name, "{} entry name", profile.tag);
    assert_eq!(boot.entry, profile.entry_index, "{} entry index", profile.tag);
    let by_name = discover_boot_script_with(
        &root,
        &script_profile,
        Some(&engine),
        &BootConfig::default()
            .with_package(boot.package.clone())
            .with_entry(profile.entry_name),
    );
    assert_eq!(by_name.entry_reason, Some(EntryReason::Config));
    assert_eq!(
        by_name.script.expect("configured name selects").entry,
        profile.entry_index
    );
    let by_index = discover_boot_script_with(
        &root,
        &script_profile,
        Some(&engine),
        &BootConfig::default()
            .with_package(boot.package.clone())
            .with_entry(format!("#{}", profile.entry_index)),
    );
    assert_eq!(by_index.entry_reason, Some(EntryReason::Config));
    assert_eq!(
        by_index.script.expect("configured index selects").entry,
        profile.entry_index
    );

    let resources = Arc::new(std::sync::Mutex::new(
        ResourceIndex::open(&root).expect("session resource index"),
    ));
    let epoch = 31 + index as u64;
    let now = Arc::new(AtomicU64::new(0));
    let session = Session::with_clock_and_audio(
        epoch,
        FakeClock(Arc::clone(&now)),
        AudioDevice::Null,
    )
    .with_directories(Directories {
        save_directory: savedata.clone(),
        cache_directory: None,
        data_directory: None,
    });
    session.attach_boot_script_with_config(
        resources,
        boot,
        script_profile,
        Some(&engine),
        Some(config.clone()),
    );

    let mut time = 0u64;
    let mut frames = Vec::new();
    let mut trace = Vec::new();
    trace.push(format!(
        "profile={} size={}x{} language={} logos={} menu_items={} states={} system={} package={} entry={}#{}",
        profile.tag,
        profile.width,
        profile.height,
        profile.language,
        profile.logos,
        menu_items,
        profile.select_states,
        usize::from(profile.with_system_data),
        package_label,
        profile.entry_name,
        profile.entry_index
    ));
    trace.push(format!("background={expected_background}"));

    let title_hash;
    if profile.logos > 0 {
        let first = poll_frame(&session, &now, &mut time, epoch);
        frames.push(first);
        assert_eq!(session.diagnostics().phase, RuntimePhase::Boot);
        trace.push(format!("boot_logos={}", session.diagnostics().ui.map_or(0, |ui| ui.boot_logos)));
        let mut guard = 0;
        while session.diagnostics().phase == RuntimePhase::Boot && guard < 400 {
            session
                .input(&[key_event("Enter")])
                .expect("skip boot logo");
            let hash = poll_frame(&session, &now, &mut time, epoch);
            frames.push(hash);
            guard += 1;
        }
        assert_ne!(
            session.diagnostics().phase,
            RuntimePhase::Boot,
            "{} boot logos finish",
            profile.tag
        );
        title_hash = poll_frame(&session, &now, &mut time, epoch);
        frames.push(title_hash);
        trace.push(format!("boot_polls={guard}"));
    } else {
        title_hash = poll_frame(&session, &now, &mut time, epoch);
        frames.push(title_hash);
    }
    assert_eq!(session.diagnostics().phase, RuntimePhase::Title);
    assert_eq!(session.diagnostics().title_items, menu_items);
    trace.push(format!("title_hash={title_hash:016x}"));

    let mut selection = 0usize;
    for (route_index, route) in profile.routes.iter().enumerate() {
        let target = route_index + 1;
        while selection != target {
            session
                .input(&[key_event("ArrowRight")])
                .expect("move title selection");
            let _ = poll_frame(&session, &now, &mut time, epoch);
            selection = (selection + 1) % menu_items;
        }
        session
            .input(&[key_event("Enter")])
            .expect("activate title route");
        let open_hash = poll_frame(&session, &now, &mut time, epoch);
        frames.push(open_hash);
        let diagnostics = session.diagnostics();
        assert_eq!(diagnostics.phase, RuntimePhase::Title);
        assert_eq!(diagnostics.title_menu_action.as_deref(), Some(*route));
        assert_eq!(diagnostics.title_pending_task.as_deref(), Some(*route));
        match *route {
            "SaveLoad" => {
                assert!(diagnostics.save_ui_open, "{} SaveLoad opens", profile.tag);
                trace.push(format!(
                    "route=SaveLoad mode={} occupied={} slots={} hash={open_hash:016x}",
                    diagnostics.save_ui_mode.unwrap_or("none"),
                    diagnostics.save_ui_occupied,
                    diagnostics.save_ui_slots
                ));
            }
            "Options" => {
                assert!(diagnostics.options_open, "{} Options opens", profile.tag);
                trace.push(format!(
                    "route=Options page={} pages={} items={} hash={open_hash:016x}",
                    diagnostics.options_page,
                    diagnostics.options_pages,
                    diagnostics.options_items
                ));
            }
            "CGGallery" => {
                assert!(diagnostics.gallery_open, "{} CGGallery opens", profile.tag);
                trace.push(format!(
                    "route=CGGallery mode={} pages={} items={} unlocked={} locked={} hash={open_hash:016x}",
                    diagnostics.gallery_mode.unwrap_or("none"),
                    diagnostics.gallery_pages,
                    diagnostics.gallery_items,
                    diagnostics.gallery_unlocked,
                    diagnostics.gallery_locked
                ));
            }
            "VoiceCollection" => {
                assert!(
                    diagnostics.voice_open,
                    "{} VoiceCollection opens",
                    profile.tag
                );
                trace.push(format!(
                    "route=VoiceCollection voices={} favorites={} character={:?} hash={open_hash:016x}",
                    diagnostics.voice_voices,
                    diagnostics.voice_favorites,
                    diagnostics.voice_character
                ));
                session
                    .input(&[key_event("ArrowDown")])
                    .expect("move voice focus");
                let _ = poll_frame(&session, &now, &mut time, epoch);
                session
                    .input(&[key_event("KeyF")])
                    .expect("toggle voice favorite");
                let favorite_hash = poll_frame(&session, &now, &mut time, epoch);
                frames.push(favorite_hash);
                let after = session.diagnostics();
                assert_eq!(after.voice_focus, 1);
                assert!(after.voice_favorites_added >= 1);
                trace.push(format!(
                    "voice_favorite favorites={} added={} removed={} saves={} errors={} hash={favorite_hash:016x}",
                    after.voice_favorites,
                    after.voice_favorites_added,
                    after.voice_favorites_removed,
                    after.audio_ui_saves,
                    after.audio_ui_errors
                ));
            }
            other => panic!("unhandled matrix route {other}"),
        }
        session
            .input(&[key_event("Escape")])
            .expect("close route overlay");
        let close_hash = poll_frame(&session, &now, &mut time, epoch);
        frames.push(close_hash);
        let closed = session.diagnostics();
        assert_eq!(closed.phase, RuntimePhase::Title);
        match *route {
            "SaveLoad" => assert!(!closed.save_ui_open),
            "Options" => assert!(!closed.options_open),
            "CGGallery" => assert!(!closed.gallery_open),
            "VoiceCollection" => assert!(!closed.voice_open),
            _ => {}
        }
        trace.push(format!("route_close={route} hash={close_hash:016x}"));
    }

    while selection != 0 {
        session
            .input(&[key_event("ArrowRight")])
            .expect("wrap title selection");
        let _ = poll_frame(&session, &now, &mut time, epoch);
        selection = (selection + 1) % menu_items;
    }

    session
        .input(&[key_event("Enter")])
        .expect("start game");
    let mut guard = 0;
    let scenario_hash = loop {
        let hash = poll_frame(&session, &now, &mut time, epoch);
        guard += 1;
        let diagnostics = session.diagnostics();
        if diagnostics.phase == RuntimePhase::Scenario && diagnostics.window_visible {
            break hash;
        }
        assert!(
            guard < 400,
            "{} game start reaches the message window",
            profile.tag
        );
    };
    frames.push(scenario_hash);
    let scenario = session.diagnostics();
    assert_eq!(scenario.waiting, RuntimeWait::Message);
    trace.push(format!("scenario_hash={scenario_hash:016x}"));

    let window = pack.message_window.layout(&config, 0, None);
    let hud_layout = pack.hud.layout(&config, Some(&window));
    let menu_button = hud_layout.button(HudAction::Menu).expect("HUD menu button");
    let click_x = f64::from(menu_button.rect.x) + f64::from(menu_button.rect.width) / 2.0;
    let click_y = f64::from(menu_button.rect.y) + f64::from(menu_button.rect.height) / 2.0;
    session
        .input(&[pointer_event(click_x, click_y)])
        .expect("click HUD menu");
    let menu_hash = poll_frame(&session, &now, &mut time, epoch);
    frames.push(menu_hash);
    let menu_open = session.diagnostics();
    assert!(menu_open.system_menu_open, "{} system menu opens", profile.tag);
    assert_eq!(menu_open.system_menu_items, 9);
    trace.push(format!(
        "system_menu items={} hash={menu_hash:016x}",
        menu_open.system_menu_items
    ));
    for _ in 0..4 {
        session
            .input(&[key_event("ArrowDown")])
            .expect("move system menu focus");
        let _ = poll_frame(&session, &now, &mut time, epoch);
    }
    session
        .input(&[key_event("Enter")])
        .expect("request back to title");
    let confirm_hash = poll_frame(&session, &now, &mut time, epoch);
    frames.push(confirm_hash);
    assert_eq!(
        session.diagnostics().system_menu_confirm,
        Some("back_to_title")
    );
    session
        .input(&[key_event("Enter")])
        .expect("confirm back to title");
    let return_hash = poll_frame(&session, &now, &mut time, epoch);
    frames.push(return_hash);
    let returned = session.diagnostics();
    assert_eq!(returned.phase, RuntimePhase::Title);
    assert_eq!(returned.back_to_title, 1);
    assert_eq!(returned.system_menu_last_action, Some("back_to_title"));
    trace.push(format!(
        "back_to_title={} confirm_hash={confirm_hash:016x} return_hash={return_hash:016x}",
        returned.back_to_title
    ));

    session
        .input(&[key_event("Enter")])
        .expect("start game again");
    let mut guard = 0;
    let restart_hash = loop {
        let hash = poll_frame(&session, &now, &mut time, epoch);
        guard += 1;
        let diagnostics = session.diagnostics();
        if diagnostics.phase == RuntimePhase::Scenario
            && diagnostics.waiting == RuntimeWait::Message
            && diagnostics.window_visible
        {
            break hash;
        }
        assert!(
            guard < 400,
            "{} restarted game reaches the message window",
            profile.tag
        );
    };
    frames.push(restart_hash);
    trace.push(format!("restart_hash={restart_hash:016x}"));

    let mut guard = 0;
    loop {
        let diagnostics = session.diagnostics();
        if diagnostics.waiting == RuntimeWait::Select {
            break;
        }
        guard += 1;
        assert!(
            guard < 32,
            "{} message advances to the choice menu",
            profile.tag
        );
        session
            .input(&[key_event("Enter")])
            .expect("advance message");
        let _ = poll_frame(&session, &now, &mut time, epoch);
    }
    let select_hash = poll_frame(&session, &now, &mut time, epoch);
    frames.push(select_hash);
    let select = session.diagnostics();
    assert!(select.select_visible);
    assert_eq!(select.select_items, 2);
    assert_eq!(select.select_style, "sheet");
    assert_eq!(select.select_state_count, profile.select_states);
    trace.push(format!(
        "select items={} style={} states={} hash={select_hash:016x}",
        select.select_items, select.select_style, select.select_state_count
    ));
    session
        .input(&[key_event("ArrowDown")])
        .expect("move choice focus");
    let focus_hash = poll_frame(&session, &now, &mut time, epoch);
    frames.push(focus_hash);
    assert_eq!(session.diagnostics().select_focus, 1);
    session
        .input(&[key_event("Enter")])
        .expect("confirm choice");
    let mut end_hash = 0u64;
    for _ in 0..8 {
        end_hash = poll_frame(&session, &now, &mut time, epoch);
        if session.diagnostics().script_done {
            break;
        }
    }
    frames.push(end_hash);
    let end = session.diagnostics();
    assert!(end.script_done, "{} scenario script ends", profile.tag);
    assert_eq!(end.outcomes.errors, 0, "{} script errors", profile.tag);
    assert!(end.events.messages >= 1);
    assert!(end.events.selects >= 1);
    assert!(end.unimplemented.is_empty());
    trace.push(format!(
        "end script_done={} errors={} messages={} selects={} hash={end_hash:016x}",
        usize::from(end.script_done),
        end.outcomes.errors,
        end.events.messages,
        end.events.selects
    ));

    let _ = session.close();
    let _ = fs::remove_dir_all(&root);

    let frames_hash = fnv1a_u64s(&frames);
    let trace_hash = fnv1a_lines(&trace);
    (frames_hash, trace_hash, trace)
}

fn golden_for(tag: &str) -> &'static Golden {
    GOLDENS
        .iter()
        .find(|golden| golden.tag == tag)
        .expect("golden recorded for profile")
}

#[test]
fn fixture_matrix_profiles_match_deterministic_frames_and_traces() {
    let mut mismatches = Vec::new();
    let mut digest_lines = Vec::new();
    for (index, profile) in PROFILES.iter().enumerate() {
        let (frames, trace, lines) = run_profile(profile, index);
        println!(
            "fixture_matrix_profile: {} frames={frames:016x} trace={trace:016x}",
            profile.tag
        );
        let golden = golden_for(profile.tag);
        if frames != golden.frames || trace != golden.trace {
            mismatches.push(format!(
                "{}: expected frames={:016x} trace={:016x}, got frames={frames:016x} trace={trace:016x}\n{}",
                profile.tag,
                golden.frames,
                golden.trace,
                lines.join("\n")
            ));
        }
        digest_lines.push(format!("{}:{frames:016x}:{trace:016x}", profile.tag));
    }
    let digest = fnv1a_lines(&digest_lines);
    println!("fixture_matrix_summary profiles={} digest={digest:016x}", PROFILES.len());
    assert!(
        mismatches.is_empty(),
        "fixture matrix golden drift:\n{}",
        mismatches.join("\n\n")
    );
    assert_eq!(
        digest, GOLDEN_MATRIX_DIGEST,
        "fixture matrix aggregate digest changed"
    );
}
