//! Shared vocabulary: constants, environment, arguments, notices and the cards every surface draws.
//!
//! Everything here is pure data or a best-effort read: a version probe is cached, a transcript read
//! never fails a turn, and a card is plain strings.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use serde_json::{Map, Value};
use tracing::warn;

use crate::config::{Config, approval_policy, persona_label, truthy, value_text};
use crate::format::{TOOL_LINE_WIDTH, clip, tokens, wib_time};
use crate::rpc::{AgentError, Update};
use crate::tg_html::{AdvisorNote, JobCard};

/// The tail matters; the beginning of a reasoning stream usually restates the question.
pub const REASONING_CHARS: usize = 1200;
/// Per note; the advisor writes a paragraph, not a report.
pub const ADVISOR_CHARS: usize = 1500;
/// How often the chat re-asks omp whether background work is still running while it shows typing
/// for it. `session_settled` and the wake's `agent_start` end the wait sooner; this catches a lost
/// one.
pub const PENDING_RECHECK: f64 = 30.0;
/// Tools whose call changes what the agent knows next time; the trace names the skill touched.
pub const SKILL_TOOLS: [&str; 2] = ["manage_skill", "learn"];
pub const PERMISSION_TIMEOUT: f64 = 120.0;
/// How omp's RPC host asks the fields of an ask form: radio/checkbox groups, text, textarea.
pub const FORM_DIALOGS: [&str; 3] = ["select", "input", "editor"];
/// omp labels a group's free-text choice "Other (type your own)".
pub const OTHER_SUFFIX: &str = "(type your own)";
/// One more try after a restart is worth it; a turn that keeps dying with the gateway is the cause.
pub const RESUME_LIMIT: i64 = 2;
/// The turn a restart cut off, wrapped as the next prompt; `{prompt}` is replaced.
pub const RESUME_PROMPT: &str = "The chat gateway restarted while you were working on the request \
below, and your previous turn was cut off. Everything you did before the cut is in this session's \
history. Check what is already done, do not repeat finished steps, and finish the request.\n\n\
Original request:\n{prompt}";
/// Credentials the harness runs on; the agent must not be able to print them.
pub const HARNESS_SECRETS: [&str; 3] =
    ["TELEGRAM_BOT_TOKEN", "HONCHO_API_KEY", "OMPWIRE_HONCHO_API_KEY"];

/// Choices that belong to the chat, not to one agent session: /new must not reset them.
pub const PREF_KEYS: [&str; 3] = ["model", "mode", "thinking"];

/// Tools plan mode lets through without a button: they only look. Everything else is refused.
pub const PLAN_READ_TOOLS: [&str; 7] = ["read", "grep", "glob", "find", "lsp", "web_search", "todo"];

/// Plan mode is ompwire's: omp's own plan review lives in its terminal UI, not over RPC. The turn is
/// told to plan; the answer ends with Approve/Deny buttons; Deny takes feedback next.
pub const PLAN_PROMPT: &str = "Plan mode is on. Investigate read-only: you may read, search and run \
read-only commands; any write, edit or other side effect will be refused. Do not implement anything. \
Reply with a concise numbered plan for the request below: the files you would change, how, and how \
you would verify it. Do not ask whether to proceed; the person approves or rejects the plan with \
buttons.\n\nRequest:\n{prompt}";
pub const PLAN_APPROVED: &str =
    "The plan above is approved. Plan mode is off: implement it now, then verify the result.";
pub const PLAN_FEEDBACK: &str = "The plan above was rejected with this feedback. Revise the plan \
accordingly; stay in plan mode and do not implement anything yet.\n\nFeedback:\n{feedback}";
pub const PLAN_OPTIONS: [&str; 2] = ["✅ Approve plan", "✏️ Deny & revise"];

pub const JOB_FINAL: [&str; 3] = ["completed", "failed", "aborted"];
/// A running job's card moves at most this often; its last state always does.
pub const JOB_EDIT_GAP: f64 = 60.0;
/// The summary waits this long for the rest of a call's start frames.
pub const JOB_OPEN_DELAY: f64 = 1.5;
/// Only the tail of a transcript is read: this runs on the event loop.
pub const JOB_ERROR_TAIL: u64 = 256 * 1024;
/// The banner names this many MCP servers, then counts the rest.
pub const MCP_LABEL_MAX: usize = 6;

/// The agent inherits the environment without the credentials this harness runs on, every
/// gateway's included: a unit loads its own bot token, and an agent that can run a shell must not be
/// able to print it.
pub fn child_env() -> HashMap<String, String> {
    let mut env: HashMap<String, String> = std::env::vars().collect();
    for name in HARNESS_SECRETS {
        env.remove(name);
    }
    let harness: Vec<String> = env
        .keys()
        .filter(|key| key.starts_with("OMPWIRE_GATEWAY_") && key.ends_with("_TOKEN"))
        .cloned()
        .collect();
    for name in harness {
        env.remove(&name);
    }
    env
}

/// `[acp] args` as omp RPC-UI arguments. The section keeps its name so existing configs load;
/// `--mode acp` and plain `--mode rpc` are read as `--mode rpc-ui`, the only mode whose `ask` tool
/// works over the wire.
pub fn agent_args(config: &Config) -> Vec<String> {
    let mut args: Vec<String> = match config.value("acp", "args") {
        Some(Value::Array(items)) if !items.is_empty() => items.iter().map(value_text).collect(),
        Some(Value::String(raw)) if !raw.is_empty() => {
            shlex::split(raw).unwrap_or_else(|| vec![raw.clone()])
        }
        _ => vec!["--mode".to_string(), "rpc-ui".to_string()],
    };
    if args.first().map(|part| part == "acp").unwrap_or(false) {
        args.remove(0); // the `omp acp` subcommand form
    }
    for index in 0..args.len() {
        if args[index] == "--mode" && index + 1 < args.len() {
            if args[index + 1] == "acp" || args[index + 1] == "rpc" {
                args[index + 1] = "rpc-ui".to_string();
            }
        } else if args[index] == "--mode=acp" || args[index] == "--mode=rpc" {
            args[index] = "--mode=rpc-ui".to_string();
        }
    }
    if !args
        .iter()
        .any(|part| part == "--mode" || part.starts_with("--mode="))
    {
        args.splice(0..0, ["--mode".to_string(), "rpc-ui".to_string()]);
    }
    args
}

/// `omp --version` once per process ("omp/18.12.6" → "18.12.6"); RPC has no handshake that reports
/// it. An agent that cannot be run is "no version", never an error.
pub async fn omp_version(command: &str) -> String {
    static VERSIONS: std::sync::LazyLock<std::sync::Mutex<HashMap<String, String>>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));
    let known = VERSIONS
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .get(command)
        .cloned();
    if let Some(known) = known {
        return known;
    }
    let mut out = String::new();
    let probe = tokio::process::Command::new(command)
        .arg("--version")
        .output();
    if let Ok(Ok(output)) = tokio::time::timeout(Duration::from_secs(10), probe).await {
        out = String::from_utf8_lossy(&output.stdout).trim().to_string();
    }
    let version = if out.is_empty() {
        String::new()
    } else {
        let tail = out.split_once('/').map(|(_, rest)| rest).unwrap_or(&out);
        tail.split_whitespace().next().unwrap_or("").to_string()
    };
    VERSIONS
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .insert(command.to_string(), version.clone());
    version
}

/// Interrupted turns of one transport, split into (resume, drop).
///
/// A transport owns its keys by prefix, so a gateway never picks up another one's turn. A turn
/// already resumed [`RESUME_LIMIT`] times died with the gateway that many times: it is dropped
/// instead of looping.
pub fn resume_plan(
    store_path: impl AsRef<std::path::Path>,
    prefix: &str,
) -> anyhow::Result<(Vec<(String, String, i64)>, Vec<(String, String, i64)>)> {
    let store = crate::store::SessionStore::open(store_path)?;
    let rows = store.interrupted(prefix)?;
    let (resume, drop): (Vec<_>, Vec<_>) = rows
        .into_iter()
        .partition(|row| row.2 < RESUME_LIMIT);
    Ok((resume, drop))
}

/// A call that only says it is waiting adds a line and no information.
pub fn is_waiting(title: &str) -> bool {
    let lower = title.trim().to_lowercase();
    lower.starts_with("waiting for") || lower.starts_with("menunggu")
}

/// The first meaningful line of a subagent brief.
///
/// omp sends the brief as markdown that opens with a heading ("# Target"), which says nothing on its
/// own. Drop the headings and keep the first line that carries the assignment.
pub fn task_brief(text: &str) -> String {
    for line in text.split('\n') {
        let clean = line.trim();
        if clean.is_empty() || clean.starts_with('#') || clean.starts_with("```") {
            continue; // headings and fences label the brief, they are not the brief
        }
        let joined = clean.split_whitespace().collect::<Vec<_>>().join(" ");
        return joined.chars().take(120).collect();
    }
    String::new()
}

/// The readable name of one option value, with its id when the two differ.
pub fn option_name(options: &Value, config_id: &str, value: &str) -> String {
    let entries = options
        .get(config_id)
        .and_then(|entry| entry.get("options"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for entry in entries {
        if value_text(entry.get("value").unwrap_or(&Value::Null)) != value {
            continue;
        }
        let name = value_text(entry.get("name").unwrap_or(&Value::Null));
        if !name.is_empty() && name != value {
            return format!("{name} (`{value}`)");
        }
    }
    format!("`{value}`")
}

/// A per-chat on/off choice; the default applies until the chat sets it.
pub fn pref(prefs: &BTreeMap<String, String>, name: &str, default: bool) -> bool {
    match prefs.get(name) {
        None => default,
        Some(value) => value == "on",
    }
}

/// The MCP servers omp loads on its own, from its `mcp.json`. In RPC mode the agent reads that file
/// itself, so this only names them for the banner; nothing is passed to the session.
pub fn mcp_server_names() -> Vec<String> {
    let mut names: Vec<String> = crate::setup::read_mcp_servers(None).keys().cloned().collect();
    names.sort();
    names
}

/// How the banner names the MCP servers: the first few, then a count of the rest.
pub fn mcp_label(names: &[String]) -> String {
    if names.is_empty() {
        return "none".to_string();
    }
    let mut shown = names
        .iter()
        .take(MCP_LABEL_MAX)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > MCP_LABEL_MAX {
        shown.push_str(&format!(" +{}", names.len() - MCP_LABEL_MAX));
    }
    shown
}

/// One line of what the agent last ran, short enough for a notice. A cut that leaves a quote open
/// ("sleep 90; echo \"selesai") reads like a bug, so the quoted tail goes first.
pub fn short_action(said: &str, width: usize) -> String {
    let line = said.lines().next().unwrap_or("").trim().to_string();
    if line.is_empty() {
        return String::new();
    }
    if line.chars().count() <= width {
        return line;
    }
    let mut cut = line.chars().take(width).collect::<String>().trim_end().to_string();
    if cut.matches('"').count() % 2 == 1 {
        // an opened quote with no closing one: drop it and its tail
        if let Some(at) = cut.rfind('"') {
            cut = cut[..at].trim_end().to_string();
        }
    }
    while cut
        .chars()
        .last()
        .map(|ch| "'([{/$;|&".contains(ch))
        .unwrap_or(false)
    {
        cut.pop();
        cut = cut.trim_end().to_string();
    }
    format!("{cut}…")
}

/// The one notice line for a retry/notice/compaction event, or "" to say nothing.
pub fn event_text(update: &Update) -> String {
    let raw = &update.raw;
    let kind = match raw.get("type") {
        Some(value) if !value_text(value).is_empty() => value_text(value),
        _ => update.kind.clone(),
    };
    match kind.as_str() {
        "auto_retry_start" => format!(
            "🔁 retry {}/{} in {:.0}s · {}",
            value_text(raw.get("attempt").unwrap_or(&Value::Null)),
            value_text(raw.get("maxAttempts").unwrap_or(&Value::Null)),
            int_value(raw.get("delayMs")) as f64 / 1000.0,
            value_text(raw.get("errorMessage").unwrap_or(&Value::Null))
        ),
        "auto_retry_end" => {
            if truthy(raw.get("success").unwrap_or(&Value::Bool(false))) {
                "🔁 retry ok".to_string()
            } else {
                format!(
                    "🔁 retry gave up: {}",
                    value_text(raw.get("finalError").unwrap_or(&Value::Null))
                )
            }
        }
        "retry_fallback_applied" => {
            let reason = value_text(raw.get("reason").unwrap_or(&Value::Null));
            format!(
                "↪️ fallback {} → {}{}",
                value_text(raw.get("from").unwrap_or(&Value::Null)),
                value_text(raw.get("to").unwrap_or(&Value::Null)),
                if reason.is_empty() {
                    String::new()
                } else {
                    format!(" ({reason})")
                }
            )
        }
        "retry_fallback_succeeded" => format!(
            "↪️ fallback {} works",
            value_text(raw.get("model").unwrap_or(&Value::Null))
        ),
        // omp's notice frame carries `message` when it has one; `text` is the rest
        "notice" => {
            let text = match raw.get("message") {
                Some(value) if truthy(value) => value_text(value),
                _ => value_text(raw.get("text").unwrap_or(&Value::Null)),
            };
            format!("⚠️ {text}")
        }
        "extension_error" => {
            let detail = match raw.get("error") {
                Some(value) if truthy(value) => value_text(value),
                _ => value_text(raw.get("message").unwrap_or(&Value::Null)),
            };
            format!("⚠️ extension error: {detail}")
        }
        "auto_compaction_start" => format!(
            "🗜️ compacting ({})…",
            value_text(raw.get("reason").unwrap_or(&Value::Null))
        ),
        "auto_compaction_end" => {
            // the transcript notice already reports before→after; only a failure is news here
            let failed = truthy(raw.get("aborted").unwrap_or(&Value::Bool(false)))
                || truthy(raw.get("errorMessage").unwrap_or(&Value::Null));
            if !failed {
                return String::new();
            }
            let reason = match raw.get("errorMessage") {
                Some(value) if truthy(value) => value_text(value),
                _ => "aborted".to_string(),
            };
            format!("🗜️ compaction failed: {reason}")
        }
        _ => String::new(),
    }
}

/// What the agent was started with, which is what decides whether anything asks.
pub fn approval_gate(agent: &super::ChatAgent) -> String {
    if agent.yolo() {
        return "yolo · nothing asks".to_string();
    }
    let approval_mode = agent.config().str("agent", "approval_mode", "write");
    if agent.mode() == "plan" {
        return "always-ask · reads only (plan mode)".to_string();
    }
    let policy = approval_policy(agent.config());
    if policy == "allow" {
        return format!("{approval_mode} · auto-allow · nothing asks");
    }
    if policy == "deny" {
        return format!("{approval_mode} · auto-deny");
    }
    let timeout = agent.config().f64("approval", "timeout", PERMISSION_TIMEOUT);
    format!("{approval_mode} · asks · {timeout:.0}s")
}

/// The agent's state as every card shows it: the start banner, /new and /status read the same rows,
/// so the three never disagree on what the chat is running.
pub fn agent_rows(agent: &super::ChatAgent) -> Vec<(String, String)> {
    let options = agent.options();
    let session = agent.session_id();
    let model = options
        .pointer("/model/currentValue")
        .map(value_text)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "?".to_string());
    let thinking = options
        .pointer("/thinking/currentValue")
        .map(value_text)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "-".to_string());
    let short_session = if session.is_empty() {
        "-".to_string()
    } else {
        session.chars().take(8).collect()
    };
    let version = agent.agent_version();
    vec![
        (
            "agent".to_string(),
            format!("omp {}", if version.is_empty() { "?" } else { &version }),
        ),
        ("ompwire".to_string(), crate::update::running_version()),
        ("session".to_string(), short_session),
        ("model".to_string(), model),
        ("mode".to_string(), agent.mode()),
        ("thinking".to_string(), thinking),
        ("approval".to_string(), approval_gate(agent)),
        // SOUL.md is read when the agent starts, so an edit shows here before it takes effect
        ("persona".to_string(), persona_label(agent.config())),
        (
            "trace".to_string(),
            if agent.verbose() { "verbose" } else { "quiet" }.to_string(),
        ),
        // off by default; shown either way so a missing thinking block has a visible reason
        (
            "reasoning".to_string(),
            if agent.reasoning() {
                "on".to_string()
            } else {
                "off · /reasoning on".to_string()
            },
        ),
        (
            "advisor".to_string(),
            if agent.advisor() {
                "on".to_string()
            } else {
                "off · /advisor on".to_string()
            },
        ),
        ("busy".to_string(), agent.busy_mode()),
        ("mcp".to_string(), mcp_label(&mcp_server_names())),
        ("cwd".to_string(), agent.cwd()),
    ]
}

/// One readable row for /status and /usage, e.g. "124k / 1M (12%)".
pub fn context_line(used: i64, size: i64) -> String {
    if size <= 0 {
        return "unknown".to_string();
    }
    format!(
        "{} / {} ({}%)",
        tokens(Some(used)),
        tokens(Some(size)),
        used * 100 / size
    )
}

/// Why a job failed, from its own transcript: omp's lifecycle frame says only `failed`, while the
/// last assistant message records the provider error (a 429 limit, an auth error).
pub fn job_error(session_file: &str) -> String {
    use std::io::{Read, Seek, SeekFrom};
    if session_file.is_empty() {
        return String::new();
    }
    let path = crate::paths::expand(session_file);
    let Ok(mut handle) = std::fs::File::open(&path) else {
        return String::new();
    };
    let Ok(length) = handle.metadata().map(|meta| meta.len()) else {
        return String::new();
    };
    if handle
        .seek(SeekFrom::Start(length.saturating_sub(JOB_ERROR_TAIL)))
        .is_err()
    {
        return String::new();
    }
    let mut bytes = Vec::new();
    if handle.read_to_end(&mut bytes).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.split('\n').collect();
    for line in lines.iter().rev().take(50) {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(message) = entry.get("message").and_then(Value::as_object) else {
            continue;
        };
        let error = value_text(message.get("errorMessage").unwrap_or(&Value::Null));
        if !error.is_empty() {
            return error
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(240)
                .collect();
        }
    }
    String::new()
}

/// The job one `subagent_lifecycle` or `subagent_progress` frame reports on.
///
/// omp splits a job over two frame types: lifecycle says it started or ended, progress says what it
/// is doing. Each frame carries the job id and the call that spawned it; the fields a frame does not
/// carry stay empty and the engine keeps what the earlier frames said.
pub fn job_from_frame(raw: &Value) -> Option<JobCard> {
    let payload = raw.get("payload")?.as_object()?;
    let frame = value_text(raw.get("type").unwrap_or(&Value::Null));
    let parent = text_of(payload, "parentToolCallId");
    if frame == "subagent_lifecycle" {
        return Some(JobCard {
            name: text_of(payload, "id"),
            agent: text_of(payload, "agent"),
            status: text_of(payload, "status"),
            parent,
            detached: truthy(payload.get("detached").unwrap_or(&Value::Bool(false))),
            session_file: text_of(payload, "sessionFile"),
            task: one_line(payload.get("description"), 160),
            ..JobCard::default()
        });
    }
    if frame != "subagent_progress" {
        return None;
    }
    let progress = payload.get("progress")?.as_object()?;
    let recent: Vec<&Map<String, Value>> = progress
        .get("recentTools")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default();
    let last = recent.last().copied();
    let last_tool = match last.and_then(|entry| entry.get("tool")) {
        Some(tool) if truthy(tool) => tool_call_line(tool, last.map(|e| text_of(e, "args"))),
        _ => String::new(),
    };
    let current_tool = match progress.get("currentTool") {
        Some(tool) if truthy(tool) => {
            tool_call_line(tool, Some(text_of(progress, "currentToolArgs")))
        }
        _ => String::new(),
    };
    let intent = if current_tool.is_empty() {
        String::new()
    } else {
        text_of(progress, "currentToolIntent")
    };
    let intent = if intent.is_empty() {
        text_of(progress, "lastIntent")
    } else {
        intent
    };
    let agent = {
        let named = text_of(progress, "agent");
        if named.is_empty() {
            text_of(payload, "agent")
        } else {
            named
        }
    };
    let model = {
        let resolved = text_of(progress, "resolvedModel");
        if resolved.is_empty() {
            text_of(progress, "resolvedModelIdentity")
        } else {
            resolved
        }
    };
    let task = {
        let assignment = text_of(payload, "assignment");
        if assignment.is_empty() {
            one_line(payload.get("task"), 160)
        } else {
            one_line(payload.get("assignment"), 160)
        }
    };
    Some(JobCard {
        name: text_of(progress, "id"),
        agent,
        model,
        status: text_of(progress, "status"),
        last_intent: clip(
            &intent.split_whitespace().collect::<Vec<_>>().join(" "),
            1,
            TOOL_LINE_WIDTH,
        ),
        last_tool: if current_tool.is_empty() {
            last_tool
        } else {
            current_tool.clone()
        },
        tool_count: int_value(progress.get("toolCount")),
        duration_ms: int_value(progress.get("durationMs")),
        current_since_ms: if current_tool.is_empty() {
            0
        } else {
            int_value(progress.get("currentToolStartMs"))
        },
        current_tool,
        parent,
        detached: truthy(payload.get("detached").unwrap_or(&Value::Bool(false))),
        session_file: text_of(payload, "sessionFile"),
        error: String::new(),
        task,
        thinking: text_of(progress, "resolvedThinkingLevel"),
        requests: int_value(progress.get("requests")),
        tokens: int_value(progress.get("tokens")),
        cost: float_value(progress.get("cost")),
    })
}

fn tool_call_line(tool: &Value, args: Option<String>) -> String {
    let name = value_text(tool);
    let args = clip(
        &args.unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" "),
        1,
        TOOL_LINE_WIDTH - 20,
    );
    if args.is_empty() {
        name
    } else {
        format!("{name}: {args}")
    }
}

fn text_of(map: &Map<String, Value>, key: &str) -> String {
    value_text(map.get(key).unwrap_or(&Value::Null))
}

fn one_line(value: Option<&Value>, width: usize) -> String {
    let text = value.map(value_text).unwrap_or_default();
    clip(
        &text.split_whitespace().collect::<Vec<_>>().join(" "),
        1,
        width,
    )
}

/// `int(value)` with Python's tolerance for strings and nulls.
pub fn int_value(value: Option<&Value>) -> i64 {
    match value {
        None | Some(Value::Null) => 0,
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|float| float as i64))
            .unwrap_or(0),
        Some(Value::Bool(flag)) => i64::from(*flag),
        Some(Value::String(text)) => text.trim().parse::<i64>().unwrap_or(0),
        Some(_) => 0,
    }
}

fn float_value(value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Number(number)) => number.as_f64().unwrap_or(0.0),
        Some(Value::String(text)) => text.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// The advisor's notes from one `advisor` frame, clipped the way the card shows them.
pub fn advisor_notes(raw: &Value) -> Vec<AdvisorNote> {
    let notes = raw
        .get("notes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    notes
        .into_iter()
        .filter_map(|note| {
            let note = note.as_object()?.clone();
            let text = clip(
                value_text(note.get("note").unwrap_or(&Value::Null)).trim(),
                40,
                ADVISOR_CHARS,
            );
            if text.trim().is_empty() {
                return None;
            }
            let severity = value_text(note.get("severity").unwrap_or(&Value::Null));
            Some(AdvisorNote {
                severity: if severity.is_empty() {
                    "note".to_string()
                } else {
                    severity
                },
                note: text,
            })
        })
        .collect()
}

/// The todo list from one `plan` frame, cleaned the way the checklist shows it.
pub fn plan_items(raw: &Value) -> Vec<crate::tg_html::PlanItem> {
    let entries = raw
        .get("entries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    entries
        .into_iter()
        .filter_map(|entry| {
            let entry = entry.as_object()?.clone();
            let content = value_text(entry.get("content").unwrap_or(&Value::Null))
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if content.is_empty() {
                return None;
            }
            let status = value_text(entry.get("status").unwrap_or(&Value::Null));
            Some(crate::tg_html::PlanItem {
                content,
                status: if status.is_empty() {
                    "pending".to_string()
                } else {
                    status
                },
            })
        })
        .collect()
}

/// The size a transcript entry's timestamp is shown at.
pub fn at_wib(iso: &str) -> String {
    wib_time(iso)
}

/// Log one agent failure at the level its cause deserves.
pub fn log_agent_error(label: &str, action: &str, exc: &AgentError) {
    warn!("{action} failed chat={label}: {exc}");
}
