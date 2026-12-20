//! Deterministic body diff for external native save containers.
//!
//! Both inputs are read-only external native containers. The probe reuses
//! `save::native` container version detection and LZW decoding to obtain the
//! uncompressed bodies, then reports aligned differing ranges, counts and a
//! digest. No body bytes or host paths are written into the repository and
//! unknown body semantics are never interpreted.

use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;

use crate::error::LucaError;
use crate::save::native::{self, MAX_NATIVE_FILE_BYTES, NativeVariant};

/// Equal bytes between two differing regions are absorbed when the gap is at
/// most this many bytes.
pub const SAVE_DIFF_MERGE_GAP: usize = 16;
/// Ranges shown inline in `range_list`.
pub const SAVE_DIFF_LIST_LIMIT: usize = 16;
/// Maximum merged ranges retained for the JSON output.
pub const SAVE_DIFF_RANGE_LIMIT: usize = 4096;

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const DIGEST_TAG: &[u8] = b"luca-save-diff-v1\n";
const RANGE_TAG: &[u8] = b"luca-save-range-v1\n";

/// One merged differing region in the decoded bodies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveDiffRange {
    pub offset: usize,
    pub length: usize,
    pub hash: String,
}

impl SaveDiffRange {
    pub fn short(&self) -> String {
        format!("{}:{}:{}", self.offset, self.length, self.hash)
    }
}

/// Deterministic comparison result for one pair of native containers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveDiffReport {
    pub variant: NativeVariant,
    pub left_bytes: usize,
    pub right_bytes: usize,
    pub same_len: bool,
    pub differing_bytes: usize,
    pub range_count: usize,
    pub ranges: Vec<SaveDiffRange>,
    pub ranges_truncated: bool,
    pub digest: String,
}

#[derive(Serialize)]
struct JsonRange<'a> {
    offset: usize,
    length: usize,
    hash: &'a str,
}

#[derive(Serialize)]
struct SaveDiffJson<'a> {
    variant: &'a str,
    left_bytes: usize,
    right_bytes: usize,
    same_len: bool,
    differing_bytes: usize,
    ranges: usize,
    ranges_truncated: bool,
    entries: Vec<JsonRange<'a>>,
    range_list: &'a str,
    digest: &'a str,
}

impl SaveDiffReport {
    pub fn range_list(&self) -> String {
        if self.ranges.is_empty() {
            return "none".to_string();
        }
        self.ranges
            .iter()
            .take(SAVE_DIFF_LIST_LIMIT)
            .map(SaveDiffRange::short)
            .collect::<Vec<_>>()
            .join(",")
    }

    pub fn summary_line(&self) -> String {
        format!(
            "save_diff_summary left_bytes={} right_bytes={} same_len={} differing_bytes={} ranges={} range_list={} digest={}",
            self.left_bytes,
            self.right_bytes,
            self.same_len,
            self.differing_bytes,
            self.range_count,
            self.range_list(),
            self.digest
        )
    }

    pub fn to_json_string(&self) -> String {
        let range_list = self.range_list();
        let json = SaveDiffJson {
            variant: self.variant.label(),
            left_bytes: self.left_bytes,
            right_bytes: self.right_bytes,
            same_len: self.same_len,
            differing_bytes: self.differing_bytes,
            ranges: self.range_count,
            ranges_truncated: self.ranges_truncated,
            entries: self
                .ranges
                .iter()
                .map(|range| JsonRange {
                    offset: range.offset,
                    length: range.length,
                    hash: &range.hash,
                })
                .collect(),
            range_list: &range_list,
            digest: &self.digest,
        };
        serde_json::to_string(&json).unwrap_or_else(|_| "{}".to_string())
    }
}

/// Decode one native container into its variant and uncompressed body.
pub fn decode_native_body(bytes: &[u8]) -> Result<(NativeVariant, Vec<u8>), LucaError> {
    let report = native::parse_savedata(bytes)
        .map_err(|issue| LucaError::Invalid(format!("native save rejected: {issue}")))?;
    Ok((report.variant, report.raw))
}

/// Read one external native container without modifying it.
pub fn load_save_file(path: &Path) -> Result<Vec<u8>, LucaError> {
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() {
        return Err(LucaError::Invalid(
            "save input is not a regular file".to_string(),
        ));
    }
    if metadata.len() > MAX_NATIVE_FILE_BYTES as u64 {
        return Err(LucaError::Invalid(format!(
            "save file exceeds {MAX_NATIVE_FILE_BYTES} bytes"
        )));
    }
    let file = fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_NATIVE_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_NATIVE_FILE_BYTES {
        return Err(LucaError::Invalid(format!(
            "save file exceeds {MAX_NATIVE_FILE_BYTES} bytes"
        )));
    }
    Ok(bytes)
}

/// Compare two decoded bodies of the same container variant.
pub fn diff_decoded_bodies(
    left: &[u8],
    right: &[u8],
    variant: NativeVariant,
) -> SaveDiffReport {
    let same_len = left.len() == right.len();
    let common = left.len().min(right.len());
    let mut differing_bytes = 0usize;
    let mut range_count = 0usize;
    let mut ranges: Vec<SaveDiffRange> = Vec::new();
    let mut current: Option<(usize, usize)> = None;

    let mut finish = |start: usize, end: usize| {
        range_count += 1;
        if ranges.len() < SAVE_DIFF_RANGE_LIMIT {
            ranges.push(SaveDiffRange {
                offset: start,
                length: end - start,
                hash: range_hash(left, right, start, end),
            });
        }
    };

    for index in 0..common {
        if left[index] == right[index] {
            continue;
        }
        differing_bytes += 1;
        match current {
            Some((start, end)) if index - end <= SAVE_DIFF_MERGE_GAP => {
                current = Some((start, index + 1));
            }
            Some((start, end)) => {
                finish(start, end);
                current = Some((index, index + 1));
            }
            None => current = Some((index, index + 1)),
        }
    }
    if left.len() != right.len() {
        let tail_start = common;
        let tail_end = left.len().max(right.len());
        differing_bytes += tail_end - tail_start;
        match current {
            Some((start, end)) if tail_start.saturating_sub(end) <= SAVE_DIFF_MERGE_GAP => {
                current = Some((start, tail_end));
            }
            Some((start, end)) => {
                finish(start, end);
                current = Some((tail_start, tail_end));
            }
            None => current = Some((tail_start, tail_end)),
        }
    }
    if let Some((start, end)) = current {
        finish(start, end);
    }

    let ranges_truncated = range_count > ranges.len();
    let digest = compute_digest(
        variant,
        left.len(),
        right.len(),
        same_len,
        differing_bytes,
        range_count,
        &ranges,
        ranges_truncated,
    );
    SaveDiffReport {
        variant,
        left_bytes: left.len(),
        right_bytes: right.len(),
        same_len,
        differing_bytes,
        range_count,
        ranges,
        ranges_truncated,
        digest,
    }
}

/// Decode and compare two native containers of the same variant.
pub fn diff_native_containers(left: &[u8], right: &[u8]) -> Result<SaveDiffReport, LucaError> {
    let (left_variant, left_body) = decode_native_body(left)?;
    let (right_variant, right_body) = decode_native_body(right)?;
    if left_variant != right_variant {
        return Err(LucaError::Invalid(format!(
            "container variants differ: {} vs {}",
            left_variant.label(),
            right_variant.label()
        )));
    }
    Ok(diff_decoded_bodies(&left_body, &right_body, left_variant))
}

/// Read and compare two external native container files.
pub fn diff_savedata_files(
    left: &Path,
    right: &Path,
) -> Result<SaveDiffReport, LucaError> {
    let left_bytes = load_save_file(left)?;
    let right_bytes = load_save_file(right)?;
    diff_native_containers(&left_bytes, &right_bytes)
}

fn range_hash(left: &[u8], right: &[u8], start: usize, end: usize) -> String {
    let mut hash = FNV_OFFSET;
    hash = fnv_update(hash, RANGE_TAG);
    for body in [left, right] {
        let slice_start = start.min(body.len());
        let slice_end = end.min(body.len()).max(slice_start);
        let slice = &body[slice_start..slice_end];
        hash = fnv_update(hash, &(slice.len() as u64).to_le_bytes());
        hash = fnv_update(hash, slice);
    }
    format!("{hash:016x}")
}

#[allow(clippy::too_many_arguments)]
fn compute_digest(
    variant: NativeVariant,
    left_bytes: usize,
    right_bytes: usize,
    same_len: bool,
    differing_bytes: usize,
    range_count: usize,
    ranges: &[SaveDiffRange],
    ranges_truncated: bool,
) -> String {
    let mut hash = FNV_OFFSET;
    hash = fnv_update(hash, DIGEST_TAG);
    fnv_field(&mut hash, variant.label());
    fnv_field(&mut hash, &left_bytes.to_string());
    fnv_field(&mut hash, &right_bytes.to_string());
    fnv_field(&mut hash, if same_len { "true" } else { "false" });
    fnv_field(&mut hash, &differing_bytes.to_string());
    fnv_field(&mut hash, &range_count.to_string());
    fnv_field(&mut hash, if ranges_truncated { "true" } else { "false" });
    for range in ranges {
        fnv_field(&mut hash, &range.offset.to_string());
        fnv_field(&mut hash, &range.length.to_string());
        fnv_field(&mut hash, &range.hash);
    }
    format!("{hash:016x}")
}

fn fnv_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn fnv_field(hash: &mut u64, value: &str) {
    *hash = fnv_update(*hash, &(value.len() as u64).to_le_bytes());
    *hash = fnv_update(*hash, value.as_bytes());
}

/// Root of the core repository built from the crate manifest directory.
fn repository_roots() -> (PathBuf, PathBuf) {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| manifest_dir.to_path_buf());
    let tasks_root = repo_root
        .parent()
        .map(|parent| parent.join("tasks"))
        .unwrap_or_else(|| repo_root.join("tasks"));
    (resolve_path(&repo_root), resolve_path(&tasks_root))
}

fn resolve_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    let mut existing = normalized.clone();
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name().map(|name| name.to_os_string()) else {
            break;
        };
        missing.push(name);
        if !existing.pop() {
            break;
        }
    }
    let mut resolved = fs::canonicalize(&existing).unwrap_or(existing);
    for part in missing.iter().rev() {
        resolved.push(part);
    }
    resolved
}

fn path_within(candidate: &Path, root: &Path) -> bool {
    let candidate = resolve_path(candidate);
    let root = resolve_path(root);
    if candidate.starts_with(&root) {
        return true;
    }
    #[cfg(windows)]
    {
        let candidate_text = candidate.to_string_lossy().replace('/', "\\");
        let root_text = root.to_string_lossy().replace('/', "\\");
        let candidate_lower = candidate_text.to_lowercase();
        let root_lower = root_text.to_lowercase();
        let prefix = if root_lower.ends_with('\\') {
            root_lower.clone()
        } else {
            format!("{root_lower}\\")
        };
        candidate_lower == root_lower || candidate_lower.starts_with(&prefix)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Reject output paths inside the core repository or its sibling tasks tree.
pub fn guard_ranges_json_path(path: &Path) -> Result<(), LucaError> {
    if path.as_os_str().is_empty() {
        return Err(LucaError::Invalid(
            "ranges JSON path is empty".to_string(),
        ));
    }
    let (repo_root, tasks_root) = repository_roots();
    if path_within(path, &repo_root) || path_within(path, &tasks_root) {
        return Err(LucaError::Invalid(
            "refusing to write ranges JSON inside the repository or tasks directory".to_string(),
        ));
    }
    Ok(())
}

/// Write the deterministic ranges JSON to an external path only.
pub fn write_ranges_json(path: &Path, report: &SaveDiffReport) -> Result<(), LucaError> {
    guard_ranges_json_path(path)?;
    if path.is_dir() {
        return Err(LucaError::Invalid(
            "ranges JSON path is a directory".to_string(),
        ));
    }
    let mut content = report.to_json_string();
    content.push('\n');
    fs::write(path, content)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "luca-save-diff-{}-{}-{tag}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |value| value.as_nanos())
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn container(body: &[u8], compression: native::CompressionKind, variant: NativeVariant) -> Vec<u8> {
        native::encode_savedata_variant(body, compression, variant).expect("container encodes")
    }

    #[test]
    fn diff_ranges_are_merged_and_aligned() {
        let left = vec![0u8; 128];
        let mut right = vec![0u8; 128];
        right[10] = 0xaa;
        right[25] = 0xbb;
        right[26] = 0xcc;
        right[80] = 0xdd;
        right[97] = 0xee;
        let left_container = container(&left, native::CompressionKind::Lzw, NativeVariant::Md5);
        let right_container = container(&right, native::CompressionKind::Raw, NativeVariant::Md5);
        let report =
            diff_native_containers(&left_container, &right_container).expect("same variant");
        assert_eq!(report.variant, NativeVariant::Md5);
        assert_eq!(report.left_bytes, 128);
        assert_eq!(report.right_bytes, 128);
        assert!(report.same_len);
        assert_eq!(report.differing_bytes, 5);
        assert_eq!(report.range_count, 2);
        assert_eq!(report.ranges.len(), 2);
        assert_eq!(report.ranges[0].offset, 10);
        assert_eq!(report.ranges[0].length, 17);
        assert_eq!(report.ranges[1].offset, 80);
        assert_eq!(report.ranges[1].length, 18);
        assert_eq!(report.ranges[0].hash.len(), 16);
        assert_eq!(report.digest.len(), 16);
        let line = report.summary_line();
        assert!(line.starts_with(
            "save_diff_summary left_bytes=128 right_bytes=128 same_len=true differing_bytes=5 ranges=2 range_list="
        ));
        assert!(line.contains(&report.ranges[0].short()));
        assert!(line.ends_with(&format!("digest={}", report.digest)));
        assert_eq!(report.to_json_string(), report.to_json_string());

        let identical = diff_native_containers(&left_container, &left_container).expect("equal");
        assert_eq!(identical.differing_bytes, 0);
        assert_eq!(identical.range_count, 0);
        assert_eq!(identical.range_list(), "none");
    }

    #[test]
    fn different_lengths_report_tail_difference() {
        let left = vec![1u8; 32];
        let mut right = vec![1u8; 48];
        right[40] = 9;
        let report = diff_decoded_bodies(&left, &right, NativeVariant::Xxh64);
        assert!(!report.same_len);
        assert_eq!(report.left_bytes, 32);
        assert_eq!(report.right_bytes, 48);
        assert_eq!(report.differing_bytes, 16);
        assert_eq!(report.range_count, 1);
        assert_eq!(report.ranges[0].offset, 32);
        assert_eq!(report.ranges[0].length, 16);

        let shorter = diff_decoded_bodies(&right, &left, NativeVariant::Xxh64);
        assert!(!shorter.same_len);
        assert_eq!(shorter.differing_bytes, 16);
        assert_eq!(shorter.range_count, 1);
        assert_eq!(shorter.ranges[0].offset, 32);
        assert_eq!(shorter.ranges[0].length, 16);
        assert_ne!(shorter.digest, report.digest);

        let left_container = container(&left, native::CompressionKind::Lzw, NativeVariant::Xxh64);
        let right_container =
            container(&right, native::CompressionKind::Lzw, NativeVariant::Xxh64);
        let via_containers =
            diff_native_containers(&left_container, &right_container).expect("xxh64 pair");
        assert_eq!(via_containers.variant, NativeVariant::Xxh64);
        assert_eq!(via_containers.summary_line(), report.summary_line());
    }

    #[test]
    fn rejects_corrupt_and_mixed_variant_containers() {
        let left = container(b"abcdef", native::CompressionKind::Raw, NativeVariant::Md5);
        let right = container(b"abcdef", native::CompressionKind::Raw, NativeVariant::Xxh64);
        assert!(diff_native_containers(&left, &right).is_err());
        assert!(diff_native_containers(&left, &left[..left.len() - 1]).is_err());
        let mut corrupt = left.clone();
        corrupt[30] ^= 0xff;
        assert!(diff_native_containers(&left, &corrupt).is_err());
        assert!(diff_native_containers(&[], &left).is_err());
        assert!(diff_native_containers(b"not a save", &left).is_err());

        let lzw = container(b"probe body probe body", native::CompressionKind::Lzw, NativeVariant::Md5);
        let mut broken = lzw.clone();
        let last = broken.len() - 1;
        broken[last] ^= 0x01;
        assert!(diff_native_containers(&lzw, &broken).is_err());
        assert!(diff_native_containers(&lzw, &lzw).is_ok());
    }

    #[test]
    fn ranges_json_path_guard_rejects_repository_paths() {
        let (repo_root, tasks_root) = repository_roots();
        let repo_target = repo_root.join("save-diff-guard-should-not-exist.json");
        let tasks_target = tasks_root.join("save-diff-guard-should-not-exist.json");
        assert!(guard_ranges_json_path(&repo_target).is_err());
        assert!(guard_ranges_json_path(&tasks_target).is_err());
        assert!(guard_ranges_json_path(Path::new("")).is_err());
        assert!(!repo_target.exists());
        assert!(!tasks_target.exists());

        let dir = TempDir::new("guard");
        let external = dir.0.join("ranges.json");
        assert!(guard_ranges_json_path(&external).is_ok());
        let report = diff_decoded_bodies(b"x", b"y", NativeVariant::Md5);
        assert!(write_ranges_json(&external, &report).is_ok());
        assert!(external.exists());
        assert!(write_ranges_json(&repo_target, &report).is_err());
        assert!(!repo_target.exists());
    }

    #[test]
    fn save_diff_never_writes_samples_and_is_deterministic() {
        let dir = TempDir::new("anti-fault");
        let left_path = dir.0.join("left.dat");
        let right_path = dir.0.join("right.dat");
        let left_bytes = container(
            &[7u8; 64],
            native::CompressionKind::Lzw,
            NativeVariant::Xxh64,
        );
        let right_body = {
            let mut body = vec![7u8; 64];
            body[3] = 9;
            body[12] = 1;
            body
        };
        let right_bytes = container(
            &right_body,
            native::CompressionKind::Lzw,
            NativeVariant::Xxh64,
        );
        fs::write(&left_path, &left_bytes).expect("left written");
        fs::write(&right_path, &right_bytes).expect("right written");
        let mut names_before: Vec<_> = fs::read_dir(&dir.0)
            .expect("list")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        names_before.sort();

        let first = diff_savedata_files(&left_path, &right_path).expect("first diff");
        let second = diff_savedata_files(&left_path, &right_path).expect("second diff");
        assert_eq!(first, second);
        assert_eq!(first.summary_line(), second.summary_line());
        assert_eq!(first.to_json_string(), second.to_json_string());
        assert_eq!(first.variant, NativeVariant::Xxh64);
        assert_eq!(first.differing_bytes, 2);
        assert_eq!(first.range_count, 1);
        assert_eq!(first.ranges[0].offset, 3);
        assert_eq!(first.ranges[0].length, 10);
        assert_eq!(fs::read(&left_path).expect("left reread"), left_bytes);
        assert_eq!(fs::read(&right_path).expect("right reread"), right_bytes);

        let json_path = dir.0.join("ranges.json");
        write_ranges_json(&json_path, &first).expect("json first");
        let first_json = fs::read(&json_path).expect("json read");
        write_ranges_json(&json_path, &second).expect("json second");
        let second_json = fs::read(&json_path).expect("json re-read");
        assert_eq!(first_json, second_json);
        let parsed: serde_json::Value =
            serde_json::from_slice(&first_json).expect("valid json");
        assert_eq!(parsed["variant"], "xxh64");
        assert_eq!(parsed["left_bytes"], 64);
        assert_eq!(parsed["differing_bytes"], 2);
        assert_eq!(parsed["ranges"], 1);
        let _ = fs::remove_file(&json_path);
        let mut names_after: Vec<_> = fs::read_dir(&dir.0)
            .expect("list")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        names_after.sort();
        assert_eq!(names_before, names_after);

        let corrupt_path = dir.0.join("corrupt.dat");
        fs::write(&corrupt_path, b"SAVEDATA\0broken").expect("corrupt written");
        assert!(diff_savedata_files(&left_path, &corrupt_path).is_err());
        assert!(diff_savedata_files(&left_path, &dir.0).is_err());
    }
}
