//! Read-only probe used to re-derive recorded format facts.
//!
//! Sub-commands are added by the stage-0 tasks; this binary never writes to the
//! files it is given and never reads more than the header it needs.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use shinki_emu_luca::LucaError;
use shinki_emu_luca::cz::cache::{self, ImageCache, ImageKey};
use shinki_emu_luca::cz::{self, CzVersion};
use shinki_emu_luca::font::metrics::{self, MetricsTable};
use shinki_emu_luca::pak::Pak;
use shinki_emu_luca::pak::{EntryFormat, HEADER_LEN, PakEntryMeta, PakHeader, PakIndex};
use shinki_emu_luca::script;
use shinki_emu_luca::script::opcode;
use shinki_emu_luca::vm::audio;
use shinki_emu_luca::vm::message;

const USAGE: &str = "usage: luca_probe --version\n       luca_probe header <pak>\n       luca_probe entries <pak> [--json]\n       luca_probe script <pak>\n       luca_probe stats <pak>...\n       luca_probe report [--all] <pak>...\n       luca_probe roundtrip <pak>...\n       luca_probe message <pak>\n       luca_probe audio <pak>\n       luca_probe text <pak>...\n       luca_probe scene <pak>...\n       luca_probe capture [--frames N] [--at K] [--width W] [--height H] [--out <file>] <pak>...\n       luca_probe cz <pak>\n       luca_probe fonts <pak>\n       luca_probe opcodes <pak>...\n       luca_probe memcheck [--count N] [--capacity-mb M] [--limit-mb L] <pak>...";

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
                opcode_label(instruction.opcode),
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
        println!("{count}\t{opcode}\t{}", opcode_label(opcode));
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
    use std::rc::Rc;

    use shinki_emu_luca::script::report;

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
        let siblings = Rc::new(by_name);

        println!("package {path}");
        let mut package_reports = Vec::new();
        for index in 0..pak.entry_count() {
            let Ok(bytes) = pak.entry_bytes(index) else {
                continue;
            };
            let name = pak.entry_name(index).unwrap_or_default().to_owned();
            let loader_map = Rc::clone(&siblings);
            let result = report::run(index, &name, &bytes, stop_at_message, move |wanted| {
                loader_map.get(wanted).cloned().ok_or(LucaError::NotFound)
            });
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
                    opcode_label(tail.opcode),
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
            opcode_label(*opcode)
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
            match message::decode(instruction) {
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
                match scene::apply(instruction, &mut scene) {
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
        println!("count opcode={opcode} name={} applied={count}", opcode_label(*opcode));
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
    use shinki_emu_luca::scene::{Decoded, Scene, apply};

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
                match apply(instruction, &mut scene) {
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
    if errors > 0 || unrecorded > 0 {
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
            if instruction.opcode == 36 {
                match message::decode(instruction) {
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
            match audio::decode(instruction, last_voice) {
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
                match message::decode(instruction) {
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
            opcode_label(opcode as u8),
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

fn opcode_label(opcode: u8) -> String {
    match opcode::name(opcode) {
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
