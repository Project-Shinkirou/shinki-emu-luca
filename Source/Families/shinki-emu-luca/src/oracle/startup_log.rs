//! Bounded parser for structured engine startup logs.
//!
//! The log format is a flat text trace: package loads, image opens paired with
//! their resolved package entry, task class registrations and observed
//! constants. Parsing is byte-oriented, bounded, and never trusts lengths from
//! the input.

use std::collections::HashMap;

use serde::Serialize;

use crate::LucaError;

/// Maximum number of input bytes inspected from one startup log.
pub const MAX_STARTUP_LOG_BYTES: usize = 64 * 1024 * 1024;
/// Maximum number of structured record occurrences kept from one log.
pub const MAX_STARTUP_LOG_RECORDS: usize = 200_000;
/// Maximum bytes in one line before it is discarded as overlong.
pub const MAX_STARTUP_LINE_BYTES: usize = 4096;

const MAX_NAME_BYTES: usize = 256;
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const DIGEST_TAG: &[u8] = b"luca-startup-log-v1\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StartupRecordKind {
    Package,
    Preload,
    Image,
    Task,
    Constant,
}

impl StartupRecordKind {
    fn tag(self) -> &'static str {
        match self {
            Self::Package => "package",
            Self::Preload => "preload",
            Self::Image => "image",
            Self::Task => "task",
            Self::Constant => "constant",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StartupRecord {
    pub kind: StartupRecordKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub op: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logical: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    pub count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StartupLogSummary {
    pub records: usize,
    pub packages: usize,
    pub images: usize,
    pub preloads: usize,
    pub tasks: usize,
    pub malformed: usize,
    pub constants: usize,
    pub distinct: usize,
    pub dropped_records: usize,
    pub truncated_bytes: usize,
    pub digest: String,
}

impl StartupLogSummary {
    /// Deterministic one-line summary consumed by probes, baselines and diffs.
    pub fn summary_line(&self) -> String {
        format!(
            "oracle_log_summary records={} packages={} images={} preloads={} tasks={} malformed={} digest={}",
            self.records,
            self.packages,
            self.images,
            self.preloads,
            self.tasks,
            self.malformed,
            self.digest
        )
    }
}

#[derive(Debug, Clone)]
pub struct StartupLog {
    pub records: Vec<StartupRecord>,
    pub summary: StartupLogSummary,
}

impl StartupLog {
    pub fn summary_line(&self) -> String {
        self.summary.summary_line()
    }

    pub fn to_json(&self) -> Result<String, LucaError> {
        #[derive(Serialize)]
        struct StartupLogJson<'a> {
            records: usize,
            packages: usize,
            images: usize,
            preloads: usize,
            tasks: usize,
            malformed: usize,
            constants: usize,
            distinct: usize,
            dropped_records: usize,
            truncated_bytes: usize,
            digest: &'a str,
            entries: &'a [StartupRecord],
        }

        let summary = &self.summary;
        let json = StartupLogJson {
            records: summary.records,
            packages: summary.packages,
            images: summary.images,
            preloads: summary.preloads,
            tasks: summary.tasks,
            malformed: summary.malformed,
            constants: summary.constants,
            distinct: summary.distinct,
            dropped_records: summary.dropped_records,
            truncated_bytes: summary.truncated_bytes,
            digest: &summary.digest,
            entries: &self.records,
        };
        serde_json::to_string(&json)
            .map_err(|error| LucaError::Invalid(format!("startup log json: {error}")))
    }
}

/// Parse a startup log with the public bounds.
pub fn parse(bytes: &[u8]) -> StartupLog {
    parse_bounded(
        bytes,
        MAX_STARTUP_LOG_BYTES,
        MAX_STARTUP_LOG_RECORDS,
        MAX_STARTUP_LINE_BYTES,
    )
}

fn parse_bounded(
    bytes: &[u8],
    max_bytes: usize,
    max_records: usize,
    max_line: usize,
) -> StartupLog {
    let limited = match bytes.get(..max_bytes) {
        Some(prefix) => prefix,
        None => bytes,
    };
    let truncated_bytes = bytes.len().saturating_sub(limited.len());
    let mut parser = ParserState::new(max_records);

    if limited.starts_with(&[0xFF, 0xFE]) {
        parse_utf16_lines(&mut parser, limited, 2, max_line, true);
    } else if limited.starts_with(&[0xFE, 0xFF]) {
        parse_utf16_lines(&mut parser, limited, 2, max_line, false);
    } else {
        let start = if limited.starts_with(&[0xEF, 0xBB, 0xBF]) {
            3
        } else {
            0
        };
        parse_utf8_lines(&mut parser, limited, start, max_line);
    }
    parser.finish(truncated_bytes)
}

fn parse_utf8_lines(parser: &mut ParserState, limited: &[u8], start: usize, max_line: usize) {
    let mut pos = start;
    let mut line_start = start;
    let mut line_len = 0usize;
    let mut overlong = false;
    while let Some(&byte) = limited.get(pos) {
        if byte == b'\n' {
            pos += 1;
            if overlong {
                parser.malformed += 1;
            } else {
                let line_end = line_start.saturating_add(line_len);
                if let Some(raw) = limited.get(line_start..line_end) {
                    parser.process_line(raw);
                }
            }
            line_start = pos;
            line_len = 0;
            overlong = false;
        } else {
            if !overlong {
                if line_len >= max_line {
                    overlong = true;
                } else {
                    line_len += 1;
                }
            }
            pos += 1;
        }
    }
    if overlong || line_len > 0 {
        // The final line has no terminator: treat it as truncated.
        parser.malformed += 1;
    }
}

fn parse_utf16_lines(
    parser: &mut ParserState,
    limited: &[u8],
    start: usize,
    max_line: usize,
    little_endian: bool,
) {
    let mut pos = start;
    let mut units: Vec<u16> = Vec::new();
    let mut line_bytes = 0usize;
    let mut overlong = false;
    while pos.saturating_add(2) <= limited.len() {
        let pair = match limited.get(pos..pos.saturating_add(2)) {
            Some(pair) => pair,
            None => break,
        };
        let unit = match (pair.first(), pair.get(1)) {
            (Some(first), Some(second)) => {
                if little_endian {
                    u16::from_le_bytes([*first, *second])
                } else {
                    u16::from_be_bytes([*first, *second])
                }
            }
            _ => break,
        };
        pos += 2;
        if unit == 0x000a {
            if overlong {
                parser.malformed += 1;
            } else if !units.is_empty() {
                if units.last() == Some(&0x000d) {
                    units.pop();
                }
                match decode_utf16_units(&units) {
                    Some(text) => parser.process_text(&text),
                    None => parser.malformed += 1,
                }
            }
            units.clear();
            line_bytes = 0;
            overlong = false;
        } else if !overlong {
            if line_bytes >= max_line {
                overlong = true;
                units.clear();
            } else {
                line_bytes += 2;
                units.push(unit);
            }
        }
    }
    if overlong || !units.is_empty() || pos < limited.len() {
        parser.malformed += 1;
    }
}

fn decode_utf16_units(units: &[u16]) -> Option<String> {
    let mut out = String::new();
    for decoded in char::decode_utf16(units.iter().copied()) {
        match decoded {
            Ok(ch) => out.push(ch),
            Err(_) => return None,
        }
    }
    Some(out)
}

struct ParserState {
    records: Vec<StartupRecord>,
    index: HashMap<String, usize>,
    occurrences: usize,
    packages: usize,
    images: usize,
    preloads: usize,
    tasks: usize,
    constants: usize,
    malformed: usize,
    dropped: usize,
    max_records: usize,
    pending_logical: Option<String>,
}

impl ParserState {
    fn new(max_records: usize) -> Self {
        Self {
            records: Vec::new(),
            index: HashMap::new(),
            occurrences: 0,
            packages: 0,
            images: 0,
            preloads: 0,
            tasks: 0,
            constants: 0,
            malformed: 0,
            dropped: 0,
            max_records,
            pending_logical: None,
        }
    }

    fn flush_pending(&mut self) {
        if let Some(logical) = self.pending_logical.take() {
            self.emit(StartupRecord {
                kind: StartupRecordKind::Image,
                op: None,
                package: None,
                entry: None,
                logical: Some(logical),
                name: None,
                value: None,
                count: 1,
            });
        }
    }

    fn emit(&mut self, mut record: StartupRecord) {
        record.count = 1;
        if self.occurrences >= self.max_records {
            self.dropped += 1;
            return;
        }
        self.occurrences += 1;
        match record.kind {
            StartupRecordKind::Package => self.packages += 1,
            StartupRecordKind::Preload => self.preloads += 1,
            StartupRecordKind::Image => self.images += 1,
            StartupRecordKind::Task => self.tasks += 1,
            StartupRecordKind::Constant => self.constants += 1,
        }
        let key = record_key(&record);
        if let Some(index) = self.index.get(&key).copied() {
            if let Some(existing) = self.records.get_mut(index) {
                existing.count = existing.count.saturating_add(1);
            }
        } else {
            let index = self.records.len();
            self.records.push(record);
            self.index.insert(key, index);
        }
    }

    fn process_line(&mut self, raw: &[u8]) {
        let raw = match raw.last() {
            Some(b'\r') => raw.get(..raw.len().saturating_sub(1)).unwrap_or(raw),
            _ => raw,
        };
        if raw
            .iter()
            .any(|byte| *byte == 0 || *byte == 0x7f || (*byte < 0x20 && *byte != b'\t'))
        {
            self.malformed += 1;
            return;
        }
        let line = match std::str::from_utf8(raw) {
            Ok(text) => text,
            Err(_) => {
                self.malformed += 1;
                return;
            }
        };
        self.handle_line(line);
    }

    fn process_text(&mut self, text: &str) {
        if text
            .chars()
            .any(|ch| ch == '\0' || ch == '\u{7f}' || (ch < '\u{20}' && ch != '\t'))
        {
            self.malformed += 1;
            return;
        }
        self.handle_line(text);
    }

    fn handle_line(&mut self, line: &str) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some(rest) = trimmed.strip_prefix("cImage::Open")
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            self.handle_image(rest.trim());
            return;
        }
        if trimmed.starts_with("task::") {
            self.handle_task(trimmed);
            return;
        }
        if let Some(rest) = strip_keyword(trimmed, "LoadHeader") {
            self.handle_load_header(rest);
            return;
        }
        if let Some(rest) = strip_keyword(trimmed, "Load") {
            self.handle_load(rest);
            return;
        }
        if let Some(rest) = keyword_rest_anywhere(trimmed, "PreLoad2") {
            self.handle_preload(rest);
            return;
        }
        if let Some(rest) = keyword_rest_anywhere(trimmed, "patch") {
            self.handle_patch(rest);
            return;
        }
        if let Some((name, value)) = parse_constant(trimmed) {
            self.flush_pending();
            self.emit(StartupRecord {
                kind: StartupRecordKind::Constant,
                op: None,
                package: None,
                entry: None,
                logical: None,
                name: Some(name),
                value: Some(value),
                count: 1,
            });
        }
    }

    fn handle_task(&mut self, line: &str) {
        let Some(name) = line.strip_prefix("task::") else {
            return;
        };
        if !valid_task_name(name) {
            self.flush_pending();
            self.malformed += 1;
            return;
        }
        self.flush_pending();
        self.emit(StartupRecord {
            kind: StartupRecordKind::Task,
            op: None,
            package: None,
            entry: None,
            logical: None,
            name: Some(line.to_string()),
            value: None,
            count: 1,
        });
    }

    fn handle_image(&mut self, arg: &str) {
        if arg.is_empty() || arg.split_whitespace().count() != 1 {
            self.flush_pending();
            self.malformed += 1;
            return;
        }
        if find_pak_separator(arg).is_some() {
            match parse_package_entry(arg) {
                Some((package, entry)) => {
                    let logical = self.pending_logical.take();
                    self.emit(StartupRecord {
                        kind: StartupRecordKind::Image,
                        op: None,
                        package: Some(package),
                        entry: Some(entry),
                        logical,
                        name: None,
                        value: None,
                        count: 1,
                    });
                }
                None => {
                    self.flush_pending();
                    self.malformed += 1;
                }
            }
            return;
        }
        match normalize_logical(arg) {
            Some(logical) => {
                self.flush_pending();
                self.pending_logical = Some(logical);
            }
            None => {
                self.flush_pending();
                self.malformed += 1;
            }
        }
    }

    fn handle_load(&mut self, rest: &str) {
        if rest.is_empty() {
            self.malformed += 1;
            return;
        }
        let (token, remainder) = split_first_token(rest);
        let package = match parse_package_token(token) {
            Some(package) => package,
            None => return,
        };
        match parse_package_meta(remainder) {
            Some(value) => {
                self.flush_pending();
                self.emit(package_record("load", package, value));
            }
            None => {
                self.flush_pending();
                self.malformed += 1;
            }
        }
    }

    fn handle_load_header(&mut self, rest: &str) {
        if rest.is_empty() {
            self.malformed += 1;
            return;
        }
        let (token, remainder) = split_first_token(rest);
        let Some(package) = parse_package_token(token) else {
            self.flush_pending();
            self.malformed += 1;
            return;
        };
        match parse_package_meta(remainder) {
            Some(value) => {
                self.flush_pending();
                self.emit(package_record("load_header", package, value));
            }
            None => {
                self.flush_pending();
                self.malformed += 1;
            }
        }
    }

    fn handle_patch(&mut self, rest: &str) {
        if rest.is_empty() {
            return;
        }
        let (token, remainder) = split_first_token(rest);
        let Some(package) = parse_package_token(token) else {
            // Patch lines may also list bare numbers; those are not records.
            return;
        };
        match parse_package_meta(remainder) {
            Some(value) => {
                self.flush_pending();
                self.emit(package_record("patch", package, value));
            }
            None => {
                self.flush_pending();
                self.malformed += 1;
            }
        }
    }

    fn handle_preload(&mut self, rest: &str) {
        if rest.is_empty() {
            self.malformed += 1;
            return;
        }
        let (token, remainder) = split_first_token(rest);
        let Some((package, entry)) = parse_package_entry(token) else {
            self.flush_pending();
            self.malformed += 1;
            return;
        };
        match parse_preload_meta(remainder) {
            Some(value) => {
                self.flush_pending();
                self.emit(StartupRecord {
                    kind: StartupRecordKind::Preload,
                    op: None,
                    package: Some(package),
                    entry: Some(entry),
                    logical: None,
                    name: None,
                    value,
                    count: 1,
                });
            }
            None => {
                self.flush_pending();
                self.malformed += 1;
            }
        }
    }

    fn finish(mut self, truncated_bytes: usize) -> StartupLog {
        self.flush_pending();
        let digest = compute_digest(&self.records, self.malformed, self.dropped, truncated_bytes);
        let summary = StartupLogSummary {
            records: self.occurrences,
            packages: self.packages,
            images: self.images,
            preloads: self.preloads,
            tasks: self.tasks,
            malformed: self.malformed,
            constants: self.constants,
            distinct: self.records.len(),
            dropped_records: self.dropped,
            truncated_bytes,
            digest,
        };
        StartupLog {
            records: self.records,
            summary,
        }
    }
}

fn package_record(op: &str, package: String, value: Option<String>) -> StartupRecord {
    StartupRecord {
        kind: StartupRecordKind::Package,
        op: Some(op.to_string()),
        package: Some(package),
        entry: None,
        logical: None,
        name: None,
        value,
        count: 1,
    }
}

fn strip_keyword<'a>(line: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(keyword)?;
    if rest.is_empty() {
        return Some(rest);
    }
    if rest.starts_with(char::is_whitespace) {
        return Some(rest.trim());
    }
    None
}

fn keyword_rest_anywhere<'a>(line: &'a str, keyword: &str) -> Option<&'a str> {
    let bytes = line.as_bytes();
    let mut start = 0usize;
    while let Some(&byte) = bytes.get(start) {
        if byte.is_ascii_whitespace() {
            start += 1;
            continue;
        }
        let mut end = start;
        while let Some(&next) = bytes.get(end) {
            if next.is_ascii_whitespace() {
                break;
            }
            end += 1;
        }
        if line.get(start..end) == Some(keyword) {
            return line.get(end..).map(str::trim);
        }
        start = end;
    }
    None
}

fn split_first_token(text: &str) -> (&str, &str) {
    let bytes = text.as_bytes();
    let mut end = 0usize;
    while let Some(&byte) = bytes.get(end) {
        if byte.is_ascii_whitespace() {
            break;
        }
        end += 1;
    }
    match text.get(..end) {
        Some(token) => {
            let remainder = text.get(end..).unwrap_or_default().trim();
            (token, remainder)
        }
        None => (text, ""),
    }
}

fn basename(token: &str) -> &str {
    token.rsplit(['/', '\\']).next().unwrap_or(token)
}

fn valid_simple_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && !name
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == ':')
}

fn valid_entry_name(name: &str) -> bool {
    valid_simple_name(name)
        && !name
            .chars()
            .any(|ch| matches!(ch, '/' | '\\' | ':'))
}

fn valid_task_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && !name
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || matches!(ch, '/' | '\\'))
}

fn parse_package_token(token: &str) -> Option<String> {
    let name = basename(token);
    let bytes = name.as_bytes();
    if bytes.len() <= 4 || bytes.len() > MAX_NAME_BYTES {
        return None;
    }
    let suffix = bytes.get(bytes.len() - 4..)?;
    if !suffix.eq_ignore_ascii_case(b".pak") {
        return None;
    }
    if !valid_simple_name(name) {
        return None;
    }
    Some(name.to_string())
}

fn find_pak_separator(token: &str) -> Option<usize> {
    let bytes = token.as_bytes();
    let needle = b".pak/";
    if bytes.len() < needle.len() {
        return None;
    }
    let mut index = 0usize;
    while index + needle.len() <= bytes.len() {
        if bytes
            .get(index..index + needle.len())
            .is_some_and(|part| part.eq_ignore_ascii_case(needle))
        {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn parse_package_entry(token: &str) -> Option<(String, String)> {
    let separator = find_pak_separator(token)?;
    let package_raw = token.get(..separator + 4)?;
    let package = parse_package_token(package_raw)?;
    let entry = token.get(separator + 5..)?;
    if !valid_entry_name(entry) {
        return None;
    }
    Some((package, entry.to_string()))
}

fn normalize_logical(token: &str) -> Option<String> {
    if token.is_empty() || token.len() > MAX_NAME_BYTES {
        return None;
    }
    let token = if token.contains(':') || token.starts_with('/') || token.starts_with('\\') {
        basename(token)
    } else {
        token
    };
    if token.is_empty() || token.len() > MAX_NAME_BYTES {
        return None;
    }
    let normalized = token.replace('\\', "/");
    if normalized.contains(':')
        || normalized
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
        || normalized.split('/').any(|part| part.is_empty())
    {
        return None;
    }
    Some(normalized)
}

fn parse_u64(text: &str) -> Option<u64> {
    if text.is_empty() || text.len() > 20 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<u64>().ok()
}

fn parse_package_meta(rest: &str) -> Option<Option<String>> {
    if rest.is_empty() {
        return Some(None);
    }
    let rest = rest.trim();
    let close = rest.find(')')?;
    let inside = rest.get(1..close)?;
    if !rest.starts_with('(') {
        return None;
    }
    let after = rest.get(close + 1..)?.trim();

    let mut inline_start = None;
    let file_part = if let Some((start_text, count_text)) =
        inside.split_once('～').or_else(|| inside.split_once('~'))
    {
        inline_start = Some(parse_u64(start_text.trim())?);
        count_text.trim()
    } else {
        inside.trim()
    };
    let count_text = file_part.strip_suffix("files")?.trim_end();
    let count = parse_u64(count_text)?;

    let after_start = if after.is_empty() {
        None
    } else {
        Some(parse_u64(after)?)
    };
    if let (Some(left), Some(right)) = (inline_start, after_start)
        && left != right
    {
        return None;
    }
    let start = inline_start.or(after_start);
    let mut value = format!("files={count}");
    if let Some(start) = start {
        value.push_str(&format!(" start={start}"));
    }
    Some(Some(value))
}

fn parse_preload_meta(rest: &str) -> Option<Option<String>> {
    let rest = rest.trim();
    if rest.is_empty() {
        return None;
    }
    let (size_token, remainder) = split_first_token(rest);
    let bytes = size_token.as_bytes();
    if bytes.len() <= 2 {
        return None;
    }
    let unit = bytes.get(bytes.len() - 2..)?;
    if !unit.eq_ignore_ascii_case(b"kb") {
        return None;
    }
    let size_text = size_token.get(..size_token.len() - 2)?;
    let size = parse_u64(size_text)?;
    let mut value = format!("size_kb={size}");
    if !remainder.is_empty() {
        let (count_token, tail) = split_first_token(remainder);
        let count = parse_u64(count_token)?;
        if tail != "files" {
            return None;
        }
        value.push_str(&format!(" files={count}"));
    }
    Some(Some(value))
}

fn parse_constant(line: &str) -> Option<(String, String)> {
    if let Some(rest) = line.strip_prefix("SystemSaveData version ") {
        let rest = rest.trim();
        let open = rest.find('(')?;
        let close = rest.find(')')?;
        if close + 1 != rest.len() || open + 1 >= close {
            return None;
        }
        let major = parse_u64(rest.get(..open)?.trim())?;
        let minor = parse_u64(rest.get(open + 1..close)?)?;
        return Some((
            "SystemSaveData.version".to_string(),
            format!("{major}({minor})"),
        ));
    }
    if line.matches('=').count() != 1 {
        return None;
    }
    let (key, value) = line.split_once('=')?;
    let key = key.trim();
    let value = value.trim();
    if key.is_empty() || key.len() > 64 || value.is_empty() || value.len() > 64 {
        return None;
    }
    let mut key_chars = key.chars();
    let first = key_chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_')
        || !key_chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return None;
    }
    if !value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '+' | '-'))
    {
        return None;
    }
    Some((key.to_string(), value.to_string()))
}

fn record_key(record: &StartupRecord) -> String {
    format!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}",
        record.kind.tag(),
        record.op.as_deref().unwrap_or_default(),
        record.package.as_deref().unwrap_or_default(),
        record.entry.as_deref().unwrap_or_default(),
        record.logical.as_deref().unwrap_or_default(),
        record.name.as_deref().unwrap_or_default(),
        record.value.as_deref().unwrap_or_default(),
    )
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

fn compute_digest(
    records: &[StartupRecord],
    malformed: usize,
    dropped: usize,
    truncated_bytes: usize,
) -> String {
    let mut hash = FNV_OFFSET;
    fnv_update(&mut hash, DIGEST_TAG);
    for record in records {
        fnv_field(&mut hash, record.kind.tag());
        fnv_field(&mut hash, record.op.as_deref().unwrap_or_default());
        fnv_field(&mut hash, record.package.as_deref().unwrap_or_default());
        fnv_field(&mut hash, record.entry.as_deref().unwrap_or_default());
        fnv_field(&mut hash, record.logical.as_deref().unwrap_or_default());
        fnv_field(&mut hash, record.name.as_deref().unwrap_or_default());
        fnv_field(&mut hash, record.value.as_deref().unwrap_or_default());
        fnv_field(&mut hash, &record.count.to_string());
    }
    fnv_field(&mut hash, &malformed.to_string());
    fnv_field(&mut hash, &dropped.to_string());
    fnv_field(&mut hash, &truncated_bytes.to_string());
    format!("{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_prefix() -> String {
        let mut prefix = String::new();
        prefix.push('Z');
        prefix.push(':');
        prefix.push('\\');
        prefix.push('x');
        prefix.push('\\');
        prefix
    }

    fn synthetic_log() -> Vec<u8> {
        let prefix = fake_prefix();
        let text = format!(
            "System information line\r\n\
             Load {prefix}files/ALPHA.PAK (12 files)\r\n\
             LoadHeader BETA.PAK (1 ～ 5 files)\r\n\
             LoadHeader BETA.PAK (5 files) 1\r\n\
             patch GAMMA.PAK (2 files)\r\n\
             PreLoad2 BETA.PAK/info01～info05 260KB 5 files\r\n\
             7 8 PreLoad2 GLYPH.PAK/info01 120KB\r\n\
             \x20\x20\x20\x20cImage::Open UI/FRAME000\r\n\
             \x20\x20\x20\x20cImage::Open UI.PAK/frame000\r\n\
             \x20\x20\x20\x20cImage::Open UI/FRAME000\r\n\
             \x20\x20\x20\x20cImage::Open UI.PAK/frame000\r\n\
             \x20\x20\x20\x20cImage::Open UI.PAK/solo\r\n\
             \x20\x20\x20\x20cImage::Open 65001\r\n\
             task::Alpha\r\n\
             task::Alpha::Scoped\r\n\
             task::Alpha\r\n\
             task::Beta\r\n\
             SAMPLE_SIZE=1234\r\n\
             OTHER_COUNT=42\r\n\
             SystemSaveData version 7(3)\r\n"
        );
        text.into_bytes()
    }

    #[test]
    fn parses_and_aggregates_synthetic_log() {
        let log = parse(&synthetic_log());
        let summary = &log.summary;
        assert_eq!(summary.records, 17);
        assert_eq!(summary.packages, 4);
        assert_eq!(summary.preloads, 2);
        assert_eq!(summary.images, 4);
        assert_eq!(summary.tasks, 4);
        assert_eq!(summary.constants, 3);
        assert_eq!(summary.malformed, 0);
        assert_eq!(summary.dropped_records, 0);
        assert_eq!(summary.truncated_bytes, 0);
        assert_eq!(summary.distinct, log.records.len());
        assert_eq!(summary.digest.len(), 16);
        assert!(summary.digest.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(
            summary.records,
            summary.packages
                + summary.preloads
                + summary.images
                + summary.tasks
                + summary.constants
        );

        // First-occurrence order with duplicates aggregated.
        assert_eq!(log.records.len(), 14);
        assert_eq!(log.records[0].kind, StartupRecordKind::Package);
        assert_eq!(log.records[0].package.as_deref(), Some("ALPHA.PAK"));
        assert_eq!(log.records[0].value.as_deref(), Some("files=12"));
        assert_eq!(log.records[1].package.as_deref(), Some("BETA.PAK"));
        assert_eq!(log.records[1].count, 2);
        assert_eq!(log.records[1].value.as_deref(), Some("files=5 start=1"));
        assert_eq!(log.records[2].op.as_deref(), Some("patch"));
        assert_eq!(log.records[2].package.as_deref(), Some("GAMMA.PAK"));

        let preload = log
            .records
            .iter()
            .find(|record| record.kind == StartupRecordKind::Preload)
            .expect("preload record");
        assert_eq!(preload.package.as_deref(), Some("BETA.PAK"));
        assert_eq!(preload.entry.as_deref(), Some("info01～info05"));
        assert_eq!(preload.value.as_deref(), Some("size_kb=260 files=5"));

        let paired = log
            .records
            .iter()
            .find(|record| record.logical.as_deref() == Some("UI/FRAME000"))
            .expect("paired image record");
        assert_eq!(paired.package.as_deref(), Some("UI.PAK"));
        assert_eq!(paired.entry.as_deref(), Some("frame000"));
        assert_eq!(paired.count, 2);

        let solo = log
            .records
            .iter()
            .find(|record| record.entry.as_deref() == Some("solo"))
            .expect("resolved-only image");
        assert_eq!(solo.logical, None);
        assert_eq!(solo.package.as_deref(), Some("UI.PAK"));

        let numeric = log
            .records
            .iter()
            .find(|record| record.logical.as_deref() == Some("65001"))
            .expect("logical-only image");
        assert_eq!(numeric.package, None);

        let task = log
            .records
            .iter()
            .find(|record| record.name.as_deref() == Some("task::Alpha"))
            .expect("task record");
        assert_eq!(task.count, 2);
        assert!(log
            .records
            .iter()
            .any(|record| record.name.as_deref() == Some("task::Alpha::Scoped")));

        let constant = log
            .records
            .iter()
            .find(|record| record.name.as_deref() == Some("SAMPLE_SIZE"))
            .expect("constant record");
        assert_eq!(constant.value.as_deref(), Some("1234"));
        let version = log
            .records
            .iter()
            .find(|record| record.name.as_deref() == Some("SystemSaveData.version"))
            .expect("version constant");
        assert_eq!(version.value.as_deref(), Some("7(3)"));

        // Host path prefixes never survive into normalized records.
        for record in &log.records {
            for value in [
                record.op.as_deref(),
                record.package.as_deref(),
                record.entry.as_deref(),
                record.logical.as_deref(),
                record.name.as_deref(),
                record.value.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                assert!(!value.contains(&fake_prefix()));
                assert!(!value.contains('\\'));
            }
        }

        let json = log.to_json().expect("json");
        assert_eq!(json, log.to_json().expect("json again"));
        assert!(!json.contains(&fake_prefix()));
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        assert_eq!(value["packages"], 4);
        assert_eq!(value["entries"].as_array().map(Vec::len), Some(14));
    }

    #[test]
    fn counts_malformed_truncated_non_utf8_and_overlong_lines() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"task::Good\r\n");
        bytes.extend_from_slice(b"\xff\xfe\r\n");
        bytes.extend_from_slice(b"cImage::Open \r\n");
        bytes.extend_from_slice(b"task::\r\n");
        bytes.extend_from_slice(b"LoadHeader BADNAME\r\n");
        bytes.extend_from_slice(b"PreLoad2 NOPE.PAK/x 12MB\r\n");
        bytes.push(b'\n');
        bytes.extend_from_slice(b"task::");
        bytes.extend(std::iter::repeat_n(b'A', MAX_STARTUP_LINE_BYTES + 8));
        bytes.push(b'\n');
        bytes.extend_from_slice(b"task::Partial");
        let log = parse(&bytes);
        assert_eq!(log.summary.tasks, 1);
        assert_eq!(log.summary.malformed, 7);
        assert_eq!(log.summary.records, 1);
        assert_eq!(log.summary.distinct, 1);
        assert_eq!(log.records[0].name.as_deref(), Some("task::Good"));
    }

    #[test]
    fn handles_out_of_order_and_duplicate_records() {
        let text = "    cImage::Open UI.PAK/early\n\
                    task::Repeat\n\
                    task::Repeat\n\
                    cImage::Open UI/LATE\n\
                    cImage::Open UI/LATE\n\
                    cImage::Open UI.PAK/late\n\
                    task::Tail\n\
                    cImage::Open UI/EOF\n";
        let log = parse(text.as_bytes());
        assert_eq!(log.summary.malformed, 0);
        assert_eq!(log.summary.images, 4);
        let names: Vec<Option<&str>> = log
            .records
            .iter()
            .map(|record| {
                record
                    .name
                    .as_deref()
                    .or(record.entry.as_deref())
                    .or(record.logical.as_deref())
            })
            .collect();
        assert_eq!(names[0], Some("early"));
        assert_eq!(names[1], Some("task::Repeat"));
        assert_eq!(names[2], Some("UI/LATE"));
        assert_eq!(names[3], Some("late"));
        assert_eq!(names[4], Some("task::Tail"));
        assert_eq!(names[5], Some("UI/EOF"));
        let repeated = log
            .records
            .iter()
            .find(|record| record.name.as_deref() == Some("task::Repeat"))
            .expect("repeat task");
        assert_eq!(repeated.count, 2);
        let late = log
            .records
            .iter()
            .find(|record| record.entry.as_deref() == Some("late"))
            .expect("late pair");
        assert_eq!(late.logical.as_deref(), Some("UI/LATE"));
        assert_eq!(late.package.as_deref(), Some("UI.PAK"));
        assert_eq!(late.count, 1);
        let standalone = log
            .records
            .iter()
            .find(|record| record.logical.as_deref() == Some("UI/LATE") && record.entry.is_none())
            .expect("standalone logical");
        assert_eq!(standalone.count, 1);
        assert!(log
            .records
            .iter()
            .any(|record| record.logical.as_deref() == Some("UI/EOF")));
    }

    #[test]
    fn decodes_bom_marked_utf8_and_utf16_logs() {
        let utf8_bom = {
            let mut bytes = vec![0xEF, 0xBB, 0xBF];
            bytes.extend_from_slice(b"task::One\r\nSAMPLE_SIZE=7\r\n");
            bytes
        };
        let parsed = parse(&utf8_bom);
        assert_eq!(parsed.summary.tasks, 1);
        assert_eq!(parsed.summary.constants, 1);
        assert_eq!(parsed.summary.malformed, 0);

        for little_endian in [true, false] {
            let mut bytes = if little_endian {
                vec![0xFF, 0xFE]
            } else {
                vec![0xFE, 0xFF]
            };
            for unit in "task::Two\r\nLoadHeader WIDE.PAK (3 files)\r\n"
                .encode_utf16()
            {
                let pair = if little_endian {
                    unit.to_le_bytes()
                } else {
                    unit.to_be_bytes()
                };
                bytes.extend_from_slice(&pair);
            }
            let parsed = parse(&bytes);
            assert_eq!(parsed.summary.tasks, 1);
            assert_eq!(parsed.summary.packages, 1);
            assert_eq!(parsed.summary.malformed, 0);
            assert_eq!(
                parsed.records[1].package.as_deref(),
                Some("WIDE.PAK")
            );
        }

        // Unpaired UTF-16 surrogates and odd trailing bytes are malformed lines.
        let mut broken = vec![0xFF, 0xFE];
        broken.extend_from_slice(&0xD800u16.to_le_bytes());
        broken.extend_from_slice(&0x000Au16.to_le_bytes());
        broken.push(0x41);
        let parsed = parse(&broken);
        assert_eq!(parsed.summary.records, 0);
        assert_eq!(parsed.summary.malformed, 2);
    }

    #[test]
    fn rejects_binary_and_empty_inputs_without_panicking() {
        let empty = parse(&[]);
        assert_eq!(empty.summary.records, 0);
        assert_eq!(empty.summary.malformed, 0);
        assert_eq!(empty.summary.digest.len(), 16);
        let binary = [0u8, 1, 2, 3, 0xff, 0xfe, b'\n', 0, 0x80, b'\n'];
        let log = parse(&binary);
        assert_eq!(log.summary.records, 0);
        assert_eq!(log.summary.malformed, 2);
        assert_eq!(log.summary.digest.len(), 16);
    }

    #[test]
    fn startup_log_parser_is_bounded_and_deterministic() {
        assert_eq!(MAX_STARTUP_LOG_BYTES, 64 * 1024 * 1024);
        assert_eq!(MAX_STARTUP_LOG_RECORDS, 200_000);

        let input = synthetic_log();
        let first = parse(&input);
        let second = parse(&input);
        assert_eq!(first.summary, second.summary);
        assert_eq!(first.records, second.records);
        assert_eq!(first.summary_line(), second.summary_line());
        assert!(first
            .summary_line()
            .starts_with("oracle_log_summary records="));

        // Byte cap truncates the slice and counts the omitted bytes.
        let limit = 48usize;
        let truncated = parse_bounded(&input, limit, MAX_STARTUP_LOG_RECORDS, 64);
        assert_eq!(truncated.summary.truncated_bytes, input.len() - limit);
        assert_eq!(
            truncated.summary,
            parse_bounded(&input, limit, MAX_STARTUP_LOG_RECORDS, 64).summary
        );

        // Record cap keeps the bound and counts every dropped occurrence.
        let many = "task::A\ntask::B\ntask::C\ntask::D\ntask::E\n".repeat(2);
        let capped = parse_bounded(
            many.as_bytes(),
            MAX_STARTUP_LOG_BYTES,
            3,
            MAX_STARTUP_LINE_BYTES,
        );
        assert_eq!(capped.summary.records, 3);
        assert_eq!(capped.summary.dropped_records, 7);
        assert_eq!(
            capped.summary,
            parse_bounded(
                many.as_bytes(),
                MAX_STARTUP_LOG_BYTES,
                3,
                MAX_STARTUP_LINE_BYTES,
            )
            .summary
        );

        // Overlong lines are discarded without being scanned as records.
        let long_line = format!("task::{}", "B".repeat(MAX_STARTUP_LINE_BYTES));
        let overlong = format!("{long_line}\ntask::OK\n");
        let bounded = parse_bounded(
            overlong.as_bytes(),
            MAX_STARTUP_LOG_BYTES,
            MAX_STARTUP_LOG_RECORDS,
            MAX_STARTUP_LINE_BYTES,
        );
        assert_eq!(bounded.summary.tasks, 1);
        assert_eq!(bounded.summary.malformed, 1);
    }
}
