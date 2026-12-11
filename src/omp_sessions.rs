//! Session-level token numbers, read from omp's own transcript.
//!
//! The ACP turn result only carries one turn's usage and dies with the process, so totals kept in
//! memory reset on every gateway restart. omp writes every assistant message with its provider usage
//! to `~/.omp/agent/sessions/<cwd-slug>/<timestamp>_<session-id>.jsonl`; summing that file gives
//! totals that survive restarts and /resume. The file is append-only and grows to megabytes, so it is
//! read incrementally from the last offset.

use crate::paths;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

/// A message whose context is below this share of the last good one, with no compaction in between,
/// is a report omp could not anchor (a resumed turn after a restart reads ~400 tokens against a
/// 700k context). Real compactions keep far more than 5%, and they leave an entry.
pub const COLLAPSE_RATIO: f64 = 0.05;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Compaction {
    /// ISO timestamp, UTC
    pub at: String,
    pub before: i64,
    pub after: i64,
}

#[derive(Clone, Debug, Default)]
pub struct SessionUsage {
    pub calls: i64,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    /// tokens the last trustworthy call carried
    pub context: i64,
    /// every compaction omp logged, oldest first
    pub compactions: Vec<Compaction>,
    /// tool call id -> the tool's own name; ACP only sends a coarse kind ("other", "think")
    pub tools: BTreeMap<String, String>,
    path: Option<PathBuf>,
    offset: u64,
    compacted: bool,
}

impl SessionUsage {
    fn add(&mut self, entry: &Value) {
        let kind = entry
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if kind == "compaction" {
            self.compacted = true;
            self.compactions.push(Compaction {
                at: entry.get("timestamp").map(text_of).unwrap_or_default(),
                before: entry.get("tokensBefore").map(int_of).unwrap_or(0),
                after: entry.get("tokensAfter").map(int_of).unwrap_or(0),
            });
            return;
        }
        let message = if kind == "message" {
            entry.get("message")
        } else {
            None
        };
        let Some(message) = message.filter(|message| message.is_object()) else {
            return;
        };
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            return;
        }
        if let Some(Value::Array(parts)) = message.get("content") {
            for part in parts {
                let Some(part) = part.as_object() else {
                    continue;
                };
                if part.get("type").and_then(Value::as_str) != Some("toolCall") {
                    continue;
                }
                let id = part.get("id").map(text_of).unwrap_or_default();
                if id.is_empty() {
                    continue;
                }
                self.tools
                    .insert(id, part.get("name").map(text_of).unwrap_or_default());
            }
        }
        let Some(usage) = message.get("usage").filter(|usage| usage.is_object()) else {
            return;
        };
        let counts = ["input", "output", "cacheRead", "cacheWrite"]
            .map(|key| usage.get(key).map(int_of).unwrap_or(0));
        let [input, output, cache_read, cache_write] = counts;
        self.calls += 1;
        self.input += input;
        self.output += output;
        self.cache_read += cache_read;
        self.cache_write += cache_write;
        let carried: i64 = counts.iter().sum();
        if carried <= 0 {
            return; // an aborted call reports zeros
        }
        if self.compacted || plausible_context(carried, self.context) {
            self.context = carried;
            self.compacted = false;
        }
    }
}

/// False for a report that collapsed to a sliver of the last good one.
pub fn plausible_context(used: i64, last_good: i64) -> bool {
    !(last_good > 0 && (used as f64) < COLLAPSE_RATIO * last_good as f64)
}

/// omp's transcript for one session, when it can be found.
pub fn transcript(session_id: &str) -> Option<PathBuf> {
    if session_id.is_empty() {
        return None;
    }
    let suffix = format!("_{session_id}.jsonl");
    let root = paths::omp_sessions_dir();
    let mut matches: Vec<PathBuf> = Vec::new();
    let folders = std::fs::read_dir(&root).ok()?;
    for folder in folders.flatten() {
        let Ok(entries) = std::fs::read_dir(folder.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().ends_with(&suffix) {
                matches.push(entry.path());
            }
        }
    }
    matches.sort();
    matches.pop()
}

/// One transcript in a working directory, for the session picker.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionListing {
    pub session_id: String,
    /// local time, `%Y-%m-%dT%H:%M`
    pub updated_at: String,
    pub size: u64,
}

/// omp's transcripts for one working directory, newest first.
///
/// RPC has no session list, and the folder name omp derives from a cwd is its own business, so the
/// cwd is read from each transcript's header (its second line) instead of guessed.
pub fn listing(cwd: &str, limit: usize) -> Vec<SessionListing> {
    let root = paths::omp_sessions_dir();
    let wanted = realpath(&paths::expand(cwd));
    let mut paths: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    let Ok(folders) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    for folder in folders.flatten() {
        let Ok(entries) = std::fs::read_dir(folder.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().map(|ext| ext != "jsonl").unwrap_or(true) {
                continue;
            }
            let Ok(modified) = entry.metadata().and_then(|meta| meta.modified()) else {
                continue;
            };
            paths.push((path, modified));
        }
    }
    // newest first, exactly as the picker shows them
    paths.sort_by_key(|entry| std::cmp::Reverse(entry.1));

    let mut found: Vec<SessionListing> = Vec::new();
    for (path, _) in paths {
        let Some(header) = session_header(&path) else {
            continue;
        };
        let header_cwd = header.get("cwd").map(text_of).unwrap_or_default();
        if realpath(&paths::expand(header_cwd)) != wanted {
            continue;
        }
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        found.push(SessionListing {
            session_id: header.get("id").map(text_of).unwrap_or_default(),
            updated_at: local_minute(metadata.modified().ok()),
            size: metadata.len(),
        });
        if found.len() >= limit {
            break;
        }
    }
    found
}

static CACHE: LazyLock<Mutex<HashMap<String, SessionUsage>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Forget every cached transcript offset (a fresh process, or a test).
pub fn clear_cache() {
    CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
}

/// Totals for one omp session, `None` when its transcript cannot be found.
///
/// A transcript that cannot be read is "no numbers" for the caller, which is what the Python
/// callers' `except OSError` produced.
pub fn usage(session_id: &str) -> Option<SessionUsage> {
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let cached_path = cache
        .get(session_id)
        .and_then(|state| state.path.clone())
        .filter(|path| path.exists());
    let path = cached_path.or_else(|| transcript(session_id))?;
    let size = std::fs::metadata(&path).ok()?.len();
    let rebuild = match cache.get(session_id) {
        None => true,
        Some(state) => state.path.as_deref() != Some(path.as_path()) || size < state.offset,
    };
    if rebuild {
        cache.insert(
            session_id.to_string(),
            SessionUsage {
                path: Some(path.clone()),
                ..SessionUsage::default()
            },
        );
    }
    let state = cache.get_mut(session_id)?;
    if size == state.offset {
        return Some(state.clone());
    }
    let mut handle = std::fs::File::open(&path).ok()?;
    handle.seek(SeekFrom::Start(state.offset)).ok()?;
    let mut chunk = Vec::new();
    handle.read_to_end(&mut chunk).ok()?;
    // a line still being written has no newline yet; leave it for the next read
    let end = chunk
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map(|index| index + 1)
        .unwrap_or(0);
    for line in chunk[..end].split(|byte| *byte == b'\n') {
        let Ok(entry) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if entry.is_object() {
            state.add(&entry);
        }
    }
    state.offset += end as u64;
    Some(state.clone())
}

fn session_header(path: &Path) -> Option<Value> {
    let mut handle = std::fs::File::open(path).ok()?;
    let mut head = String::new();
    // three lines are enough for a header; a broken byte stops the read, not the search
    let mut buffer = [0u8; 8192];
    for _ in 0..3 {
        let read = handle.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        head.push_str(&String::from_utf8_lossy(&buffer[..read]));
        if head.matches('\n').count() >= 3 {
            break;
        }
    }
    head.lines()
        .take(3)
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|entry| entry.get("type").and_then(Value::as_str) == Some("session"))
}

fn realpath(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// `time.strftime("%Y-%m-%dT%H:%M", time.localtime(mtime))`.
fn local_minute(modified: Option<std::time::SystemTime>) -> String {
    let Some(modified) = modified else {
        return String::new();
    };
    let stamp: chrono::DateTime<chrono::Local> = modified.into();
    stamp.format("%Y-%m-%dT%H:%M").to_string()
}

/// Python `str(value)` for the fields a transcript carries.
fn text_of(value: &Value) -> String {
    match value {
        // every caller is Python's `str(value or "")`: nothing reads as no text
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}

/// Python `int(value or 0)`, tolerating a float or a numeric string.
fn int_of(value: &Value) -> i64 {
    match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|float| float as i64))
            .unwrap_or(0),
        Value::String(text) => text.trim().parse().unwrap_or(0),
        Value::Bool(true) => 1,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;

    fn transcript_file(session_id: &str) -> PathBuf {
        let folder = paths::omp_sessions_dir().join("-");
        std::fs::create_dir_all(&folder).unwrap();
        folder.join(format!("2026-10-24T15-09-06-491Z_{session_id}.jsonl"))
    }

    fn append(path: &Path, entries: &[Value]) {
        use std::io::Write;
        let mut handle = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        for entry in entries {
            let text = serde_json::to_string(entry).unwrap();
            writeln!(handle, "{text}").unwrap();
        }
    }

    fn call(input: i64, output: i64, read: i64, write: i64) -> Value {
        serde_json::json!({"type": "message", "message": {"role": "assistant", "usage": {
            "input": input, "output": output, "cacheRead": read, "cacheWrite": write}}})
    }

    #[test]
    fn session_totals_come_from_the_transcript_and_survive_a_restart() {
        let _sb = Sandbox::new();
        clear_cache();
        let path = transcript_file("abc");
        append(&path, &[call(100, 50, 700_000, 0), call(395, 216, 0, 0)]);

        let first = usage("abc").unwrap();
        assert_eq!(
            (first.calls, first.input, first.output, first.cache_read),
            (2, 495, 266, 700_000)
        );
        // the 611-token call is an unanchored report, not the context
        assert_eq!(first.context, 700_150);

        append(&path, &[call(1_744, 245, 724_501, 0)]);
        assert_eq!(usage("abc").unwrap().calls, 3);

        // a new process has an empty cache and still reads the whole history
        clear_cache();
        let again = usage("abc").unwrap();
        assert_eq!(
            (again.calls, again.input, again.context),
            (3, 2_239, 726_490)
        );
        assert!(path.exists());
    }

    #[test]
    fn a_compaction_entry_lets_the_context_fall() {
        let _sb = Sandbox::new();
        clear_cache();
        let path = transcript_file("c");
        append(
            &path,
            &[
                call(10, 10, 700_000, 0),
                serde_json::json!({"type": "compaction"}),
                call(30_000, 100, 0, 0),
            ],
        );
        assert_eq!(usage("c").unwrap().context, 30_100);
        assert_eq!(usage("c").unwrap().compactions.len(), 1);
    }

    #[test]
    fn a_collapsed_report_after_a_restart_keeps_the_context() {
        let _sb = Sandbox::new();
        clear_cache();
        let path = transcript_file("s");
        append(&path, &[call(103, 544, 718_041, 0)]);

        let first = usage("s").unwrap();
        assert_eq!(first.context, 718_688);
        // a later 395-token report is below 5% of the last good one and is ignored
        append(&path, &[call(395, 0, 0, 0)]);
        let second = usage("s").unwrap();
        assert_eq!(second.context, 718_688);
        assert_eq!(second.calls, 2);
    }

    #[test]
    fn the_transcript_names_each_tool_call_by_its_id() {
        let _sb = Sandbox::new();
        clear_cache();
        let path = transcript_file("xyz");
        append(
            &path,
            &[
                serde_json::json!({"type": "message", "message": {"role": "assistant",
                "content": [
                    {"type": "text", "text": "cek"},
                    {"type": "toolCall", "id": "toolu_1|fc_toolu_1", "name": "wait",
                     "arguments": {}}]}}),
            ],
        );
        assert_eq!(usage("xyz").unwrap().tools["toolu_1|fc_toolu_1"], "wait");

        append(
            &path,
            &[
                serde_json::json!({"type": "message", "message": {"role": "assistant",
                "content": [
                    {"type": "toolCall", "id": "toolu_2", "name": "mcp__kaneo_get_task",
                     "arguments": {}}]}}),
            ],
        );
        assert_eq!(
            usage("xyz").unwrap().tools["toolu_2"],
            "mcp__kaneo_get_task"
        );
    }

    #[test]
    fn an_unknown_session_has_no_totals() {
        let _sb = Sandbox::new();
        clear_cache();
        assert!(usage("missing").is_none());
        assert!(transcript("").is_none());
    }

    #[test]
    fn a_partial_last_line_waits_for_its_newline() {
        let _sb = Sandbox::new();
        clear_cache();
        let path = transcript_file("p");
        let entry = serde_json::to_string(&call(10, 5, 0, 0)).unwrap();
        std::fs::write(&path, format!("{entry}\n{}", &entry[..10])).unwrap();
        assert_eq!(usage("p").unwrap().calls, 1);

        std::fs::write(&path, format!("{entry}\n{entry}\n")).unwrap();
        assert_eq!(usage("p").unwrap().calls, 2);
    }

    #[test]
    fn a_compaction_report_is_kept_with_its_numbers() {
        let _sb = Sandbox::new();
        clear_cache();
        let path = transcript_file("k");
        append(
            &path,
            &[
                call(100, 500, 734_000, 0),
                serde_json::json!({"type": "compaction", "timestamp": "2026-10-25T03:41:30.184Z",
                    "tokensBefore": 735_061, "tokensAfter": 68_185}),
            ],
        );
        let usage = usage("k").unwrap();
        assert_eq!(usage.context, 734_600);
        assert_eq!(usage.compactions[0].before, 735_061);
        assert_eq!(usage.compactions[0].after, 68_185);
        assert_eq!(usage.compactions[0].at, "2026-10-25T03:41:30.184Z");
    }

    #[test]
    fn the_listing_reads_the_header_for_the_cwd() {
        let _sb = Sandbox::new();
        let cwd = paths::home().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let folder = paths::omp_sessions_dir().join("-");
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("2026-10-24T15-09-06-491Z_list.jsonl");
        let header = serde_json::json!({"type": "session", "id": "list", "cwd": cwd});
        std::fs::write(
            &path,
            format!("{}\n{}\n", serde_json::json!({"type": "meta"}), header),
        )
        .unwrap();

        let found = listing(&cwd.to_string_lossy(), 50);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].session_id, "list");
        assert_eq!(found[0].size, std::fs::metadata(&path).unwrap().len());
        assert!(found[0].updated_at.len() == "2026-10-24T15:09".len());

        assert!(listing("/nowhere", 50).is_empty());
    }

    #[test]
    fn a_plausible_context_check_ignores_only_a_collapse() {
        assert!(plausible_context(700_000, 0));
        assert!(plausible_context(40_000, 700_000));
        assert!(!plausible_context(30_000, 700_000));
        assert!(!plausible_context(395, 1_048_576));
    }
}
