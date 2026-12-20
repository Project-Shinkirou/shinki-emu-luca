//! Bounded mapper from external file I/O records to package entries.
//!
//! The input is a generic CSV trace (`time,path,offset,length,op`) collected
//! outside the repository. Host paths are only used to match a package below
//! one of the supplied search roots; mapped records keep the relative package
//! name, the entry name and a resource kind. Only package headers, indexes and
//! name tables are read, never entry payloads.

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::error::LucaError;
use crate::pak::{Pak, PakHeader};

/// Maximum number of input bytes inspected from one trace file.
pub const MAX_IO_TRACE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum number of data records processed from one trace file.
pub const MAX_IO_TRACE_RECORDS: usize = 200_000;
/// Maximum bytes in one CSV line before it is discarded as overlong.
pub const MAX_IO_TRACE_LINE_BYTES: usize = 4096;
/// Maximum entries accepted from one package header before it is ignored.
pub const MAX_PACKAGE_ENTRIES: usize = 500_000;

const MAX_PACKAGE_DEPTH: usize = 4;
const MAX_NAME_BYTES: usize = 256;
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const DIGEST_TAG: &[u8] = b"luca-io-trace-v1\n";
const READ_OPS: [&str; 4] = ["read", "pread", "readfile", "irp_mj_read"];

/// Resource kind inferred from the relative package path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IoAccessKind {
    Image,
    Audio,
    Script,
    Font,
    Movie,
    Entry,
}

impl IoAccessKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Audio => "audio",
            Self::Script => "script",
            Self::Font => "font",
            Self::Movie => "movie",
            Self::Entry => "entry",
        }
    }
}

/// One mapped access group, aggregated by identical key in first-seen order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoMappedAccess {
    pub kind: IoAccessKind,
    /// Relative package path below its search root, using `/` separators.
    pub package: String,
    pub entry: String,
    pub offset: u64,
    pub length: u64,
    pub op: String,
    pub count: usize,
}

impl IoMappedAccess {
    pub fn qualified_name(&self) -> String {
        format!("{}/{}", self.package, self.entry)
    }
}

/// Counters plus deterministic digest for one mapped trace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoTraceSummary {
    pub records: usize,
    pub mapped: usize,
    pub packages: usize,
    pub unmapped: usize,
    pub skipped: usize,
    pub digest: String,
}

impl IoTraceSummary {
    pub fn summary_line(&self) -> String {
        format!(
            "oracle_io_summary records={} mapped={} packages={} unmapped={} skipped={} digest={}",
            self.records,
            self.mapped,
            self.packages,
            self.unmapped,
            self.skipped,
            self.digest
        )
    }
}

/// Full mapping result; `summary_line()` is the only probe output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoTraceReport {
    pub summary: IoTraceSummary,
    pub accesses: Vec<IoMappedAccess>,
    pub malformed: usize,
    pub non_pak: usize,
    pub unknown_op: usize,
    pub dropped_records: usize,
    pub truncated_bytes: usize,
    pub format_valid: bool,
}

impl IoTraceReport {
    pub fn summary_line(&self) -> String {
        self.summary.summary_line()
    }
}

#[derive(Debug, Clone)]
struct EntrySpan {
    index: u32,
    offset: u64,
    end: u64,
    name: String,
}

#[derive(Debug, Clone)]
struct CatalogPackage {
    relative: String,
    normalized_full: String,
    normalized_relative: String,
    relative_suffix: String,
    basename_lower: String,
    block_size: u64,
    kind: IoAccessKind,
    spans: Vec<EntrySpan>,
    prefix_max_end: Vec<u64>,
}

/// Packages discovered below the supplied search roots.
#[derive(Debug, Clone, Default)]
pub struct IoPackageCatalog {
    packages: Vec<CatalogPackage>,
}

impl IoPackageCatalog {
    pub fn scan(roots: &[PathBuf]) -> Result<Self, LucaError> {
        if roots.is_empty() {
            return Err(LucaError::Invalid("no search roots supplied".to_string()));
        }
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut packages = Vec::new();
        for root in roots {
            let metadata = fs::metadata(root)?;
            if !metadata.is_dir() {
                return Err(LucaError::Invalid(
                    "search root is not a directory".to_string(),
                ));
            }
            let mut found = Vec::new();
            collect_pak_files(root, 0, &mut found)?;
            found.sort_by(|left, right| {
                relative_name(root, left, false).cmp(&relative_name(root, right, false))
            });
            for path in found {
                let key = normalize_match_path(&path.to_string_lossy());
                if !seen.insert(key) {
                    continue;
                }
                if let Some(package) = load_package(root, &path) {
                    packages.push(package);
                }
            }
        }
        packages.sort_by(|left, right| {
            left.normalized_full
                .cmp(&right.normalized_full)
                .then(left.relative.cmp(&right.relative))
        });
        Ok(Self { packages })
    }

    pub fn package_count(&self) -> usize {
        self.packages.len()
    }

    fn match_package(&self, trace_path: &str) -> Option<&CatalogPackage> {
        let normalized = normalize_match_path(trace_path);
        let basename = normalized.rsplit('/').next().unwrap_or_default();
        if !basename.ends_with(".pak") {
            return None;
        }
        let mut best: Vec<(&CatalogPackage, usize)> = Vec::new();
        for package in &self.packages {
            if package.basename_lower != basename {
                continue;
            }
            let host_score = if normalized == package.normalized_full
                || normalized.ends_with(&format!("/{}", package.normalized_full))
            {
                Some(package.normalized_full.len().saturating_add(1))
            } else {
                None
            };
            let relative_score = if normalized == package.normalized_relative
                || normalized.ends_with(&package.relative_suffix)
            {
                Some(package.normalized_relative.len())
            } else {
                None
            };
            let Some(score) = host_score.or(relative_score) else {
                continue;
            };
            best.push((package, score));
        }
        let max_score = best.iter().map(|(_, score)| *score).max()?;
        let mut winners = best
            .into_iter()
            .filter(|(_, score)| *score == max_score)
            .map(|(package, _)| package);
        let first = winners.next()?;
        if winners.all(|other| other.relative == first.relative) {
            Some(first)
        } else {
            None
        }
    }
}

/// Scan search roots and map the trace bytes with the public bounds.
pub fn map_trace(bytes: &[u8], roots: &[PathBuf]) -> Result<IoTraceReport, LucaError> {
    let catalog = IoPackageCatalog::scan(roots)?;
    Ok(map_io_trace(bytes, &catalog))
}

/// Map trace bytes against an already scanned catalog with the public bounds.
pub fn map_io_trace(bytes: &[u8], catalog: &IoPackageCatalog) -> IoTraceReport {
    map_io_trace_bounded(
        bytes,
        catalog,
        MAX_IO_TRACE_BYTES,
        MAX_IO_TRACE_RECORDS,
        MAX_IO_TRACE_LINE_BYTES,
    )
}

pub(crate) fn map_io_trace_bounded(
    bytes: &[u8],
    catalog: &IoPackageCatalog,
    max_bytes: usize,
    max_records: usize,
    max_line: usize,
) -> IoTraceReport {
    let (limited, truncated_bytes) = limit_trace_bytes(bytes, max_bytes);
    let mut state = MapperState::new(catalog, max_records);
    let start = if limited.starts_with(&[0xEF, 0xBB, 0xBF]) {
        3
    } else {
        0
    };
    let mut line_start = start;
    let mut position = start;
    while let Some(&byte) = limited.get(position) {
        if byte == b'\n' {
            let mut line_end = position;
            if line_end > line_start && limited.get(line_end - 1) == Some(&b'\r') {
                line_end -= 1;
            }
            if let Some(raw) = limited.get(line_start..line_end) {
                state.process_line(raw, max_line);
            }
            position += 1;
            line_start = position;
        } else {
            position += 1;
        }
    }
    if let Some(raw) = limited.get(line_start..) {
        let trimmed = raw.strip_suffix(b"\r").unwrap_or(raw);
        if !trimmed.is_empty() {
            state.process_line(trimmed, max_line);
        }
    }
    state.finish(truncated_bytes)
}

fn limit_trace_bytes(bytes: &[u8], max_bytes: usize) -> (&[u8], usize) {
    if bytes.len() <= max_bytes {
        return (bytes, 0);
    }
    let prefix = bytes.get(..max_bytes).unwrap_or_default();
    let boundary = prefix
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |index| index + 1);
    let limited = bytes.get(..boundary).unwrap_or_default();
    (limited, bytes.len().saturating_sub(limited.len()))
}

struct MapperState<'a> {
    catalog: &'a IoPackageCatalog,
    max_records: usize,
    records: usize,
    mapped: usize,
    unmapped: usize,
    skipped: usize,
    malformed: usize,
    non_pak: usize,
    unknown_op: usize,
    dropped_records: usize,
    accesses: Vec<IoMappedAccess>,
    access_index: HashMap<String, usize>,
    packages: BTreeSet<String>,
    first_line_seen: bool,
    format_valid: bool,
}

impl<'a> MapperState<'a> {
    fn new(catalog: &'a IoPackageCatalog, max_records: usize) -> Self {
        Self {
            catalog,
            max_records,
            records: 0,
            mapped: 0,
            unmapped: 0,
            skipped: 0,
            malformed: 0,
            non_pak: 0,
            unknown_op: 0,
            dropped_records: 0,
            accesses: Vec::new(),
            access_index: HashMap::new(),
            packages: BTreeSet::new(),
            first_line_seen: false,
            format_valid: false,
        }
    }

    fn process_line(&mut self, raw: &[u8], max_line: usize) {
        let Ok(text) = std::str::from_utf8(raw) else {
            if raw.iter().any(|byte| !byte.is_ascii_whitespace()) {
                self.record_malformed();
            }
            return;
        };
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        if !self.first_line_seen {
            self.first_line_seen = true;
            if is_header(text) {
                self.format_valid = true;
                return;
            }
            self.format_valid = raw.len() <= max_line
                && matches!(
                    parse_csv_fields(text),
                    Ok(fields) if fields.len() == 5
                );
        }
        if raw.len() > max_line {
            self.record_malformed();
            return;
        }
        if self.records >= self.max_records {
            self.record_dropped();
            return;
        }
        let Ok(fields) = parse_csv_fields(text) else {
            self.record_malformed();
            return;
        };
        if fields.len() != 5 {
            self.record_malformed();
            return;
        }
        let path = fields[1].trim();
        let Ok(offset) = fields[2].trim().parse::<i64>() else {
            self.record_malformed();
            return;
        };
        let Ok(length) = fields[3].trim().parse::<i64>() else {
            self.record_malformed();
            return;
        };
        if path.is_empty() || offset < 0 || length <= 0 {
            self.record_malformed();
            return;
        }
        let op = fields[4].trim().to_ascii_lowercase();
        if !READ_OPS.contains(&op.as_str()) {
            self.record_unknown_op();
            return;
        }
        if !is_pak_path(path) {
            self.record_non_pak();
            return;
        }
        let Some(package) = self.catalog.match_package(path) else {
            self.record_unmapped();
            return;
        };
        let start = offset as u64;
        let length = length as u64;
        if package.block_size == 0 || !start.is_multiple_of(package.block_size) {
            self.record_unmapped();
            return;
        }
        let Some(end) = start.checked_add(length) else {
            self.record_unmapped();
            return;
        };
        let Some(span) = locate_span(package, start, end) else {
            self.record_unmapped();
            return;
        };
        self.records = self.records.saturating_add(1);
        self.mapped = self.mapped.saturating_add(1);
        self.packages.insert(package.relative.clone());
        let key = format!(
            "{}\x1f{}\x1f{}\x1f{}\x1f{}\x1f{}",
            package.kind.as_str(),
            package.relative,
            span.name,
            start,
            length,
            op
        );
        if let Some(index) = self.access_index.get(&key).copied() {
            if let Some(access) = self.accesses.get_mut(index) {
                access.count = access.count.saturating_add(1);
            }
        } else if self.accesses.len() < self.max_records.max(1) {
            let index = self.accesses.len();
            self.accesses.push(IoMappedAccess {
                kind: package.kind,
                package: package.relative.clone(),
                entry: span.name.clone(),
                offset: start,
                length,
                op,
                count: 1,
            });
            self.access_index.insert(key, index);
        }
    }

    fn record_unmapped(&mut self) {
        self.records = self.records.saturating_add(1);
        self.unmapped = self.unmapped.saturating_add(1);
    }

    fn record_malformed(&mut self) {
        self.records = self.records.saturating_add(1);
        self.skipped = self.skipped.saturating_add(1);
        self.malformed = self.malformed.saturating_add(1);
    }

    fn record_non_pak(&mut self) {
        self.records = self.records.saturating_add(1);
        self.skipped = self.skipped.saturating_add(1);
        self.non_pak = self.non_pak.saturating_add(1);
    }

    fn record_unknown_op(&mut self) {
        self.records = self.records.saturating_add(1);
        self.skipped = self.skipped.saturating_add(1);
        self.unknown_op = self.unknown_op.saturating_add(1);
    }

    fn record_dropped(&mut self) {
        self.records = self.records.saturating_add(1);
        self.skipped = self.skipped.saturating_add(1);
        self.dropped_records = self.dropped_records.saturating_add(1);
    }

    fn finish(self, truncated_bytes: usize) -> IoTraceReport {
        let packages = self.packages.len();
        let digest = compute_digest(
            &self.accesses,
            self.records,
            self.mapped,
            packages,
            self.unmapped,
            self.skipped,
            self.dropped_records,
            truncated_bytes,
        );
        let summary = IoTraceSummary {
            records: self.records,
            mapped: self.mapped,
            packages,
            unmapped: self.unmapped,
            skipped: self.skipped,
            digest,
        };
        IoTraceReport {
            summary,
            accesses: self.accesses,
            malformed: self.malformed,
            non_pak: self.non_pak,
            unknown_op: self.unknown_op,
            dropped_records: self.dropped_records,
            truncated_bytes,
            format_valid: self.format_valid,
        }
    }
}

fn locate_span(package: &CatalogPackage, start: u64, end: u64) -> Option<&EntrySpan> {
    let spans = &package.spans;
    if spans.is_empty() {
        return None;
    }
    let mut found: Option<&EntrySpan> = None;
    let mut index = package
        .prefix_max_end
        .partition_point(|&max_end| max_end <= start);
    while let Some(span) = spans.get(index) {
        if span.offset >= end {
            break;
        }
        if span.end > start {
            if found.is_some() {
                return None;
            }
            found = Some(span);
        }
        index += 1;
    }
    let span = found?;
    if span.offset <= start && end <= span.end {
        Some(span)
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_digest(
    accesses: &[IoMappedAccess],
    records: usize,
    mapped: usize,
    packages: usize,
    unmapped: usize,
    skipped: usize,
    dropped_records: usize,
    truncated_bytes: usize,
) -> String {
    let mut hash = FNV_OFFSET;
    fnv_update(&mut hash, DIGEST_TAG);
    for access in accesses {
        fnv_field(&mut hash, access.kind.as_str());
        fnv_field(&mut hash, &access.package);
        fnv_field(&mut hash, &access.entry);
        fnv_field(&mut hash, &access.offset.to_string());
        fnv_field(&mut hash, &access.length.to_string());
        fnv_field(&mut hash, &access.op);
        fnv_field(&mut hash, &access.count.to_string());
    }
    fnv_field(&mut hash, &records.to_string());
    fnv_field(&mut hash, &mapped.to_string());
    fnv_field(&mut hash, &packages.to_string());
    fnv_field(&mut hash, &unmapped.to_string());
    fnv_field(&mut hash, &skipped.to_string());
    fnv_field(&mut hash, &dropped_records.to_string());
    fnv_field(&mut hash, &truncated_bytes.to_string());
    format!("{hash:016x}")
}

fn fnv_update(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= u64::from(*byte);
        *hash = hash.wrapping_mul(FNV_PRIME);
    }
}

fn fnv_field(hash: &mut u64, value: &str) {
    fnv_update(hash, &(value.len() as u64).to_le_bytes());
    fnv_update(hash, value.as_bytes());
}

fn collect_pak_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) -> Result<(), LucaError> {
    if depth > MAX_PACKAGE_DEPTH {
        return Ok(());
    }
    let mut children = Vec::new();
    for entry in fs::read_dir(dir)? {
        children.push(entry?);
    }
    children.sort_by_key(|entry| entry.file_name());
    for child in children {
        let file_type = child.file_type()?;
        let path = child.path();
        if file_type.is_dir() {
            collect_pak_files(&path, depth + 1, out)?;
        } else if file_type.is_file()
            && path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("pak"))
        {
            out.push(path);
        }
    }
    Ok(())
}

fn load_package(root: &Path, path: &Path) -> Option<CatalogPackage> {
    let length = fs::metadata(path).ok()?.len();
    let mut file = File::open(path).ok()?;
    let mut head = [0u8; 36];
    file.read_exact(&mut head).ok()?;
    let header = PakHeader::parse(&head).ok()?;
    let pre = header.pre_count()?;
    if header.block_size == 0 {
        return None;
    }
    let entry_count = header.entry_count as usize;
    if entry_count > MAX_PACKAGE_ENTRIES {
        return None;
    }
    let index_at = 36usize.checked_add((pre as usize).checked_mul(4)?)?;
    let index_end = index_at.checked_add(entry_count.checked_mul(8)?)?;
    let data_offset = u64::from(header.data_offset);
    if data_offset > length || u64::try_from(index_end).ok()? > data_offset {
        return None;
    }
    if header.has_name_table()
        && header.subdir_offset != 0
        && u64::from(header.subdir_offset) >= data_offset
    {
        return None;
    }
    drop(file);
    let pak = Pak::open(path).ok()?;
    if pak.header().block_size == 0 {
        return None;
    }
    let relative = relative_name(root, path, false);
    let basename_lower = path.file_name()?.to_string_lossy().to_lowercase();
    let relative_lower = relative.to_lowercase();
    let normalized_full = normalize_match_path(&path.to_string_lossy());
    let kind = classify_kind(&relative_lower);
    let block = u64::from(pak.header().block_size);
    let mut spans = Vec::with_capacity(pak.entry_count());
    for (position, meta) in pak.index().entries.iter().enumerate() {
        if meta.length == 0 {
            continue;
        }
        let end = meta.offset.checked_add(u64::from(meta.length))?;
        let entry = meta
            .name
            .as_deref()
            .map(sanitize_entry_name)
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| format!("#{position}"));
        spans.push(EntrySpan {
            index: u32::try_from(position).ok()?,
            offset: meta.offset,
            end,
            name: entry,
        });
    }
    spans.sort_by(|left, right| {
        left.offset
            .cmp(&right.offset)
            .then(left.index.cmp(&right.index))
    });
    let mut prefix_max_end = Vec::with_capacity(spans.len());
    let mut max_end = 0u64;
    for span in &spans {
        max_end = max_end.max(span.end);
        prefix_max_end.push(max_end);
    }
    Some(CatalogPackage {
        relative,
        normalized_full,
        normalized_relative: relative_lower.clone(),
        relative_suffix: format!("/{relative_lower}"),
        basename_lower,
        block_size: block,
        kind,
        spans,
        prefix_max_end,
    })
}

fn relative_name(root: &Path, path: &Path, stem: bool) -> String {
    let relative = path.strip_prefix(root).unwrap_or(path);
    let mut parts: Vec<String> = relative
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if stem && let Some(last) = parts.last_mut() {
        let without = Path::new(last.as_str())
            .file_stem()
            .map(|value| value.to_string_lossy().into_owned());
        if let Some(name) = without {
            *last = name;
        }
    }
    parts.join("/")
}

fn normalize_match_path(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for part in replaced.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            if parts.last().is_some_and(|last| *last != "..") {
                parts.pop();
            } else {
                parts.push(part);
            }
            continue;
        }
        parts.push(part);
    }
    parts.join("/").to_lowercase()
}

fn is_pak_path(path: &str) -> bool {
    let normalized = path.trim().replace('\\', "/");
    let basename = normalized.rsplit('/').next().unwrap_or_default();
    basename.len() > 4 && basename.to_ascii_lowercase().ends_with(".pak")
}

fn sanitize_entry_name(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() || matches!(ch, '/' | '\\' | ':') {
            continue;
        }
        if out.len() + ch.len_utf8() > MAX_NAME_BYTES {
            break;
        }
        out.push(ch);
    }
    out
}

fn classify_kind(relative_lower: &str) -> IoAccessKind {
    let tokens: Vec<&str> = relative_lower
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();
    let has = |predicates: &[&str]| tokens.iter().any(|token| predicates.contains(token));
    if tokens
        .iter()
        .any(|token| *token == "movie" || token.ends_with("movie"))
    {
        return IoAccessKind::Movie;
    }
    if has(&["music", "bgm", "voice", "audio", "sound", "se"])
        || tokens
            .iter()
            .any(|token| *token == "sysse" || (token.len() > 2 && token.ends_with("se")))
    {
        return IoAccessKind::Audio;
    }
    if has(&["script", "scripts"]) || tokens.iter().any(|token| token.starts_with("script")) {
        return IoAccessKind::Script;
    }
    if has(&["font", "fonts"]) || tokens.iter().any(|token| token.starts_with("font")) {
        return IoAccessKind::Font;
    }
    if has(&[
        "image", "images", "cg", "bg", "chara", "parts", "manual", "graphic",
    ]) || tokens.iter().any(|token| token.contains("cg"))
    {
        return IoAccessKind::Image;
    }
    IoAccessKind::Entry
}

fn is_header(text: &str) -> bool {
    let expected = ["time", "path", "offset", "length", "op"];
    match parse_csv_fields(text) {
        Ok(fields) if fields.len() == expected.len() => fields
            .iter()
            .zip(expected)
            .all(|(field, name)| field.trim().eq_ignore_ascii_case(name)),
        _ => false,
    }
}

fn parse_csv_fields(line: &str) -> Result<Vec<String>, ()> {
    let chars: Vec<char> = line.chars().collect();
    let mut fields = Vec::new();
    let mut index = 0usize;
    loop {
        let mut probe = index;
        while probe < chars.len() && matches!(chars[probe], ' ' | '\t') {
            probe += 1;
        }
        let mut field = String::new();
        if chars.get(probe) == Some(&'"') {
            index = probe + 1;
            let mut closed = false;
            while let Some(&ch) = chars.get(index) {
                if ch == '"' {
                    if chars.get(index + 1) == Some(&'"') {
                        field.push('"');
                        index += 2;
                        continue;
                    }
                    closed = true;
                    index += 1;
                    break;
                }
                field.push(ch);
                index += 1;
            }
            if !closed {
                return Err(());
            }
            while index < chars.len() && matches!(chars[index], ' ' | '\t') {
                index += 1;
            }
            if index < chars.len() && chars.get(index) != Some(&',') {
                return Err(());
            }
            fields.push(field.trim().to_string());
            if index >= chars.len() {
                break;
            }
            index += 1;
            if index >= chars.len() {
                fields.push(String::new());
                break;
            }
        } else {
            index = probe;
            while index < chars.len() && chars[index] != ',' {
                if chars[index] == '"' {
                    return Err(());
                }
                field.push(chars[index]);
                index += 1;
            }
            fields.push(field.trim().to_string());
            if index >= chars.len() {
                break;
            }
            index += 1;
            if index >= chars.len() {
                fields.push(String::new());
                break;
            }
        }
    }
    Ok(fields)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;
    use crate::fixtures::{PAK_VARIANTS, PakEntry, PakPlan, build_pak};

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "luca-io-trace-{}-{}-{tag}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |value| value.as_nanos())
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("temp root");
            Self(path)
        }

        fn write_package(&self, relative: &str, block_size: u32, entries: Vec<PakEntry>) {
            let pak = build_pak(&PakPlan {
                flags: PAK_VARIANTS[2],
                block_size,
                id_start: 0,
                subdir: None,
                entries,
            });
            let path = self.0.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("package dir");
            }
            fs::write(path, pak).expect("package written");
        }

        fn write_bytes(&self, relative: &str, bytes: &[u8]) {
            let path = self.0.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("decoy dir");
            }
            fs::write(path, bytes).expect("decoy written");
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn entry_offset(package: &CatalogPackage, entry: &str) -> u64 {
        package
            .spans
            .iter()
            .find(|span| span.name == entry)
            .map(|span| span.offset)
            .expect("entry present")
    }

    #[test]
    fn maps_block_aligned_offsets_to_entries() {
        let root = TempRoot::new("map");
        root.write_package(
            "image/SAMPLE.PAK",
            256,
            vec![
                PakEntry::new("alpha", vec![1u8; 256]),
                PakEntry::new("beta", vec![2u8; 512]),
            ],
        );
        root.write_package(
            "music/TRACKS.PAK",
            128,
            vec![PakEntry::new("theme", vec![3u8; 128])],
        );
        root.write_package(
            "script/MAIN.PAK",
            64,
            vec![PakEntry::new("start", vec![4u8; 64])],
        );
        root.write_package(
            "font/GLYPH.PAK",
            128,
            vec![PakEntry::new("table", vec![5u8; 128])],
        );
        root.write_package(
            "misc/DATA.PAK",
            128,
            vec![PakEntry::new("blob", vec![6u8; 128])],
        );

        let catalog = IoPackageCatalog::scan(std::slice::from_ref(&root.0)).expect("catalog");
        assert_eq!(catalog.package_count(), 5);
        let find = |name: &str| {
            catalog
                .packages
                .iter()
                .find(|package| package.relative == name)
                .expect("package present")
        };
        let alpha = entry_offset(find("image/SAMPLE.PAK"), "alpha");
        let beta = entry_offset(find("image/SAMPLE.PAK"), "beta");
        assert_eq!(alpha % 256, 0);
        assert_eq!(beta % 256, 0);
        let theme = entry_offset(find("music/TRACKS.PAK"), "theme");
        let start = entry_offset(find("script/MAIN.PAK"), "start");
        let table = entry_offset(find("font/GLYPH.PAK"), "table");
        let blob = entry_offset(find("misc/DATA.PAK"), "blob");

        let drive = 'Z';
        let root_bs = format!("{drive}:\\fake\\root");
        let root_fs = format!("{drive}:/fake/root");
        let csv = format!(
            "\u{feff}time,path,offset,length,op\r\n\
              0.1,{root_bs}\\image\\SAMPLE.PAK,{alpha},128,read\r\n\
              0.2,{root_fs}/image/SAMPLE.PAK,{alpha},128,read\r\n\
              0.3,{root_bs}\\image\\SAMPLE.PAK,{beta},512,ReadFile\r\n\
              0.4,{root_bs}\\music\\TRACKS.PAK,{theme},128,pread\r\n\
              0.5,{root_bs}\\script\\MAIN.PAK,{start},64,read\r\n\
              0.6,{root_bs}\\font\\GLYPH.PAK,{table},128,read\r\n\
              0.7,{root_bs}\\misc\\DATA.PAK,{blob},128,read\r\n"
        );
        let report = map_io_trace(csv.as_bytes(), &catalog);
        assert!(report.format_valid);
        assert_eq!(report.summary.records, 7);
        assert_eq!(report.summary.mapped, 7);
        assert_eq!(report.summary.packages, 5);
        assert_eq!(report.summary.unmapped, 0);
        assert_eq!(report.summary.skipped, 0);
        assert_eq!(report.accesses.len(), 6);
        assert_eq!(report.accesses[0].entry, "alpha");
        assert_eq!(report.accesses[0].kind, IoAccessKind::Image);
        assert_eq!(report.accesses[0].count, 2);
        assert_eq!(
            report.accesses[0].qualified_name(),
            "image/SAMPLE.PAK/alpha"
        );
        assert_eq!(report.accesses[1].entry, "beta");
        assert_eq!(report.accesses[2].kind, IoAccessKind::Audio);
        assert_eq!(report.accesses[2].op, "pread");
        assert_eq!(report.accesses[3].kind, IoAccessKind::Script);
        assert_eq!(report.accesses[4].kind, IoAccessKind::Font);
        assert_eq!(report.accesses[5].kind, IoAccessKind::Entry);
        assert!(report.summary_line().starts_with(
            "oracle_io_summary records=7 mapped=7 packages=5 unmapped=0 skipped=0 digest="
        ));
        assert_eq!(
            report.summary_line().split("digest=").nth(1).map(str::len),
            Some(16)
        );
        let second = map_io_trace(csv.as_bytes(), &catalog);
        assert_eq!(report, second);
        assert_eq!(report.summary_line(), second.summary_line());
        assert!(!report.summary_line().contains("fake"));
        assert!(!report.summary_line().contains('\\'));
    }

    #[test]
    fn maps_block_aligned_mid_entry_reads() {
        let root = TempRoot::new("mid");
        root.write_package(
            "image/GRID.PAK",
            64,
            vec![PakEntry::new("tile", vec![7u8; 256])],
        );
        let catalog = IoPackageCatalog::scan(std::slice::from_ref(&root.0)).expect("catalog");
        let package = &catalog.packages[0];
        let offset = entry_offset(package, "tile") + 128;
        let csv = format!("time,path,offset,length,op\n0,image/GRID.PAK,{offset},64,read\n");
        let report = map_io_trace(csv.as_bytes(), &catalog);
        assert_eq!(report.summary.mapped, 1);
        assert_eq!(report.accesses[0].entry, "tile");
        assert_eq!(report.accesses[0].offset, offset);
        assert_eq!(report.accesses[0].length, 64);
    }

    #[test]
    fn counts_cross_entry_out_of_bounds_negative_and_malformed_records() {
        let root = TempRoot::new("invalid");
        root.write_package(
            "image/SAMPLE.PAK",
            128,
            vec![
                PakEntry::new("first", vec![1u8; 128]),
                PakEntry::new("second", vec![2u8; 128]),
            ],
        );
        let catalog = IoPackageCatalog::scan(std::slice::from_ref(&root.0)).expect("catalog");
        let package = &catalog.packages[0];
        let first = entry_offset(package, "first");
        let second = entry_offset(package, "second");
        let unaligned = first + 1;

        let csv = format!(
            "time,path,offset,length,op\n\
             0,image/SAMPLE.PAK,{first},128,read\n\
             1,image/SAMPLE.PAK,{first},256,read\n\
             2,image/SAMPLE.PAK,{second},4096,read\n\
             3,image/SAMPLE.PAK,{first},0,read\n\
             4,image/SAMPLE.PAK,-128,128,read\n\
             5,image/SAMPLE.PAK,{first},128,write\n\
             6,image/OTHER.DAT,{first},128,read\n\
             7,image/UNKNOWN.PAK,{first},128,read\n\
             8,image/SAMPLE.PAK,{first},128\n\
             9,image/SAMPLE.PAK,{first},128,read,extra\n\
             10,\"image/SAMPLE.PAK,{first},128,read\n\
             11,image/SAMPLE.PAK,{unaligned},128,read\n\
             12,image/SAMPLE.PAK,{first},999999999999999999999999999999,read\n"
        );
        let report = map_io_trace(csv.as_bytes(), &catalog);
        assert!(report.format_valid);
        assert_eq!(report.summary.mapped, 1);
        assert_eq!(report.summary.unmapped, 4);
        assert_eq!(report.summary.skipped, 8);
        assert_eq!(
            report.summary.records,
            report.summary.mapped + report.summary.unmapped + report.summary.skipped
        );
        assert_eq!(report.non_pak, 1);
        assert_eq!(report.unknown_op, 1);
        assert_eq!(report.malformed, 6);
        let second_run = map_io_trace(csv.as_bytes(), &catalog);
        assert_eq!(report.summary_line(), second_run.summary_line());
        assert_eq!(report.accesses, second_run.accesses);
    }

    #[test]
    fn rejects_empty_and_malformed_trace_format() {
        let root = TempRoot::new("format");
        root.write_package(
            "image/SAMPLE.PAK",
            128,
            vec![PakEntry::new("only", vec![1u8; 128])],
        );
        let catalog = IoPackageCatalog::scan(std::slice::from_ref(&root.0)).expect("catalog");

        let empty = map_io_trace(b"", &catalog);
        assert!(!empty.format_valid);
        assert_eq!(empty.summary.records, 0);

        let header_only = map_io_trace(b"time,path,offset,length,op\n\n", &catalog);
        assert!(header_only.format_valid);
        assert_eq!(header_only.summary.records, 0);

        let wrong = map_io_trace(b"a,b,c\n1,2,3\n", &catalog);
        assert!(!wrong.format_valid);
        assert_eq!(wrong.summary.mapped, 0);

        let binary = map_io_trace(&[0xFF, 0xFE, 0x00, 0x01], &catalog);
        assert!(!binary.format_valid);
        assert_eq!(binary.summary.records, 1);
        assert_eq!(binary.summary.skipped, 1);
        assert_eq!(binary.summary.mapped, 0);
    }

    #[test]
    fn io_trace_maps_offsets_to_entries_without_unbounded_reads() {
        let root = TempRoot::new("bounds");
        let mut payload = vec![0u8; 1024 * 1024];
        payload[0] = 9;
        root.write_package("image/BIG.PAK", 4096, vec![PakEntry::new("huge", payload)]);
        // Header-only decoy with an impossible entry count must be ignored
        // without allocating or reading payload bytes.
        let mut bogus = vec![0u8; 36];
        bogus[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        bogus[12..16].copy_from_slice(&2048u32.to_le_bytes());
        root.write_bytes("image/BOGUS.PAK", &bogus);
        let catalog = IoPackageCatalog::scan(std::slice::from_ref(&root.0)).expect("catalog");
        assert_eq!(catalog.package_count(), 1);
        let package = &catalog.packages[0];
        let offset = entry_offset(package, "huge");

        let csv = format!(
            "time,path,offset,length,op\n\
             0,image/BIG.PAK,{offset},4096,read\n\
             1,image/BIG.PAK,{offset},4096,pread\n\
             2,image/BIG.PAK,{offset},4096,read\n\
             3,image/BIG.PAK,{offset},4096,read\n\
             4,image/BIG.PAK,{offset},4096,read\n"
        );
        let full = map_io_trace(csv.as_bytes(), &catalog);
        assert_eq!(full.summary.records, 5);
        assert_eq!(full.summary.mapped, 5);
        assert_eq!(full.accesses[0].count, 4);
        assert_eq!(full.accesses[1].count, 1);
        assert_eq!(
            full.summary_line(),
            map_io_trace(csv.as_bytes(), &catalog).summary_line()
        );

        let limited = map_io_trace_bounded(csv.as_bytes(), &catalog, 4096, 3, 256);
        assert!(limited.format_valid);
        assert_eq!(limited.summary.records, 5);
        assert_eq!(limited.summary.mapped, 3);
        assert_eq!(limited.summary.skipped, 2);
        assert_eq!(limited.dropped_records, 2);
        assert_eq!(limited.truncated_bytes, 0);
        assert!(limited.accesses.len() <= 3);
        assert_eq!(
            limited.summary_line(),
            map_io_trace_bounded(csv.as_bytes(), &catalog, 4096, 3, 256).summary_line()
        );

        let truncated = map_io_trace_bounded(csv.as_bytes(), &catalog, 64, 100, 256);
        assert!(truncated.truncated_bytes > 0);
        assert!(truncated.summary.records < full.summary.records);
        assert_eq!(
            truncated.summary_line(),
            map_io_trace_bounded(csv.as_bytes(), &catalog, 64, 100, 256).summary_line()
        );

        let overlong_line = format!(
            "time,path,offset,length,op\n0,image/BIG.PAK,{offset},4096,read\n{}\n",
            "x".repeat(300)
        );
        let overlong = map_io_trace_bounded(overlong_line.as_bytes(), &catalog, 4096, 100, 64);
        assert_eq!(overlong.summary.mapped, 1);
        assert_eq!(overlong.summary.skipped, 1);
        assert_eq!(overlong.malformed, 1);

        let overflow_end = format!(
            "time,path,offset,length,op\n0,image/BIG.PAK,{},9223372036854775807,read\n",
            offset
        );
        let overflow = map_io_trace(overflow_end.as_bytes(), &catalog);
        assert_eq!(overflow.summary.mapped, 0);
        assert_eq!(overflow.summary.unmapped, 1);
    }
}
