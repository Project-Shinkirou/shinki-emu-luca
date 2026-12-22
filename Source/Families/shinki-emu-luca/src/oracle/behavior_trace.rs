//! Unified JSONL behavior trace shared by original and core captures.
//!
//! The sink is inert unless `SHINKI_LUCA_TRACE_PATH` names a non-empty path:
//! construction neither touches the filesystem nor changes session behavior
//! when the variable is absent or empty. Emitted records carry only numeric
//! identifiers, lengths, digests and normalized event names; raw game text,
//! host paths and script content never enter the trace.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use serde::Serialize;
use serde_json::{Value, json};

/// Environment variable selecting the JSONL trace output path.
pub const TRACE_ENV: &str = "SHINKI_LUCA_TRACE_PATH";

#[derive(Clone)]
pub struct TraceSink {
    inner: Arc<Inner>,
}

struct Inner {
    state: Mutex<SinkState>,
    start: Instant,
}

struct SinkState {
    file: File,
    seq: u64,
}

#[derive(Serialize)]
struct TraceLine<'a> {
    seq: u64,
    ms: u64,
    kind: &'a str,
    hook: Option<&'a str>,
    call_id: Option<u64>,
    checkpoint: Option<&'a str>,
    fields: Value,
    data_ref: Option<&'a str>,
}

impl TraceSink {
    /// Open the sink named by `SHINKI_LUCA_TRACE_PATH`.
    ///
    /// Absent or empty values return `None` without touching the filesystem.
    pub fn from_env() -> Option<Self> {
        Self::from_env_value(std::env::var_os(TRACE_ENV))
    }

    /// Testable variant of [`TraceSink::from_env`] taking the raw value.
    pub fn from_env_value(value: Option<OsString>) -> Option<Self> {
        match value {
            Some(path) if !path.is_empty() => Self::open(Path::new(&path)),
            _ => None,
        }
    }

    /// Create or truncate `path`, creating parent directories as needed.
    ///
    /// Returns `None` when the file cannot be opened so tracing never breaks
    /// a session.
    pub fn open(path: impl AsRef<Path>) -> Option<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).ok()?;
        }
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)
            .ok()?;
        Some(Self {
            inner: Arc::new(Inner {
                state: Mutex::new(SinkState { file, seq: 0 }),
                start: Instant::now(),
            }),
        })
    }

    /// Append one normalized event line and flush it to the file.
    ///
    /// `fields` should already contain only numeric identifiers, lengths,
    /// digests or normalized names. A non-object value is wrapped under
    /// `value` so every emitted line keeps the documented object shape.
    pub fn emit(
        &self,
        kind: &str,
        hook: Option<&str>,
        checkpoint: Option<&str>,
        fields: Value,
    ) {
        let fields = if fields.is_object() {
            fields
        } else {
            json!({ "value": fields })
        };
        let mut state = self.lock();
        let line = TraceLine {
            seq: state.seq,
            ms: self.inner.start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            kind,
            hook,
            call_id: None,
            checkpoint,
            fields,
            data_ref: None,
        };
        let Ok(mut encoded) = serde_json::to_string(&line) else {
            return;
        };
        encoded.push('\n');
        if state.file.write_all(encoded.as_bytes()).is_err() {
            return;
        }
        let _ = state.file.flush();
        state.seq = state.seq.wrapping_add(1);
    }

    fn lock(&self) -> MutexGuard<'_, SinkState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn temp_root(tag: &str) -> PathBuf {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "luca-behavior-trace-{}-{}-{tag}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        path
    }

    #[test]
    fn trace_sink_is_disabled_without_a_nonempty_path() {
        assert!(TraceSink::from_env_value(None).is_none());
        assert!(TraceSink::from_env_value(Some(OsString::new())).is_none());
    }

    #[test]
    fn trace_sink_writes_valid_jsonl_with_sequence_and_fields() {
        let root = temp_root("jsonl");
        let path = root.join("nested").join("trace.jsonl");
        fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        fs::write(&path, "stale-bytes\n").expect("stale file");
        let sink = TraceSink::open(&path).expect("sink opens");
        sink.emit(
            "session_start",
            None,
            None,
            json!({"session_epoch": 9, "count": 1}),
        );
        let clone = sink.clone();
        clone.emit(
            "ui_input",
            Some("input"),
            Some("title"),
            json!({"kind": 3, "pressed": true, "x": 1.5}),
        );
        drop(sink);
        drop(clone);

        let text = fs::read_to_string(&path).expect("trace reads");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let first: Value = serde_json::from_str(lines[0]).expect("first json");
        let second: Value = serde_json::from_str(lines[1]).expect("second json");
        assert_eq!(first["seq"], 0);
        assert_eq!(second["seq"], 1);
        assert!(first["ms"].as_u64().is_some());
        assert!(second["ms"].as_u64().is_some());
        assert_eq!(first["kind"], "session_start");
        assert!(first["hook"].is_null());
        assert!(first["call_id"].is_null());
        assert!(first["checkpoint"].is_null());
        assert!(first["data_ref"].is_null());
        assert_eq!(first["fields"]["session_epoch"], 9);
        assert_eq!(second["kind"], "ui_input");
        assert_eq!(second["hook"], "input");
        assert_eq!(second["checkpoint"], "title");
        assert_eq!(second["fields"]["pressed"], true);
        assert_eq!(second["fields"]["x"], 1.5);
        assert_eq!(second["call_id"], Value::Null);
        assert_eq!(second["data_ref"], Value::Null);

        let _ = fs::remove_dir_all(&root);
    }
}
