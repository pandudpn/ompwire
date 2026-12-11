//! Read and change omp's own config.yml — the compaction settings only.
//!
//! omp reads ~/.omp/agent/config.yml itself, with comments and a deliberate key order. Rewriting
//! the whole file with a YAML dumper would throw both away, so a change is a targeted text edit of
//! the `compaction:` block: every other byte stays as it was. Writes are atomic and the first one
//! leaves a backup next to the file.

use crate::paths;
use regex::Regex;
use serde_json::{Map, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub const MIN_PERCENT: i64 = 10;
pub const MAX_PERCENT: i64 = 95;

const KEY_ORDER: [&str; 2] = ["enabled", "thresholdPercent"];

static HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^compaction:\s*(#.*)?$").expect("compaction header regex"));
static BLOCK_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\s*)([A-Za-z_][\w-]*)(\s*:.*)$").expect("compaction key regex")
});

/// omp's own config file.
pub fn path() -> PathBuf {
    paths::omp_config_file()
}

/// omp's compaction block, `{}` when the file or the block is missing.
pub fn read_compaction() -> Map<String, Value> {
    let Ok(text) = std::fs::read_to_string(path()) else {
        return Map::new();
    };
    let Ok(data) = serde_yaml_ng::from_str::<serde_yaml_ng::Value>(&text) else {
        return Map::new();
    };
    let Some(block) = data.get("compaction") else {
        return Map::new();
    };
    match serde_json::to_value(block) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

/// The keys a caller may change: `thresholdPercent` (10..95), `enabled` (bool).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CompactionChanges {
    pub threshold_percent: Option<i64>,
    pub enabled: Option<bool>,
}

impl CompactionChanges {
    pub fn threshold(percent: i64) -> CompactionChanges {
        CompactionChanges {
            threshold_percent: Some(percent),
            enabled: None,
        }
    }

    pub fn enabled(enabled: bool) -> CompactionChanges {
        CompactionChanges {
            threshold_percent: None,
            enabled: Some(enabled),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CompactionError {
    #[error("thresholdPercent must be an int in 10..95")]
    Percent,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Edit the compaction block in place and return the block as it now reads.
pub fn set_compaction(changes: CompactionChanges) -> Result<Map<String, Value>, CompactionError> {
    if let Some(percent) = changes.threshold_percent
        && !(MIN_PERCENT..=MAX_PERCENT).contains(&percent)
    {
        return Err(CompactionError::Percent);
    }

    let file = path();
    let original = std::fs::read_to_string(&file).ok();

    let mut updated = read_compaction();
    let mut changed: Map<String, Value> = Map::new();
    if let Some(percent) = changes.threshold_percent {
        updated.insert("thresholdPercent".into(), Value::from(percent));
        changed.insert("thresholdPercent".into(), Value::from(percent));
    }
    if let Some(enabled) = changes.enabled {
        updated.insert("enabled".into(), Value::from(enabled));
        changed.insert("enabled".into(), Value::from(enabled));
    }

    let rendered = render_block(original.as_deref(), &changed, &updated);
    write_atomic(&file, &rendered, original.as_deref())?;
    Ok(updated)
}

/// The new file text: only the lines for the changed keys move.
fn render_block(
    original: Option<&str>,
    changes: &Map<String, Value>,
    updated: &Map<String, Value>,
) -> String {
    let Some(original) = original else {
        return format!("compaction:\n{}", key_lines(updated, "  "));
    };

    let mut lines = split_keepends(original);
    let start = lines
        .iter()
        .position(|line| HEADER.is_match(line.strip_suffix('\n').unwrap_or(line)));

    let Some(start) = start else {
        if lines.is_empty()
            || lines
                .last()
                .map(|line| line.ends_with('\n'))
                .unwrap_or(false)
        {
            if lines
                .last()
                .map(|line| !line.trim().is_empty())
                .unwrap_or(false)
            {
                lines.push("\n".into());
            }
        } else if let Some(last) = lines.last_mut() {
            last.push('\n');
        }
        lines.push("compaction:\n".into());
        lines.push(key_lines(updated, "  "));
        return lines.concat();
    };

    let mut end = start + 1;
    while end < lines.len() {
        let line = &lines[end];
        let indented = line.starts_with(' ') || line.starts_with('\t');
        if line.trim().is_empty() || !indented {
            break;
        }
        end += 1;
    }

    let mut rewritten: Vec<String> = Vec::new();
    let mut remaining = changes.clone();
    for line in &lines[start + 1..end] {
        let content = line.strip_suffix('\n').unwrap_or(line);
        if let Some(caps) = BLOCK_KEY.captures(content) {
            let key = caps[2].to_string();
            if remaining.contains_key(&key) {
                let indent = &caps[1];
                let value = updated.get(&key).cloned().unwrap_or(Value::Null);
                rewritten.push(format!("{indent}{key}: {}\n", fmt_value(&value)));
                remaining.remove(&key);
                continue;
            }
        }
        rewritten.push(line.clone());
    }
    rewritten.push(key_lines(&remaining, "  "));

    let mut out = lines[..=start].concat();
    out.push_str(&rewritten.concat());
    out.push_str(&lines[end..].concat());
    out
}

fn key_lines(values: &Map<String, Value>, indent: &str) -> String {
    let mut keys: Vec<&String> = KEY_ORDER
        .iter()
        .filter(|key| values.contains_key(**key))
        .map(|key| {
            values
                .get_key_value(*key)
                .map(|(key, _)| key)
                .expect("present")
        })
        .collect();
    let mut extras: Vec<&String> = values
        .keys()
        .filter(|key| !KEY_ORDER.contains(&key.as_str()))
        .collect();
    extras.sort();
    keys.extend(extras);
    let mut out = String::new();
    for key in keys {
        let value = values.get(key).cloned().unwrap_or(Value::Null);
        out.push_str(&format!("{indent}{key}: {}\n", fmt_value(&value)));
    }
    out
}

/// Python `str(value)` for the scalars a compaction block holds.
fn fmt_value(value: &Value) -> String {
    match value {
        Value::Bool(true) => "true".into(),
        Value::Bool(false) => "false".into(),
        Value::Null => "None".into(),
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        other => other.to_string(),
    }
}

/// Python's `splitlines(keepends=True)` for a file written with newlines.
fn split_keepends(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0;
    for (index, ch) in text.char_indices() {
        if ch == '\n' {
            out.push(text[start..=index].to_string());
            start = index + 1;
        }
    }
    if start < text.len() {
        out.push(text[start..].to_string());
    }
    out
}

fn write_atomic(file: &Path, text: &str, original: Option<&str>) -> std::io::Result<()> {
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let name = file
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let backup = file.with_file_name(format!("{name}.ompwire-bak"));
    if let Some(original) = original
        && !backup.exists()
    {
        std::fs::write(&backup, original)?;
    }
    let temp = file.with_file_name(format!("{name}.{}", uuid::Uuid::new_v4()));
    {
        let mut handle = std::fs::File::create(&temp)?;
        handle.write_all(text.as_bytes())?;
    }
    match std::fs::rename(&temp, file) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&temp);
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;

    fn write_config(text: &str) {
        let file = path();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, text).unwrap();
    }

    #[test]
    fn the_round_trip_preserves_the_file() {
        let _sb = Sandbox::new();
        let original = "# my omp config\n\
                        model: anthropic/claude-x  # keep this comment\n\
                        compaction:\n  thresholdPercent: 70\n\
                        edit:\n  mode: hashline  # trailing comment\n";
        write_config(original);

        set_compaction(CompactionChanges::threshold(55)).unwrap();
        let text = std::fs::read_to_string(path()).unwrap();
        assert!(text.contains("thresholdPercent: 55"));
        assert!(text.contains("keep this comment") && text.contains("trailing comment"));
        let backup = path().with_file_name("config.yml.ompwire-bak");
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), original);

        set_compaction(CompactionChanges::enabled(false)).unwrap();
        assert!(
            std::fs::read_to_string(path())
                .unwrap()
                .contains("enabled: false")
        );
        let block = read_compaction();
        assert_eq!(block["thresholdPercent"], Value::from(55));
        assert_eq!(block["enabled"], Value::from(false));

        // backup written once: still the original
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), original);
    }

    #[test]
    fn a_missing_block_is_created_at_the_end() {
        let _sb = Sandbox::new();
        write_config("model: x\nother:\n  key: 1\n");

        set_compaction(CompactionChanges::threshold(40)).unwrap();
        let text = std::fs::read_to_string(path()).unwrap();
        assert!(text.contains("thresholdPercent: 40"));
        assert!(text.contains("key: 1"));
        let block = read_compaction();
        assert_eq!(block.len(), 1);
        assert_eq!(block["thresholdPercent"], Value::from(40));
    }

    #[test]
    fn an_invalid_percent_is_rejected_and_the_file_untouched() {
        let _sb = Sandbox::new();
        write_config("compaction:\n  thresholdPercent: 70\n");

        assert!(matches!(
            set_compaction(CompactionChanges::threshold(5)),
            Err(CompactionError::Percent)
        ));
        assert!(matches!(
            set_compaction(CompactionChanges::threshold(99)),
            Err(CompactionError::Percent)
        ));
        assert!(
            std::fs::read_to_string(path())
                .unwrap()
                .contains("thresholdPercent: 70")
        );
        assert!(!path().with_file_name("config.yml.ompwire-bak").exists());
        assert!(matches!(
            set_compaction(CompactionChanges::threshold(5))
                .unwrap_err()
                .to_string()
                .as_str(),
            "thresholdPercent must be an int in 10..95"
        ));
    }

    #[test]
    fn a_file_with_one_key_gains_the_other_inside_the_block() {
        let _sb = Sandbox::new();
        write_config("compaction:\n  thresholdPercent: 70\nmodel: x\n");

        set_compaction(CompactionChanges::enabled(true)).unwrap();
        let text = std::fs::read_to_string(path()).unwrap();
        assert_eq!(
            text,
            "compaction:\n  thresholdPercent: 70\n  enabled: true\nmodel: x\n"
        );
    }

    #[test]
    fn a_blank_line_ends_the_block() {
        let _sb = Sandbox::new();
        write_config("compaction:\n  thresholdPercent: 70\n\nedit:\n  mode: x\n");

        set_compaction(CompactionChanges::threshold(50)).unwrap();
        let text = std::fs::read_to_string(path()).unwrap();
        assert_eq!(
            text,
            "compaction:\n  thresholdPercent: 50\n\nedit:\n  mode: x\n"
        );
    }

    #[test]
    fn a_missing_file_starts_from_the_block_alone() {
        let _sb = Sandbox::new();
        set_compaction(CompactionChanges::enabled(true)).unwrap();
        assert_eq!(
            std::fs::read_to_string(path()).unwrap(),
            "compaction:\n  enabled: true\n"
        );
        assert!(!path().with_file_name("config.yml.ompwire-bak").exists());
    }

    #[test]
    fn a_missing_file_reads_as_an_empty_block() {
        let _sb = Sandbox::new();
        assert!(read_compaction().is_empty());
        write_config("model: x\n");
        assert!(read_compaction().is_empty());
        write_config("compaction: nonsense\n");
        assert!(read_compaction().is_empty());
    }
}
