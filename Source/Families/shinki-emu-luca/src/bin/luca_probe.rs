//! Read-only probe used to re-derive recorded format facts.
//!
//! Sub-commands are added by the stage-0 tasks; this binary never writes to the
//! files it is given and never reads more than the header it needs.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use shinki_emu_luca::LucaError;
use shinki_emu_luca::cz::cache::{self, ImageCache, ImageKey};
use shinki_emu_luca::discovery::{
    BootConfig, discover_boot_script_with, resolve_script_profile,
};
use shinki_emu_luca::cz::{self, CzVersion};
use shinki_emu_luca::exe::{
    DEFAULT_STRING_BUDGET, DEFAULT_STRING_MAX, DEFAULT_STRING_MIN, EngineProfile, ExeImage,
    TaskCategory,
};
use shinki_emu_luca::font::metrics::{self, MetricsTable};
use shinki_emu_luca::oracle::frame_diff;
use shinki_emu_luca::oracle::save_diff;
use shinki_emu_luca::param::{self, ParamPayload};
use shinki_emu_luca::save::native;
use shinki_emu_luca::pak::Pak;
use shinki_emu_luca::pak::{EntryFormat, HEADER_LEN, PakEntryMeta, PakHeader, PakIndex};
use shinki_emu_luca::profile::{
    ResourceIndex, ResourceOrigin, VariantCatalog, VariantRequest,
};
use shinki_emu_luca::script;
use shinki_emu_luca::script::opcode::Sem;
use shinki_emu_luca::script::profile::{ScriptLayout, ScriptProfile};
use shinki_emu_luca::task;
use shinki_emu_luca::vm::audio;
use shinki_emu_luca::vm::message;

const USAGE: &str = "usage: luca_probe --version\n       luca_probe header <pak>\n       luca_probe entries <pak> [--json]\n       luca_probe script <pak>\n       luca_probe stats <pak>...\n       luca_probe report [--all] <pak>...\n       luca_probe roundtrip <pak>...\n       luca_probe message <pak>\n       luca_probe audio <pak>\n       luca_probe text <pak>...\n       luca_probe scene <pak>...\n       luca_probe capture [--frames N] [--at K] [--width W] [--height H] [--out <file>] <pak>...\n       luca_probe cz <pak>\n       luca_probe fonts <pak>\n       luca_probe opcodes <pak>...\n       luca_probe memcheck [--count N] [--capacity-mb M] [--limit-mb L] <pak>...\n       luca_probe exe <exe>\n       luca_probe profile <exe>\n       luca_probe resources <game-root> <exe> [--language TAG] [--resolution WxH] [--language-token TOKEN=TAG]... [--resolution-token TOKEN=WxH]...\n       luca_probe boot-entry <game-root> <exe> [--language TAG] [--package NAME] [--entry NAME|#INDEX] [--language-token TOKEN=TAG]...\n       luca_probe param <pak> [--exe <exe>] [--system-dir <dir>]\n       luca_probe native-save <path>...\n       luca_probe native-import <dir>...\n       luca_probe native-write <source-dir> <destination-dir>\n       luca_probe native-system <dir>...\n       luca_probe tasks [--flow] <exe> <pak>...\n       luca_probe boot <game-root> <exe>\n       luca_probe title <game-root> <exe>\n       luca_probe options <game-root> <exe>\n       luca_probe save-ui <game-root> <exe>\n       luca_probe gallery <game-root> <exe>\n       luca_probe voice-music <game-root> <exe>\n       luca_probe system-menu <game-root> <exe> [--language TAG]\n       luca_probe mvt <pak> [--at K]\n       luca_probe oracle-log <startup-log> [--json]\n       luca_probe trace <game-root> [--flow boot,title,...]\n       luca_probe parity <game-root> --flow <boot,title,...> [--strict]\n       luca_probe parity-diff <startup-log> <game-root> --flow <boot,title,...> [--expect-digest <hex>]\n       luca_probe oracle-io <io-trace.csv> <search-root>...\n       luca_probe frame-diff <left.png> <right.png> [--tolerance N] [--region x,y,w,h] [--json]\n       luca_probe save-diff <left.dat> <right.dat> [--ranges-json <external-path>]";

fn native_save_root_rules(
    executable: &Path,
    config: &shinki_emu_luca::config::GlobalConfig,
    engine: &EngineProfile,
) -> shinki_emu_luca::save::NativeSaveRootRules {
    let executable = std::fs::canonicalize(executable).unwrap_or_else(|_| executable.to_path_buf());
    shinki_emu_luca::save::NativeSaveRootRules {
        executable_directory: executable.parent().map(Path::to_path_buf),
        appdata_directory: shinki_emu_luca::save::host_appdata_directory(),
        engine_namespace: engine.storage_namespace().map(str::to_owned),
        title: shinki_emu_luca::save::runtime_native_save_title(config, Some(engine)),
        scan_appdata: true,
    }
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);

    match args.next().as_deref() {
        Some("--version" | "-V") => {
            println!("luca_probe {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("header") => match args.next() {
            Some(path) => run(probe_header(Path::new(&path))),
            None => usage(),
        },
        Some("entries") => match args.next() {
            Some(path) => {
                let json = args.next().as_deref() == Some("--json");
                run(probe_entries(Path::new(&path), json))
            }
            None => usage(),
        },
        Some("script") => match args.next() {
            Some(path) => run(probe_script(Path::new(&path))),
            None => usage(),
        },
        Some("stats") => {
            let paths: Vec<String> = args.collect();
            if paths.is_empty() {
                usage()
            } else {
                run(probe_stats(&paths))
            }
        }
        Some("roundtrip") => {
            let paths: Vec<String> = args.collect();
            if paths.is_empty() {
                usage()
            } else {
                run(probe_roundtrip(&paths))
            }
        }
        Some("report") => {
            let rest: Vec<String> = args.collect();
            if rest.iter().all(|arg| arg == "--all") {
                usage()
            } else {
                run(probe_report(&rest))
            }
        }
        Some("message") => match args.next() {
            Some(path) => run(probe_message(Path::new(&path))),
            None => usage(),
        },
        Some("audio") => match args.next() {
            Some(path) => run(probe_audio(Path::new(&path))),
            None => usage(),
        },
        Some("text") => {
            let paths: Vec<String> = args.collect();
            if paths.is_empty() {
                usage()
            } else {
                run(probe_text(&paths))
            }
        }
        Some("scene") => {
            let paths: Vec<String> = args.collect();
            if paths.is_empty() {
                usage()
            } else {
                run(probe_scene(&paths))
            }
        }
        Some("capture") => {
            let rest: Vec<String> = args.collect();
            run(probe_capture(&rest))
        }
        Some("cz") => match args.next() {
            Some(path) => run(probe_cz(Path::new(&path))),
            None => usage(),
        },
        Some("fonts") => match args.next() {
            Some(path) => run(probe_fonts(Path::new(&path))),
            None => usage(),
        },
        Some("opcodes") => {
            let paths: Vec<String> = args.collect();
            if paths.is_empty() {
                usage()
            } else {
                run(probe_opcodes(&paths))
            }
        }
        Some("memcheck") => {
            let rest: Vec<String> = args.collect();
            run(probe_memcheck(&rest))
        }
        Some("exe") => match args.next() {
            Some(path) => run(probe_exe(Path::new(&path))),
            None => usage(),
        },
        Some("profile") => match args.next() {
            Some(path) => run(probe_profile(Path::new(&path))),
            None => usage(),
        },
        Some("resources") => {
            let rest: Vec<String> = args.collect();
            run(probe_resources(&rest))
        }
        Some("boot-entry") => {
            let rest: Vec<String> = args.collect();
            run(probe_boot_entry(&rest))
        }
        Some("param") => {
            let rest: Vec<String> = args.collect();
            if rest.is_empty() {
                usage()
            } else {
                run(probe_param(&rest))
            }
        }
        Some("native-save") => {
            let rest: Vec<String> = args.collect();
            if rest.is_empty() {
                usage()
            } else {
                run(probe_native_save(&rest))
            }
        }
        Some("native-import") => {
            let rest: Vec<String> = args.collect();
            if rest.is_empty() {
                usage()
            } else {
                run(probe_native_import(&rest))
            }
        }
        Some("native-write") => {
            let rest: Vec<String> = args.collect();
            if rest.len() != 2 {
                usage()
            } else {
                run(probe_native_write(&rest))
            }
        }
        Some("native-system") => {
            let rest: Vec<String> = args.collect();
            if rest.is_empty() {
                usage()
            } else {
                run(probe_native_system(&rest))
            }
        }
        Some("tasks") => {
            let rest: Vec<String> = args.collect();
            if rest.len() < 2 {
                usage()
            } else {
                run(probe_tasks(&rest))
            }
        }
        Some("boot") => {
            let rest: Vec<String> = args.collect();
            if rest.len() < 2 {
                usage()
            } else {
                run(probe_boot(&rest))
            }
        }
        Some("title") => {
            let rest: Vec<String> = args.collect();
            if rest.len() < 2 {
                usage()
            } else {
                run(probe_title(&rest))
            }
        }
        Some("options") => {
            let rest: Vec<String> = args.collect();
            if rest.len() < 2 {
                usage()
            } else {
                run(probe_options(&rest))
            }
        }
        Some("save-ui") => {
            let rest: Vec<String> = args.collect();
            if rest.len() < 2 {
                usage()
            } else {
                run(probe_save_ui(&rest))
            }
        }
        Some("gallery") => {
            let rest: Vec<String> = args.collect();
            if rest.len() < 2 {
                usage()
            } else {
                run(probe_gallery(&rest))
            }
        }
        Some("voice-music") => {
            let rest: Vec<String> = args.collect();
            if rest.len() < 2 {
                usage()
            } else {
                run(probe_voice_music(&rest))
            }
        }
        Some("mvt") => {
            let rest: Vec<String> = args.collect();
            if rest.is_empty() {
                usage()
            } else {
                run(probe_mvt(&rest))
            }
        }
        Some("system-menu") => {
            let rest: Vec<String> = args.collect();
            if rest.len() < 2 {
                usage()
            } else {
                run(probe_system_menu(&rest))
            }
        }
        Some("oracle-log") => {
            let rest: Vec<String> = args.collect();
            run(probe_oracle_log(&rest))
        }
        Some("trace") => {
            let rest: Vec<String> = args.collect();
            probe_trace(&rest)
        }
        Some("parity") => {
            let rest: Vec<String> = args.collect();
            probe_parity(&rest)
        }
        Some("parity-diff") => {
            let rest: Vec<String> = args.collect();
            probe_parity_diff(&rest)
        }
        Some("oracle-io") => {
            let rest: Vec<String> = args.collect();
            probe_oracle_io(&rest)
        }
        Some("frame-diff") => {
            let rest: Vec<String> = args.collect();
            probe_frame_diff(&rest)
        }
        Some("save-diff") => {
            let rest: Vec<String> = args.collect();
            probe_save_diff(&rest)
        }
        Some(other) => {
            eprintln!("unknown argument: {other}");
            usage()
        }
        None => usage(),
    }
}

fn usage() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::from(2)
}

fn run(result: Result<(), LucaError>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("luca_probe: {error}");
            ExitCode::FAILURE
        }
    }
}

fn format_version(parts: [u16; 4]) -> String {
    format!("{}.{}.{}.{}", parts[0], parts[1], parts[2], parts[3])
}

const TRACE_FLOWS: &[&str] = &[
    "boot",
    "logo",
    "title",
    "background",
    "menu",
    "hud",
    "select",
    "backlog",
    "options",
    "save_load",
    "gallery",
    "voice_music",
    "system_menu",
    "font",
    "audio",
    "script",
    "discovery",
    "start",
    "message",
];

const DEFAULT_TRACE_FLOWS: &[&str] = &[
    "boot",
    "title",
    "menu",
    "hud",
    "select",
    "backlog",
    "options",
    "save_load",
    "gallery",
    "voice_music",
    "system_menu",
    "font",
    "discovery",
];

enum TraceProbeError {
    Usage(String),
    Runtime(LucaError),
}

impl From<LucaError> for TraceProbeError {
    fn from(error: LucaError) -> Self {
        Self::Runtime(error)
    }
}

fn probe_trace(args: &[String]) -> ExitCode {
    match trace_probe_impl(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(TraceProbeError::Usage(message)) => {
            eprintln!("luca_probe trace: {message}");
            ExitCode::from(2)
        }
        Err(TraceProbeError::Runtime(error)) => {
            eprintln!("luca_probe: {error}");
            ExitCode::FAILURE
        }
    }
}

fn trace_probe_impl(args: &[String]) -> Result<(), TraceProbeError> {
    let mut game_root: Option<&str> = None;
    let mut flows: Option<Vec<&str>> = None;
    let mut position = 0usize;
    while position < args.len() {
        match args[position].as_str() {
            "--flow" => {
                let value = args.get(position + 1).ok_or_else(|| {
                    TraceProbeError::Usage("--flow expects a comma-separated list".to_string())
                })?;
                let mut parsed: Vec<&str> = Vec::new();
                for raw in value.split(',') {
                    let name = raw.trim();
                    if name.is_empty() || !TRACE_FLOWS.contains(&name) {
                        return Err(TraceProbeError::Usage(format!(
                            "unsupported flow '{name}'"
                        )));
                    }
                    if !parsed.contains(&name) {
                        parsed.push(name);
                    }
                }
                if parsed.is_empty() {
                    return Err(TraceProbeError::Usage(
                        "--flow list is empty".to_string(),
                    ));
                }
                flows = Some(parsed);
                position += 2;
            }
            option if option.starts_with("--") => {
                return Err(TraceProbeError::Usage(format!(
                    "unknown option {option}"
                )));
            }
            value => {
                if game_root.replace(value).is_some() {
                    return Err(TraceProbeError::Usage(
                        "trace expects a single <game-root>".to_string(),
                    ));
                }
                position += 1;
            }
        }
    }
    let game_root = Path::new(game_root.ok_or_else(|| {
        TraceProbeError::Usage("trace expects <game-root>".to_string())
    })?);
    let flows: Vec<&str> = flows
        .unwrap_or_else(|| DEFAULT_TRACE_FLOWS.to_vec());

    use shinki_emu_luca::oracle::{parity, trace};
    let (_, image) = discover_trace_exe(game_root)
        .ok_or_else(|| TraceProbeError::Runtime(LucaError::Invalid(
            "no executable profile found below game root".to_string(),
        )))?;
    let engine = EngineProfile::from_exe(&image)?;
    let root = shinki_emu_luca::session::resource_root("", game_root);
    let index = ResourceIndex::open_with_exe(&root, &image)?;
    let resources = Arc::new(Mutex::new(index));
    trace::enable_global();
    let parity_enabled = parity::enable_global_from_env();
    let result = (|| -> Result<(), TraceProbeError> {
        let (config, names) = {
            let index = resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let config = trace::with_purpose("discovery", || {
                shinki_emu_luca::config::GlobalConfig::engine_defaults(Some(&engine), &index)
            });
            let names = trace::with_purpose("discovery", || config.select_ui_names(&index));
            (config, names)
        };
        let width = config.screen.base_width;
        let height = config.screen.base_height;
        for flow in flows {
            run_trace_flow(
                flow,
                &root,
                &resources,
                &engine,
                &config,
                &names,
                width,
                height,
            )?;
        }
        Ok(())
    })();
    let summary = trace::global_summary();
    trace::disable_global();
    if parity_enabled {
        parity::disable_global();
    }
    result?;
    println!("{}", summary.summary_line());
    Ok(())
}

fn discover_trace_exe(game_root: &Path) -> Option<(PathBuf, ExeImage)> {
    let entries = std::fs::read_dir(game_root).ok()?;
    let mut executables: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if !kind.is_file() {
            continue;
        }
        let path = entry.path();
        let is_exe = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"));
        let is_uninstall = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.to_ascii_lowercase().contains("uninstall"));
        if is_exe && !is_uninstall {
            executables.push(path);
        }
    }
    executables.sort();
    let mut fallback = None;
    for path in executables {
        let Ok(image) = ExeImage::open(&path) else {
            continue;
        };
        let Ok(profile) = EngineProfile::from_exe(&image) else {
            continue;
        };
        if profile.opcodes().is_some() {
            return Some((path, image));
        }
        if fallback.is_none() {
            fallback = Some((path, image));
        }
    }
    fallback
}

#[allow(clippy::too_many_arguments)]
fn run_trace_flow(
    flow: &str,
    root: &Path,
    resources: &Arc<Mutex<ResourceIndex>>,
    engine: &EngineProfile,
    config: &shinki_emu_luca::config::GlobalConfig,
    names: &[String],
    width: u32,
    height: u32,
) -> Result<(), TraceProbeError> {
    shinki_emu_luca::oracle::parity::run_flow(
        flow,
        root,
        resources,
        Some(engine),
        config,
        names,
        width,
        height,
    )
    .map_err(TraceProbeError::from)
}

enum ParityProbeError {
    Usage(String),
    Runtime(LucaError),
}

impl From<LucaError> for ParityProbeError {
    fn from(error: LucaError) -> Self {
        Self::Runtime(error)
    }
}

fn probe_parity(args: &[String]) -> ExitCode {
    match parity_probe_impl(args) {
        Ok(code) => ExitCode::from(code),
        Err(ParityProbeError::Usage(message)) => {
            eprintln!("luca_probe parity: {message}");
            ExitCode::from(2)
        }
        Err(ParityProbeError::Runtime(error)) => {
            eprintln!("luca_probe parity: {error}");
            ExitCode::from(2)
        }
    }
}

fn parity_probe_impl(args: &[String]) -> Result<u8, ParityProbeError> {
    let mut game_root: Option<&str> = None;
    let mut flows: Option<Vec<&str>> = None;
    let mut position = 0usize;
    while position < args.len() {
        match args[position].as_str() {
            "--flow" => {
                let value = args.get(position + 1).ok_or_else(|| {
                    ParityProbeError::Usage("--flow expects a comma-separated list".to_string())
                })?;
                let mut parsed: Vec<&str> = Vec::new();
                for raw in value.split(',') {
                    let name = raw.trim();
                    if name.is_empty() || !TRACE_FLOWS.contains(&name) {
                        return Err(ParityProbeError::Usage(format!(
                            "unsupported flow '{name}'"
                        )));
                    }
                    if !parsed.contains(&name) {
                        parsed.push(name);
                    }
                }
                if parsed.is_empty() {
                    return Err(ParityProbeError::Usage(
                        "--flow list is empty".to_string(),
                    ));
                }
                flows = Some(parsed);
                position += 2;
            }
            "--strict" => {
                position += 1;
            }
            option if option.starts_with("--") => {
                return Err(ParityProbeError::Usage(format!(
                    "unknown option {option}"
                )));
            }
            value => {
                if game_root.replace(value).is_some() {
                    return Err(ParityProbeError::Usage(
                        "parity expects a single <game-root>".to_string(),
                    ));
                }
                position += 1;
            }
        }
    }
    let game_root = Path::new(game_root.ok_or_else(|| {
        ParityProbeError::Usage("parity expects <game-root>".to_string())
    })?);
    let flows: Vec<&str> = flows.unwrap_or_else(|| DEFAULT_TRACE_FLOWS.to_vec());

    use shinki_emu_luca::oracle::{parity, trace};
    let (exe_path, image) = discover_trace_exe(game_root)
        .ok_or_else(|| ParityProbeError::Runtime(LucaError::Invalid(
            "no executable profile found below game root".to_string(),
        )))?;
    let engine = EngineProfile::from_exe(&image)?;
    let root = shinki_emu_luca::session::resource_root("", game_root);
    let index = ResourceIndex::open_with_exe(&root, &image)?;
    let resources = Arc::new(Mutex::new(index));
    trace::enable_global();
    parity::enable_global_strict();
    let mut save_root_summary: Option<String> = None;
    let result = (|| -> Result<(), ParityProbeError> {
        let (config, names) = parity::with_phase("discovery", || {
            let index = resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let config = trace::with_purpose("discovery", || {
                shinki_emu_luca::config::GlobalConfig::engine_defaults(Some(&engine), &index)
            });
            let names = trace::with_purpose("discovery", || config.select_ui_names(&index));
            (config, names)
        });
        let width = config.screen.base_width;
        let height = config.screen.base_height;
        for flow in &flows {
            parity::with_phase(flow, || {
                parity::run_flow(
                    flow,
                    &root,
                    &resources,
                    Some(&engine),
                    &config,
                    &names,
                    width,
                    height,
                )
            })?;
        }
        if flows.contains(&"save_load") {
            let mut save_config = config.clone();
            if let Ok(scan) = param::scan_system_files(game_root) {
                let _ = save_config.apply_system_scan(&scan);
            }
            let declared = shinki_emu_luca::save::Directories {
                save_directory: game_root.join("savedata"),
                cache_directory: None,
                data_directory: None,
            };
            let environment = std::env::var_os(shinki_emu_luca::save::NATIVE_SAVEDATA_ENV);
            let native_rules = native_save_root_rules(&exe_path, &save_config, &engine);
            let root_plan = shinki_emu_luca::save::resolve_save_roots(
                &declared,
                &save_config.save_root,
                environment.as_deref(),
                Some(game_root),
                &native_rules,
            );
            let summary = shinki_emu_luca::save::manager::summarize_save_roots(
                &root_plan,
                None,
                &save_config,
            );
            save_root_summary = Some(format!(
                "{}\n{}",
                shinki_emu_luca::save::manager::save_root_plan_line(&root_plan),
                summary.summary_line()
            ));
        }
        Ok(())
    })();
    let bundle = parity::global_bundle();
    trace::disable_global();
    parity::disable_global();
    result?;
    println!("{}", bundle.report.summary_line());
    if let Some(summary) = save_root_summary {
        println!("{summary}");
    }
    if flows.contains(&"save_load")
        && let Ok(guard) = resources.lock().map_err(|_| ())
    {
        let index = &*guard;
        let mut config = shinki_emu_luca::config::GlobalConfig::engine_defaults(Some(&engine), index);
        if let Ok(scan) = param::scan_system_files(Path::new(game_root)) {
            let _ = config.apply_system_scan(&scan);
        }
        let names = config.select_ui_names(index);
        let plan = shinki_emu_luca::ui::save_load::discover_with_names(
            index,
            &names,
            &config,
            Some(&engine),
        );
        let declared = shinki_emu_luca::save::Directories {
            save_directory: game_root.join("savedata"),
            cache_directory: None,
            data_directory: None,
        };
        let environment = std::env::var_os(shinki_emu_luca::save::NATIVE_SAVEDATA_ENV);
        let native_rules = native_save_root_rules(&exe_path, &config, &engine);
        let root_plan = shinki_emu_luca::save::resolve_save_roots(
            &declared,
            &config.save_root,
            environment.as_deref(),
            Some(game_root),
            &native_rules,
        );
        if let Ok(manager) =
            shinki_emu_luca::save::manager::SaveDataManager::load_with_plan(
                &root_plan,
                engine.native_save_variant(),
            )
        {
            let occupied = manager.occupancy();
            let views = shinki_emu_luca::ui::save_load::views_from_manager(&manager);
            println!(
                "{}",
                plan.layout_summary(
                    &config,
                    shinki_emu_luca::ui::save_load::SaveLoadMode::Load,
                    &occupied,
                    &views,
                    None
                )
            );
        }
    }
    Ok(bundle.exit_code())
}

enum ParityDiffProbeError {
    Usage(String),
    Runtime(LucaError),
}

impl From<LucaError> for ParityDiffProbeError {
    fn from(error: LucaError) -> Self {
        Self::Runtime(error)
    }
}

fn probe_parity_diff(args: &[String]) -> ExitCode {
    match parity_diff_probe_impl(args) {
        Ok(code) => ExitCode::from(code),
        Err(ParityDiffProbeError::Usage(message)) => {
            eprintln!("luca_probe parity-diff: {message}");
            ExitCode::from(2)
        }
        Err(ParityDiffProbeError::Runtime(error)) => {
            eprintln!("luca_probe parity-diff: {error}");
            ExitCode::from(2)
        }
    }
}

fn parity_diff_probe_impl(args: &[String]) -> Result<u8, ParityDiffProbeError> {
    let mut startup_log: Option<&str> = None;
    let mut game_root: Option<&str> = None;
    let mut flows: Option<Vec<&str>> = None;
    let mut expect_digest: Option<String> = None;
    let mut position = 0usize;
    while position < args.len() {
        match args[position].as_str() {
            "--flow" => {
                let value = args.get(position + 1).ok_or_else(|| {
                    ParityDiffProbeError::Usage(
                        "--flow expects a comma-separated list".to_string(),
                    )
                })?;
                let mut parsed: Vec<&str> = Vec::new();
                for raw in value.split(',') {
                    let name = raw.trim();
                    if name.is_empty() || !TRACE_FLOWS.contains(&name) {
                        return Err(ParityDiffProbeError::Usage(format!(
                            "unsupported flow '{name}'"
                        )));
                    }
                    if !parsed.contains(&name) {
                        parsed.push(name);
                    }
                }
                if parsed.is_empty() {
                    return Err(ParityDiffProbeError::Usage(
                        "--flow list is empty".to_string(),
                    ));
                }
                flows = Some(parsed);
                position += 2;
            }
            "--expect-digest" => {
                let value = args.get(position + 1).ok_or_else(|| {
                    ParityDiffProbeError::Usage(
                        "--expect-digest expects 16 hex characters".to_string(),
                    )
                })?;
                let trimmed = value.trim();
                if trimmed.len() != 16
                    || !trimmed.bytes().all(|byte| byte.is_ascii_hexdigit())
                {
                    return Err(ParityDiffProbeError::Usage(
                        "--expect-digest expects 16 hex characters".to_string(),
                    ));
                }
                expect_digest = Some(trimmed.to_ascii_lowercase());
                position += 2;
            }
            option if option.starts_with("--") => {
                return Err(ParityDiffProbeError::Usage(format!(
                    "unknown option {option}"
                )));
            }
            value => {
                if startup_log.is_none() {
                    startup_log = Some(value);
                } else if game_root.is_none() {
                    game_root = Some(value);
                } else {
                    return Err(ParityDiffProbeError::Usage(
                        "parity-diff expects <startup-log> <game-root>".to_string(),
                    ));
                }
                position += 1;
            }
        }
    }
    let startup_log = Path::new(startup_log.ok_or_else(|| {
        ParityDiffProbeError::Usage(
            "parity-diff expects <startup-log> <game-root>".to_string(),
        )
    })?);
    let game_root = Path::new(game_root.ok_or_else(|| {
        ParityDiffProbeError::Usage(
            "parity-diff expects <startup-log> <game-root>".to_string(),
        )
    })?);
    let flows: Vec<&str> = flows.unwrap_or_else(|| DEFAULT_TRACE_FLOWS.to_vec());
    let parsed = load_startup_log(startup_log)?;

    use shinki_emu_luca::oracle::{diff, parity, trace};
    let (_, image) = discover_trace_exe(game_root)
        .ok_or_else(|| ParityDiffProbeError::Runtime(LucaError::Invalid(
            "no executable profile found below game root".to_string(),
        )))?;
    let engine = EngineProfile::from_exe(&image)?;
    let root = shinki_emu_luca::session::resource_root("", game_root);
    let index = ResourceIndex::open_with_exe(&root, &image)?;
    let resources = Arc::new(Mutex::new(index));
    trace::enable_global();
    parity::enable_global_strict();
    let result = (|| -> Result<(), ParityDiffProbeError> {
        let (config, names) = {
            let index = resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let config = trace::with_purpose("discovery", || {
                shinki_emu_luca::config::GlobalConfig::engine_defaults(
                    Some(&engine),
                    &index,
                )
            });
            let names = trace::with_purpose("discovery", || config.select_ui_names(&index));
            (config, names)
        };
        let width = config.screen.base_width;
        let height = config.screen.base_height;
        for flow in flows {
            parity::with_phase(flow, || {
                parity::run_flow(
                    flow,
                    &root,
                    &resources,
                    Some(&engine),
                    &config,
                    &names,
                    width,
                    height,
                )
            })?;
        }
        Ok(())
    })();
    let snapshot = trace::global_snapshot()
        .unwrap_or_else(|| shinki_emu_luca::oracle::trace::ResourceTrace::with_capacity(0));
    let bundle = parity::global_bundle();
    trace::disable_global();
    parity::disable_global();
    result?;
    let report = {
        let index = resources
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        diff::diff(&parsed, &snapshot, &index, bundle.report.violations)
    };
    print!("{}", report.render());
    if let Some(expected) = expect_digest
        && !report.matches_digest(&expected)
    {
        eprintln!(
            "luca_probe parity-diff: digest mismatch expected={expected} actual={}",
            report.digest_hex()
        );
        return Ok(diff::PARITY_DIFF_EXIT_MISMATCH);
    }
    Ok(diff::PARITY_DIFF_EXIT_OK)
}

fn load_startup_log(
    path: &Path,
) -> Result<shinki_emu_luca::oracle::startup_log::StartupLog, LucaError> {
    let file = File::open(path)?;
    let mut bytes = Vec::new();
    let limit = u64::try_from(shinki_emu_luca::oracle::startup_log::MAX_STARTUP_LOG_BYTES)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    file.take(limit).read_to_end(&mut bytes)?;
    if bytes.is_empty() {
        return Err(LucaError::Invalid("startup log is empty".to_string()));
    }
    let parsed = shinki_emu_luca::oracle::startup_log::parse(&bytes);
    if parsed.summary.records == 0 {
        return Err(LucaError::Invalid(format!(
            "no structured startup log records (malformed={})",
            parsed.summary.malformed
        )));
    }
    if parsed.summary.truncated_bytes > 0 || parsed.summary.dropped_records > 0 {
        return Err(LucaError::Invalid(format!(
            "startup log exceeded bounds: truncated_bytes={} dropped_records={}",
            parsed.summary.truncated_bytes, parsed.summary.dropped_records
        )));
    }
    Ok(parsed)
}

fn probe_oracle_log(args: &[String]) -> Result<(), LucaError> {
    let mut json = false;
    let mut path: Option<PathBuf> = None;
    for arg in args {
        if arg == "--json" {
            json = true;
            continue;
        }
        if arg.starts_with("--") {
            return Err(LucaError::Invalid(format!(
                "oracle-log: unknown option {arg}"
            )));
        }
        if path.is_some() {
            return Err(LucaError::Invalid(
                "oracle-log expects a single startup log path".to_string(),
            ));
        }
        path = Some(PathBuf::from(arg));
    }
    let path = match path.or_else(|| std::env::var_os("SHINKI_LUCA_STARTUP_LOG").map(PathBuf::from)) {
        Some(path) => path,
        None => {
            return Err(LucaError::Invalid(
                "oracle-log expects <startup-log> or SHINKI_LUCA_STARTUP_LOG".to_string(),
            ));
        }
    };
    let file = File::open(&path)?;
    let mut bytes = Vec::new();
    let limit = u64::try_from(shinki_emu_luca::oracle::startup_log::MAX_STARTUP_LOG_BYTES)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    file.take(limit).read_to_end(&mut bytes)?;
    if bytes.is_empty() {
        return Err(LucaError::Invalid("startup log is empty".to_string()));
    }
    let parsed = shinki_emu_luca::oracle::startup_log::parse(&bytes);
    if json {
        println!("{}", parsed.to_json()?);
    } else {
        println!("{}", parsed.summary_line());
    }
    if parsed.summary.truncated_bytes > 0 || parsed.summary.dropped_records > 0 {
        return Err(LucaError::Invalid(format!(
            "startup log exceeded bounds: truncated_bytes={} dropped_records={}",
            parsed.summary.truncated_bytes, parsed.summary.dropped_records
        )));
    }
    if parsed.summary.records == 0 {
        return Err(LucaError::Invalid(format!(
            "no structured startup log records (malformed={})",
            parsed.summary.malformed
        )));
    }
    Ok(())
}

enum OracleIoProbeError {
    Usage(String),
    Runtime(LucaError),
}

impl From<LucaError> for OracleIoProbeError {
    fn from(error: LucaError) -> Self {
        Self::Runtime(error)
    }
}

impl From<std::io::Error> for OracleIoProbeError {
    fn from(error: std::io::Error) -> Self {
        Self::Runtime(LucaError::from(error))
    }
}

fn probe_oracle_io(args: &[String]) -> ExitCode {
    match oracle_io_probe_impl(args) {
        Ok(code) => ExitCode::from(code),
        Err(OracleIoProbeError::Usage(message)) => {
            eprintln!("luca_probe oracle-io: {message}");
            ExitCode::from(2)
        }
        Err(OracleIoProbeError::Runtime(error)) => {
            eprintln!("luca_probe oracle-io: {error}");
            ExitCode::from(2)
        }
    }
}

fn oracle_io_probe_impl(args: &[String]) -> Result<u8, OracleIoProbeError> {
    let mut positionals: Vec<&str> = Vec::new();
    for arg in args {
        if arg.starts_with("--") {
            return Err(OracleIoProbeError::Usage(format!(
                "unknown option {arg}"
            )));
        }
        positionals.push(arg.as_str());
    }
    let Some(first) = positionals.first().copied() else {
        return Err(OracleIoProbeError::Usage(
            "oracle-io expects <io-trace.csv> <search-root>...".to_string(),
        ));
    };
    let first_path = PathBuf::from(first);
    let (trace_path, roots): (PathBuf, Vec<PathBuf>) = if first_path.is_file() {
        (
            first_path,
            positionals.iter().skip(1).map(PathBuf::from).collect(),
        )
    } else if let Some(trace) = std::env::var_os("SHINKI_LUCA_IO_TRACE").map(PathBuf::from) {
        (
            trace,
            positionals
                .iter()
                .copied()
                .map(PathBuf::from)
                .collect(),
        )
    } else {
        (
            first_path,
            positionals.iter().skip(1).map(PathBuf::from).collect(),
        )
    };
    if roots.is_empty() {
        return Err(OracleIoProbeError::Usage(
            "oracle-io expects at least one <search-root>".to_string(),
        ));
    }
    let file = File::open(&trace_path)?;
    let mut bytes = Vec::new();
    let limit = u64::try_from(shinki_emu_luca::oracle::io_trace::MAX_IO_TRACE_BYTES)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    file.take(limit).read_to_end(&mut bytes)?;
    if bytes.is_empty() {
        return Err(OracleIoProbeError::Runtime(LucaError::Invalid(
            "io trace is empty".to_string(),
        )));
    }
    let report = shinki_emu_luca::oracle::io_trace::map_trace(&bytes, &roots)?;
    if !report.format_valid {
        return Err(OracleIoProbeError::Runtime(LucaError::Invalid(
            "io trace CSV format mismatch".to_string(),
        )));
    }
    if report.summary.records == 0 {
        return Err(OracleIoProbeError::Runtime(LucaError::Invalid(
            "no io trace records".to_string(),
        )));
    }
    println!("{}", report.summary_line());
    if report.truncated_bytes > 0 || report.dropped_records > 0 {
        eprintln!(
            "luca_probe oracle-io: io trace exceeded bounds: truncated_bytes={} dropped_records={}",
            report.truncated_bytes, report.dropped_records
        );
        return Ok(2);
    }
    Ok(0)
}

fn probe_frame_diff(args: &[String]) -> ExitCode {
    match frame_diff_probe_impl(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("luca_probe frame-diff: {message}");
            ExitCode::from(2)
        }
    }
}

fn frame_diff_probe_impl(args: &[String]) -> Result<(), String> {
    let mut tolerance = 0u8;
    let mut region: Option<frame_diff::FrameRegion> = None;
    let mut json = false;
    let mut positionals: Vec<&str> = Vec::new();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--tolerance" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| "--tolerance expects N".to_string())?;
                tolerance =
                    frame_diff::parse_tolerance(value).map_err(|error| error.to_string())?;
            }
            "--region" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| "--region expects x,y,w,h".to_string())?;
                region = Some(
                    frame_diff::FrameRegion::parse(value).map_err(|error| error.to_string())?,
                );
            }
            "--json" => json = true,
            other if other.starts_with("--") => {
                return Err(format!("unknown option {other}"));
            }
            other => positionals.push(other),
        }
        index += 1;
    }
    if positionals.len() != 2 {
        return Err("frame-diff expects <left.png> <right.png>".to_string());
    }
    let left = frame_diff::load_frame_png(Path::new(positionals[0]))
        .map_err(|error| error.to_string())?;
    let right = frame_diff::load_frame_png(Path::new(positionals[1]))
        .map_err(|error| error.to_string())?;
    let options = frame_diff::FrameDiffOptions { tolerance, region };
    let report = frame_diff::diff_frames(&left, &right, &options)
        .map_err(|error| error.to_string())?;
    if json {
        println!("{}", report.to_json_string());
    } else {
        println!("{}", report.summary_line());
    }
    Ok(())
}

fn probe_save_diff(args: &[String]) -> ExitCode {
    match save_diff_probe_impl(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("luca_probe save-diff: {message}");
            ExitCode::from(2)
        }
    }
}

fn save_diff_probe_impl(args: &[String]) -> Result<(), String> {
    let mut ranges_json: Option<&str> = None;
    let mut positionals: Vec<&str> = Vec::new();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--ranges-json" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| "--ranges-json expects a path".to_string())?;
                ranges_json = Some(value);
            }
            other if other.starts_with("--") => {
                return Err(format!("unknown option {other}"));
            }
            other => positionals.push(other),
        }
        index += 1;
    }
    if positionals.len() != 2 {
        return Err("save-diff expects <left.dat> <right.dat>".to_string());
    }
    let report = save_diff::diff_savedata_files(
        Path::new(positionals[0]),
        Path::new(positionals[1]),
    )
    .map_err(|error| error.to_string())?;
    if let Some(path) = ranges_json {
        save_diff::write_ranges_json(Path::new(path), &report)
            .map_err(|error| error.to_string())?;
    }
    println!("{}", report.summary_line());
    Ok(())
}

fn probe_exe(path: &Path) -> Result<(), LucaError> {
    let image = ExeImage::open(path)?;
    println!("machine=0x{:04x}", image.machine());
    println!("pe={}", if image.is_pe32_plus() { "pe32+" } else { "pe32" });
    println!("image_base=0x{:x}", image.image_base());
    println!("sections={}", image.sections().len());
    println!("resources={}", image.resources().entries().len());
    if let Some(info) = image.version_info()? {
        if let Some(fixed) = info.fixed {
            println!("version_file={}", format_version(fixed.file_version));
            println!("version_product={}", format_version(fixed.product_version));
            println!("version_flags=0x{:x}", fixed.flags);
            println!("version_os=0x{:x}", fixed.os);
            println!("version_type={}", fixed.file_type);
            println!("version_subtype={}", fixed.subtype);
        }
        println!("version_tables={}", info.tables.len());
        println!(
            "version_strings={}",
            info.tables.iter().map(|table| table.strings.len()).sum::<usize>()
        );
        println!("version_translations={}", info.translations.len());
    }
    let packages = image.embedded_packages()?;
    println!("embedded_packages={}", packages.len());
    for package in &packages {
        let header = &package.header;
        let pre = package
            .pre
            .as_ref()
            .map(|words| words.iter().map(u32::to_string).collect::<Vec<_>>().join(","))
            .unwrap_or_default();
        let readable = package.open(&image).map_or_else(
            |_| "unreadable".to_string(),
            |pak| pak.entry_count().to_string(),
        );
        println!(
            "embedded={} language={} size={} data_offset={} entry_count={} id_start={} block_size={} subdir_offset={} flags=0x{:08x} pre={} readable_entries={}",
            package.entry.name.label(),
            package.entry.language.label(),
            package.entry.size,
            header.data_offset,
            header.entry_count,
            header.id_start,
            header.block_size,
            header.subdir_offset,
            header.flags,
            pre,
            readable,
        );
    }
    let strings = image.ascii_strings(
        Some(&[".rdata", ".data"]),
        DEFAULT_STRING_MIN,
        DEFAULT_STRING_MAX,
        DEFAULT_STRING_BUDGET,
    );
    println!("ascii_strings={}", strings.len());
    Ok(())
}

fn probe_profile(path: &Path) -> Result<(), LucaError> {
    let image = ExeImage::open(path)?;
    let profile = EngineProfile::from_exe(&image)?;
    match profile.version() {
        Some(version) => {
            let file = version
                .file_version
                .map(format_version)
                .unwrap_or_else(|| "none".to_string());
            let product = version
                .product_version
                .map(format_version)
                .unwrap_or_else(|| "none".to_string());
            println!("version_file={file}");
            println!("version_product={product}");
            println!("version_tables={}", version.string_tables);
            println!("version_strings={}", version.strings);
            println!("version_translations={}", version.translations);
        }
        None => println!("version=none"),
    }
    match profile.opcodes() {
        Some(names) => println!("opcodes={}", names.len()),
        None => println!("opcodes=unrecorded"),
    }
    if let Some(delta) = profile.opcode_delta() {
        println!("opcode_recorded={}", delta.recorded);
        println!("opcode_missing={}", delta.missing.len());
        println!("opcode_added={}", delta.added.len());
        println!("opcode_shifted={}", delta.shifted);
    }
    println!("tasks={}", profile.tasks().len());
    let counts = profile.category_counts();
    for category in TaskCategory::ALL {
        let count = counts.get(&category).copied().unwrap_or(0);
        println!("tasks_{}={count}", category.label());
    }
    println!("rtti_classes={}", profile.classes().len());
    println!("templates={}", profile.templates().len());
    let diagnostics = profile.diagnostics();
    println!("strings_scanned={}", diagnostics.strings_scanned);
    let unrecorded = if diagnostics.unrecorded.is_empty() {
        "none".to_string()
    } else {
        diagnostics.unrecorded.join(",")
    };
    println!("unrecorded={unrecorded}");
    for task in profile.tasks() {
        println!("task={task}");
    }
    for class in profile.classes() {
        println!("class={class}");
    }
    for template in profile.templates() {
        println!("template={template}");
    }
    Ok(())
}

fn probe_param(args: &[String]) -> Result<(), LucaError> {
    let mut package: Option<&Path> = None;
    let mut exe: Option<PathBuf> = None;
    let mut system_dir: Option<PathBuf> = None;
    let mut at = 0usize;
    while at < args.len() {
        match args[at].as_str() {
            "--exe" => {
                let value = args
                    .get(at + 1)
                    .ok_or_else(|| LucaError::Invalid("param --exe needs a path".to_string()))?;
                exe = Some(PathBuf::from(value));
                at += 2;
            }
            "--system-dir" => {
                let value = args.get(at + 1).ok_or_else(|| {
                    LucaError::Invalid("param --system-dir needs a directory".to_string())
                })?;
                system_dir = Some(PathBuf::from(value));
                at += 2;
            }
            other if other.starts_with("--") => {
                return Err(LucaError::Invalid(format!(
                    "param does not accept option {other}"
                )));
            }
            other => {
                if package.is_some() {
                    return Err(LucaError::Invalid(
                        "param accepts one package path".to_string(),
                    ));
                }
                package = Some(Path::new(other));
                at += 1;
            }
        }
    }
    let path = package.ok_or_else(|| LucaError::Invalid("param needs a package path".to_string()))?;
    let pak = Pak::open(path)?;
    let report = param::parse_package(&pak)?;
    println!(
        "entries={} tables={} errors={} unrecorded_fields={} opaque_bytes={}",
        pak.entry_count(),
        report.tables.len(),
        report.errors(),
        report.unrecorded_fields(),
        report.opaque_bytes(),
    );
    for table in &report.tables {
        let detail = match &table.payload {
            ParamPayload::CgTable(cg) => {
                let page_entries: usize = cg.pages.iter().map(|page| page.entries.len()).sum();
                let page_group_refs: usize = cg
                    .pages
                    .iter()
                    .flat_map(|page| page.entries.iter())
                    .filter(|word| (**word as i16) < 0)
                    .count();
                let page_aux_words: usize = cg.pages.iter().map(|page| page.aux.len()).sum();
                let group_ids: usize = cg.groups.iter().map(|group| group.ids.len()).sum();
                let domain_slots: usize = cg.domains.iter().map(|domain| domain.slots.len()).sum();
                format!(
                    "pages={} page_entries={page_entries} page_group_refs={page_group_refs} page_aux_words={page_aux_words} groups={} group_ids={group_ids} domains={} domain_slots={domain_slots}",
                    cg.pages.len(),
                    cg.groups.len(),
                    cg.domains.len(),
                )
            }
            ParamPayload::VoiceParam(voice) => {
                let distinct_masks: std::collections::BTreeSet<u64> =
                    voice.character_masks.iter().copied().collect();
                format!(
                    "characters={} columns={} declared_columns={} names={} tag={} voices={} adjustments_nonzero={} mask_bytes={} masks_distinct={} flags_nonzero={} extra_start={} extra_count={} extra_bytes={}",
                    voice.characters,
                    voice.name_columns,
                    voice.declared_columns,
                    voice.names.len(),
                    voice.header_tag,
                    voice.voices,
                    voice.adjustments.iter().filter(|value| **value != 0).count(),
                    voice.mask_bytes,
                    distinct_masks.len(),
                    voice.voice_flags.iter().filter(|value| **value != 0).count(),
                    voice.extra_voice_id_start,
                    voice.extra_voice_count,
                    voice.extra_opaque.len(),
                )
            }
            ParamPayload::CharVolume { words } => format!(
                "words={} values={}",
                words.len(),
                words
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            ParamPayload::SeUsed { records } => {
                let ids: Vec<u32> = records
                    .iter()
                    .flat_map(|record| record.ids.iter().copied())
                    .collect();
                format!(
                    "records={} ids={} min_id={} max_id={} empty_rows={}",
                    records.len(),
                    ids.len(),
                    ids.iter().min().map(u32::to_string).unwrap_or_else(|| "none".to_string()),
                    ids.iter().max().map(u32::to_string).unwrap_or_else(|| "none".to_string()),
                    records.iter().filter(|record| record.ids.is_empty()).count(),
                )
            }
            ParamPayload::SeAdjust { words } => format!(
                "words={} min_word={} max_word={}",
                words.len(),
                words.iter().min().map(u16::to_string).unwrap_or_else(|| "none".to_string()),
                words.iter().max().map(u16::to_string).unwrap_or_else(|| "none".to_string()),
            ),
            ParamPayload::NamedAdjust { records } => {
                let mut values: Vec<u8> = records.iter().map(|record| record.value).collect();
                values.sort_unstable();
                values.dedup();
                format!(
                    "records={} distinct_value_bytes={}",
                    records.len(),
                    values
                        .iter()
                        .map(u8::to_string)
                        .collect::<Vec<_>>()
                        .join(","),
                )
            }
            ParamPayload::Opaque => format!("bytes={}", table.raw.len()),
        };
        println!(
            "table={} name={} family={} records={} unrecorded={} opaque_bytes={} raw_bytes={} {detail}",
            table.entry_index,
            table.name.as_deref().unwrap_or("none"),
            table.family.label(),
            table.record_count(),
            table.unrecorded_fields,
            table.opaque_bytes(),
            table.raw.len(),
        );
    }
    for issue in &report.issues {
        println!(
            "error entry={} name={} category={}",
            issue.entry_index,
            issue.name.as_deref().unwrap_or("none"),
            issue.category,
        );
    }
    if let Some(exe) = exe {
        let image = ExeImage::open(&exe)?;
        let profile = EngineProfile::from_exe(&image)?;
        let declared: std::collections::BTreeSet<&str> = profile
            .param_tables()
            .iter()
            .map(String::as_str)
            .collect();
        let present: std::collections::BTreeSet<&str> = report
            .tables
            .iter()
            .filter_map(|table| table.name.as_deref())
            .collect();
        let unprofiled: Vec<&str> = present
            .iter()
            .copied()
            .filter(|name| !declared.contains(name))
            .collect();
        let missing: Vec<&str> = profile
            .param_tables()
            .iter()
            .map(String::as_str)
            .filter(|name| !present.contains(name))
            .collect();
        println!(
            "profile_tables={} unprofiled_tables={} missing_profile_tables={}",
            profile.param_tables().len(),
            unprofiled.len(),
            missing.len(),
        );
        for name in profile.param_tables() {
            println!("profile_table={name}");
        }
        if !unprofiled.is_empty() {
            println!("unprofiled={}", unprofiled.join(","));
        }
    }
    if let Some(dir) = system_dir {
        let scan = param::scan_system_files(&dir)?;
        for file in &scan.files {
            println!(
                "system_file name={} kind={} bytes={} unrecorded={}",
                file.name,
                file.kind.label(),
                file.bytes.len(),
                file.unrecorded_fields,
            );
        }
        for skipped in &scan.skipped {
            println!("system_skipped={skipped}");
        }
        println!(
            "system_files={} system_bytes={}",
            scan.files.len(),
            scan.files.iter().map(|file| file.bytes.len()).sum::<usize>(),
        );
    }
    println!(
        "summary tables={} errors={} unrecorded_fields={} opaque_bytes={}",
        report.tables.len(),
        report.errors(),
        report.unrecorded_fields(),
        report.opaque_bytes(),
    );
    if report.errors() == 0 {
        Ok(())
    } else {
        Err(LucaError::Invalid(format!(
            "PARAM package reported {} errors",
            report.errors()
        )))
    }
}

fn probe_boot(args: &[String]) -> Result<(), LucaError> {
    let [game_root, executable] = args else {
        return Err(LucaError::Invalid(
            "boot expects <game-root> <exe>".to_string(),
        ));
    };
    let image = ExeImage::open(executable)?;
    let engine = EngineProfile::from_exe(&image)?;
    let root = shinki_emu_luca::session::resource_root("", Path::new(game_root));
    let index = ResourceIndex::open_with_exe(&root, &image)?;
    let plan = shinki_emu_luca::ui::boot_logo::discover(&index, Some(&engine), 1920, 1080);
    let diagnostics = &plan.diagnostics;
    let facts = engine.boot_logo_facts();
    println!("boot_logos={}", plan.entries.len());
    println!("boot_source=profile");
    println!("boot_token_from_profile={}", diagnostics.token_from_profile);
    println!("boot_token_fallback={}", diagnostics.token_fallback);
    println!("boot_order_from_code={}", diagnostics.order_from_code);
    println!("boot_order_fallback={}", diagnostics.order_fallback);
    println!("boot_timing_fallback={}", diagnostics.timing_fallback);
    println!("boot_hold_from_code={}", diagnostics.hold_from_code);
    println!("boot_hold_from_data={}", diagnostics.hold_from_data);
    println!("boot_code_refs={}", facts.code_refs.len());
    println!("boot_full_frame_candidates={}", diagnostics.full_frame_candidates);
    println!("boot_non_opaque_candidates={}", diagnostics.non_opaque_candidates);
    println!("boot_unmatched_candidates={}", diagnostics.unmatched_candidates);
    println!("boot_missing_logo={}", diagnostics.missing_logo);
    println!("boot_hold_ticks={}", plan.timing.hold_ticks);
    println!("boot_fade_ticks={}", plan.timing.fade_ticks);
    println!("boot_skip_fade_ticks={}", plan.timing.skip_fade_ticks);
    println!(
        "boot_background={},{},{},{}",
        plan.background[0], plan.background[1], plan.background[2], plan.background[3]
    );
    println!("boot_skip={}", plan.skip.as_str());
    for (step, entry) in plan.entries.iter().enumerate() {
        println!(
            "step={step} id={} name={} hold_ticks={}",
            entry.image_id, entry.name, plan.timing.hold_ticks
        );
    }
    Ok(())
}

fn probe_options(args: &[String]) -> Result<(), LucaError> {
    let [game_root, executable] = args else {
        return Err(LucaError::Invalid(
            "options expects <game-root> <exe>".to_string(),
        ));
    };
    let image = ExeImage::open(executable)?;
    let engine = EngineProfile::from_exe(&image)?;
    let root = shinki_emu_luca::session::resource_root("", Path::new(game_root));
    let index = ResourceIndex::open_with_exe(&root, &image)?;
    let config = shinki_emu_luca::config::GlobalConfig::engine_defaults(Some(&engine), &index);
    let ui = shinki_emu_luca::ui::UiPack::load_with_config(&index, &config, Some(&engine));
    let options = &ui.options;
    println!(
        "options_family={} background={} tabs={} parts={} preview={} check={} profile_templates={} missing={} fallback={}",
        options.diagnostics.family,
        options.diagnostics.background,
        options.diagnostics.tab_sheets,
        options.diagnostics.parts,
        options.diagnostics.preview,
        options.diagnostics.check,
        options.diagnostics.profile_templates,
        options.diagnostics.missing,
        options.diagnostics.fallback,
    );
    let summary = options.summary(&config);
    println!("options_summary: {summary}");
    let mut native_files = 0usize;
    if let Ok(scan) = param::scan_system_files(Path::new(game_root)) {
        for file in &scan.files {
            let lower = file.name.to_ascii_lowercase();
            if !matches!(lower.as_str(), "config.dat" | "config2.dat") {
                continue;
            }
            match shinki_emu_luca::config::native::parse(&file.bytes) {
                Ok(document) => {
                    native_files += 1;
                    println!(
                        "options_native_config file={} blocks={} trailing={} roundtrip={}",
                        file.relative,
                        document.blocks.len(),
                        document.trailing.len(),
                        document
                            .serialize()
                            .is_ok_and(|written| written == file.bytes),
                    );
                }
                Err(error) => println!("options_native_config file={} error={error}", file.relative),
            }
        }
    }
    println!("options_native_files={native_files}");
    Ok(())
}

fn probe_save_ui(args: &[String]) -> Result<(), LucaError> {
    let [game_root, executable] = args else {
        return Err(LucaError::Invalid(
            "save-ui expects <game-root> <exe>".to_string(),
        ));
    };
    let image = ExeImage::open(executable)?;
    let engine = EngineProfile::from_exe(&image)?;
    let root = shinki_emu_luca::session::resource_root("", Path::new(game_root));
    let index = ResourceIndex::open_with_exe(&root, &image)?;
    let mut config = shinki_emu_luca::config::GlobalConfig::engine_defaults(Some(&engine), &index);
    if let Ok(scan) = param::scan_system_files(Path::new(game_root)) {
        let _ = config.apply_system_scan(&scan);
    }
    let ui = shinki_emu_luca::ui::UiPack::load_with_config(&index, &config, Some(&engine));
    let plan = &ui.save_load;
    let facts = engine.save_facts();
    let slots: Vec<String> = facts.literal_slots.iter().map(u32::to_string).collect();
    println!(
        "save_load_facts: quick_save={} autosave={} literal_slots={}",
        facts.has_quick_save,
        facts.has_autosave_indicator,
        slots.join(",")
    );
    println!(
        "save_load_diagnostics: pages={} manual_pages={} labels={} auto={} quick={} quick_from_profile={} profile_templates={} missing={} fallback={}",
        plan.diagnostics.pages,
        plan.diagnostics.manual_pages,
        plan.diagnostics.page_labels,
        plan.diagnostics.auto_slot,
        plan.diagnostics.quick_slot,
        plan.diagnostics.quick_slot_from_profile,
        plan.diagnostics.profile_templates,
        plan.diagnostics.missing,
        plan.diagnostics.fallback,
    );
    println!("save_load_summary: {}", plan.summary(&config));
    let declared = shinki_emu_luca::save::Directories {
        save_directory: Path::new(game_root).join("savedata"),
        cache_directory: None,
        data_directory: None,
    };
    let environment = std::env::var_os(shinki_emu_luca::save::NATIVE_SAVEDATA_ENV);
    let native_rules = native_save_root_rules(Path::new(executable), &config, &engine);
    let root_plan = shinki_emu_luca::save::resolve_save_roots(
        &declared,
        &config.save_root,
        environment.as_deref(),
        Some(Path::new(game_root)),
        &native_rules,
    );
    println!(
        "{}",
        shinki_emu_luca::save::manager::save_root_plan_line(&root_plan)
    );
    let root_summary = shinki_emu_luca::save::manager::summarize_save_roots(
        &root_plan,
        Some(plan),
        &config,
    );
    println!("{}", root_summary.summary_line());
    let mut directories: Vec<PathBuf> = Vec::new();
    if let Some(external) = std::env::var_os("SHINKI_LUCA_NATIVE_SAVEDATA") {
        for path in std::env::split_paths(&external) {
            if path.is_dir() {
                directories.push(path);
            }
        }
    }
    directories.sort();
    directories.dedup();
    let mut native_lines = Vec::new();
    let mut write_lines = Vec::new();
    let mut native_slots = 0usize;
    let mut native_rejected = 0usize;
    let mut native_ignored = 0usize;
    let mut native_skipped = 0usize;
    let mut native_visible = 0usize;
    let mut native_thumbs = 0usize;
    let mut write_slots = 0usize;
    let mut write_rewritable = 0usize;
    let mut write_md5 = 0usize;
    let mut write_xxh64 = 0usize;
    let mut write_compact = 0usize;
    let mut write_extended = 0usize;
    let mut write_thumbs = 0usize;
    let mut write_decoded = 0usize;
    let mut write_verified = 0usize;
    let mut write_unknown_fields = 0usize;
    let mut write_unknown_bytes = 0usize;
    for (index, directory) in directories.iter().enumerate() {
        let report = native::import_directory(directory)?;
        native_rejected += report.rejected.len();
        native_ignored += report.ignored;
        native_skipped += report.skipped;
        let manager = shinki_emu_luca::save::manager::SaveDataManager::load(directory)?;
        if manager.rejected != 0 || manager.fallback_errors != 0 || manager.store_error {
            return Err(LucaError::Invalid(format!(
                "save-ui native sample directory {} failed validation",
                directory.display()
            )));
        }
        for slot in manager.native_slots().values() {
            let draft = native::NativeSlotWrite::from_import(slot);
            let encoded = draft
                .encode_slot()
                .map_err(|issue| LucaError::Invalid(format!("native write prediction: {issue}")))?;
            write_slots += 1;
            write_rewritable += 1;
            match slot.container.variant {
                native::NativeVariant::Md5 => write_md5 += 1,
                native::NativeVariant::Xxh64 => write_xxh64 += 1,
            }
            match slot.info.as_ref().map(|info| info.kind) {
                Some(native::NativeInfoKind::Compact) => write_compact += 1,
                Some(native::NativeInfoKind::Extended) => write_extended += 1,
                None => {}
            }
            if encoded.thumbnail.is_some() {
                write_thumbs += 1;
            }
            if let Ok(state) = slot.decode_body() {
                write_decoded += 1;
                write_verified += state.verified_fields;
                write_unknown_fields += state.unknown_fields;
                write_unknown_bytes += state.unknown_bytes;
            }
            write_lines.push(format!(
                "dir={index} slot={:03} variant={} compression={} info_kind={} thumb={} write_digest={:016x}",
                slot.slot,
                slot.container.variant.label(),
                slot.container.compression.label(),
                slot.info
                    .as_ref()
                    .map(|info| info.kind.label())
                    .unwrap_or("absent"),
                encoded.thumbnail.is_some(),
                encoded.digest()
            ));
        }
        let occupied = manager.occupancy();
        let mut visible = Vec::new();
        let mut thumbs = 0usize;
        for slot in occupied.iter().copied() {
            if slot == 0 {
                continue;
            }
            let native = manager
                .native_slot(slot)
                .ok_or_else(|| LucaError::Invalid("listed save slot is not native".to_string()))?;
            if native.thumbnail.is_some() {
                thumbs += 1;
            }
            let appears = (0..plan.diagnostics.pages).any(|page| {
                plan.page_slots_with_occupied(
                    &config,
                    shinki_emu_luca::ui::save_load::SaveLoadMode::Load,
                    page,
                    &occupied,
                )
                .contains(&slot)
            });
            if appears {
                visible.push(slot);
            }
        }
        native_lines.push(format!(
            "dir={index} occupied={} visible={} thumbs={thumbs}",
            occupied.len(),
            visible.len()
        ));
        native_slots += occupied.len();
        native_visible += visible.len();
        native_thumbs += thumbs;
    }
    native_lines.sort();
    let native_digest = native::fnv1a64(native_lines.join("\n").as_bytes());
    println!(
        "save_load_native_summary dirs={} occupied={} visible={} thumbs={} rejected={} ignored={} skipped={} digest={:016x}",
        directories.len(),
        native_slots,
        native_visible,
        native_thumbs,
        native_rejected,
        native_ignored,
        native_skipped,
        native_digest
    );
    write_lines.sort();
    let write_digest = native::fnv1a64(write_lines.join("\n").as_bytes());
    println!(
        "save_load_native_write_summary dirs={} slots={} rewritable={} variant_md5={} variant_xxh64={} info_compact={} info_extended={} thumbnails={} body_decoded={} body_verified_fields={} body_unknown_fields={} body_unknown_bytes={} digest={:016x}",
        directories.len(),
        write_slots,
        write_rewritable,
        write_md5,
        write_xxh64,
        write_compact,
        write_extended,
        write_thumbs,
        write_decoded,
        write_verified,
        write_unknown_fields,
        write_unknown_bytes,
        write_digest
    );
    let mode = shinki_emu_luca::ui::save_load::SaveLoadMode::Load;
    let plan_manager = shinki_emu_luca::save::manager::SaveDataManager::load_with_plan(
        &root_plan,
        engine.native_save_variant(),
    )?;
    let occupied = plan_manager.occupancy();
    let views = shinki_emu_luca::ui::save_load::views_from_manager(&plan_manager);
    println!(
        "{}",
        plan.layout_summary(&config, mode, &occupied, &views, ui.body_font.as_ref())
    );
    let layout = plan.layout(&config, mode, 0, &occupied);
    let hud_layout = ui.hud.layout(&config, None);
    let hud_actions: Vec<String> = hud_layout
        .buttons
        .iter()
        .map(|button| {
            let cx = button.rect.x + i32::try_from(button.rect.width / 2).unwrap_or(0);
            let cy = button.rect.y + i32::try_from(button.rect.height / 2).unwrap_or(0);
            let hit = hud_layout.hit(f64::from(cx), f64::from(cy));
            format!(
                "{}:{},{}:{}",
                button.action.as_str(),
                button.rect.x,
                button.rect.y,
                hit.map_or("none", |action| action.as_str())
            )
        })
        .collect();
    let menu_actions: Vec<&str> = ui
        .system_menu
        .items
        .iter()
        .map(|item| item.action.label())
        .collect();
    let save_menu_items = menu_actions
        .iter()
        .filter(|label| matches!(**label, "save" | "load" | "quick_save" | "quick_load"))
        .count();
    let input_digest = shinki_emu_luca::save::native::fnv1a64(
        format!(
            "skin={} interactive={} actions={} menu={}",
            ui.hud.skin().as_str(),
            hud_layout.interactive(),
            hud_actions.join(";"),
            menu_actions.join(";")
        )
        .as_bytes(),
    );
    println!(
        "save_load_input_summary hud_skin={} hud_buttons={} hud_interactive={} hud_actions=[{}] system_menu_items={} save_menu_items={} save_load_cells={} save_load_hit_first={} digest={:016x}",
        ui.hud.skin().as_str(),
        hud_layout.buttons.len(),
        hud_layout.interactive(),
        hud_actions.join(","),
        ui.system_menu.items.len(),
        save_menu_items,
        layout.cells.len(),
        layout
            .cells
            .first()
            .and_then(|cell| {
                let (cx, cy) = cell.rect.center();
                layout.hit_cell(f64::from(cx), f64::from(cy))
            })
            .map_or(0, |index| index + 1),
        input_digest
    );
    let mut rejection_lines = Vec::new();
    let mut body_rejected = 0usize;
    let mut ready = 0usize;
    let mut visible_slots = 0usize;
    for slot in occupied.iter().copied() {
        let appears = (0..plan.diagnostics.pages).any(|page| {
            plan.page_slots_with_occupied(&config, mode, page, &occupied)
                .contains(&slot)
        });
        let state = match plan_manager.slot_load_state(slot) {
            Some(shinki_emu_luca::save::manager::SlotLoadState::Ready) => {
                ready += 1;
                "ready"
            }
            Some(shinki_emu_luca::save::manager::SlotLoadState::BodyRejected) => {
                body_rejected += 1;
                "body_rejected"
            }
            Some(shinki_emu_luca::save::manager::SlotLoadState::System) => "system",
            None => "missing",
        };
        if appears {
            visible_slots += 1;
        }
        rejection_lines.push(format!(
            "slot={slot:03} state={state} visible={appears}"
        ));
    }
    rejection_lines.sort();
    let rejection_digest =
        shinki_emu_luca::save::native::fnv1a64(rejection_lines.join("\n").as_bytes());
    println!(
        "save_load_rejection_summary slots={} visible={} container_rejected={} ready={} body_rejected={} fallback_errors={} store_error={} digest={:016x}",
        occupied.len(),
        visible_slots,
        plan_manager.rejected,
        ready,
        body_rejected,
        plan_manager.fallback_errors,
        plan_manager.store_error,
        rejection_digest
    );
    Ok(())
}

fn probe_gallery(args: &[String]) -> Result<(), LucaError> {
    let [game_root, executable] = args else {
        return Err(LucaError::Invalid(
            "gallery expects <game-root> <exe>".to_string(),
        ));
    };
    let image = ExeImage::open(executable)?;
    let engine = EngineProfile::from_exe(&image)?;
    let root = shinki_emu_luca::session::resource_root("", Path::new(game_root));
    let index = ResourceIndex::open_with_exe(&root, &image)?;
    let config = shinki_emu_luca::config::GlobalConfig::engine_defaults(Some(&engine), &index);
    let ui = shinki_emu_luca::ui::UiPack::load_with_config(&index, &config, Some(&engine));
    let plan = &ui.gallery;
    let diagnostics = &plan.diagnostics;
    println!(
        "gallery_diagnostics: source={} pages={} items={} groups={} refs={} standalone={} members={} unique_ids={} indexed={} collection={} issues={} previews={} preview_missing={} background={} frame={} closed={} cursor={} scroll_marks={} scroll_pieces={} labels={} tabs={} pointers={} decorations={} preview_template={} variant_template={} profile_templates={} missing={} fallback={}",
        diagnostics.source,
        diagnostics.pages,
        diagnostics.items,
        diagnostics.groups,
        diagnostics.refs,
        diagnostics.standalone,
        diagnostics.members,
        diagnostics.unique_ids,
        diagnostics.indexed,
        diagnostics.collection,
        diagnostics.issues,
        diagnostics.previews,
        diagnostics.preview_missing,
        diagnostics.background,
        diagnostics.frame,
        diagnostics.closed,
        diagnostics.cursor,
        diagnostics.scroll_marks,
        diagnostics.scroll_pieces,
        diagnostics.labels,
        diagnostics.tabs,
        diagnostics.pointers,
        diagnostics.decorations,
        diagnostics.preview_template,
        diagnostics.variant_template,
        diagnostics.profile_templates,
        diagnostics.missing,
        diagnostics.fallback,
    );
    println!("gallery_summary: {}", plan.summary(&config));
    Ok(())
}

fn probe_voice_music(args: &[String]) -> Result<(), LucaError> {
    let [game_root, executable] = args else {
        return Err(LucaError::Invalid(
            "voice-music expects <game-root> <exe>".to_string(),
        ));
    };
    let image = ExeImage::open(executable)?;
    let engine = EngineProfile::from_exe(&image)?;
    let root = shinki_emu_luca::session::resource_root("", Path::new(game_root));
    let index = ResourceIndex::open_with_exe(&root, &image)?;
    let config = shinki_emu_luca::config::GlobalConfig::engine_defaults(Some(&engine), &index);
    let ui = shinki_emu_luca::ui::UiPack::load_with_config(&index, &config, Some(&engine));
    let plan = &ui.audio_archive;
    println!("voice_music_params: {}", plan.params_summary());
    println!("voice_music_ui: {}", plan.ui_summary(&config));
    println!("voice_music_summary: {}", plan.summary(&config));
    Ok(())
}

fn probe_title(args: &[String]) -> Result<(), LucaError> {
    let [game_root, executable] = args else {
        return Err(LucaError::Invalid(
            "title expects <game-root> <exe>".to_string(),
        ));
    };
    let image = ExeImage::open(executable)?;
    let engine = EngineProfile::from_exe(&image)?;
    let root = shinki_emu_luca::session::resource_root("", Path::new(game_root));
    let index = ResourceIndex::open_with_exe(&root, &image)?;
    let facts = engine.title_facts();
    let discovery = shinki_emu_luca::ui::title::discover(&index, 1920, 1080, Some(&engine));
    let diagnostics = &discovery.diagnostics;
    println!("title_classes={}", facts.classes_matched);
    println!("title_vtable_entries={}", facts.vtable_entries);
    println!("title_scanned_functions={}", facts.scanned_functions);
    println!("title_references={}", facts.image_refs.len());
    println!("title_matched_references={}", diagnostics.matched_references);
    println!("title_unreferenced_role_assets={}", diagnostics.unreferenced_role_assets);
    println!("title_fallback={}", diagnostics.profile_fallback);
    println!("title_backgrounds={}", diagnostics.backgrounds);
    println!("title_missing={}", diagnostics.missing_count());
    println!(
        "title_audio_refs={} title_audio_resolved={} title_audio_missing={} title_menu_tasks={} title_unrouted={} title_animation_frames={} title_animation_fallback={}",
        diagnostics.audio_references,
        diagnostics.audio_resolved,
        diagnostics.audio_missing,
        diagnostics.menu_tasks,
        diagnostics.unrouted_menu_items,
        diagnostics.animation_frames,
        diagnostics.animation_timing_fallback,
    );
    println!(
        "title_task_class={} images={} audio={} tasks={}",
        facts.task_classes.len(),
        facts.image_refs.len(),
        facts
            .task_classes
            .iter()
            .map(|class| class.audio_refs.len())
            .sum::<usize>(),
        facts
            .task_classes
            .iter()
            .map(|class| class.task_refs.len())
            .sum::<usize>(),
    );
    for class in &facts.task_classes {
        println!(
            "title_class name={} images={} audio={} tasks={}",
            class.name,
            class.image_refs.len(),
            class.audio_refs.len(),
            class.task_refs.len(),
        );
    }
    let placed = |label: &str, placed: &shinki_emu_luca::ui::PlacedImage| {
        println!(
            "title_{label} x={} y={} w={} h={} scale_milli={}",
            placed.x,
            placed.y,
            (placed.image.width as f32 * placed.scale).round() as i32,
            (placed.image.height as f32 * placed.scale).round() as i32,
            (placed.scale * 1000.0).round() as i64,
        );
    };
    if let Some(screen) = discovery.screen.as_ref() {
        if let (Some(id), Some(name)) = (screen.background_id, screen.background_name.as_ref()) {
            println!("title_background_id={id} title_background_name={name}");
        }
        if let Some(background) = &screen.background {
            placed("background_layout", background);
        }
        if let Some(logo) = &screen.logo {
            placed("logo_layout", logo);
        }
        if let Some(glow) = &screen.logo_glow {
            placed("logo_glow_layout", glow);
        }
        if let Some(menu) = &screen.menu {
            println!(
                "title_menu w={} h={} items={} selection_box={}",
                (menu.image.width as f32 * menu.scale).round() as u32,
                (menu.image.height as f32 * menu.scale).round() as u32,
                menu.items.len(),
                menu.selection_box,
            );
            for (index, item) in menu.items.iter().enumerate() {
                println!(
                    "title_item index={index} x={} y={} w={} h={} source={},{},{},{}",
                    item.x,
                    item.y,
                    item.width,
                    item.height,
                    item.normal.x,
                    item.normal.y,
                    item.normal.width,
                    item.normal.height,
                );
            }
        }
        if let Some(bar) = &screen.bar {
            placed("bar_layout", bar);
        }
        if let Some(arrow) = &screen.arrow {
            println!(
                "title_arrow w={} h={} scale_milli={}",
                arrow.image.width,
                arrow.image.height,
                (arrow.scale * 1000.0).round() as i64,
            );
        }
        for copyright in &screen.copyright {
            placed("copyright_layout", copyright);
        }
        for layer in &screen.effects {
            println!(
                "title_effect id={} rva={} name={}",
                layer.image_id, layer.reference_rva, layer.name
            );
        }
        for movie in &screen.movies {
            println!(
                "title_movie id={} rva={} name={}",
                movie.image_id, movie.reference_rva, movie.name
            );
        }
        println!(
            "title_animation frame_ticks={} timing_fallback={} transition_ticks={} movie={}",
            screen.animation.frame_ticks,
            screen.animation.timing_fallback,
            screen.transition_ticks,
            screen
                .animation
                .movie
                .as_ref()
                .map_or("none", |movie| movie.name.as_str()),
        );
        for (index, route) in screen.menu_routes.iter().enumerate() {
            println!("title_route index={index} action={}", route.label());
        }
        if let Some(word) = &screen.audio.bgm {
            println!(
                "title_audio kind=bgm word={} name={} package={}",
                word.word, word.name, word.package
            );
        }
        if let Some(word) = &screen.audio.se {
            println!(
                "title_audio kind=se word={} name={} package={}",
                word.word, word.name, word.package
            );
        }
    }
    println!(
        "summary {}",
        shinki_emu_luca::ui::title::summary(discovery.screen.as_ref(), diagnostics)
    );
    println!(
        "animation_summary {}",
        shinki_emu_luca::ui::title::animation_summary(discovery.screen.as_ref(), diagnostics)
    );
    Ok(())
}

fn probe_system_menu(args: &[String]) -> Result<(), LucaError> {
    let mut language: Option<String> = None;
    let mut positional: Vec<String> = Vec::new();
    let mut index = 0usize;
    while let Some(argument) = args.get(index) {
        index += 1;
        match argument.as_str() {
            "--language" => {
                let value = args
                    .get(index)
                    .ok_or_else(|| LucaError::Invalid("--language needs a value".to_string()))?;
                index += 1;
                language = Some(value.clone());
            }
            other if other.starts_with("--") => {
                return Err(LucaError::Invalid(format!("unknown option {other}")));
            }
            other => positional.push(other.to_string()),
        }
    }
    let [game_root, executable] = positional.as_slice() else {
        return Err(LucaError::Invalid(
            "system-menu expects <game-root> <exe>".to_string(),
        ));
    };
    let image = ExeImage::open(Path::new(executable))?;
    let engine = EngineProfile::from_exe(&image)?;
    let root = shinki_emu_luca::session::resource_root("", Path::new(game_root));
    let index = ResourceIndex::open_with_exe(&root, &image)?;
    let mut config = shinki_emu_luca::config::GlobalConfig::engine_defaults(Some(&engine), &index);
    if let Some(language) = language {
        config.language = language;
    }
    let mut ui = shinki_emu_luca::ui::UiPack::load_with_config(&index, &config, Some(&engine));
    let _ = ui.take_body_font();
    let plan = &ui.system_menu;
    println!("system_menu_summary: {}", plan.summary(&config));
    println!(
        "system_menu_language_summary: {}",
        plan.language_summary(&config)
    );
    for (index, item) in plan.items.iter().enumerate() {
        println!(
            "system_menu_item index={index} action={} group={} column={} source={},{},{},{} selected={},{},{},{}",
            item.action.label(),
            item.group,
            item.column,
            item.normal_source.x,
            item.normal_source.y,
            item.normal_source.width,
            item.normal_source.height,
            item.selected_source.x,
            item.selected_source.y,
            item.selected_source.width,
            item.selected_source.height,
        );
    }
    Ok(())
}


fn probe_mvt(args: &[String]) -> Result<(), LucaError> {
    use shinki_emu_luca::mvt;

    let mut at = 0u64;
    let mut packages = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--at" => at = count(iter.next(), "--at")?,
            other if other.starts_with("--") => {
                return Err(LucaError::Invalid(format!(
                    "unknown option for mvt: {other}"
                )));
            }
            path => packages.push(PathBuf::from(path)),
        }
    }
    if packages.len() != 1 {
        return Err(LucaError::Invalid(
            "mvt expects exactly one package".to_string(),
        ));
    }
    let pak = Pak::open(&packages[0])?;
    let mut selected = None;
    for index in 0..pak.entry_count() {
        let Some(entry) = pak.entry_meta(index) else {
            continue;
        };
        if entry.length < mvt::MAGIC.len() as u32 {
            continue;
        }
        let mut head = [0u8; 4];
        pak.entry_reader(index)?.read_exact(&mut head)?;
        if head == mvt::MAGIC {
            selected = Some(index);
            break;
        }
    }
    let Some(index) = selected else {
        return Err(LucaError::NotFound);
    };
    let bytes = pak.entry_bytes(index)?;
    let mut decoder = mvt::MvtDecoder::open(&bytes, mvt::MvtLoop::Once)?;
    let header = decoder.header();
    println!(
        "entry={index} width={} height={} display_width={} display_height={} fps={} flags={},{},{},{} payload_bytes={} frame_interval_us={}",
        header.width,
        header.height,
        header.display_width,
        header.display_height,
        header.fps,
        header.flags[0],
        header.flags[1],
        header.flags[2],
        header.flags[3],
        header.payload_len,
        header.frame_interval_us().unwrap_or(0),
    );
    let mut frames = 0u64;
    let mut selected_frame = None;
    let mut last_pts = 0u64;
    let mut last_duration = 0u64;
    while let Some(frame) = decoder.next_blocking()? {
        if frames == at {
            selected_frame = Some((
                frame.pts_us,
                frame.duration_us,
                frame.image.width,
                frame.image.height,
                mvt::frame_hash(&frame),
            ));
        }
        last_pts = frame.pts_us;
        last_duration = frame.duration_us;
        frames = frames
            .checked_add(1)
            .ok_or_else(|| LucaError::Invalid("MVT frame count overflowed".to_string()))?;
    }
    let end_us = last_pts.saturating_add(last_duration);
    println!(
        "frames={frames} end_us={end_us} loops_completed={}",
        decoder.loops_completed()
    );
    let Some((pts, duration, width, height, hash)) = selected_frame else {
        return Err(LucaError::Invalid(format!(
            "MVT frame {at} is outside the {frames} decoded frames"
        )));
    };
    let byte_count = u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(4);
    println!(
        "frame index={at} pts_us={pts} duration_us={duration} size={width}x{height} bytes={byte_count} hash={hash:016x}"
    );
    println!(
        "summary entry={index} width={} height={} display_width={} display_height={} fps={} frames={frames} at={at} hash={hash:016x}",
        header.width, header.height, header.display_width, header.display_height, header.fps,
    );
    Ok(())
}

fn probe_native_save(args: &[String]) -> Result<(), LucaError> {
    let paths: Vec<PathBuf> = args.iter().map(PathBuf::from).collect();
    let report = native::probe_paths(&paths)?;
    println!("{}", report.render());
    Ok(())
}

fn probe_native_import(args: &[String]) -> Result<(), LucaError> {
    let mut reports = Vec::new();
    let mut total_slots = 0usize;
    let mut total_rejected = 0usize;
    let mut total_ignored = 0usize;
    let mut total_skipped = 0usize;
    let mut body_totals = native::NativeBodySummary::default();
    for arg in args {
        let report = native::import_directory(Path::new(arg))?;
        total_slots += report.slots.len();
        total_rejected += report.rejected.len();
        total_ignored += report.ignored;
        total_skipped += report.skipped;
        let body = report.body_summary();
        body_totals.slots += body.slots;
        body_totals.decoded += body.decoded;
        body_totals.verified_fields += body.verified_fields;
        body_totals.unknown_fields += body.unknown_fields;
        body_totals.unknown_bytes += body.unknown_bytes;
        body_totals.history_records += body.history_records;
        body_totals.queue_records += body.queue_records;
        reports.push(report);
    }
    let joined = reports
        .iter()
        .map(native::NativeDirectoryImport::render)
        .collect::<Vec<_>>()
        .join("\n");
    for rendered in &reports {
        println!("{}", rendered.render());
    }
    body_totals.digest = native::fnv1a64(
        reports
            .iter()
            .flat_map(|report| report.body_lines())
            .collect::<Vec<_>>()
            .join("\n")
            .as_bytes(),
    );
    println!(
        "native_import_total dirs={} slots={} rejected={} ignored={} skipped={} body_decoded={} body_verified_fields={} body_unknown_fields={} body_unknown_bytes={} body_state_digest={:016x} hash={:016x}",
        reports.len(),
        total_slots,
        total_rejected,
        total_ignored,
        total_skipped,
        body_totals.decoded,
        body_totals.verified_fields,
        body_totals.unknown_fields,
        body_totals.unknown_bytes,
        body_totals.digest,
        native::fnv1a64(joined.as_bytes())
    );
    Ok(())
}

fn probe_native_write(args: &[String]) -> Result<(), LucaError> {
    let source = PathBuf::from(&args[0]);
    let destination = PathBuf::from(&args[1]);
    let report = native::import_directory(&source)?;
    std::fs::create_dir_all(&destination)?;
    let source_canonical = std::fs::canonicalize(&source)?;
    let destination_canonical = std::fs::canonicalize(&destination)?;
    if destination_canonical == source_canonical
        || destination_canonical.starts_with(&source_canonical)
    {
        return Err(LucaError::Invalid(
            "native-write destination must be outside the source directory".to_string(),
        ));
    }
    let mut lines = Vec::new();
    let mut field_lines = Vec::new();
    let mut variant_md5 = 0usize;
    let mut variant_xxh64 = 0usize;
    let mut info_compact = 0usize;
    let mut info_extended = 0usize;
    let mut thumbnails = 0usize;
    let mut body_decoded = 0usize;
    let mut body_verified = 0usize;
    let mut body_unknown_fields = 0usize;
    let mut body_unknown_bytes = 0usize;
    for slot in &report.slots {
        let draft = native::NativeSlotWrite::from_import(slot);
        let encoded = draft
            .encode_slot()
            .map_err(|issue| LucaError::Invalid(format!("native write summary: {issue}")))?;
        match slot.container.variant {
            native::NativeVariant::Md5 => variant_md5 += 1,
            native::NativeVariant::Xxh64 => variant_xxh64 += 1,
        }
        match slot.info.as_ref().map(|info| info.kind) {
            Some(native::NativeInfoKind::Compact) => info_compact += 1,
            Some(native::NativeInfoKind::Extended) => info_extended += 1,
            None => {}
        }
        if encoded.thumbnail.is_some() {
            thumbnails += 1;
        }
        if let Ok(state) = slot.decode_body() {
            body_decoded += 1;
            body_verified += state.verified_fields;
            body_unknown_fields += state.unknown_fields;
            body_unknown_bytes += state.unknown_bytes;
        }
        field_lines.push(format!(
            "slot={:03} variant={} compression={} info_kind={} thumb={} field_digest={:016x}",
            slot.slot,
            slot.container.variant.label(),
            slot.container.compression.label(),
            slot.info
                .as_ref()
                .map(|info| info.kind.label())
                .unwrap_or("absent"),
            encoded.thumbnail.is_some(),
            encoded.digest()
        ));
        let outcome = native::write_slot(
            &destination,
            &draft,
            native::NativeWriteOptions {
                overwrite: false,
                backup: false,
            },
        )?;
        lines.push(format!(
            "slot={:03} compression={} payload_bytes={} written={}",
            slot.slot,
            slot.container.compression.label(),
            slot.container.raw.len(),
            outcome.written.len()
        ));
    }
    let verify = native::import_directory(&destination)?;
    if !verify.rejected.is_empty() || verify.slots_digest() != report.slots_digest() {
        return Err(LucaError::Invalid(
            "written native slots do not verify against the source".to_string(),
        ));
    }
    lines.sort();
    for line in &lines {
        println!("{line}");
    }
    println!(
        "native_write slots={} rejected={} ignored={} skipped={} verified=true hash={:016x}",
        report.slots.len(),
        report.rejected.len(),
        report.ignored,
        report.skipped,
        native::fnv1a64(lines.join("\n").as_bytes())
    );
    field_lines.sort();
    println!(
        "native_write_fields slots={} variant_md5={} variant_xxh64={} info_compact={} info_extended={} thumbnails={} body_decoded={} body_verified_fields={} body_unknown_fields={} body_unknown_bytes={} digest={:016x}",
        report.slots.len(),
        variant_md5,
        variant_xxh64,
        info_compact,
        info_extended,
        thumbnails,
        body_decoded,
        body_verified,
        body_unknown_fields,
        body_unknown_bytes,
        native::fnv1a64(field_lines.join("\n").as_bytes())
    );
    Ok(())
}

fn probe_native_system(args: &[String]) -> Result<(), LucaError> {
    use shinki_emu_luca::save::system::SystemSaveData;

    let mut summary_lines = Vec::new();
    let mut total_slots = 0usize;
    for (index, arg) in args.iter().enumerate() {
        let report = native::import_directory(Path::new(arg))?;
        let mut lines = Vec::new();
        for slot in &report.slots {
            if native::classify_slot(slot.slot) != native::NativeSlotClass::System {
                continue;
            }
            let system = SystemSaveData::from_import(slot)
                .map_err(|issue| LucaError::Invalid(format!("native system slot: {issue}")))?;
            lines.push(system.summary_line());
        }
        lines.sort();
        for line in &lines {
            println!("{line}");
        }
        let digest = native::fnv1a64(lines.join("\n").as_bytes());
        let summary = format!(
            "native_system dir={} slots={} rejected={} ignored={} skipped={} hash={:016x}",
            index,
            lines.len(),
            report.rejected.len(),
            report.ignored,
            report.skipped,
            digest
        );
        println!("{summary}");
        summary_lines.push(summary);
        total_slots += lines.len();
    }
    println!(
        "native_system_total dirs={} slots={} hash={:016x}",
        args.len(),
        total_slots,
        native::fnv1a64(summary_lines.join("\n").as_bytes())
    );
    Ok(())
}

fn probe_tasks(args: &[String]) -> Result<(), LucaError> {
    let mut flow = false;
    let mut positionals = Vec::new();
    for arg in args {
        if arg == "--flow" {
            flow = true;
        } else if arg.starts_with("--") {
            return Err(LucaError::Invalid(format!("unknown option for tasks: {arg}")));
        } else {
            positionals.push(arg.clone());
        }
    }
    if positionals.len() < 2 {
        return Err(LucaError::Invalid(
            "tasks expects <exe> <pak>...".to_string(),
        ));
    }
    let exe = Path::new(&positionals[0]);
    let image = ExeImage::open(exe)?;
    let profile = EngineProfile::from_exe(&image)?;
    let script_profile = ScriptProfile::from_engine_profile(&profile, ScriptLayout::MULTILINGUAL);
    let mut table: Option<task::TaskTable> = None;
    let mut scans = Vec::new();
    let mut packages = Vec::new();
    let mut package_count = 0usize;
    for arg in &positionals[1..] {
        package_count += 1;
        let pak = Pak::open(Path::new(arg))?;
        if let Some(found) = task::TaskTable::from_package(&pak)? {
            match &table {
                Some(existing) if existing.names() != found.names() => {
                    return Err(LucaError::Invalid(
                        "task tables differ between the given packages".to_string(),
                    ));
                }
                None => table = Some(found),
                _ => {}
            }
        }
        scans.push(task::scan_package(&pak, &script_profile));
        packages.push(pak);
    }
    let table = table.ok_or_else(|| {
        LucaError::Invalid("no _task table found in the given packages".to_string())
    })?;
    let merged = task::merge_scans(&scans);
    let unprofiled = table.unprofiled(&profile);
    let unknown = merged.unknown_ids(&table);
    println!(
        "profile_tasks={} table_tasks={} unprofiled={} unknown_ids={}",
        profile.tasks().len(),
        table.len(),
        unprofiled.len(),
        unknown.len(),
    );
    for index in 0..table.len() {
        let id = u16::try_from(index + 1)
            .map_err(|_| LucaError::Invalid("task id does not fit u16".to_string()))?;
        let name = table.name(id).unwrap_or("none");
        println!(
            "task id={} name={} profile={} hits={}",
            id,
            name,
            if profile.has_task(name) { "yes" } else { "no" },
            merged.hits.get(&id).copied().unwrap_or(0),
        );
    }
    for (id, count) in &merged.hits {
        if table.name(*id).is_none() {
            println!("task id={id} name=unknown profile=no hits={count}");
        }
    }
    for name in &unprofiled {
        println!("unprofiled={name}");
    }
    let summary = format!(
        "packages={package_count} scripts={} undecodable={} malformed={} without_id={} with_result_variable={} without_result_variable={} hits={} distinct_ids={} table_tasks={} profile_tasks={} unprofiled={} unknown_ids={}",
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
    println!("summary {summary}");
    if merged.malformed > 0 {
        return Err(LucaError::Invalid(format!(
            "{} TASK records have malformed operands",
            merged.malformed
        )));
    }
    if flow {
        let compat = task::TaskCompatConfig::default();
        let reports: Vec<task::TaskFlowReport> = packages
            .iter()
            .map(|pak| {
                task::scan_flow_package(
                    pak,
                    &script_profile,
                    &table,
                    Some(&profile),
                    &compat,
                )
            })
            .collect();
        let report = task::merge_flow_reports(reports);
        for entry in &report.entries {
            println!("{}", entry.report_line());
        }
        println!("flow_{}", report.summary());
        if report.unclassified > 0 {
            return Err(LucaError::Invalid(format!(
                "{} mainline TASK hits are not classified",
                report.unclassified
            )));
        }
    }
    Ok(())
}

fn parse_extent(text: &str) -> Result<(u32, u32), LucaError> {
    let (width, height) = text
        .split_once(['x', 'X'])
        .ok_or_else(|| LucaError::Invalid(format!("resolution {text:?} is not WxH")))?;
    let width = width
        .parse::<u32>()
        .map_err(|_| LucaError::Invalid(format!("resolution width {width:?} is not numeric")))?;
    let height = height
        .parse::<u32>()
        .map_err(|_| LucaError::Invalid(format!("resolution height {height:?} is not numeric")))?;
    if width == 0 || height == 0 {
        return Err(LucaError::Invalid(format!(
            "resolution {width}x{height} must be non-zero"
        )));
    }
    Ok((width, height))
}

fn probe_resources(args: &[String]) -> Result<(), LucaError> {
    let mut positional = Vec::new();
    let mut catalog = VariantCatalog::new();
    let mut request = VariantRequest::default();
    let mut index = 0usize;
    while let Some(argument) = args.get(index) {
        index += 1;
        let value = match argument.as_str() {
            "--language" | "--resolution" | "--language-token" | "--resolution-token" => {
                let value = args.get(index).ok_or_else(|| {
                    LucaError::Invalid(format!("{argument} needs a value"))
                })?;
                index += 1;
                value.as_str()
            }
            other if other.starts_with("--") => {
                return Err(LucaError::Invalid(format!("unknown option {other}")));
            }
            other => {
                positional.push(other);
                continue;
            }
        };
        match argument.as_str() {
            "--language" => request.language = Some(value.to_owned()),
            "--resolution" => request.resolution = Some(parse_extent(value)?),
            "--language-token" => {
                let (token, language) = value.split_once('=').ok_or_else(|| {
                    LucaError::Invalid("--language-token expects TOKEN=TAG".to_string())
                })?;
                if token.is_empty() || language.is_empty() {
                    return Err(LucaError::Invalid(
                        "--language-token needs non-empty token and tag".to_string(),
                    ));
                }
                catalog = catalog.with_language(token, language);
            }
            "--resolution-token" => {
                let (token, extent) = value.split_once('=').ok_or_else(|| {
                    LucaError::Invalid("--resolution-token expects TOKEN=WxH".to_string())
                })?;
                if token.is_empty() {
                    return Err(LucaError::Invalid(
                        "--resolution-token needs a non-empty token".to_string(),
                    ));
                }
                catalog = catalog.with_resolution(token, parse_extent(extent)?);
            }
            _ => unreachable!("only parsed options reach here"),
        }
    }
    let [game_root, executable] = positional.as_slice() else {
        return Err(LucaError::Invalid(
            "resources expects <game-root> <exe>".to_string(),
        ));
    };
    let image = ExeImage::open(executable)?;
    let game_root = Path::new(game_root);
    let root = shinki_emu_luca::session::resource_root("", game_root);
    let index = ResourceIndex::open_with_variants(&root, Some(&image), &catalog, request.clone())?;
    let summary = index.summary();
    let sources = index.sources();
    let entries: usize = sources.iter().map(|source| source.entry_count).sum();
    let languages = if summary.variant_languages.is_empty() {
        "none".to_string()
    } else {
        summary
            .variant_languages
            .iter()
            .map(|(language, count)| format!("{language}:{count}"))
            .collect::<Vec<_>>()
            .join(",")
    };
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
    println!("disk_packages={}", summary.disk_packages);
    println!("embedded_packages={}", summary.embedded_packages);
    println!("packages={}", summary.packages);
    println!("loose_movies={}", summary.loose_movies);
    println!("skipped={}", summary.skipped);
    println!("entries={entries}");
    println!("named_entries={}", summary.named_entries);
    println!("variant_languages={languages}");
    println!("variant_resolutions={resolutions}");
    println!(
        "request_language={}",
        request.language.as_deref().unwrap_or("none")
    );
    println!(
        "request_resolution={}",
        request
            .resolution
            .map(|(width, height)| format!("{width}x{height}"))
            .unwrap_or_else(|| "none".to_string())
    );
    println!("{}", index.image_composition_summary().summary_line());
    for source in sources {
        if let ResourceOrigin::EmbeddedPackage {
            resource,
            language,
        } = source.origin
        {
            println!(
                "embedded={resource} language={language} entries={} id_start={}",
                source.entry_count,
                source.id_start.unwrap_or(0)
            );
        }
    }
    Ok(())
}

fn probe_boot_entry(args: &[String]) -> Result<(), LucaError> {
    let mut positional = Vec::new();
    let mut config = BootConfig::default();
    let mut catalog = VariantCatalog::new();
    let mut index = 0usize;
    while let Some(argument) = args.get(index) {
        index += 1;
        let value = match argument.as_str() {
            "--language" | "--package" | "--entry" | "--language-token" => {
                let value = args.get(index).ok_or_else(|| {
                    LucaError::Invalid(format!("{argument} needs a value"))
                })?;
                index += 1;
                value.as_str()
            }
            other if other.starts_with("--") => {
                return Err(LucaError::Invalid(format!("unknown option {other}")));
            }
            other => {
                positional.push(other);
                continue;
            }
        };
        match argument.as_str() {
            "--language" => config.language = Some(value.to_owned()),
            "--package" => config.package = Some(value.to_owned()),
            "--entry" => config.entry = Some(value.to_owned()),
            "--language-token" => {
                let (token, language) = value.split_once('=').ok_or_else(|| {
                    LucaError::Invalid("--language-token expects TOKEN=TAG".to_string())
                })?;
                if token.is_empty() || language.is_empty() {
                    return Err(LucaError::Invalid(
                        "--language-token needs non-empty token and tag".to_string(),
                    ));
                }
                catalog = catalog.with_language(token, language);
            }
            _ => unreachable!("only parsed options reach here"),
        }
    }
    config.catalog = catalog;
    let [game_root, executable] = positional.as_slice() else {
        return Err(LucaError::Invalid(
            "boot-entry expects <game-root> <exe>".to_string(),
        ));
    };
    let image = ExeImage::open(executable)?;
    let engine = EngineProfile::from_exe(&image)?;
    let game_root = Path::new(game_root);
    let root = shinki_emu_luca::session::resource_root("", game_root);
    let profile = resolve_script_profile(Some(&engine), &root);
    let discovery = discover_boot_script_with(&root, &profile, Some(&engine), &config);
    let diagnostics = &discovery.diagnostics;
    println!(
        "profile_opcodes={}",
        engine
            .opcodes()
            .map(|names| names.len().to_string())
            .unwrap_or_else(|| "unrecorded".to_string())
    );
    println!("profile_references={}", engine.package_references().len());
    println!("profile_text_slots={}", profile.layout().text_slots);
    println!("script_packages={}", diagnostics.script_packages);
    println!("packages_scanned={}", diagnostics.packages_scanned);
    println!("skipped_packages={}", diagnostics.skipped_packages);
    println!("scripts_decoded={}", diagnostics.scripts_decoded);
    println!("startup_candidates={}", diagnostics.startup_candidates);
    println!("references_resolved={}", diagnostics.references_resolved);
    println!("references_unresolved={}", diagnostics.references_unresolved);
    println!(
        "profile_reference_packages={}",
        diagnostics.profile_reference_packages
    );
    println!(
        "language_tagged_packages={}",
        diagnostics.language_tagged_packages
    );
    println!(
        "language_match_packages={}",
        diagnostics.language_match_packages
    );
    match &discovery.script {
        Some(boot) => {
            println!("package={}", boot.package);
            println!("entry={}", boot.entry);
            println!(
                "name={}",
                if boot.name.is_empty() { "-" } else { &boot.name }
            );
            println!("instructions={}", boot.script.instructions().len());
            println!(
                "package_reason={}",
                discovery
                    .package_reason
                    .map(|reason| reason.as_str())
                    .unwrap_or("none")
            );
            println!(
                "entry_reason={}",
                discovery
                    .entry_reason
                    .map(|reason| reason.as_str())
                    .unwrap_or("none")
            );
            println!(
                "language={}",
                discovery.language.as_deref().unwrap_or("none")
            );
            println!(
                "request_language={}",
                config.language.as_deref().unwrap_or("none")
            );
            Ok(())
        }
        None => {
            let code = discovery
                .failure
                .as_ref()
                .map(|failure| failure.code())
                .unwrap_or("no-decodable-entry");
            println!("package=none");
            println!("entry=none");
            println!("name=none");
            println!("instructions=0");
            println!("package_reason=none");
            println!("entry_reason=none");
            println!("language=none");
            println!(
                "request_language={}",
                config.language.as_deref().unwrap_or("none")
            );
            println!("error={code}");
            Err(LucaError::NotFound)
        }
    }
}

fn probe_header(path: &Path) -> Result<(), LucaError> {
    let mut file = File::open(path)?;

    let mut header_bytes = [0u8; HEADER_LEN];
    file.read_exact(&mut header_bytes)?;
    let header = PakHeader::parse(&header_bytes)?;

    let pre_words = header.pre_count().ok_or_else(|| {
        LucaError::Invalid(format!(
            "flags {:#010x} select an unrecorded pre-data count",
            header.flags
        ))
    })?;

    let mut pre = Vec::with_capacity(pre_words as usize);
    let mut word = [0u8; 4];
    for _ in 0..pre_words {
        file.read_exact(&mut word)?;
        pre.push(u32::from_le_bytes(word));
    }

    println!("data_offset={}", header.data_offset);
    println!("entry_count={}", header.entry_count);
    println!("id_start={}", header.id_start);
    println!("block_size={}", header.block_size);
    println!("subdir_offset={}", header.subdir_offset);
    println!("flags=0x{:08x}", header.flags);
    println!(
        "pre={}",
        pre.iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",")
    );
    println!("unknown={}", u8::from(header.has_unknown_block()));
    Ok(())
}

fn probe_entries(path: &Path, json: bool) -> Result<(), LucaError> {
    let mut reader = BufReader::with_capacity(64 * 1024, File::open(path)?);

    let mut header_bytes = [0u8; HEADER_LEN];
    reader.read_exact(&mut header_bytes)?;
    let header = PakHeader::parse(&header_bytes)?;
    let index = PakIndex::read(&mut reader, header)?;

    if json {
        println!("[");
    } else {
        println!("index\tname\toffset\tlength\tmagic\tformat");
    }

    let last = index.entries.len().saturating_sub(1);
    for (i, entry) in index.entries.iter().enumerate() {
        let head = read_head(&mut reader, entry.offset, entry.length)?;
        let format = match EntryFormat::from_magic(&head) {
            Some(format) => format,
            None => match read_entry(&mut reader, entry.offset, entry.length)? {
                Some(body) => EntryFormat::classify(&body, entry.length),
                None => EntryFormat::Unknown,
            },
        };
        let magic = hex(&head, entry.length.min(4) as usize);

        if json {
            let comma = if i == last { "" } else { "," };
            println!(
                "{{\"index\":{},\"name\":{},\"offset\":{},\"length\":{},\"magic\":\"{}\",\"format\":\"{}\"}}{}",
                entry.index,
                json_name(entry.name.as_deref()),
                entry.offset,
                entry.length,
                magic,
                format.as_str(),
                comma
            );
        } else {
            println!(
                "{}\t{}\t{}\t{}\t{}\t{}",
                entry.index,
                entry.name.as_deref().unwrap_or("-"),
                entry.offset,
                entry.length,
                magic,
                format.as_str()
            );
        }
    }

    if json {
        println!("]");
    }
    Ok(())
}

/// Disassemble every script entry of a package.
///
/// Entries whose bytes are not an instruction chain are reported as errors
/// rather than aborted on, because the recorded script packages contain a known
/// number of such entries and the probe exists to re-derive that number. The
/// process exit code stays successful: an anomaly in the input is data, not a
/// tool failure.
fn probe_script(path: &Path) -> Result<(), LucaError> {
    let profile = ScriptProfile::from_env()?;
    let mut reader = BufReader::with_capacity(64 * 1024, File::open(path)?);

    let mut header_bytes = [0u8; HEADER_LEN];
    reader.read_exact(&mut header_bytes)?;
    let header = PakHeader::parse(&header_bytes)?;
    let index = PakIndex::read(&mut reader, header)?;

    let mut scripts = 0usize;
    let mut instructions = 0usize;
    let mut errors = 0usize;

    for entry in &index.entries {
        let label = entry_label(entry.name.as_deref(), entry.index);

        if entry.length == 0 {
            println!("# entry {label} len=0 empty");
            continue;
        }

        let body = match classify_entry(&mut reader, entry)? {
            Classified::Magic => continue,
            Classified::Skipped => {
                eprintln!(
                    "luca_probe: entry {label} is {} bytes, above the analysis limit",
                    entry.length
                );
                continue;
            }
            Classified::Body(body) => body,
        };

        let format = EntryFormat::classify(&body, entry.length);
        if format != EntryFormat::Script {
            if format == EntryFormat::Unknown {
                errors += 1;
                match first_failure(&body) {
                    Some(error) => eprintln!("error entry={label} {error}"),
                    None => eprintln!("error entry={label} no instruction chain"),
                }
            }
            continue;
        }

        scripts += 1;
        println!("# entry {label} len={} script", entry.length);

        let mut pos = 0usize;
        while pos < body.len() {
            let instruction = match script::next_instruction(&body, pos) {
                Ok(instruction) => instruction,
                Err(error) => {
                    errors += 1;
                    eprintln!("error entry={label} {error}");
                    break;
                }
            };
            pos = instruction.next_pos(body.len());
            instructions += 1;
            println!(
                "{}\t{}\t{}\t{}\t{}\t{}",
                instruction.pos,
                instruction.len,
                instruction.opcode,
                instruction.flag,
                opcode_label(profile.table(), instruction.opcode),
                hex(instruction.params, instruction.params.len())
            );
        }
    }

    println!(
        "total\tentries={} scripts={} instructions={} errors={}",
        index.entries.len(),
        scripts,
        instructions,
        errors
    );
    Ok(())
}

/// Aggregate the instruction stream of one or more packages.
///
/// The histogram is the sum over every entry whose chain closes exactly at the
/// entry end; a rejected chain contributes nothing, so the total stays
/// comparable with the recorded histogram. Rejected entries are listed at the
/// end instead of being silently dropped.
fn probe_stats(paths: &[String]) -> Result<(), LucaError> {
    let profile = ScriptProfile::from_env()?;
    let mut stats = script::stats::Stats::default();
    let mut entries = 0usize;
    let mut scripts = 0usize;
    let mut failures = Vec::new();

    for path in paths {
        let mut reader = BufReader::with_capacity(64 * 1024, File::open(path)?);

        let mut header_bytes = [0u8; HEADER_LEN];
        reader.read_exact(&mut header_bytes)?;
        let header = PakHeader::parse(&header_bytes)?;
        let index = PakIndex::read(&mut reader, header)?;

        println!("pak\t{path}");

        for entry in &index.entries {
            entries += 1;
            let label = entry_label(entry.name.as_deref(), entry.index);

            if entry.length == 0 {
                continue;
            }

            let body = match classify_entry(&mut reader, entry)? {
                Classified::Magic => continue,
                Classified::Skipped => {
                    eprintln!(
                        "luca_probe: entry {label} is {} bytes, above the analysis limit",
                        entry.length
                    );
                    continue;
                }
                Classified::Body(body) => body,
            };

            let format = EntryFormat::classify(&body, entry.length);
            if format != EntryFormat::Script {
                if format == EntryFormat::Unknown {
                    let reason = match first_failure(&body) {
                        Some(error) => error.to_string(),
                        None => "no instruction chain".to_string(),
                    };
                    failures.push(format!("entry={label} {reason}"));
                }
                continue;
            }

            match stats.record_script(&body) {
                Ok(count) => {
                    scripts += 1;
                    println!("script\t{label}\t{count}");
                }
                Err(error) => failures.push(format!("entry={label} {error}")),
            }
        }
    }

    println!("histogram");
    for (opcode, count) in stats.histogram() {
        println!(
            "{count}\t{opcode}\t{}",
            opcode_label(profile.table(), opcode)
        );
    }

    println!(
        "total\tentries={entries} scripts={scripts} instructions={} distinct={} failures={}",
        stats.instruction_total(),
        stats.distinct_opcodes(),
        failures.len()
    );

    println!("failures");
    for failure in &failures {
        println!("\t{failure}");
    }
    Ok(())
}

/// Execute every script entry of the given packages under the injected clock
/// and report per-script executability, where a failing or stalled script
/// stopped, and the unimplemented opcode histogram.
///
/// Without `--all` execution stops at the first `MESSAGE` event or `END`; with
/// `--all` each script runs past messages until its natural stop or the
/// visited-record bound. Every script starts from a fresh seeded variable state
/// and cross-script jumps resolve inside the same package, so repeating the
/// command prints identical numbers. Entry name text is quoted; the payload is
/// never printed.
fn probe_report(args: &[String]) -> Result<(), LucaError> {
    use std::collections::HashMap;
    use std::sync::Arc;

    use shinki_emu_luca::script::report;

    let profile = ScriptProfile::from_env()?;
    let mut stop_at_message = true;
    let mut packages = Vec::new();
    for arg in args {
        if arg == "--all" {
            stop_at_message = false;
        } else {
            packages.push(arg.clone());
        }
    }
    if packages.is_empty() {
        return Err(LucaError::Invalid(
            "report needs at least one package".to_string(),
        ));
    }

    let mut entries = 0usize;
    let mut reports = Vec::new();

    for path in &packages {
        let pak = Pak::open(path)?;
        entries += pak.entry_count();

        let mut by_name = HashMap::new();
        for index in 0..pak.entry_count() {
            if let Some(name) = pak.entry_name(index).filter(|name| !name.is_empty())
                && let Ok(bytes) = pak.entry_bytes(index)
            {
                by_name.insert(name.to_owned(), bytes.into_owned());
            }
        }
        let siblings = Arc::new(by_name);

        println!("package {path}");
        let mut package_reports = Vec::new();
        for index in 0..pak.entry_count() {
            let Ok(bytes) = pak.entry_bytes(index) else {
                continue;
            };
            let name = pak.entry_name(index).unwrap_or_default().to_owned();
            let loader_map = Arc::clone(&siblings);
            let result = report::run_with(
                index,
                &name,
                &bytes,
                stop_at_message,
                move |wanted| loader_map.get(wanted).cloned().ok_or(LucaError::NotFound),
                &profile,
            );
            let label = if result.name.is_empty() {
                "-".to_string()
            } else {
                json_name(Some(&result.name))
            };
            match result.tail {
                Some(tail) => println!(
                    "script entry={} name={label} status={} stop={} steps={} tail_script={} tail_pos={} tail_opcode={} tail_name={}",
                    result.entry,
                    result.stop.status(),
                    result.stop.detail(),
                    result.steps,
                    tail.script,
                    tail.pos,
                    tail.opcode,
                    opcode_label(profile.table(), tail.opcode),
                ),
                None => println!(
                    "script entry={} name={label} status={} stop={} steps={} tail_script=- tail_pos=- tail_opcode=- tail_name=-",
                    result.entry,
                    result.stop.status(),
                    result.stop.detail(),
                    result.steps,
                ),
            }
            package_reports.push(result);
        }
        let package_summary = report::summarize(&package_reports);
        println!(
            "package_summary entries={} scripts={} clean={} failed={} stalled={} undecodable={} steps={} unimplemented_hits={}",
            pak.entry_count(),
            package_summary.scripts,
            package_summary.clean,
            package_summary.failed,
            package_summary.stalled,
            package_summary.undecodable,
            package_summary.steps,
            package_summary.unimplemented_total(),
        );
        reports.extend(package_reports);
    }

    let summary = report::summarize(&reports);
    println!(
        "unimplemented distinct={} hits={}",
        summary.unimplemented.len(),
        summary.unimplemented_total()
    );
    for (opcode, hits) in &summary.unimplemented {
        println!(
            "hits {hits} opcode={opcode} name={}",
            opcode_label(profile.table(), *opcode)
        );
    }
    println!(
        "summary packages={} entries={entries} scripts={} clean={} failed={} stalled={} undecodable={} steps={} unimplemented_distinct={} unimplemented_hits={}",
        packages.len(),
        summary.scripts,
        summary.clean,
        summary.failed,
        summary.stalled,
        summary.undecodable,
        summary.steps,
        summary.unimplemented.len(),
        summary.unimplemented_total(),
    );
    Ok(())
}

/// Decode and re-encode every script entry, comparing the result with the
/// stored bytes.
///
/// A mismatch means the decoder dropped something the format carries, so the
/// command fails instead of only printing a number. Entries the classifier
/// rejects are skipped: they are not scripts, and the roundtrip claim is about
/// legal scripts.
fn probe_roundtrip(paths: &[String]) -> Result<(), LucaError> {
    let mut entries = 0usize;
    let mut scripts = 0usize;
    let mut instructions = 0usize;
    let mut mismatches = 0usize;
    let mut errors = 0usize;

    for path in paths {
        let mut reader = BufReader::with_capacity(64 * 1024, File::open(path)?);

        let mut header_bytes = [0u8; HEADER_LEN];
        reader.read_exact(&mut header_bytes)?;
        let header = PakHeader::parse(&header_bytes)?;
        let index = PakIndex::read(&mut reader, header)?;

        println!("pak\t{path}");

        for entry in &index.entries {
            entries += 1;
            let label = entry_label(entry.name.as_deref(), entry.index);

            if entry.length == 0 {
                continue;
            }

            let body = match classify_entry(&mut reader, entry)? {
                Classified::Magic => continue,
                Classified::Skipped => {
                    eprintln!(
                        "luca_probe: entry {label} is {} bytes, above the analysis limit",
                        entry.length
                    );
                    continue;
                }
                Classified::Body(body) => body,
            };

            if EntryFormat::classify(&body, entry.length) != EntryFormat::Script {
                continue;
            }

            match script::decode(&body) {
                Ok(decoded) => {
                    let encoded = script::encode(&decoded);
                    if encoded == body {
                        scripts += 1;
                        instructions += decoded.instructions().len();
                    } else {
                        mismatches += 1;
                        let at = first_difference(&body, &encoded);
                        eprintln!(
                            "mismatch entry={label} first_diff={at} stored={} encoded={}",
                            body.len(),
                            encoded.len()
                        );
                        println!("mismatch\t{label}\t{at}");
                    }
                }
                Err(error) => {
                    errors += 1;
                    eprintln!("error entry={label} {error}");
                    println!("error\t{label}\t{error}");
                }
            }
        }
    }

    println!(
        "total\tentries={entries} scripts={scripts} instructions={instructions} mismatches={mismatches} errors={errors}"
    );

    if mismatches > 0 || errors > 0 {
        return Err(LucaError::Invalid(format!(
            "{mismatches} scripts did not re-encode byte for byte, {errors} failed to decode"
        )));
    }
    Ok(())
}

fn first_difference(stored: &[u8], encoded: &[u8]) -> usize {
    stored
        .iter()
        .zip(encoded)
        .position(|(left, right)| left != right)
        .unwrap_or_else(|| stored.len().min(encoded.len()))
}

/// Decode every message-family instruction of a script package and print the
/// first `MESSAGE` whose text slots are not all empty.
fn probe_message(path: &Path) -> Result<(), LucaError> {
    use std::collections::BTreeMap;

    let profile = ScriptProfile::from_env()?;
    let mut reader = BufReader::with_capacity(64 * 1024, File::open(path)?);
    let mut header_bytes = [0u8; HEADER_LEN];
    reader.read_exact(&mut header_bytes)?;
    let header = PakHeader::parse(&header_bytes)?;
    let index = PakIndex::read(&mut reader, header)?;

    let mut scripts = 0usize;
    let mut family = 0usize;
    let mut messages = 0usize;
    let mut unrecorded = 0usize;
    let mut errors = 0usize;
    let mut counts = BTreeMap::new();
    let mut first = None;

    for entry in &index.entries {
        let label = entry_label(entry.name.as_deref(), entry.index);
        if entry.length == 0 {
            continue;
        }
        let body = match classify_entry(&mut reader, entry)? {
            Classified::Magic => continue,
            Classified::Skipped => {
                eprintln!(
                    "luca_probe: entry {label} is {} bytes, above the analysis limit",
                    entry.length
                );
                continue;
            }
            Classified::Body(body) => body,
        };
        if EntryFormat::classify(&body, entry.length) != EntryFormat::Script {
            continue;
        }
        let decoded = match script::decode(&body) {
            Ok(decoded) => decoded,
            Err(error) => {
                errors += 1;
                eprintln!("error entry={label} {error}");
                continue;
            }
        };
        scripts += 1;

        for instruction in decoded.instructions() {
            match message::decode_with(instruction, &profile) {
                Ok(message::Decoded::NotHandled) => {}
                Ok(message::Decoded::Unrecorded(reason)) => {
                    unrecorded += 1;
                    eprintln!(
                        "unrecorded entry={label} pos={} opcode={} {reason}",
                        instruction.pos, instruction.opcode
                    );
                }
                Ok(message::Decoded::Event(kind)) => {
                    family += 1;
                    let name = match &kind {
                        message::EventKind::Message(_) => "MESSAGE",
                        message::EventKind::Clear => "MESSAGE_CLEAR",
                        message::EventKind::MessageWait => "MESSAGE_WAIT",
                        message::EventKind::MessageArSet(_) => "MESSAGE_AR_SET",
                        message::EventKind::FadeWindow(_) => "FADE_WINDOW",
                        message::EventKind::Select(_) => "SELECT",
                        message::EventKind::CloseWindow(_) => "CLOSE_WINDOW",
                        message::EventKind::LogBegin(_) => "LOG_BEGIN",
                        message::EventKind::LogBreak => "LOG_BREAK",
                        message::EventKind::LogEnd(_) => "LOG_END",
                        message::EventKind::Audio(_) => "AUDIO",
                        message::EventKind::Control(_) => "CONTROL",
                        message::EventKind::Movie(_) => "MOVIE",
                    };
                    *counts.entry(name).or_insert(0usize) += 1;
                    if let message::EventKind::Message(value) = kind {
                        messages += 1;
                        if first.is_none()
                            && value.texts.iter().any(|text| !text.is_empty())
                        {
                            first = Some((label.clone(), instruction.pos, value));
                        }
                    }
                }
                Err(error) => {
                    errors += 1;
                    eprintln!("error entry={label} pos={} {error}", instruction.pos);
                }
            }
        }
    }

    for (name, count) in &counts {
        println!("count {name}={count}");
    }
    let Some((label, pos, value)) = first else {
        return Err(LucaError::Invalid(
            "no MESSAGE with non-empty text found".to_string(),
        ));
    };
    println!("first entry={label} pos={pos}");
    println!("voice_id={}", value.voice_id);
    println!(
        "nonempty={}",
        value.texts.iter().any(|text| !text.is_empty())
    );
    println!("text_jp={}", value.texts[0]);
    println!("text_en={}", value.texts[1]);
    println!("text_cn={}", value.texts[2]);
    println!(
        "summary scripts={scripts} family={family} messages={messages} unrecorded={unrecorded} errors={errors}"
    );
    if errors > 0 || unrecorded > 0 {
        return Err(LucaError::Invalid(format!(
            "{errors} errors and {unrecorded} unrecorded message records"
        )));
    }
    Ok(())
}

/// Apply the scene instructions of one or more script packages to a fresh
/// scene and report how many records of each opcode matched the recorded
/// layouts (`tasks/LUCA-SPEC.md` §4.12).
fn probe_scene(paths: &[String]) -> Result<(), LucaError> {
    use std::collections::BTreeMap;

    use shinki_emu_luca::scene::{self, Scene};

    let profile = ScriptProfile::from_env()?;
    let mut scene = Scene::new();
    let mut applied: BTreeMap<u8, usize> = BTreeMap::new();
    let mut unrecorded = 0usize;
    let mut errors = 0usize;

    for path in paths {
        let mut reader = BufReader::with_capacity(64 * 1024, File::open(path)?);
        let mut header_bytes = [0u8; HEADER_LEN];
        reader.read_exact(&mut header_bytes)?;
        let header = PakHeader::parse(&header_bytes)?;
        let index = PakIndex::read(&mut reader, header)?;

        for entry in &index.entries {
            let label = entry_label(entry.name.as_deref(), entry.index);
            if entry.length == 0 {
                continue;
            }
            let body = match classify_entry(&mut reader, entry)? {
                Classified::Magic => continue,
                Classified::Skipped => {
                    eprintln!(
                        "luca_probe: entry {label} is {} bytes, above the analysis limit",
                        entry.length
                    );
                    continue;
                }
                Classified::Body(body) => body,
            };
            if EntryFormat::classify(&body, entry.length) != EntryFormat::Script {
                continue;
            }
            let decoded = match script::decode(&body) {
                Ok(decoded) => decoded,
                Err(error) => {
                    errors += 1;
                    eprintln!("error entry={label} {error}");
                    continue;
                }
            };
            for instruction in decoded.instructions() {
                match scene::apply_with_profile(instruction, &mut scene, &profile) {
                    Ok(scene::Decoded::NotHandled) => {}
                    Ok(scene::Decoded::Applied) => {
                        *applied.entry(instruction.opcode).or_insert(0) += 1;
                    }
                    Ok(scene::Decoded::Degraded(reason)) => {
                        unrecorded += 1;
                        eprintln!(
                            "degraded entry={label} pos={} opcode={} {reason}",
                            instruction.pos, instruction.opcode
                        );
                    }
                    Ok(scene::Decoded::Unrecorded(reason)) => {
                        unrecorded += 1;
                        eprintln!(
                            "unrecorded entry={label} pos={} opcode={} {reason}",
                            instruction.pos, instruction.opcode
                        );
                    }
                    Err(error) => {
                        errors += 1;
                        eprintln!("error entry={label} pos={} {error}", instruction.pos);
                    }
                }
            }
        }
    }

    for (opcode, count) in &applied {
        println!(
            "count opcode={opcode} name={} applied={count}",
            opcode_label(profile.table(), *opcode)
        );
    }
    println!(
        "summary layers={} unrecorded={unrecorded} errors={errors}",
        scene.len()
    );
    if errors > 0 || unrecorded > 0 {
        return Err(LucaError::Invalid(format!(
            "{errors} errors and {unrecorded} unrecorded scene records"
        )));
    }
    Ok(())
}

/// Apply the scene instructions of the given packages to a fresh scene and
/// render the frame at the requested index on the 60 Hz host timeline.
///
/// Textures come from an empty source because the image word to package entry
/// mapping is still open (`tasks/LUCA-SPEC.md` §4.14): unresolved layers stay
/// transparent and are counted as missing instead of guessing an entry. The
/// checksum covers the canvas dimensions and RGBA bytes, so repeating the same
/// invocation prints the same hash.
fn probe_capture(args: &[String]) -> Result<(), LucaError> {
    use shinki_emu_luca::scene::capture;
    use shinki_emu_luca::scene::canvas::{DEFAULT_HEIGHT, DEFAULT_WIDTH};
    use shinki_emu_luca::scene::{Decoded, Scene};

    let profile = ScriptProfile::from_env()?;
    let mut frames = 1u64;
    let mut at = 0u64;
    let mut width = DEFAULT_WIDTH;
    let mut height = DEFAULT_HEIGHT;
    let mut out: Option<PathBuf> = None;
    let mut packages = Vec::new();

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--frames" => frames = count(iter.next(), "--frames")?,
            "--at" => at = count(iter.next(), "--at")?,
            "--width" => width = dimension(iter.next(), "--width")?,
            "--height" => height = dimension(iter.next(), "--height")?,
            "--out" => {
                let value = iter
                    .next()
                    .ok_or_else(|| LucaError::Invalid("--out needs a path".to_string()))?;
                out = Some(PathBuf::from(value));
            }
            path => packages.push(path.to_string()),
        }
    }

    if packages.is_empty() {
        return Err(LucaError::Invalid(
            "capture needs at least one package".to_string(),
        ));
    }
    if width == 0 || height == 0 {
        return Err(LucaError::Invalid(
            "capture dimensions must be non-zero".to_string(),
        ));
    }

    let mut scene = Scene::new();
    let mut unrecorded = 0usize;
    let mut errors = 0usize;

    for path in &packages {
        let mut reader = BufReader::with_capacity(64 * 1024, File::open(path)?);
        let mut header_bytes = [0u8; HEADER_LEN];
        reader.read_exact(&mut header_bytes)?;
        let header = PakHeader::parse(&header_bytes)?;
        let index = PakIndex::read(&mut reader, header)?;

        for entry in &index.entries {
            let label = entry_label(entry.name.as_deref(), entry.index);
            if entry.length == 0 {
                continue;
            }
            let body = match classify_entry(&mut reader, entry)? {
                Classified::Magic => continue,
                Classified::Skipped => {
                    eprintln!(
                        "luca_probe: entry {label} is {} bytes, above the analysis limit",
                        entry.length
                    );
                    continue;
                }
                Classified::Body(body) => body,
            };
            if EntryFormat::classify(&body, entry.length) != EntryFormat::Script {
                continue;
            }
            let decoded = match script::decode(&body) {
                Ok(decoded) => decoded,
                Err(error) => {
                    errors += 1;
                    eprintln!("error entry={label} {error}");
                    continue;
                }
            };
            for instruction in decoded.instructions() {
                match shinki_emu_luca::scene::apply_with_profile(
                    instruction,
                    &mut scene,
                    &profile,
                ) {
                    Ok(Decoded::NotHandled | Decoded::Applied) => {}
                    Ok(Decoded::Degraded(reason)) => {
                        unrecorded += 1;
                        eprintln!(
                            "degraded entry={label} pos={} opcode={} {reason}",
                            instruction.pos, instruction.opcode
                        );
                    }
                    Ok(Decoded::Unrecorded(reason)) => {
                        unrecorded += 1;
                        eprintln!(
                            "unrecorded entry={label} pos={} opcode={} {reason}",
                            instruction.pos, instruction.opcode
                        );
                    }
                    Err(error) => {
                        errors += 1;
                        eprintln!("error entry={label} pos={} {error}", instruction.pos);
                    }
                }
            }
        }
    }

    let textures = std::collections::HashMap::<u16, std::sync::Arc<cz::Image>>::new();
    let captured = capture::capture(&mut scene, width, height, frames, at, &textures)?;
    println!(
        "frame={} time_micros={}",
        captured.frame, captured.now_micros
    );
    println!(
        "size={}x{} bytes={}",
        captured.canvas.width,
        captured.canvas.height,
        captured.canvas.pixels.len()
    );
    println!(
        "layers={} drawn={} missing={}",
        captured.stats.layers, captured.stats.drawn, captured.stats.missing
    );
    println!("hash={:016x}", captured.hash);
    if let Some(path) = out {
        std::fs::write(&path, &captured.canvas.pixels)?;
        println!("rgba={}", path.display());
    }
    println!(
        "summary layers={} unrecorded={unrecorded} errors={errors} frames={frames} at={at} hash={:016x}",
        scene.len(),
        captured.hash
    );
    // Unrecorded scene forms are diagnostics counted in the summary; only a
    // record that failed to decode is an error.
    if errors > 0 {
        return Err(LucaError::Invalid(format!(
            "{errors} errors and {unrecorded} unrecorded scene records"
        )));
    }
    Ok(())
}

/// Decode every audio instruction of a script package and report the command
/// histogram. `VOICE` resolves to the voice id of the most recent `MESSAGE`.
fn probe_audio(path: &Path) -> Result<(), LucaError> {
    use std::collections::BTreeMap;

    let profile = ScriptProfile::from_env()?;
    let mut reader = BufReader::with_capacity(64 * 1024, File::open(path)?);
    let mut header_bytes = [0u8; HEADER_LEN];
    reader.read_exact(&mut header_bytes)?;
    let header = PakHeader::parse(&header_bytes)?;
    let index = PakIndex::read(&mut reader, header)?;

    let mut scripts = 0usize;
    let mut commands = 0usize;
    let mut unrecorded = 0usize;
    let mut errors = 0usize;
    let mut counts = BTreeMap::new();

    for entry in &index.entries {
        let label = entry_label(entry.name.as_deref(), entry.index);
        if entry.length == 0 {
            continue;
        }
        let body = match classify_entry(&mut reader, entry)? {
            Classified::Magic => continue,
            Classified::Skipped => {
                eprintln!(
                    "luca_probe: entry {label} is {} bytes, above the analysis limit",
                    entry.length
                );
                continue;
            }
            Classified::Body(body) => body,
        };
        if EntryFormat::classify(&body, entry.length) != EntryFormat::Script {
            continue;
        }
        let decoded = match script::decode(&body) {
            Ok(decoded) => decoded,
            Err(error) => {
                errors += 1;
                eprintln!("error entry={label} {error}");
                continue;
            }
        };
        scripts += 1;
        let mut last_voice = 0u16;

        for instruction in decoded.instructions() {
            if profile.semantic(instruction.opcode) == Some(Sem::Message) {
                match message::decode_with(instruction, &profile) {
                    Ok(message::Decoded::Event(message::EventKind::Message(value))) => {
                        last_voice = value.voice_id;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        errors += 1;
                        eprintln!("error entry={label} pos={} {error}", instruction.pos);
                    }
                }
                continue;
            }
            match audio::decode_with(instruction, last_voice, &profile) {
                Ok(audio::Decoded::NotHandled) => {}
                Ok(audio::Decoded::Unrecorded(reason)) => {
                    unrecorded += 1;
                    eprintln!(
                        "unrecorded entry={label} pos={} opcode={} {reason}",
                        instruction.pos, instruction.opcode
                    );
                }
                Ok(audio::Decoded::Command(command)) => {
                    commands += 1;
                    let name = match &command {
                        audio::AudioCommand::Bgm(_) => "BGM",
                        audio::AudioCommand::Se(_) => "SE",
                        audio::AudioCommand::Voice { .. } => "VOICE",
                        audio::AudioCommand::VoiceStop => "VOICE_STOP",
                        audio::AudioCommand::Volume(_) => "VOLUME",
                        audio::AudioCommand::SeStop => "SE_STOP",
                        audio::AudioCommand::BgmPush => "BGM_PUSH",
                        audio::AudioCommand::BgmPop => "BGM_POP",
                        audio::AudioCommand::BgmAsyncFadeStop => "BGM_ASYNC_FADE_STOP",
                    };
                    *counts.entry(name).or_insert(0usize) += 1;
                }
                Err(error) => {
                    errors += 1;
                    eprintln!("error entry={label} pos={} {error}", instruction.pos);
                }
            }
        }
    }

    for (name, count) in &counts {
        println!("count {name}={count}");
    }
    println!(
        "summary scripts={scripts} commands={commands} unrecorded={unrecorded} errors={errors}"
    );
    if errors > 0 {
        return Err(LucaError::Invalid(format!("{errors} audio record errors")));
    }
    Ok(())
}

/// Report the inline markup inventory of every message-family text slot
/// (`tasks/LUCA-SPEC.md` §4.16).
///
/// Only counts are printed: the text itself never leaves the probe, so the
/// command can be rerun on the reference work without copying script content.
fn probe_text(paths: &[String]) -> Result<(), LucaError> {
    use std::collections::BTreeMap;

    use shinki_emu_luca::text;

    let profile = ScriptProfile::from_env()?;
    struct Tally {
        texts: usize,
        characters: usize,
        speakers: usize,
        breaks: usize,
        pauses: usize,
        rubies: usize,
        bolds: usize,
        colours: usize,
        sounds: usize,
        variables: usize,
        unsupported: BTreeMap<char, usize>,
    }

    impl Tally {
        fn add(&mut self, raw: &str) {
            let document = text::parse(raw);
            self.texts += 1;
            self.characters += document.characters();
            self.speakers += usize::from(document.speaker.is_some());
            self.rubies += document.rubies;
            self.bolds += document.bolds;
            self.colours += document.colours;
            self.sounds += document.sounds;
            self.variables += document.variables;
            for token in &document.tokens {
                match token {
                    text::Token::Break => self.breaks += 1,
                    text::Token::Pause => self.pauses += 1,
                    _ => {}
                }
            }
            for (tag, count) in &document.unsupported {
                *self.unsupported.entry(*tag).or_insert(0) += count;
            }
        }
    }

    let mut tally = Tally {
        texts: 0,
        characters: 0,
        speakers: 0,
        breaks: 0,
        pauses: 0,
        rubies: 0,
        bolds: 0,
        colours: 0,
        sounds: 0,
        variables: 0,
        unsupported: BTreeMap::new(),
    };
    let mut scripts = 0usize;
    let mut errors = 0usize;

    for path in paths {
        let mut reader = BufReader::with_capacity(64 * 1024, File::open(path)?);
        let mut header_bytes = [0u8; HEADER_LEN];
        reader.read_exact(&mut header_bytes)?;
        let header = PakHeader::parse(&header_bytes)?;
        let index = PakIndex::read(&mut reader, header)?;

        for entry in &index.entries {
            let label = entry_label(entry.name.as_deref(), entry.index);
            if entry.length == 0 {
                continue;
            }
            let body = match classify_entry(&mut reader, entry)? {
                Classified::Magic => continue,
                Classified::Skipped => {
                    eprintln!(
                        "luca_probe: entry {label} is {} bytes, above the analysis limit",
                        entry.length
                    );
                    continue;
                }
                Classified::Body(body) => body,
            };
            if EntryFormat::classify(&body, entry.length) != EntryFormat::Script {
                continue;
            }
            let decoded = match script::decode(&body) {
                Ok(decoded) => decoded,
                Err(error) => {
                    errors += 1;
                    eprintln!("error entry={label} {error}");
                    continue;
                }
            };
            scripts += 1;

            for instruction in decoded.instructions() {
                match message::decode_with(instruction, &profile) {
                    Ok(message::Decoded::NotHandled | message::Decoded::Unrecorded(_)) => {}
                    Ok(message::Decoded::Event(kind)) => match kind {
                        message::EventKind::Message(value) => {
                            for slot in &value.texts {
                                tally.add(slot);
                            }
                        }
                        message::EventKind::Select(value) => {
                            for slot in &value.texts {
                                tally.add(slot);
                            }
                        }
                        message::EventKind::LogBegin(value) => {
                            for slot in &value.texts {
                                tally.add(slot);
                            }
                        }
                        _ => {}
                    },
                    Err(error) => {
                        errors += 1;
                        eprintln!("error entry={label} pos={} {error}", instruction.pos);
                    }
                }
            }
        }
    }

    println!("tag speaker={}", tally.speakers);
    println!("tag break={}", tally.breaks);
    println!("tag pause={}", tally.pauses);
    println!("tag ruby={}", tally.rubies);
    println!("tag bold={}", tally.bolds);
    println!("tag colour={}", tally.colours);
    println!("tag sound={}", tally.sounds);
    println!("tag variable={}", tally.variables);
    for (tag, count) in &tally.unsupported {
        println!("tag unsupported:{tag}={count}");
    }
    println!(
        "summary scripts={scripts} texts={} characters={} errors={errors}",
        tally.texts, tally.characters
    );
    if errors > 0 {
        return Err(LucaError::Invalid(format!("{errors} text record errors")));
    }
    Ok(())
}

/// Aggregate per-opcode facts: which `flag` values occur, the parameter
/// lengths, and how often each fixed `u16` word holds an offset that lands on
/// an instruction start.
///
/// The word columns separate a branch target from an ordinary operand: a target
/// should hit an instruction boundary almost every time, while a number that
/// merely happens to fit `u16` hits it far less often.
fn probe_opcodes(paths: &[String]) -> Result<(), LucaError> {
    use std::collections::BTreeMap;

    let profile = ScriptProfile::from_env()?;
    #[derive(Clone, Default)]
    struct Word {
        samples: u64,
        in_range: u64,
        at_end: u64,
        offsets: u64,
        min: u16,
        max: u16,
    }

    impl Word {
        fn record(&mut self, value: u16, positions: &[usize], end: usize) {
            if self.samples == 0 {
                self.min = value;
                self.max = value;
            }
            self.min = self.min.min(value);
            self.max = self.max.max(value);
            self.samples += 1;
            let value = usize::from(value);
            if value <= end {
                self.in_range += 1;
            }
            if value == end {
                self.at_end += 1;
            }
            if positions.binary_search(&value).is_ok() {
                self.offsets += 1;
            }
        }

        fn column(&self) -> String {
            if self.samples == 0 {
                "-".to_string()
            } else {
                format!(
                    "{}/{}@{}..{} in={} end={}",
                    self.offsets, self.samples, self.min, self.max, self.in_range, self.at_end
                )
            }
        }
    }

    #[derive(Clone, Default)]
    struct Stat {
        count: u64,
        flags: BTreeMap<u8, u64>,
        lengths: BTreeMap<usize, u64>,
        word0: Word,
        word1: Word,
        word2: Word,
        prelast: Word,
        last: Word,
    }

    let mut stats = vec![Stat::default(); 256];
    let mut scripts = 0usize;

    for path in paths {
        let mut reader = BufReader::with_capacity(64 * 1024, File::open(path)?);

        let mut header_bytes = [0u8; HEADER_LEN];
        reader.read_exact(&mut header_bytes)?;
        let header = PakHeader::parse(&header_bytes)?;
        let index = PakIndex::read(&mut reader, header)?;

        for entry in &index.entries {
            let label = entry_label(entry.name.as_deref(), entry.index);
            if entry.length == 0 {
                continue;
            }

            let body = match classify_entry(&mut reader, entry)? {
                Classified::Magic => continue,
                Classified::Skipped => {
                    eprintln!(
                        "luca_probe: entry {label} is {} bytes, above the analysis limit",
                        entry.length
                    );
                    continue;
                }
                Classified::Body(body) => body,
            };

            if EntryFormat::classify(&body, entry.length) != EntryFormat::Script {
                continue;
            }
            let Ok(decoded) = script::decode(&body) else {
                eprintln!("luca_probe: entry {label} failed to decode");
                continue;
            };

            scripts += 1;
            let positions: Vec<usize> = decoded
                .instructions()
                .iter()
                .map(|instruction| instruction.pos)
                .collect();

            for instruction in decoded.instructions() {
                let stat = &mut stats[usize::from(instruction.opcode)];
                stat.count += 1;
                *stat.flags.entry(instruction.flag).or_default() += 1;
                *stat.lengths.entry(instruction.params.len()).or_default() += 1;
                if instruction.params.len() >= 2 {
                    let value =
                        u16::from_le_bytes([instruction.params[0], instruction.params[1]]);
                    stat.word0.record(value, &positions, body.len());
                }
                if instruction.params.len() >= 4 {
                    let value =
                        u16::from_le_bytes([instruction.params[2], instruction.params[3]]);
                    stat.word1.record(value, &positions, body.len());
                }
                if instruction.params.len() >= 6 {
                    let value =
                        u16::from_le_bytes([instruction.params[4], instruction.params[5]]);
                    stat.word2.record(value, &positions, body.len());
                }
                if instruction.params.len() >= 2 {
                    let at = instruction.params.len() - 2;
                    let value =
                        u16::from_le_bytes([instruction.params[at], instruction.params[at + 1]]);
                    stat.last.record(value, &positions, body.len());
                }
                if instruction.params.len() >= 4 {
                    let at = instruction.params.len() - 4;
                    let value =
                        u16::from_le_bytes([instruction.params[at], instruction.params[at + 1]]);
                    stat.prelast.record(value, &positions, body.len());
                }
            }
        }
    }

    println!("opcode\tname\tcount\tflags\tparams\tword0\tword1\tword2\tprelast\tlast");
    let mut order: Vec<usize> = (0..256).collect();
    order.sort_by(|left, right| stats[*right].count.cmp(&stats[*left].count));

    for opcode in order {
        let stat = &stats[opcode];
        if stat.count == 0 {
            continue;
        }
        let flags = stat
            .flags
            .iter()
            .map(|(flag, count)| format!("{flag}:{count}"))
            .collect::<Vec<_>>()
            .join(",");
        let lengths = stat
            .lengths
            .iter()
            .map(|(length, count)| format!("{length}:{count}"))
            .collect::<Vec<_>>()
            .join(",");
        println!(
            "{opcode}\t{}\t{}\t{flags}\t{lengths}\t{}\t{}\t{}\t{}\t{}",
            opcode_label(profile.table(), opcode as u8),
            stat.count,
            stat.word0.column(),
            stat.word1.column(),
            stat.word2.column(),
            stat.prelast.column(),
            stat.last.column()
        );
    }

    println!("total\tscripts={scripts}");
    Ok(())
}

/// Print the header of every image entry in a package.
///
/// Only the recorded header bytes are read; no palette or bitmap is loaded.
fn probe_cz(path: &Path) -> Result<(), LucaError> {
    let pak = Pak::open(path)?;

    println!("index\tversion\theader_len\twidth\theight\tdepth\tflags");
    let mut containers = 0usize;
    let mut errors = 0usize;

    for index in 0..pak.entry_count() {
        let Some(entry) = pak.entry_meta(index) else {
            continue;
        };
        if entry.length < 8 {
            continue;
        }

        let mut head = [0u8; 8];
        let mut reader = pak.entry_reader(index)?;
        reader.read_exact(&mut head)?;
        if CzVersion::from_magic(&head).is_none() {
            continue;
        }

        let want = entry.length.min(64) as usize;
        let mut header = vec![0u8; want];
        reader.seek(SeekFrom::Start(0))?;
        reader.read_exact(&mut header)?;

        match cz::parse_header(&header) {
            Ok(parsed) => {
                containers += 1;
                println!(
                    "{}\tCZ{}\t{}\t{}\t{}\t{}\t{}",
                    entry.index,
                    parsed.version.code(),
                    parsed.header_len,
                    parsed.width,
                    parsed.height,
                    parsed.depth,
                    parsed.flags
                );
            }
            Err(error) => {
                errors += 1;
                eprintln!("error entry={index} {error}");
            }
        }
    }

    println!(
        "summary\tentries={} containers={containers} errors={errors}",
        pak.entry_count()
    );
    Ok(())
}

/// Print the header of every glyph metrics table in a package.
///
/// The layout is decided from the eight-byte header first: only an entry whose
/// length equals `8 + 3n + 262144` is loaded, so running this on an image or
/// audio package reads eight bytes per entry instead of the whole payload.
fn probe_fonts(path: &Path) -> Result<(), LucaError> {
    let pak = Pak::open(path)?;

    println!("index\tname\tsize\tline\tbase\tglyphs\tbytes");
    let mut tables = 0usize;
    let mut sizes = Vec::new();

    for index in 0..pak.entry_count() {
        let Some(entry) = pak.entry_meta(index) else {
            continue;
        };
        if entry.length < metrics::HEADER_LEN as u32 {
            continue;
        }

        let mut head = [0u8; metrics::HEADER_LEN];
        pak.entry_reader(index)?.read_exact(&mut head)?;
        let count = usize::from(u16::from_le_bytes([head[6], head[7]]));
        let expected = metrics::HEADER_LEN + metrics::RECORD_LEN * count + metrics::TAIL_BYTES;
        if expected != entry.length as usize {
            continue;
        }

        let bytes = pak.entry_bytes(index)?;
        match MetricsTable::parse(&bytes) {
            Ok(table) => {
                tables += 1;
                sizes.push(table.size());
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    entry.index,
                    entry.name.as_deref().unwrap_or("-"),
                    table.size(),
                    table.line_height(),
                    table.base(),
                    table.glyph_count(),
                    entry.length
                );
            }
            Err(error) => eprintln!("error entry={index} {error}"),
        }
    }

    println!(
        "summary\tentries={} tables={tables} sizes={}",
        pak.entry_count(),
        sizes
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(",")
    );
    Ok(())
}

/// Fill the decode cache with images from the given packages and report how
/// far the resident set grew.
///
/// The loop deliberately uses the same `ImageCache` the resource index uses,
/// with the recorded key shape, so the figure covers the retained images plus
/// the transient buffers of one decode. A package that fails to decode an
/// entry is counted rather than aborted on: the bound is about memory, and one
/// bad entry should not hide the peak of the other 199.
fn probe_memcheck(args: &[String]) -> Result<(), LucaError> {
    let mut count = 200usize;
    let mut capacity = cache::DEFAULT_CAPACITY_BYTES;
    let mut limit = 512u64 << 20;
    let mut packages = Vec::new();

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--count" => count = number(iter.next(), "--count")?,
            "--capacity-mb" => {
                capacity = number(iter.next(), "--capacity-mb")?
                    .checked_mul(1024 * 1024)
                    .ok_or_else(|| LucaError::Invalid("--capacity-mb overflows".to_string()))?;
            }
            "--limit-mb" => {
                limit = u64::try_from(number(iter.next(), "--limit-mb")?)
                    .map_err(|_| LucaError::Invalid("--limit-mb overflows".to_string()))?
                    .checked_mul(1024 * 1024)
                    .ok_or_else(|| LucaError::Invalid("--limit-mb overflows".to_string()))?;
            }
            path => packages.push(path.to_string()),
        }
    }

    if packages.is_empty() {
        return Err(LucaError::Invalid(
            "memcheck needs at least one package".to_string(),
        ));
    }
    if count == 0 {
        return Err(LucaError::Invalid("--count must be at least 1".to_string()));
    }

    // Taken before any package is opened so the growth includes index memory.
    let baseline = working_set().map(|(current, _)| current);

    let mut paks = Vec::with_capacity(packages.len());
    for path in &packages {
        paks.push(Pak::open(path)?);
    }

    let mut cache = ImageCache::new(capacity);
    let mut decoded = 0usize;
    let mut failed = 0usize;

    'packages: for (package, (path, pak)) in packages.iter().zip(paks.iter()).enumerate() {
        let package = u32::try_from(package)
            .map_err(|_| LucaError::Invalid("too many packages".to_string()))?;

        for index in 0..pak.entry_count() {
            if decoded >= count {
                break 'packages;
            }
            let Some(entry) = pak.entry_meta(index) else {
                continue;
            };
            if entry.length < 8 {
                continue;
            }

            let mut head = [0u8; 8];
            pak.entry_reader(index)?.read_exact(&mut head)?;
            if CzVersion::from_magic(&head).is_none() {
                continue;
            }

            let entry_index = u32::try_from(index)
                .map_err(|_| LucaError::Invalid("too many entries".to_string()))?;
            let key = ImageKey::new(package, entry_index, ImageKey::FULL);
            if cache.get(key).is_some() {
                continue;
            }

            let bytes = pak.entry_bytes(index)?;
            match cz::decode(&bytes) {
                Ok(image) => {
                    cache.insert(key, image);
                    decoded += 1;
                }
                Err(error) => {
                    failed += 1;
                    eprintln!("luca_probe: {path} entry {index}: {error}");
                }
            }
        }
    }

    let stats = cache.stats();
    println!("capacity_bytes={}", cache.capacity());
    println!("images={decoded} failed={failed}");
    println!(
        "cache_entries={} cache_bytes={}",
        cache.len(),
        cache.used_bytes()
    );
    println!(
        "hits={} misses={} evictions={} oversized={}",
        stats.hits, stats.misses, stats.evictions, stats.oversized
    );

    match (baseline, working_set()) {
        (Some(baseline), Some((current, peak))) => {
            let delta = peak.saturating_sub(baseline);
            println!("rss_baseline={baseline}");
            println!("rss_current={current}");
            println!("rss_peak={peak}");
            println!("rss_delta={delta}");
            println!("limit={limit}");
            if delta > limit {
                return Err(LucaError::Invalid(format!(
                    "peak resident growth {delta} exceeds the {limit} byte limit"
                )));
            }
        }
        _ => println!("rss=unavailable on this platform"),
    }
    Ok(())
}

fn number(value: Option<&String>, flag: &str) -> Result<usize, LucaError> {
    let value = value.ok_or_else(|| LucaError::Invalid(format!("{flag} needs a value")))?;
    value
        .parse()
        .map_err(|_| LucaError::Invalid(format!("{flag} needs a number, got {value}")))
}

fn count(value: Option<&String>, flag: &str) -> Result<u64, LucaError> {
    let value = value.ok_or_else(|| LucaError::Invalid(format!("{flag} needs a value")))?;
    value
        .parse()
        .map_err(|_| LucaError::Invalid(format!("{flag} needs a number, got {value}")))
}

fn dimension(value: Option<&String>, flag: &str) -> Result<u32, LucaError> {
    let value = count(value, flag)?;
    u32::try_from(value).map_err(|_| LucaError::Invalid(format!("{flag} is too large")))
}

/// Resident set of this process and its lifetime peak, in bytes.
///
/// The measurement lives in the probe, not the core: the core stays free of
/// platform APIs, and only this binary needs a memory figure.
#[cfg(windows)]
fn working_set() -> Option<(u64, u64)> {
    use std::mem::size_of;

    /// `PROCESS_MEMORY_COUNTERS`; the call writes it, only two fields are read.
    #[repr(C)]
    #[derive(Default)]
    #[allow(dead_code)]
    struct Counters {
        cb: u32,
        page_faults: u32,
        peak_working_set: usize,
        working_set: usize,
        quota_peak_paged: usize,
        quota_paged: usize,
        quota_peak_nonpaged: usize,
        quota_nonpaged: usize,
        pagefile: usize,
        peak_pagefile: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(process: isize, counters: *mut Counters, size: u32) -> i32;
    }

    let mut counters = Counters {
        cb: u32::try_from(size_of::<Counters>()).ok()?,
        ..Counters::default()
    };
    // SAFETY: `counters` is a live instance of the structure the call expects,
    // its size is passed verbatim, and the current-process pseudo handle needs
    // no closing.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    (ok != 0).then_some((counters.working_set as u64, counters.peak_working_set as u64))
}

#[cfg(target_os = "linux")]
fn working_set() -> Option<(u64, u64)> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let mut current = None;
    let mut peak = None;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            current = kilobytes(rest);
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            peak = kilobytes(rest);
        }
    }
    Some((current?, peak?))
}

#[cfg(target_os = "linux")]
fn kilobytes(text: &str) -> Option<u64> {
    text.split_whitespace().next()?.parse::<u64>().ok().map(|kb| kb * 1024)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn working_set() -> Option<(u64, u64)> {
    None
}

/// Walk the chain of an entry the classifier rejected and return the record
/// that made it illegal.
fn first_failure(body: &[u8]) -> Option<script::DisassemblyError> {
    let mut pos = 0usize;
    while pos < body.len() {
        match script::next_instruction(body, pos) {
            Ok(instruction) => pos = instruction.next_pos(body.len()),
            Err(error) => return Some(error),
        }
    }
    None
}

fn opcode_label(table: &script::opcode::Table, opcode: u8) -> String {
    match table.name(opcode) {
        Some(name) => name.to_string(),
        None => format!("op{opcode}"),
    }
}

/// Entry name for diagnostics, falling back to the index when the name table is
/// absent or the bytes are not UTF-8.
fn entry_label(name: Option<&str>, index: u32) -> String {
    match name {
        Some(name) => format!("{index} {}", json_name(Some(name))),
        None => index.to_string(),
    }
}

/// Read at most the four bytes that identify a format, without loading the
/// entry itself.
fn read_head<R: BufRead + Seek>(
    reader: &mut R,
    offset: u64,
    length: u32,
) -> Result<[u8; 4], LucaError> {
    let mut head = [0u8; 4];
    let want = length.min(4) as usize;
    if want == 0 {
        return Ok(head);
    }
    reader.seek(SeekFrom::Start(offset))?;
    reader.read_exact(&mut head[..want])?;
    Ok(head)
}

/// Outcome of looking at one entry before deciding whether to analyse it.
enum Classified {
    /// A magic decided the format, so no instruction chain can start here; the
    /// payload was never loaded, which keeps the probe from reading a whole
    /// image or audio entry it will not analyse.
    Magic,
    /// No magic, so the bytes are needed to walk the instruction chain.
    Body(Vec<u8>),
    /// Larger than [`MAX_CLASSIFY_BYTES`]; reported instead of loaded.
    Skipped,
}

fn classify_entry<R: BufRead + Seek>(
    reader: &mut R,
    entry: &PakEntryMeta,
) -> Result<Classified, LucaError> {
    let head = read_head(reader, entry.offset, entry.length)?;
    if EntryFormat::from_magic(&head).is_some() {
        return Ok(Classified::Magic);
    }
    Ok(match read_entry(reader, entry.offset, entry.length)? {
        Some(body) => Classified::Body(body),
        None => Classified::Skipped,
    })
}

/// Entries above this size are reported as `Unknown` rather than loaded, so a
/// mis-sized index cannot make the probe allocate the whole package.
const MAX_CLASSIFY_BYTES: u64 = 16 * 1024 * 1024;

fn read_entry<R: BufRead + Seek>(
    reader: &mut R,
    offset: u64,
    length: u32,
) -> Result<Option<Vec<u8>>, LucaError> {
    if u64::from(length) > MAX_CLASSIFY_BYTES {
        return Ok(None);
    }
    let mut body = vec![0u8; length as usize];
    if length > 0 {
        reader.seek(SeekFrom::Start(offset))?;
        reader.read_exact(&mut body)?;
    }
    Ok(Some(body))
}

fn hex(bytes: &[u8], len: usize) -> String {
    bytes[..len].iter().map(|byte| format!("{byte:02x}")).collect()
}

fn json_name(name: Option<&str>) -> String {
    let Some(text) = name else {
        return "null".to_string();
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            ' '..='~' => out.push(ch),
            ch => {
                let code = ch as u32;
                if code <= 0xffff {
                    out.push_str(&format!("\\u{code:04x}"));
                } else {
                    let value = code - 0x1_0000;
                    let high = 0xd800 + (value >> 10);
                    let low = 0xdc00 + (value & 0x3ff);
                    out.push_str(&format!("\\u{high:04x}\\u{low:04x}"));
                }
            }
        }
    }
    out.push('"');
    out
}
