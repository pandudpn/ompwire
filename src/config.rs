//! Configuration loading.
//!
//! Precedence: built-in defaults < config.toml < one gateway's own settings < runtime overrides
//! (overrides.json, set from a chat) < environment variables. Secrets never live in config.toml;
//! they come from the environment (.env).
//!
//! The merged config is a dynamic JSON map, not a struct: config files of every past version must
//! keep loading, and unknown keys survive a merge (a leftover key is inert, never an error).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::paths;

/// env var -> (section, key). Flat names keep .env readable.
pub const ENV_OVERRIDES: &[(&str, &str, &str)] = &[
    ("OMPWIRE_ACP_COMMAND", "acp", "command"),
    ("OMPWIRE_ACP_ARGS", "acp", "args"),
    ("OMPWIRE_CWD", "agent", "cwd"),
    ("OMPWIRE_MODEL", "agent", "model"),
    ("OMPWIRE_MODE", "agent", "mode"),
    ("OMPWIRE_APPROVAL", "agent", "approval_mode"),
    ("OMPWIRE_IDLE_TIMEOUT", "session", "idle_timeout"),
    ("OMPWIRE_FILES_MAX_MB", "files", "max_mb"),
    ("OMPWIRE_FILES_INCOMING_DIR", "files", "incoming_dir"),
];

/// Rides along on every session, on top of the configured prose. These are protocol, not taste:
/// the transport parses them, and an install that upgraded keeps working without re-running setup.
pub const PROTOCOL_HINT: &str = "Two markers this chat understands, both on their own line:\n\
- <<file: /absolute/path>> sends that file (image, PDF, chart, any document) to the user. \
The path must be inside your working directory; the marker itself is removed from the text. \
One marker can carry several paths separated by a pipe.\n\
- <<options: first | second | third>> asks the user to choose; the transport turns it into \
buttons and removes the line.";

pub const SOUL_FILENAME: &str = "SOUL.md";
/// not "schedules": that name sits beside schedules.toml
pub const SCHEDULE_LOGS: &str = "schedule-logs";

const CHAT_FORMAT_HINT: &str = "You are answering inside a chat window. Markdown renders: bold, \
italic, code, fenced blocks with language tags, headers, lists, links, and blockquotes. Tables \
auto-format — write them freely. Keep prose tight; match the scope of the message.";

static HTML_COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<!--.*?-->").unwrap());

/// The built-in defaults. A function, not a static: the store and incoming paths follow the
/// sandbox / `OMPWIRE_CONFIG_DIR` of the moment they are read.
pub fn defaults() -> Map<String, Value> {
    let state = paths::state_dir();
    let value = json!({
        // the agent process; the section name predates RPC and is kept so existing configs load
        "acp": {
            "command": "omp",
            "args": ["--mode", "rpc-ui"],
            "startup_timeout": 60.0,
            "turn_timeout": 900.0,
        },
        "agent": {
            "cwd": "~",
            "model": "",
            "mode": "default",
            "thinking": "xhigh",
            // Approvals are ON by default: blanket approval plus $HOME as workspace eventually
            // rewrites something nobody asked to touch. `/yolo` turns it off per chat.
            "yolo": false,
            // Measured against omp 18.12: `always-ask` never raises a request; `write` allows
            // reads and file writes and asks for every shell command.
            "approval_mode": "write",
            "persona": "",
            "chat_format_hint": CHAT_FORMAT_HINT,
            "permission_policy": "ask",
            "extra_instructions": "",
        },
        "session": {
            "store": state.join("cli").join("sessions.db").to_string_lossy(),
            "idle_timeout": 1800,
            "new_on_busy": "next_turn",
        },
        "stream": {
            "enabled": true,
            "show_tool_calls": true,
            "show_usage": false,
            // seconds between two messages in one chat; Telegram allows about one a second
            "min_gap": 1.0,
            "show_reasoning": false,
            "show_advisor": true,
            "compaction_warn": 0.6,
            "quiet_minutes": 5.0,
        },
        "approval": {
            "policy": "ask",
            "timeout": 120.0,
        },
        "files": {
            "max_mb": 20.0,
            "incoming_dir": state.join("files").to_string_lossy(),
        },
        "logging": {
            "level": "INFO",
            "file": "",
        },
        "gateway": {
            "platform": "telegram",
        },
        "telegram": {
            "busy_message": "steer",
            "resume_interrupted": true,
        },
    });
    match value {
        Value::Object(map) => map,
        _ => unreachable!(),
    }
}

/// Resolved configuration plus where it came from.
#[derive(Clone, Debug, Default)]
pub struct Config {
    pub data: Map<String, Value>,
    pub path: Option<PathBuf>,
    pub warnings: Vec<String>,
    /// where /approve and /reasoning persist; a gateway has its own, the CLI the shared one
    pub overrides_path: Option<PathBuf>,
}

impl Config {
    pub fn section(&self, name: &str) -> Map<String, Value> {
        self.data
            .get(name)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    }

    pub fn value(&self, section: &str, key: &str) -> Option<&Value> {
        self.data.get(section)?.get(key)
    }

    pub fn set(&mut self, section: &str, key: &str, value: Value) {
        let entry = self
            .data
            .entry(section.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        entry
            .as_object_mut()
            .unwrap()
            .insert(key.to_string(), value);
    }

    /// Text the way Python's `str(config.get(...) or default)` reads it: null, false and ""
    /// fall back; numbers and booleans become their text.
    pub fn str(&self, section: &str, key: &str, default: &str) -> String {
        match self.value(section, key) {
            None | Some(Value::Null) => default.to_string(),
            Some(Value::String(s)) if s.is_empty() => default.to_string(),
            Some(Value::String(s)) => s.clone(),
            Some(Value::Bool(false)) => default.to_string(),
            Some(other) => value_text(other),
        }
    }

    pub fn f64(&self, section: &str, key: &str, default: f64) -> f64 {
        self.value(section, key).and_then(as_f64).unwrap_or(default)
    }

    pub fn i64(&self, section: &str, key: &str, default: i64) -> i64 {
        self.value(section, key)
            .and_then(as_f64)
            .map(|v| v as i64)
            .unwrap_or(default)
    }

    pub fn bool(&self, section: &str, key: &str, default: bool) -> bool {
        self.value(section, key).map(truthy).unwrap_or(default)
    }

    /// A list value: a TOML array, or a comma-separated / single string.
    pub fn list(&self, section: &str, key: &str) -> Vec<String> {
        match self.value(section, key) {
            Some(Value::Array(items)) => items.iter().map(value_text).collect(),
            Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
            Some(Value::Null) | None => Vec::new(),
            Some(other) => vec![value_text(other)],
        }
    }

    pub fn overrides_path(&self) -> PathBuf {
        self.overrides_path
            .clone()
            .unwrap_or_else(paths::overrides_file)
    }
}

/// Python truthiness for JSON values.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|v| v != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

pub fn as_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

/// A value as text, Python `str()` style for scalars (floats keep `.0` like `20.0`).
pub fn value_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(f) = n.as_f64() {
                python_float(f)
            } else {
                n.to_string()
            }
        }
        other => other.to_string(),
    }
}

/// `repr(float)` for the values configs hold: 20.0, 0.6, 1e-05 is not a concern here.
pub fn python_float(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e16 {
        format!("{value:.1}")
    } else {
        let text = format!("{value}");
        text
    }
}

pub fn deep_merge(base: &Map<String, Value>, over: &Map<String, Value>) -> Map<String, Value> {
    let mut out = base.clone();
    for (key, value) in over {
        match (out.get_mut(key), value) {
            (Some(Value::Object(existing)), Value::Object(incoming)) => {
                *existing = deep_merge(existing, incoming);
            }
            _ => {
                out.insert(key.clone(), value.clone());
            }
        }
    }
    out
}

/// An env string as a bool/int/float/list/str without a schema.
pub fn coerce(raw: &str) -> Value {
    let low = raw.trim().to_lowercase();
    if low == "true" || low == "false" {
        return Value::Bool(low == "true");
    }
    if low == "1" || low == "0" {
        return Value::Bool(low == "1");
    }
    if let Ok(i) = raw.trim().parse::<i64>() {
        return json!(i);
    }
    if let Ok(f) = raw.trim().parse::<f64>()
        && f.is_finite()
    {
        return json!(f);
    }
    if raw.contains(',') {
        return Value::Array(
            raw.split(',')
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(|p| Value::String(p.into()))
                .collect(),
        );
    }
    Value::String(raw.to_string())
}

/// TOML document to JSON (datetimes become their text).
pub fn toml_to_json(value: toml::Value) -> Value {
    match value {
        toml::Value::String(s) => Value::String(s),
        toml::Value::Integer(i) => json!(i),
        toml::Value::Float(f) => json!(f),
        toml::Value::Boolean(b) => Value::Bool(b),
        toml::Value::Datetime(d) => Value::String(d.to_string()),
        toml::Value::Array(a) => Value::Array(a.into_iter().map(toml_to_json).collect()),
        toml::Value::Table(t) => {
            Value::Object(t.into_iter().map(|(k, v)| (k, toml_to_json(v))).collect())
        }
    }
}

pub fn parse_toml(text: &str) -> Result<Map<String, Value>, toml::de::Error> {
    let table: toml::Table = toml::from_str(text)?;
    Ok(table
        .into_iter()
        .map(|(k, v)| (k, toml_to_json(v)))
        .collect())
}

pub fn find_config_path(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(explicit) = explicit {
        let path = paths::expand(explicit);
        return path.is_file().then_some(path);
    }
    if let Some(dir) = paths::config_dir_override() {
        let path = dir.join("config.toml");
        return path.is_file().then_some(path);
    }
    let home = paths::home();
    [
        home.join(".config/ompwire/config.toml"),
        home.join(".ompwire/config.toml"),
    ]
    .into_iter()
    .find(|p| p.is_file())
}

pub fn config_search_paths() -> Vec<String> {
    let home = paths::home();
    [
        home.join(".config/ompwire/config.toml"),
        home.join(".ompwire/config.toml"),
    ]
    .iter()
    .map(|p| p.display().to_string())
    .collect()
}

pub fn load_overrides(path: Option<&Path>) -> Map<String, Value> {
    let target = path
        .map(Path::to_path_buf)
        .unwrap_or_else(paths::overrides_file);
    std::fs::read_to_string(target)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn write_overrides(target: &Path, data: &Map<String, Value>) -> std::io::Result<()> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // sort_keys=True, indent=2, like the Python writer, so diffs of the file stay stable
    let sorted = sort_value(&Value::Object(data.clone()));
    std::fs::write(
        target,
        serde_json::to_string_pretty(&sorted).unwrap_or_default() + "\n",
    )
}

fn sort_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<_, _> = map
                .iter()
                .map(|(k, v)| (k.clone(), sort_value(v)))
                .collect();
            Value::Object(sorted.into_iter().collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_value).collect()),
        other => other.clone(),
    }
}

/// Persist a runtime setting without touching the user's annotated config.toml.
pub fn save_override(
    section: &str,
    key: &str,
    value: Value,
    path: Option<&Path>,
) -> std::io::Result<PathBuf> {
    let target = path
        .map(Path::to_path_buf)
        .unwrap_or_else(paths::overrides_file);
    let mut data = load_overrides(Some(&target));
    let entry = data
        .entry(section.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    entry
        .as_object_mut()
        .unwrap()
        .insert(key.to_string(), value);
    write_overrides(&target, &data)?;
    Ok(target)
}

/// Drop a runtime setting so the file underneath decides again. True when one was there.
pub fn clear_override(section: &str, key: &str, path: Option<&Path>) -> bool {
    let target = path
        .map(Path::to_path_buf)
        .unwrap_or_else(paths::overrides_file);
    let mut data = load_overrides(Some(&target));
    let Some(Value::Object(sec)) = data.get_mut(section) else {
        return false;
    };
    if sec.remove(key).is_none() {
        return false;
    }
    if sec.is_empty() {
        data.remove(section);
    }
    write_overrides(&target, &data).is_ok()
}

/// Parse one dotenv file: `KEY=value`, `export KEY=value`, quotes stripped, comments skipped.
pub fn read_env_file(path: &Path) -> Vec<(String, String)> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || !line.contains('=') {
            continue;
        }
        let (key, value) = line.split_once('=').unwrap();
        let key = key.trim();
        let key = key.strip_prefix("export ").unwrap_or(key).trim();
        let value = value.trim().trim_matches('"').trim_matches('\'');
        if !key.is_empty() && !value.is_empty() {
            out.push((key.to_string(), value.to_string()));
        }
    }
    out
}

/// Fill missing keys from .env files. Real environment variables win.
fn load_env_files(env: &mut BTreeMap<String, String>) {
    let candidates: Vec<PathBuf> = match paths::config_dir_override() {
        // a sandbox must not pick up the real install's credentials
        Some(dir) => vec![dir.join(".env")],
        None => vec![
            paths::home().join(".config/ompwire/.env"),
            paths::home().join(".ompwire/.env"),
            PathBuf::from(".env"),
        ],
    };
    for path in candidates {
        for (key, value) in read_env_file(&path) {
            env.entry(key).or_insert(value);
        }
    }
}

#[derive(Default)]
pub struct LoadOptions {
    pub explicit: Option<PathBuf>,
    /// the environment to read; `None` = the process environment
    pub env: Option<BTreeMap<String, String>>,
    /// one gateway's own settings
    pub layer: Option<Map<String, Value>>,
    pub overrides_path: Option<PathBuf>,
}

#[derive(Debug, thiserror::Error)]
#[error("config error: {path} is not valid TOML ({reason})")]
pub struct ConfigError {
    pub path: String,
    pub reason: String,
}

pub fn load_config(explicit: Option<&Path>) -> Result<Config, ConfigError> {
    load(LoadOptions {
        explicit: explicit.map(Path::to_path_buf),
        ..Default::default()
    })
}

/// Defaults, then config.toml, then `layer`, then the runtime overrides, then the environment.
pub fn load(options: LoadOptions) -> Result<Config, ConfigError> {
    let mut env = options.env.unwrap_or_else(|| std::env::vars().collect());
    load_env_files(&mut env);
    let path = find_config_path(options.explicit.as_deref());
    let mut warnings = Vec::new();

    let mut file_data = Map::new();
    if let Some(path) = &path {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        file_data = parse_toml(&text).map_err(|e| ConfigError {
            path: path.display().to_string(),
            reason: e.message().to_string(),
        })?;
    }
    if path.is_none()
        && let Some(explicit) = &options.explicit
    {
        warnings.push(format!(
            "config file not found: {} (using defaults + env)",
            explicit.display()
        ));
    }

    // `append_system_prompt` was split into persona + chat_format_hint
    let mut layer = options.layer.unwrap_or_default();
    for source in [&mut file_data, &mut layer] {
        if let Some(Value::Object(agent)) = source.get_mut("agent")
            && let Some(old) = agent.remove("append_system_prompt")
        {
            agent.entry("chat_format_hint").or_insert(old);
            warnings.push(
                "[agent] append_system_prompt is now chat_format_hint; rename it (a persona goes in SOUL.md)".into(),
            );
        }
    }

    // a runtime toggle (/yolo, /approval, /model) is a decision made after the file was
    // written, so it beats the file; only the environment outranks it
    let mut merged = deep_merge(&defaults(), &file_data);
    if !layer.is_empty() {
        merged = deep_merge(&merged, &layer);
    }
    let overrides_path =
        paths::expand(options.overrides_path.unwrap_or_else(paths::overrides_file));
    merged = deep_merge(&merged, &load_overrides(Some(&overrides_path)));

    for (name, section, key) in ENV_OVERRIDES {
        if let Some(raw) = env.get(*name)
            && !raw.is_empty()
        {
            let entry = merged
                .entry(section.to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Value::Object(sec) = entry {
                sec.insert(key.to_string(), coerce(raw));
            }
        }
    }

    let mut config = Config {
        data: merged,
        path,
        warnings,
        overrides_path: Some(overrides_path),
    };
    let cwd = config.str("agent", "cwd", "");
    if !cwd.is_empty() {
        config.set(
            "agent",
            "cwd",
            Value::String(paths::expand(&cwd).to_string_lossy().into()),
        );
    }
    let store = config.str("session", "store", "");
    config.set(
        "session",
        "store",
        Value::String(paths::expand(&store).to_string_lossy().into()),
    );
    Ok(config)
}

/// Approval policy, honouring [approval] and the old [agent] permission_policy alias.
pub fn approval_policy(config: &Config) -> String {
    let policy = config.str("approval", "policy", "");
    if !policy.is_empty() {
        return policy;
    }
    config.str("agent", "permission_policy", "ask")
}

pub fn soul_path(state_dir: &Path) -> PathBuf {
    paths::expand(state_dir).join(SOUL_FILENAME)
}

/// SOUL.md for whichever owner this config runs as: beside its session store.
pub fn soul_path_for(config: &Config) -> PathBuf {
    let store = config.str("session", "store", "");
    if !store.is_empty()
        && let Some(parent) = paths::expand(&store).parent()
    {
        return parent.join(SOUL_FILENAME);
    }
    paths::cli_dir().join(SOUL_FILENAME)
}

fn strip_comments(text: &str) -> String {
    HTML_COMMENT.replace_all(text, "").to_string()
}

/// The active persona: SOUL.md when present, else [agent].persona.
pub fn persona_for(config: &Config, state_dir: Option<&Path>) -> String {
    let path = match state_dir {
        Some(dir) => soul_path(dir),
        None => soul_path_for(config),
    };
    let text = if path.is_file() {
        std::fs::read_to_string(&path).unwrap_or_default()
    } else {
        String::new()
    };
    let text = strip_comments(&text);
    let text = text.trim();
    if !text.is_empty() {
        return text.to_string();
    }
    config.str("agent", "persona", "").trim().to_string()
}

/// Everything appended to the agent's system prompt: persona, chat-format hint, protocol markers.
pub fn system_prompt(config: &Config, state_dir: Option<&Path>) -> String {
    let persona = persona_for(config, state_dir);
    let hint = config
        .str("agent", "chat_format_hint", "")
        .trim()
        .to_string();
    [persona, hint, PROTOCOL_HINT.to_string()]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
        .trim()
        .to_string()
}

/// Where the active persona comes from, for status cards.
pub fn persona_label(config: &Config) -> String {
    let path = soul_path_for(config);
    let text = std::fs::read_to_string(&path)
        .map(|t| strip_comments(&t).trim().to_string())
        .unwrap_or_default();
    if !text.is_empty() {
        return format!("{} ({} chars)", path.display(), text.chars().count());
    }
    if !config.str("agent", "persona", "").trim().is_empty() {
        return "config [agent].persona".into();
    }
    format!("none · write {}", path.display())
}

fn pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // kill(pid, 0): ESRCH = gone, EPERM = alive but not ours
    match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None) {
        Ok(()) => true,
        Err(nix::errno::Errno::ESRCH) => false,
        Err(_) => true,
    }
}

/// True while a serve lock at or under `path` names a live pid.
fn state_in_use(path: &Path) -> bool {
    let locks: Vec<PathBuf> = if path.is_file() {
        vec![path.to_path_buf()]
    } else {
        walk_files(path)
    };
    for lock in locks {
        let name = lock
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if !name.starts_with("serve") || !name.ends_with(".lock") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&lock) else {
            continue;
        };
        let Some(pid) = text
            .split_whitespace()
            .next()
            .and_then(|t| t.parse::<i32>().ok())
        else {
            continue;
        };
        if pid_alive(pid) {
            return true;
        }
    }
    false
}

fn walk_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk_files(&path));
        } else {
            out.push(path);
        }
    }
    out
}

fn sorted_children(dir: &Path) -> Vec<PathBuf> {
    let mut items: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|e| e.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    items.sort();
    items
}

/// Move the state ~/.local/state/ompwire held up to 0.17 into the config folder, piece by piece;
/// one line per thing moved. Never moves over an existing file, never a busy gateway's folder.
pub fn migrate_state_dir(target: Option<&Path>) -> Vec<String> {
    let new = target.map(paths::expand).unwrap_or_else(paths::state_dir);
    let old = paths::legacy_state_dir();
    if !old.is_dir() || old == new {
        return Vec::new();
    }
    let top_busy = sorted_children(&old).iter().any(|p| {
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        name.starts_with("serve") && name.ends_with(".lock") && state_in_use(p)
    });
    let mut pieces: Vec<(PathBuf, PathBuf)> = Vec::new();
    for item in sorted_children(&old) {
        let name = item.file_name().unwrap().to_string_lossy().to_string();
        if name == "gateways" && item.is_dir() {
            for gateway in sorted_children(&item) {
                if gateway.is_dir() && !state_in_use(&gateway) {
                    let gname = gateway.file_name().unwrap().to_owned();
                    for path in sorted_children(&gateway) {
                        let dest = new
                            .join("gateways")
                            .join(&gname)
                            .join(path.file_name().unwrap());
                        pieces.push((path, dest));
                    }
                }
            }
        } else if name == "schedules" && item.is_dir() {
            for job in sorted_children(&item) {
                if job.is_dir() {
                    for path in sorted_children(&job) {
                        let dest = new
                            .join(SCHEDULE_LOGS)
                            .join(job.file_name().unwrap())
                            .join(path.file_name().unwrap());
                        pieces.push((path, dest));
                    }
                }
            }
        } else if !top_busy {
            pieces.push((item.clone(), new.join(&name)));
        }
    }
    let mut moved = Vec::new();
    for (source, destination) in pieces {
        if destination.exists() {
            continue;
        }
        if let Some(parent) = destination.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if std::fs::rename(&source, &destination).is_ok() {
            moved.push(format!(
                "state: {} -> {}",
                source.display(),
                destination.display()
            ));
        }
    }
    let mut leftovers: Vec<PathBuf> = Vec::new();
    for child in sorted_children(&old) {
        leftovers.extend(sorted_children(&child));
    }
    leftovers.extend(sorted_children(&old));
    leftovers.push(old);
    for leftover in leftovers {
        let _ = std::fs::remove_dir(leftover);
    }
    moved
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;

    fn opts(path: &Path, overrides: &Path) -> LoadOptions {
        LoadOptions {
            explicit: Some(path.to_path_buf()),
            env: Some(BTreeMap::new()),
            layer: None,
            overrides_path: Some(overrides.to_path_buf()),
        }
    }

    #[test]
    fn a_runtime_toggle_beats_the_config_file() {
        let sb = Sandbox::new();
        let target = sb.path().join("config.toml");
        std::fs::write(
            &target,
            "[agent]\nyolo = false\n\n[approval]\npolicy = \"ask\"\n",
        )
        .unwrap();
        let overrides = sb.path().join("overrides.json");
        std::fs::write(&overrides, r#"{"approval": {"policy": "allow"}}"#).unwrap();
        let loaded = load(opts(&target, &overrides)).unwrap();
        assert_eq!(approval_policy(&loaded), "allow");
    }

    #[test]
    fn a_config_file_value_survives_an_unrelated_override() {
        let sb = Sandbox::new();
        let target = sb.path().join("config.toml");
        std::fs::write(&target, "[agent]\nmodel = \"omniroute/coding-max\"\n").unwrap();
        let overrides = sb.path().join("overrides.json");
        std::fs::write(&overrides, r#"{"stream": {"show_reasoning": true}}"#).unwrap();
        let loaded = load(opts(&target, &overrides)).unwrap();
        assert_eq!(loaded.str("agent", "model", ""), "omniroute/coding-max");
        assert!(loaded.bool("stream", "show_reasoning", false));
    }

    #[test]
    fn the_environment_outranks_everything() {
        let sb = Sandbox::new();
        let target = sb.path().join("config.toml");
        std::fs::write(&target, "[agent]\nmodel = \"a/b\"\n").unwrap();
        let mut o = opts(&target, &sb.path().join("o.json"));
        o.env = Some(BTreeMap::from([
            ("OMPWIRE_MODEL".to_string(), "c/d".to_string()),
            ("OMPWIRE_IDLE_TIMEOUT".into(), "60".into()),
        ]));
        let loaded = load(o).unwrap();
        assert_eq!(loaded.str("agent", "model", ""), "c/d");
        assert_eq!(loaded.i64("session", "idle_timeout", 0), 60);
    }

    #[test]
    fn overrides_round_trip_and_clear() {
        let sb = Sandbox::new();
        let path = sb.path().join("o.json");
        save_override("agent", "yolo", Value::Bool(true), Some(&path)).unwrap();
        assert_eq!(
            load_overrides(Some(&path))["agent"]["yolo"],
            Value::Bool(true)
        );
        assert!(clear_override("agent", "yolo", Some(&path)));
        assert!(!clear_override("agent", "yolo", Some(&path)));
        assert!(load_overrides(Some(&path)).is_empty());
    }

    #[test]
    fn coerce_reads_env_strings_like_python() {
        assert_eq!(coerce("true"), Value::Bool(true));
        assert_eq!(coerce("1"), Value::Bool(true));
        assert_eq!(coerce("42"), json!(42));
        assert_eq!(coerce("1.5"), json!(1.5));
        assert_eq!(coerce("a, b"), json!(["a", "b"]));
        assert_eq!(coerce("plain"), json!("plain"));
    }

    #[test]
    fn the_old_append_system_prompt_key_becomes_the_format_hint() {
        let sb = Sandbox::new();
        let target = sb.path().join("config.toml");
        std::fs::write(&target, "[agent]\nappend_system_prompt = \"be brief\"\n").unwrap();
        let loaded = load(opts(&target, &sb.path().join("o.json"))).unwrap();
        assert_eq!(loaded.str("agent", "chat_format_hint", ""), "be brief");
        assert_eq!(loaded.warnings.len(), 1);
    }

    #[test]
    fn system_prompt_orders_persona_hint_protocol() {
        let sb = Sandbox::new();
        let dir = sb.path().join("gw");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SOUL.md"), "<!-- template -->\nI am Vidura").unwrap();
        let config = load(LoadOptions {
            env: Some(BTreeMap::new()),
            ..Default::default()
        })
        .unwrap();
        let prompt = system_prompt(&config, Some(&dir));
        assert!(prompt.starts_with("I am Vidura\n\nYou are answering inside a chat window."));
        assert!(prompt.ends_with(PROTOCOL_HINT));
        assert!(!prompt.contains("template"));
    }

    #[test]
    fn config_dir_override_reads_only_that_directory() {
        // a sandbox install must not inherit the real install's credentials or settings
        let _sb = Sandbox::new();
        let real = paths::home().join(".config/ompwire");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join(".env"), "TELEGRAM_BOT_TOKEN=real-token\n").unwrap();
        std::fs::write(
            real.join("config.toml"),
            "[agent]\nmodel = \"real-model\"\n",
        )
        .unwrap();

        let loaded = load(LoadOptions {
            env: Some(BTreeMap::new()),
            ..Default::default()
        })
        .unwrap();

        assert_eq!(loaded.str("agent", "model", ""), "");
        assert!(loaded.str("telegram", "bot_token", "").is_empty());
    }

    /// A sandbox is one private machine: the legacy state root lives under its own home.
    fn legacy_files(names: &[(&str, &str)]) {
        for (path, body) in names {
            let target = paths::legacy_state_dir().join(path);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(target, body).unwrap();
        }
    }

    #[test]
    fn state_migration_moves_idle_gateways_and_leaves_a_running_one() {
        // gateways restart one at a time; the first must not take a sibling's live database
        let sb = Sandbox::new();
        let old = paths::legacy_state_dir();
        let new = sb.path().join("state");
        legacy_files(&[
            ("gateways/idle/sessions.db", "idle"),
            ("gateways/busy/sessions.db", "busy"),
            ("schedules/job/run.txt", "out"),
        ]);
        for name in ["idle", "busy"] {
            std::fs::create_dir_all(new.join("gateways").join(name)).unwrap();
            std::fs::write(new.join("gateways").join(name).join("gateway.toml"), "").unwrap();
        }
        std::fs::write(
            old.join("gateways/busy/serve.lock"),
            format!("{}\n", std::process::id()),
        )
        .unwrap();
        std::fs::create_dir_all(old.join("cli")).unwrap();

        let moved = migrate_state_dir(Some(&new));

        let read = |path: PathBuf| std::fs::read_to_string(path).unwrap();
        assert_eq!(read(new.join("gateways/idle/sessions.db")), "idle");
        assert!(new.join("gateways/idle/gateway.toml").is_file());
        assert!(new.join("cli").is_dir());
        assert_eq!(read(new.join("schedule-logs/job/run.txt")), "out");
        assert!(old.join("gateways/busy/sessions.db").is_file());
        assert!(!new.join("gateways/busy/sessions.db").exists());
        assert_eq!(moved.len(), 3);

        // once the busy one stops, its own restart finishes the move and the old root goes away
        std::fs::write(old.join("gateways/busy/serve.lock"), "999999999\n").unwrap();
        migrate_state_dir(Some(&new));
        assert_eq!(read(new.join("gateways/busy/sessions.db")), "busy");
        assert!(!old.exists());
    }

    #[test]
    fn state_migration_never_overwrites_a_newer_store() {
        let sb = Sandbox::new();
        let old = paths::legacy_state_dir();
        legacy_files(&[
            ("gateways/bot/sessions.db", "old"),
            ("gateways/bot/ompwire.log", "old log"),
        ]);
        let new = sb.path().join("state");
        std::fs::create_dir_all(new.join("gateways/bot")).unwrap();
        std::fs::write(new.join("gateways/bot/sessions.db"), "new").unwrap();

        let moved = migrate_state_dir(Some(&new));

        let names: Vec<String> = moved
            .iter()
            .map(|line| line.rsplit('/').next().unwrap_or("").to_string())
            .collect();
        assert_eq!(names, ["ompwire.log"]);
        assert_eq!(
            std::fs::read_to_string(new.join("gateways/bot/sessions.db")).unwrap(),
            "new"
        );
        assert_eq!(
            std::fs::read_to_string(old.join("gateways/bot/sessions.db")).unwrap(),
            "old"
        );
    }

    #[test]
    fn config_persona_is_used_when_there_is_no_soul() {
        let sb = Sandbox::new();
        let dir = sb.path().join("gw");
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = load(LoadOptions {
            env: Some(BTreeMap::new()),
            ..Default::default()
        })
        .unwrap();
        config.set("agent", "persona", json!("You are calm."));

        let prompt = system_prompt(&config, Some(&dir));

        assert!(
            prompt.starts_with("You are calm."),
            "the config persona is the fallback: {prompt}"
        );
    }
}
