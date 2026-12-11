//! Telegram HTML formatting: cards, tool blocks, help and schedule run cards.
//!
//! Every string produced here is Telegram HTML (`esc` for values, `<pre>` grids for alignment).
//! It exists so the rest of the code can stay platform-neutral.
//!
//! The job-card types live here too: they are the plain data the engine fills in and every surface
//! renders, so the renderer that owns their text also owns their shape.

use serde_json::Value;

use crate::format::{TOOL_LINE_WIDTH, clip, tokens};

/// One tool call as the turn saw it, ready for the surface to render.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolTrace {
    pub kind: String,
    pub title: String,
    pub command: String,
    pub output: String,
    pub status: String,
    pub subagent: String,
    pub steps: Vec<String>,
    pub brief: String,
    /// omp's name for it (bash, wait, todo, …); `kind` is the fallback class
    pub tool: String,
}

/// One entry of the agent's todo list; status is pending, in_progress or completed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlanItem {
    pub content: String,
    pub status: String,
}

/// A tool call omp moved to the background (`async`): its card, from start to end.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BackgroundJob {
    pub job_id: String,
    pub command: String,
    /// on the engine's clock
    pub began: f64,
    pub state: String,
    pub output: String,
    pub wall_ms: i64,
}

impl BackgroundJob {
    /// A job starts running; Python's dataclass default is the only field that is not an argument.
    pub fn new(job_id: impl Into<String>, command: impl Into<String>, began: f64) -> BackgroundJob {
        BackgroundJob {
            job_id: job_id.into(),
            command: command.into(),
            began,
            state: "running".to_string(),
            output: String::new(),
            wall_ms: 0,
        }
    }
}

/// One subagent the `task` tool spawned, as the chat's own card shows it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JobCard {
    pub name: String,
    pub agent: String,
    pub model: String,
    pub status: String,
    pub last_intent: String,
    pub last_tool: String,
    pub tool_count: i64,
    pub duration_ms: i64,
    /// the call in flight and when it began: omp's durationMs stops while one long call runs
    pub current_tool: String,
    pub current_since_ms: i64,
    /// the `task` call that spawned it: one summary card per call
    pub parent: String,
    /// a background agent, which can outlive the turn that spawned it
    pub detached: bool,
    /// the job's own transcript; the reason it failed is written there
    pub session_file: String,
    pub error: String,
    /// what the parent asked it to do: the assignment, else the task description
    pub task: String,
    pub thinking: String,
    pub requests: i64,
    pub tokens: i64,
    pub cost: f64,
}

/// One note of the advisor model, as the chat shows it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AdvisorNote {
    pub severity: String,
    pub note: String,
}

/// One group of the command list: a heading, then `command` with its description.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HelpSection {
    pub heading: String,
    pub items: Vec<(String, String)>,
}

pub(crate) const JOB_FINAL: [&str; 3] = ["completed", "failed", "aborted"];

fn is_final(status: &str) -> bool {
    JOB_FINAL.contains(&status)
}

/// Python's `html.escape(..., quote=False)`, and the `str()` every caller fed it.
pub fn esc(value: impl std::fmt::Display) -> String {
    let text = value.to_string();
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
    }
    out
}

fn text_len(text: &str) -> usize {
    text.chars().count()
}

/// Monospace, column-aligned key/value block.
pub fn grid(rows: impl IntoIterator<Item = (String, String)>) -> String {
    let pairs: Vec<(String, String)> = rows
        .into_iter()
        .filter(|(_key, value)| !value.is_empty())
        .collect();
    if pairs.is_empty() {
        return String::new();
    }
    let width = pairs
        .iter()
        .map(|(key, _)| text_len(key))
        .max()
        .unwrap_or(0);
    let body = pairs
        .iter()
        .map(|(key, value)| {
            let mut padded = key.clone();
            padded.extend(std::iter::repeat_n(' ', width - text_len(key)));
            format!("{padded}  {value}")
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("<pre>{}</pre>", esc(body))
}

/// A status card: title line, aligned grid, optional footer.
pub fn card(
    title: &str,
    subtitle: &str,
    rows: impl IntoIterator<Item = (String, String)>,
    footer: &str,
) -> String {
    let mut parts = vec![format!("<b>{}</b>", esc(title))];
    if !subtitle.is_empty() {
        parts[0].push_str(&format!(" · <i>{}</i>", esc(subtitle)));
    }
    let block = grid(rows);
    if !block.is_empty() {
        parts.push(block);
    }
    if !footer.is_empty() {
        parts.push(format!("<i>{}</i>", esc(footer)));
    }
    parts.join("\n")
}

/// Config-change notice: one line, old value struck through to the new one.
pub fn change(label: &str, old: &str, new: &str, note: &str) -> String {
    let line = format!(
        "⚙️ <b>{}</b>  <s>{}</s> → <code>{}</code>",
        esc(label),
        esc(old),
        esc(new)
    );
    if note.is_empty() {
        line
    } else {
        format!("{line}\n<i>{}</i>", esc(note))
    }
}

fn display(value: Option<&Value>) -> String {
    match value {
        None => "0".to_string(),
        Some(Value::Null) => "0".to_string(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

/// omp's SessionStats as card rows: messages, tool calls, tokens, cost, context.
pub fn stats_rows(stats: &Value) -> Vec<(String, String)> {
    let counts = match stats.get("tokens") {
        Some(value) if truthy(value) => value.clone(),
        _ => Value::Null,
    };
    let count = |name: &str| counts.get(name).and_then(Value::as_i64);
    let mut rows = vec![
        (
            "messages".to_string(),
            format!(
                "{} you · {} agent · {} total",
                display(stats.get("userMessages")),
                display(stats.get("assistantMessages")),
                display(stats.get("totalMessages"))
            ),
        ),
        (
            "tools".to_string(),
            format!("{} calls", display(stats.get("toolCalls"))),
        ),
        (
            "tokens".to_string(),
            format!(
                "in {} · out {}",
                tokens(count("input")),
                tokens(count("output"))
            ),
        ),
        (
            "cache".to_string(),
            format!(
                "{} read · {} written",
                tokens(count("cacheRead")),
                tokens(count("cacheWrite"))
            ),
        ),
        ("total".to_string(), tokens(count("total"))),
    ];
    if let Some(cost) = stats.get("cost").and_then(Value::as_f64) {
        rows.push(("cost".to_string(), format!("${cost:.4}")));
    }
    if let Some(premium) = stats.get("premiumRequests").filter(|value| truthy(value)) {
        rows.push((
            "premium".to_string(),
            format!("{} requests", display(Some(premium))),
        ));
    }
    let usage = match stats.get("contextUsage") {
        Some(value) if truthy(value) => value,
        _ => &Value::Null,
    };
    if let Some(window) = usage.get("contextWindow").filter(|value| truthy(value)) {
        let used = usage.get("tokens").and_then(Value::as_i64).unwrap_or(0);
        let window = window.as_i64().unwrap_or(1).max(1);
        rows.push((
            "context".to_string(),
            format!(
                "{} / {} ({}%)",
                tokens(Some(used)),
                tokens(Some(window)),
                used * 100 / window
            ),
        ));
    }
    rows
}

/// Python truthiness for a JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// What the tool is for, at a glance; anything not listed is a plugin or MCP tool.
const TOOL_ICONS: &[(&str, &str)] = &[
    ("bash", "💻"),
    ("eval", "🐍"),
    ("read", "📖"),
    ("write", "✍️"),
    ("edit", "✏️"),
    ("delete", "🗑️"),
    ("move", "📦"),
    ("grep", "🔍"),
    ("glob", "🔍"),
    ("find", "🔍"),
    ("ast_grep", "🔍"),
    ("ast_edit", "🧬"),
    ("lsp", "🧭"),
    ("web_search", "🌐"),
    ("fetch", "🌐"),
    ("browser", "🌐"),
    ("github", "🐙"),
    ("task", "🤖"),
    ("subagent", "🤖"),
    ("wait", "⏳"),
    ("todo", "📋"),
    ("ask", "❓"),
    ("debug", "🐞"),
    ("checkpoint", "📍"),
    ("rewind", "⏪"),
    ("recall", "🧠"),
    ("retain", "🧠"),
    ("reflect", "🧠"),
    ("memory_edit", "🧠"),
    ("learn", "🎓"),
    ("manage_skill", "🎓"),
    ("security_scan", "🛡️"),
    ("image", "🖼️"),
    ("ida", "🔬"),
    ("computer", "🖱️"),
];

pub fn tool_icon(tool: &str) -> &'static str {
    if tool.starts_with("mcp__") {
        return "🔌";
    }
    TOOL_ICONS
        .iter()
        .find(|(name, _)| *name == tool)
        .map_or("🔧", |(_, icon)| icon)
}

/// An MCP tool arrives as mcp__<server>_<tool>; the reader wants server and tool.
pub fn tool_label(tool: &str) -> &str {
    tool.strip_prefix("mcp__").unwrap_or(tool)
}

/// One tool call as a fenced block: the command and its output in one `<pre>`.
///
/// One argument per field of the trace it draws, so a surface hands over what the wire carried.
#[allow(clippy::too_many_arguments)]
pub fn tool_block(
    tool: &str,
    title: &str,
    command: &str,
    output: &str,
    status: &str,
    subagent: &str,
    steps: &[String],
    brief: &str,
) -> String {
    let tool = if tool.is_empty() { "tool" } else { tool };
    let mut head = format!("{} <code>{}</code>", tool_icon(tool), esc(tool_label(tool)));
    if status == "in_progress" {
        head.push_str(" · <i>running</i>");
    } else if !status.is_empty() && status != "completed" && status != "pending" {
        head.push_str(&format!(" · <i>{}</i>", esc(status)));
    }

    let width = TOOL_LINE_WIDTH + 40;
    let mut lines: Vec<String> = Vec::new();
    let command_lines: Vec<&str> = command.lines().collect();
    if !command.is_empty() {
        // inside a fence the command can keep its line breaks, so a heredoc or a chained pipeline
        // stays readable instead of collapsing into one long line
        let head_lines = &command_lines[..command_lines.len().min(6)];
        lines.push(format!("$ {}", clip(head_lines[0], 1, width)));
        for line in &head_lines[1..] {
            lines.push(format!("  {}", clip(line, 1, width)));
        }
        if command_lines.len() > 6 {
            lines.push("  …".to_string());
        }
    } else if !title.is_empty() {
        lines.push(clip(title, 1, width));
    }
    if !subagent.is_empty() {
        lines.push(clip(&format!("subagent: {subagent}"), 1, width));
    }
    if !brief.is_empty() {
        lines.push(clip(&format!("task: {brief}"), 1, width));
    }
    let tail_start = steps.len().saturating_sub(4);
    for step in &steps[tail_start..] {
        lines.push(clip(&format!("  · {step}"), 1, width));
    }
    if !output.trim().is_empty() {
        lines.push(clip(output, 8, TOOL_LINE_WIDTH));
    }
    if lines.is_empty() {
        // a status-only update (a background job's pulse) has no command or output of its own. The
        // status becomes the body, alone: repeating it in the head as well put the same words twice
        // in one card.
        let body = clip(
            if status.is_empty() {
                "working…"
            } else {
                status
            },
            1,
            width,
        );
        let bare = format!("{} <code>{}</code>", tool_icon(tool), esc(tool_label(tool)));
        return format!("{bare}\n<pre>{}</pre>", esc(body));
    }
    format!("{head}\n<pre>{}</pre>", esc(lines.join("\n")))
}

/// The agent's todo list: done items struck through, the current one in bold.
pub fn plan_card(items: &[PlanItem]) -> String {
    let done = items
        .iter()
        .filter(|item| item.status == "completed")
        .count();
    let mut lines = vec![format!(
        "📋 <b>Todo</b> · <i>{done}/{} done</i>",
        items.len()
    )];
    for item in items {
        let mut text = esc(&item.content);
        if item.status == "completed" {
            text = format!("<s>{text}</s>");
        } else if item.status == "in_progress" {
            text = format!("<b>{text}</b>");
        }
        let mark = match item.status.as_str() {
            "completed" => "☑️",
            "in_progress" => "▶️",
            _ => "⬜",
        };
        lines.push(format!("{mark} {text}"));
    }
    lines.join("\n")
}

/// The card that opens a `task` call: one row per job with its task, then the totals.
pub fn job_group(group: &[JobCard], spawned: i64) -> String {
    let word = if spawned == 1 { "agent" } else { "agents" };
    let background = if group.iter().any(|card| card.detached) {
        "background "
    } else {
        ""
    };
    let mut lines: Vec<String> = Vec::new();
    for card in group {
        lines.push(job_row(card));
        if !card.task.is_empty() {
            lines.push(format!("  {}", card.task));
        }
    }
    let totals = group_totals(group);
    if !totals.is_empty() {
        lines.push(String::new());
        lines.push(totals);
    }
    format!(
        "🤖 <b>subagent</b> (spawned {spawned} {background}{word})\n<pre>{}</pre>",
        esc(lines.join("\n"))
    )
}

/// One subagent as a card of its own: what it is, what it last did, how it is doing.
pub fn job_block(card: &JobCard) -> String {
    let details = job_details(card);
    let width = details
        .iter()
        .map(|(label, _)| text_len(label))
        .max()
        .unwrap_or(0);
    let body = details
        .iter()
        .map(|(label, value)| {
            let mut padded = label.clone();
            padded.extend(std::iter::repeat_n(' ', width - text_len(label)));
            format!("{padded}  {value}")
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "🤖 <b>subagent</b> - {} · <i>{}</i>\n<pre>{}</pre>",
        esc(&card.name),
        esc(job_line(card)),
        esc(body)
    )
}

/// The advisor model's notes on the turn, one block each with its severity.
pub fn advisor_block(notes: &[AdvisorNote]) -> String {
    let mut parts = vec!["⚖️ <b>advisor</b>".to_string()];
    for note in notes {
        parts.push(format!(
            "{} <i>{}</i>\n<pre>{}</pre>",
            severity_mark(&note.severity),
            esc(&note.severity),
            esc(&note.note)
        ));
    }
    parts.join("\n")
}

/// Grouped command list: heading, then `command` with its description.
pub fn help_sections(sections: &[HelpSection]) -> String {
    let mut out: Vec<String> = Vec::new();
    for section in sections {
        out.push(format!("<b>{}</b>", esc(&section.heading)));
        for (name, description) in &section.items {
            out.push(format!("/{name} · <i>{}</i>", esc(description)));
        }
        out.push(String::new());
    }
    out.join("\n").trim_end().to_string()
}

/// One scheduled run, as the chat should see it.
///
/// A bare "schedule · name" line above an unformatted answer reads like a log tail. The same turn
/// shown as a card, with what it cost and what it touched, is something worth waking up to.
pub fn run_card(
    title: &str,
    when: &str,
    status: &str,
    rows: impl IntoIterator<Item = (String, String)>,
    body_html: &str,
    footer: &str,
) -> String {
    let mut parts = vec![format!(
        "🗓️ <b>{}</b> · <i>{}</i> · {status}",
        esc(title),
        esc(when)
    )];
    let block = grid(rows);
    if !block.is_empty() {
        parts.push(block);
    }
    if !body_html.trim().is_empty() {
        parts.push(body_html.trim().to_string());
    }
    if !footer.is_empty() {
        parts.push(format!("<i>{}</i>", esc(footer)));
    }
    parts.join("\n\n")
}

/// A status badge that survives being read at a glance.
pub fn run_status(ok: bool, word: &str) -> String {
    format!("{} <b>{}</b>", if ok { "✅" } else { "⛔" }, esc(word))
}

/// Clamp a page index and slice it; page is zero-based here.
pub fn paginate<T: Clone>(items: &[T], page: i64, per_page: usize) -> (Vec<T>, i64, i64) {
    assert!(per_page > 0, "per_page must not be zero");
    let per_page_i = per_page as i64;
    let pages = std::cmp::max(1, (items.len() as i64 + per_page_i - 1) / per_page_i);
    let page = std::cmp::max(0, std::cmp::min(page, pages - 1));
    let start = (page * per_page_i) as usize;
    let end = std::cmp::min(start + per_page, items.len());
    let window = if start < end {
        items[start..end].to_vec()
    } else {
        Vec::new()
    };
    (window, page, pages)
}

/// Inline keyboard rows, two buttons each.
pub fn two_columns<T>(buttons: Vec<T>) -> Vec<Vec<T>> {
    let mut rows = Vec::new();
    let mut buttons: std::collections::VecDeque<T> = buttons.into();
    while !buttons.is_empty() {
        let take = buttons.len().min(2);
        rows.push(buttons.drain(..take).collect());
    }
    rows
}

/// A background job as the tool card every surface already draws: the command, its newest output,
/// and in the status how long it has run or how it ended.
pub fn background_trace(job: &BackgroundJob, now: f64) -> ToolTrace {
    let elapsed = ((now - job.began) * 1000.0) as i64;
    let status = if job.state == "running" {
        format!("{} · running · {}", job.job_id, job_duration(elapsed))
    } else {
        let word = if job.state == "completed" {
            "done"
        } else {
            job.state.as_str()
        };
        let wall = if job.wall_ms != 0 {
            job.wall_ms
        } else {
            ((now - job.began) * 1000.0) as i64
        };
        format!("{} · {word} · {}", job.job_id, job_duration(wall))
    };
    // omp appends the wall time to the last output; the status line already says it
    let lines: Vec<&str> = job
        .output
        .trim_end()
        .split('\n')
        .filter(|line| !line.starts_with("Wall time:"))
        .collect();
    // What a silent job cannot say for itself, the card says: the command it runs (one line, the
    // call's own card may have scrolled away) and the newest lines it printed.
    let command = if job.command.trim().is_empty() {
        String::new()
    } else {
        job.command
            .split('\n')
            .next()
            .unwrap_or("")
            .chars()
            .take(60)
            .collect()
    };
    let start = lines.len().saturating_sub(3);
    ToolTrace {
        kind: "bash".to_string(),
        tool: "bash".to_string(),
        command,
        output: lines[start..].join("\n").trim_end().to_string(),
        status,
        ..ToolTrace::default()
    }
}

/// The tool behind a call: omp's own name when it sent one, else a safe guess.
pub fn tool_name(kind: &str, raw_input: &Value, named: &str) -> String {
    let path = raw_input
        .get("path")
        .filter(|value| truthy(value))
        .map(|value| match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        })
        .unwrap_or_default();
    if let Some(rest) = path.strip_prefix("xd://") {
        // a device runs through read or write; the device says what happened, "write" does not
        let name = rest.split('/').next().unwrap_or("");
        return if name.is_empty() {
            "device".to_string()
        } else {
            name.to_string()
        };
    }
    if !named.is_empty() {
        return named.to_string();
    }
    if raw_input.get("tasks").is_some_and(truthy) {
        return "task".to_string();
    }
    match kind {
        "think" => "todo".to_string(),
        "fetch" => "web_search".to_string(),
        "" => "tool".to_string(),
        other => other.to_string(),
    }
}

/// The word a card shows for a job's state.
pub fn job_status(status: &str) -> String {
    match status {
        "" | "started" => "running".to_string(),
        "completed" => "✅ done".to_string(),
        "failed" => "⛔ failed".to_string(),
        "aborted" => "⛔ aborted".to_string(),
        other => other.to_string(),
    }
}

/// How long a job has run, in the shape a card shows it: 42s, 1m20s, 1h05m.
pub fn job_duration(ms: i64) -> String {
    let elapsed = std::cmp::max(0, ms);
    if elapsed < 1000 {
        // a job that has just started reports a few hundred ms; "0s" reads like a bug
        return if elapsed == 0 {
            "0s".to_string()
        } else {
            "<1s".to_string()
        };
    }
    let total = elapsed / 1000;
    let hours = total / 3600;
    let rest = total % 3600;
    let minutes = rest / 60;
    let seconds = rest % 60;
    if hours != 0 {
        return format!("{hours}h{minutes:02}m");
    }
    if minutes != 0 {
        return format!("{minutes}m{seconds:02}s");
    }
    format!("{seconds}s")
}

fn plural(count: i64, word: &str) -> String {
    format!("{count} {word}{}", if count > 1 { "s" } else { "" })
}

/// The status line of a job card: running · 1m20s · 3 tools, or how it ended, with the reason when
/// it failed (a "failed" with nothing after it sends the person digging).
pub fn job_line(card: &JobCard) -> String {
    if is_final(&card.status) {
        let status = job_status(&card.status);
        return if card.error.is_empty() {
            status
        } else {
            format!("{status} · {}", card.error)
        };
    }
    let mut parts = vec![job_status(&card.status)];
    if card.duration_ms != 0 {
        parts.push(job_duration(card.duration_ms));
    }
    if card.tool_count != 0 {
        parts.push(plural(card.tool_count, "tool"));
    }
    parts.join(" · ")
}

/// What the job last did: what it was for, then the call behind it. A job that has not called a tool
/// yet says so, so every card has the line the person looks for.
pub fn job_action(card: &JobCard) -> String {
    let done = [card.last_intent.as_str(), card.last_tool.as_str()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    if !done.is_empty() {
        return done;
    }
    if is_final(&card.status) {
        "none".to_string()
    } else {
        "starting…".to_string()
    }
}

/// One line of the summary card: name · agent type · status, how long, how many tools.
pub fn job_row(card: &JobCard) -> String {
    let agent = if card.agent.is_empty() {
        "task"
    } else {
        card.agent.as_str()
    };
    let mut parts = vec![card.name.clone(), agent.to_string(), job_line(card)];
    if is_final(&card.status) && card.tool_count != 0 {
        parts.push(plural(card.tool_count, "tool"));
    }
    parts.join(" · ")
}

/// The mark an advisor note carries in the chat, by how much it should weigh.
pub fn severity_mark(severity: &str) -> &'static str {
    match severity {
        "blocker" => "🛑",
        "concern" => "⚠️",
        "nit" => "💡",
        _ => "📝",
    }
}

/// What a job has spent so far: requests, tokens, cost. Empty until omp reports any.
pub fn job_usage(card: &JobCard) -> String {
    let mut parts: Vec<String> = Vec::new();
    if card.requests != 0 {
        parts.push(plural(card.requests, "request"));
    }
    if card.tokens != 0 {
        parts.push(format!("{} tokens", tokens(Some(card.tokens))));
    }
    if card.cost != 0.0 {
        parts.push(format!("${:.2}", card.cost));
    }
    parts.join(" · ")
}

/// The labelled lines of a job card, below its title and status. A line with nothing to say is left
/// out, so a job that has just started does not show empty labels.
pub fn job_details(card: &JobCard) -> Vec<(String, String)> {
    let mut model = if card.model.is_empty() {
        "?".to_string()
    } else {
        card.model.clone()
    };
    if !card.thinking.is_empty() && !model.contains(&card.thinking) {
        model.push_str(&format!(" · thinking {}", card.thinking));
    }
    let rows = [
        ("Task", card.task.clone()),
        (
            "Type",
            if card.agent.is_empty() {
                "task".to_string()
            } else {
                card.agent.clone()
            },
        ),
        ("Model", model),
        ("Usage", job_usage(card)),
        ("Last action", job_action(card)),
    ];
    rows.into_iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(label, value)| (label.to_string(), value))
        .collect()
}

/// The summary card's footer: how many jobs run, ended, failed, and what they spent.
pub fn group_totals(group: &[JobCard]) -> String {
    let running = group.iter().filter(|card| !is_final(&card.status)).count() as i64;
    let done = group
        .iter()
        .filter(|card| card.status == "completed")
        .count() as i64;
    let failed = group.len() as i64 - running - done;
    let mut parts: Vec<String> = Vec::new();
    if running != 0 {
        parts.push(format!("{running} running"));
    }
    if done != 0 {
        parts.push(format!("{done} done"));
    }
    if failed != 0 {
        parts.push(format!("{failed} failed"));
    }
    let used: i64 = group.iter().map(|card| card.tool_count).sum();
    if used != 0 {
        parts.push(plural(used, "tool"));
    }
    let spent: i64 = group.iter().map(|card| card.tokens).sum();
    if spent != 0 {
        parts.push(format!("{} tokens", tokens(Some(spent))));
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    /// Every case captured from the Python implementation: the same inputs, the exact output.
    const PYTHON_CASES: &str = r####"[
 {
  "label": "grid pads labels and escapes values",
  "fn": "grid",
  "args": {
   "rows": [
    [
     "cwd",
     "/home/you"
    ],
    [
     "model",
     "a<b"
    ],
    [
     "empty",
     ""
    ]
   ]
  },
  "expected": "<pre>cwd    /home/you\nmodel  a&lt;b</pre>"
 },
 {
  "label": "grid drops every empty row",
  "fn": "grid",
  "args": {
   "rows": [
    [
     "a",
     ""
    ]
   ]
  },
  "expected": ""
 },
 {
  "label": "card with subtitle and footer",
  "fn": "card",
  "args": {
   "title": "🟢 ompwire",
   "subtitle": "0.1.0",
   "rows": [
    [
     "agent",
     "omp 18.12.6"
    ]
   ],
   "footer": "footer"
  },
  "expected": "<b>🟢 ompwire</b> · <i>0.1.0</i>\n<pre>agent  omp 18.12.6</pre>\n<i>footer</i>"
 },
 {
  "label": "card without subtitle rows or footer",
  "fn": "card",
  "args": {
   "title": "🔴 ompwire stopping",
   "subtitle": "",
   "rows": [],
   "footer": ""
  },
  "expected": "<b>🔴 ompwire stopping</b>"
 },
 {
  "label": "card escapes its title",
  "fn": "card",
  "args": {
   "title": "a<b",
   "subtitle": "c&d",
   "rows": [],
   "footer": "e>f"
  },
  "expected": "<b>a&lt;b</b> · <i>c&amp;d</i>\n<i>e&gt;f</i>"
 },
 {
  "label": "change with a note",
  "fn": "change",
  "args": {
   "label": "model",
   "old": "old/model",
   "new": "new/model",
   "note": "note"
  },
  "expected": "⚙️ <b>model</b>  <s>old/model</s> → <code>new/model</code>\n<i>note</i>"
 },
 {
  "label": "change without a note",
  "fn": "change",
  "args": {
   "label": "yolo",
   "old": "off",
   "new": "on",
   "note": ""
  },
  "expected": "⚙️ <b>yolo</b>  <s>off</s> → <code>on</code>"
 },
 {
  "label": "tool block fences command and output together",
  "fn": "tool_block",
  "args": {
   "tool": "execute",
   "title": "",
   "command": "ls -1 | head -2",
   "output": "a\nb",
   "status": "completed",
   "subagent": "",
   "steps": [],
   "brief": ""
  },
  "expected": "🔧 <code>execute</code>\n<pre>$ ls -1 | head -2\na\nb</pre>"
 },
 {
  "label": "tool block keeps multiline commands readable",
  "fn": "tool_block",
  "args": {
   "tool": "execute",
   "title": "",
   "command": "python3 - <<'PY'\nprint(1)\nPY",
   "output": "",
   "status": "",
   "subagent": "",
   "steps": [],
   "brief": ""
  },
  "expected": "🔧 <code>execute</code>\n<pre>$ python3 - &lt;&lt;'PY'\n  print(1)\n  PY</pre>"
 },
 {
  "label": "tool block escapes html in output",
  "fn": "tool_block",
  "args": {
   "tool": "execute",
   "title": "",
   "command": "echo '<b>'",
   "output": "<b>x</b>",
   "status": "",
   "subagent": "",
   "steps": [],
   "brief": ""
  },
  "expected": "🔧 <code>execute</code>\n<pre>$ echo '&lt;b&gt;'\n&lt;b&gt;x&lt;/b&gt;</pre>"
 },
 {
  "label": "tool block names the subagent",
  "fn": "tool_block",
  "args": {
   "tool": "other",
   "title": "Reading note.txt via subagent",
   "command": "",
   "output": "",
   "status": "in_progress",
   "subagent": "ReadNote (sonic)",
   "steps": [],
   "brief": ""
  },
  "expected": "🔧 <code>other</code> · <i>running</i>\n<pre>Reading note.txt via subagent\nsubagent: ReadNote (sonic)</pre>"
 },
 {
  "label": "tool block with status only",
  "fn": "tool_block",
  "args": {
   "tool": "bash",
   "title": "",
   "command": "",
   "output": "",
   "status": "job-7 · running · 3s",
   "subagent": "",
   "steps": [],
   "brief": ""
  },
  "expected": "💻 <code>bash</code>\n<pre>job-7 · running · 3s</pre>"
 },
 {
  "label": "tool block with a failure status",
  "fn": "tool_block",
  "args": {
   "tool": "bash",
   "title": "Deploy",
   "command": "",
   "output": "boom",
   "status": "failed",
   "subagent": "",
   "steps": [],
   "brief": "ship it"
  },
  "expected": "💻 <code>bash</code> · <i>failed</i>\n<pre>Deploy\ntask: ship it\nboom</pre>"
 },
 {
  "label": "tool block shows the last four steps",
  "fn": "tool_block",
  "args": {
   "tool": "read",
   "title": "",
   "command": "",
   "output": "",
   "status": "",
   "subagent": "",
   "steps": [
    "s1",
    "s2",
    "s3",
    "s4",
    "s5"
   ],
   "brief": ""
  },
  "expected": "📖 <code>read</code>\n<pre>  · s2\n  · s3\n  · s4\n  · s5</pre>"
 },
 {
  "label": "tool block names an mcp tool",
  "fn": "tool_block",
  "args": {
   "tool": "mcp__honcho_recall",
   "title": "",
   "command": "",
   "output": "",
   "status": "",
   "subagent": "",
   "steps": [],
   "brief": ""
  },
  "expected": "🔌 <code>honcho_recall</code>\n<pre>working…</pre>"
 },
 {
  "label": "tool block falls back to the word tool",
  "fn": "tool_block",
  "args": {
   "tool": "",
   "title": "",
   "command": "",
   "output": "",
   "status": "",
   "subagent": "",
   "steps": [],
   "brief": ""
  },
  "expected": "🔧 <code>tool</code>\n<pre>working…</pre>"
 },
 {
  "label": "tool block clips a long command line",
  "fn": "tool_block",
  "args": {
   "tool": "execute",
   "title": "",
   "command": "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
   "output": "",
   "status": "",
   "subagent": "",
   "steps": [],
   "brief": ""
  },
  "expected": "🔧 <code>execute</code>\n<pre>$ xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx…</pre>"
 },
 {
  "label": "tool block shows six command lines then an ellipsis",
  "fn": "tool_block",
  "args": {
   "tool": "execute",
   "title": "",
   "command": "cmd0\ncmd1\ncmd2\ncmd3\ncmd4\ncmd5\ncmd6\ncmd7\ncmd8",
   "output": "",
   "status": "",
   "subagent": "",
   "steps": [],
   "brief": ""
  },
  "expected": "🔧 <code>execute</code>\n<pre>$ cmd0\n  cmd1\n  cmd2\n  cmd3\n  cmd4\n  cmd5\n  …</pre>"
 },
 {
  "label": "tool block clips a long output",
  "fn": "tool_block",
  "args": {
   "tool": "execute",
   "title": "",
   "command": "",
   "output": "row 0\nrow 1\nrow 2\nrow 3\nrow 4\nrow 5\nrow 6\nrow 7\nrow 8\nrow 9\nrow 10\nrow 11",
   "status": "completed",
   "subagent": "",
   "steps": [],
   "brief": ""
  },
  "expected": "🔧 <code>execute</code>\n<pre>row 0\nrow 1\nrow 2\nrow 3\nrow 4\nrow 5\nrow 6\nrow 7\n… +4 more line(s)</pre>"
 },
 {
  "label": "plan card marks each state",
  "fn": "plan_card",
  "args": {
   "items": [
    {
     "content": "done one",
     "status": "completed"
    },
    {
     "content": "doing",
     "status": "in_progress"
    },
    {
     "content": "later",
     "status": "pending"
    }
   ]
  },
  "expected": "📋 <b>Todo</b> · <i>1/3 done</i>\n☑️ <s>done one</s>\n▶️ <b>doing</b>\n⬜ later"
 },
 {
  "label": "plan card with no items",
  "fn": "plan_card",
  "args": {
   "items": []
  },
  "expected": "📋 <b>Todo</b> · <i>0/0 done</i>"
 },
 {
  "label": "plan card escapes content",
  "fn": "plan_card",
  "args": {
   "items": [
    {
     "content": "a<b",
     "status": "pending"
    }
   ]
  },
  "expected": "📋 <b>Todo</b> · <i>0/1 done</i>\n⬜ a&lt;b"
 },
 {
  "label": "job block of a running job",
  "fn": "job_block",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "omniroute/coding-worker:xhigh",
    "status": "running",
    "last_intent": "Counting py files",
    "last_tool": "bash: find . -name '*.py'",
    "tool_count": 3,
    "duration_ms": 80000,
    "parent": "toolu_parent",
    "detached": true,
    "session_file": "",
    "error": "",
    "task": "count the python files",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": "🤖 <b>subagent</b> - CountPy · <i>running · 1m20s · 3 tools</i>\n<pre>Task         count the python files\nType         task\nModel        omniroute/coding-worker:xhigh\nLast action  Counting py files · bash: find . -name '*.py'</pre>"
 },
 {
  "label": "job block of a finished job",
  "fn": "job_block",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "omniroute/coding-worker:xhigh",
    "status": "completed",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 2,
    "duration_ms": 6562,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "count",
    "thinking": "xhigh",
    "requests": 2,
    "tokens": 7274,
    "cost": 0.25
   }
  },
  "expected": "🤖 <b>subagent</b> - CountPy · <i>✅ done</i>\n<pre>Task         count\nType         task\nModel        omniroute/coding-worker:xhigh\nUsage        2 requests · 7.27k tokens · $0.25\nLast action  none</pre>"
 },
 {
  "label": "job block of a failed job names the reason",
  "fn": "job_block",
  "args": {
   "card": {
    "name": "Boom",
    "agent": "task",
    "model": "",
    "status": "failed",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 1,
    "duration_ms": 0,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "429 rate limit",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": "🤖 <b>subagent</b> - Boom · <i>⛔ failed · 429 rate limit</i>\n<pre>Type         task\nModel        ?\nLast action  none</pre>"
 },
 {
  "label": "job group summary",
  "fn": "job_group",
  "args": {
   "group": [
    {
     "name": "CountPy",
     "agent": "task",
     "model": "omniroute/coding-worker:xhigh",
     "status": "running",
     "last_intent": "Counting py files",
     "last_tool": "bash: find . -name '*.py'",
     "tool_count": 3,
     "duration_ms": 80000,
     "parent": "toolu_parent",
     "detached": true,
     "session_file": "",
     "error": "",
     "task": "count the python files",
     "thinking": "",
     "requests": 0,
     "tokens": 0,
     "cost": 0.0
    },
    {
     "name": "Other",
     "agent": "task",
     "model": "",
     "status": "completed",
     "last_intent": "",
     "last_tool": "",
     "tool_count": 2,
     "duration_ms": 0,
     "parent": "",
     "detached": false,
     "session_file": "",
     "error": "",
     "task": "",
     "thinking": "",
     "requests": 0,
     "tokens": 1000,
     "cost": 0.0
    }
   ],
   "spawned": 2
  },
  "expected": "🤖 <b>subagent</b> (spawned 2 background agents)\n<pre>CountPy · task · running · 1m20s · 3 tools\n  count the python files\nOther · task · ✅ done · 2 tools\n\n1 running · 1 done · 5 tools · 1k tokens</pre>"
 },
 {
  "label": "job group of one agent",
  "fn": "job_group",
  "args": {
   "group": [
    {
     "name": "Solo",
     "agent": "task",
     "model": "",
     "status": "",
     "last_intent": "",
     "last_tool": "",
     "tool_count": 0,
     "duration_ms": 0,
     "parent": "",
     "detached": false,
     "session_file": "",
     "error": "",
     "task": "",
     "thinking": "",
     "requests": 0,
     "tokens": 0,
     "cost": 0.0
    }
   ],
   "spawned": 1
  },
  "expected": "🤖 <b>subagent</b> (spawned 1 agent)\n<pre>Solo · task · running\n\n1 running</pre>"
 },
 {
  "label": "job group without tasks",
  "fn": "job_group",
  "args": {
   "group": [
    {
     "name": "A",
     "agent": "task",
     "model": "",
     "status": "running",
     "last_intent": "",
     "last_tool": "",
     "tool_count": 0,
     "duration_ms": 0,
     "parent": "",
     "detached": false,
     "session_file": "",
     "error": "",
     "task": "",
     "thinking": "",
     "requests": 0,
     "tokens": 0,
     "cost": 0.0
    },
    {
     "name": "B",
     "agent": "task",
     "model": "",
     "status": "failed",
     "last_intent": "",
     "last_tool": "",
     "tool_count": 0,
     "duration_ms": 0,
     "parent": "",
     "detached": false,
     "session_file": "",
     "error": "",
     "task": "",
     "thinking": "",
     "requests": 0,
     "tokens": 0,
     "cost": 0.0
    }
   ],
   "spawned": 2
  },
  "expected": "🤖 <b>subagent</b> (spawned 2 agents)\n<pre>A · task · running\nB · task · ⛔ failed\n\n1 running · 1 failed</pre>"
 },
 {
  "label": "advisor notes carry a severity mark",
  "fn": "advisor_block",
  "args": {
   "notes": [
    {
     "severity": "blocker",
     "note": "this loses a file"
    },
    {
     "severity": "concern",
     "note": "a<b"
    },
    {
     "severity": "note",
     "note": "fine"
    }
   ]
  },
  "expected": "⚖️ <b>advisor</b>\n🛑 <i>blocker</i>\n<pre>this loses a file</pre>\n⚠️ <i>concern</i>\n<pre>a&lt;b</pre>\n📝 <i>note</i>\n<pre>fine</pre>"
 },
 {
  "label": "help sections group commands",
  "fn": "help_sections",
  "args": {
   "sections": [
    {
     "heading": "session",
     "items": [
      [
       "new",
       "start over"
      ],
      [
       "sessions",
       "list them"
      ]
     ]
    },
    {
     "heading": "info",
     "items": [
      [
       "help",
       "this list"
      ]
     ]
    }
   ]
  },
  "expected": "<b>session</b>\n/new · <i>start over</i>\n/sessions · <i>list them</i>\n\n<b>info</b>\n/help · <i>this list</i>"
 },
 {
  "label": "run card of a done run",
  "fn": "run_card",
  "args": {
   "title": "morning",
   "when": "every day at 07:00",
   "status": "✅ <b>done</b>",
   "rows": [
    [
     "took",
     "12.4s"
    ],
    [
     "sent to",
     "telegram · ephemeral"
    ]
   ],
   "body_html": "<b>All clear</b>",
   "footer": "20:20:00 WIB · 12.4s · morning"
  },
  "expected": "🗓️ <b>morning</b> · <i>every day at 07:00</i> · ✅ <b>done</b>\n\n<pre>took     12.4s\nsent to  telegram · ephemeral</pre>\n\n<b>All clear</b>\n\n<i>20:20:00 WIB · 12.4s · morning</i>"
 },
 {
  "label": "run card of a failed run",
  "fn": "run_card",
  "args": {
   "title": "morning",
   "when": "every day at 07:00",
   "status": "⛔ <b>agent failed</b>",
   "rows": [
    [
     "took",
     "0.4s"
    ]
   ],
   "body_html": "<pre>ACP command not found: omp</pre>",
   "footer": ""
  },
  "expected": "🗓️ <b>morning</b> · <i>every day at 07:00</i> · ⛔ <b>agent failed</b>\n\n<pre>took  0.4s</pre>\n\n<pre>ACP command not found: omp</pre>"
 },
 {
  "label": "run card without rows or body",
  "fn": "run_card",
  "args": {
   "title": "t",
   "when": "w",
   "status": "✅ <b>done</b>",
   "rows": [],
   "body_html": "   ",
   "footer": ""
  },
  "expected": "🗓️ <b>t</b> · <i>w</i> · ✅ <b>done</b>"
 },
 {
  "label": "run status ok",
  "fn": "run_status",
  "args": {
   "ok": true,
   "word": "done"
  },
  "expected": "✅ <b>done</b>"
 },
 {
  "label": "run status failed",
  "fn": "run_status",
  "args": {
   "ok": false,
   "word": "agent failed"
  },
  "expected": "⛔ <b>agent failed</b>"
 },
 {
  "label": "stats rows of a full session",
  "fn": "stats_rows",
  "args": {
   "stats": {
    "userMessages": 3,
    "assistantMessages": 4,
    "totalMessages": 7,
    "toolCalls": 12,
    "tokens": {
     "input": 58600,
     "output": 1050000,
     "cacheRead": 940,
     "cacheWrite": 0,
     "total": 1108600
    },
    "cost": 1.23456,
    "premiumRequests": 2,
    "contextUsage": {
     "contextWindow": 1048576,
     "tokens": 41943
    }
   }
  },
  "expected": [
   [
    "messages",
    "3 you · 4 agent · 7 total"
   ],
   [
    "tools",
    "12 calls"
   ],
   [
    "tokens",
    "in 58.6k · out 1.05M"
   ],
   [
    "cache",
    "940 read · 0 written"
   ],
   [
    "total",
    "1.11M"
   ],
   [
    "cost",
    "$1.2346"
   ],
   [
    "premium",
    "2 requests"
   ],
   [
    "context",
    "41.9k / 1.05M (3%)"
   ]
  ]
 },
 {
  "label": "stats rows of an empty session",
  "fn": "stats_rows",
  "args": {
   "stats": {}
  },
  "expected": [
   [
    "messages",
    "0 you · 0 agent · 0 total"
   ],
   [
    "tools",
    "0 calls"
   ],
   [
    "tokens",
    "in ? · out ?"
   ],
   [
    "cache",
    "? read · ? written"
   ],
   [
    "total",
    "?"
   ]
  ]
 },
 {
  "label": "stats rows without a cost",
  "fn": "stats_rows",
  "args": {
   "stats": {
    "userMessages": 0,
    "tokens": {
     "input": 0,
     "output": 0
    }
   }
  },
  "expected": [
   [
    "messages",
    "0 you · 0 agent · 0 total"
   ],
   [
    "tools",
    "0 calls"
   ],
   [
    "tokens",
    "in 0 · out 0"
   ],
   [
    "cache",
    "? read · ? written"
   ],
   [
    "total",
    "?"
   ]
  ]
 },
 {
  "label": "job line of a running job",
  "fn": "job_line",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "running",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 3,
    "duration_ms": 80000,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": "running · 1m20s · 3 tools"
 },
 {
  "label": "job row of a running job",
  "fn": "job_row",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "running",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 3,
    "duration_ms": 80000,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": "CountPy · task · running · 1m20s · 3 tools"
 },
 {
  "label": "job action of a running job",
  "fn": "job_action",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "running",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 3,
    "duration_ms": 80000,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": "starting…"
 },
 {
  "label": "job usage of a running job",
  "fn": "job_usage",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "running",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 3,
    "duration_ms": 80000,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": ""
 },
 {
  "label": "job details of a running job",
  "fn": "job_details",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "running",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 3,
    "duration_ms": 80000,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": [
   [
    "Type",
    "task"
   ],
   [
    "Model",
    "?"
   ],
   [
    "Last action",
    "starting…"
   ]
  ]
 },
 {
  "label": "job line of a fresh job",
  "fn": "job_line",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "started",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 0,
    "duration_ms": 0,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": "running"
 },
 {
  "label": "job row of a fresh job",
  "fn": "job_row",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "started",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 0,
    "duration_ms": 0,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": "CountPy · task · running"
 },
 {
  "label": "job action of a fresh job",
  "fn": "job_action",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "started",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 0,
    "duration_ms": 0,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": "starting…"
 },
 {
  "label": "job usage of a fresh job",
  "fn": "job_usage",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "started",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 0,
    "duration_ms": 0,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": ""
 },
 {
  "label": "job details of a fresh job",
  "fn": "job_details",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "started",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 0,
    "duration_ms": 0,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": [
   [
    "Type",
    "task"
   ],
   [
    "Model",
    "?"
   ],
   [
    "Last action",
    "starting…"
   ]
  ]
 },
 {
  "label": "job line of a completed job",
  "fn": "job_line",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "completed",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 3,
    "duration_ms": 80000,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": "✅ done"
 },
 {
  "label": "job row of a completed job",
  "fn": "job_row",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "completed",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 3,
    "duration_ms": 80000,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": "CountPy · task · ✅ done · 3 tools"
 },
 {
  "label": "job action of a completed job",
  "fn": "job_action",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "completed",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 3,
    "duration_ms": 80000,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": "none"
 },
 {
  "label": "job usage of a completed job",
  "fn": "job_usage",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "completed",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 3,
    "duration_ms": 80000,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": ""
 },
 {
  "label": "job details of a completed job",
  "fn": "job_details",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "completed",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 3,
    "duration_ms": 80000,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": [
   [
    "Type",
    "task"
   ],
   [
    "Model",
    "?"
   ],
   [
    "Last action",
    "none"
   ]
  ]
 },
 {
  "label": "job line of a failed job with a reason",
  "fn": "job_line",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "failed",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 0,
    "duration_ms": 0,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "429 rate limit",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": "⛔ failed · 429 rate limit"
 },
 {
  "label": "job row of a failed job with a reason",
  "fn": "job_row",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "failed",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 0,
    "duration_ms": 0,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "429 rate limit",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": "CountPy · task · ⛔ failed · 429 rate limit"
 },
 {
  "label": "job action of a failed job with a reason",
  "fn": "job_action",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "failed",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 0,
    "duration_ms": 0,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "429 rate limit",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": "none"
 },
 {
  "label": "job usage of a failed job with a reason",
  "fn": "job_usage",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "failed",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 0,
    "duration_ms": 0,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "429 rate limit",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": ""
 },
 {
  "label": "job details of a failed job with a reason",
  "fn": "job_details",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "failed",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 0,
    "duration_ms": 0,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "429 rate limit",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": [
   [
    "Type",
    "task"
   ],
   [
    "Model",
    "?"
   ],
   [
    "Last action",
    "none"
   ]
  ]
 },
 {
  "label": "job line of an aborted job",
  "fn": "job_line",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "aborted",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 0,
    "duration_ms": 0,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": "⛔ aborted"
 },
 {
  "label": "job row of an aborted job",
  "fn": "job_row",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "aborted",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 0,
    "duration_ms": 0,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": "CountPy · task · ⛔ aborted"
 },
 {
  "label": "job action of an aborted job",
  "fn": "job_action",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "aborted",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 0,
    "duration_ms": 0,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": "none"
 },
 {
  "label": "job usage of an aborted job",
  "fn": "job_usage",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "aborted",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 0,
    "duration_ms": 0,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": ""
 },
 {
  "label": "job details of an aborted job",
  "fn": "job_details",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "aborted",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 0,
    "duration_ms": 0,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": [
   [
    "Type",
    "task"
   ],
   [
    "Model",
    "?"
   ],
   [
    "Last action",
    "none"
   ]
  ]
 },
 {
  "label": "job duration of 0ms",
  "fn": "job_duration",
  "args": {
   "ms": 0
  },
  "expected": "0s"
 },
 {
  "label": "job duration of 420ms",
  "fn": "job_duration",
  "args": {
   "ms": 420
  },
  "expected": "<1s"
 },
 {
  "label": "job duration of 6562ms",
  "fn": "job_duration",
  "args": {
   "ms": 6562
  },
  "expected": "6s"
 },
 {
  "label": "job duration of 80000ms",
  "fn": "job_duration",
  "args": {
   "ms": 80000
  },
  "expected": "1m20s"
 },
 {
  "label": "job duration of 3930000ms",
  "fn": "job_duration",
  "args": {
   "ms": 3930000
  },
  "expected": "1h05m"
 },
 {
  "label": "job duration of 999ms",
  "fn": "job_duration",
  "args": {
   "ms": 999
  },
  "expected": "<1s"
 },
 {
  "label": "job duration of 1000ms",
  "fn": "job_duration",
  "args": {
   "ms": 1000
  },
  "expected": "1s"
 },
 {
  "label": "job duration of 60000ms",
  "fn": "job_duration",
  "args": {
   "ms": 60000
  },
  "expected": "1m00s"
 },
 {
  "label": "job duration of 3600000ms",
  "fn": "job_duration",
  "args": {
   "ms": 3600000
  },
  "expected": "1h00m"
 },
 {
  "label": "job duration of 86400000ms",
  "fn": "job_duration",
  "args": {
   "ms": 86400000
  },
  "expected": "24h00m"
 },
 {
  "label": "job duration of -5ms",
  "fn": "job_duration",
  "args": {
   "ms": -5
  },
  "expected": "0s"
 },
 {
  "label": "job status of ''",
  "fn": "job_status",
  "args": {
   "status": ""
  },
  "expected": "running"
 },
 {
  "label": "job status of 'started'",
  "fn": "job_status",
  "args": {
   "status": "started"
  },
  "expected": "running"
 },
 {
  "label": "job status of 'running'",
  "fn": "job_status",
  "args": {
   "status": "running"
  },
  "expected": "running"
 },
 {
  "label": "job status of 'completed'",
  "fn": "job_status",
  "args": {
   "status": "completed"
  },
  "expected": "✅ done"
 },
 {
  "label": "job status of 'failed'",
  "fn": "job_status",
  "args": {
   "status": "failed"
  },
  "expected": "⛔ failed"
 },
 {
  "label": "job status of 'aborted'",
  "fn": "job_status",
  "args": {
   "status": "aborted"
  },
  "expected": "⛔ aborted"
 },
 {
  "label": "job status of 'queued'",
  "fn": "job_status",
  "args": {
   "status": "queued"
  },
  "expected": "queued"
 },
 {
  "label": "group totals of a mixed group",
  "fn": "group_totals",
  "args": {
   "group": [
    {
     "name": "CountPy",
     "agent": "task",
     "model": "omniroute/coding-worker:xhigh",
     "status": "running",
     "last_intent": "Counting py files",
     "last_tool": "bash: find . -name '*.py'",
     "tool_count": 3,
     "duration_ms": 80000,
     "parent": "toolu_parent",
     "detached": true,
     "session_file": "",
     "error": "",
     "task": "count the python files",
     "thinking": "",
     "requests": 0,
     "tokens": 0,
     "cost": 0.0
    },
    {
     "name": "Other",
     "agent": "task",
     "model": "",
     "status": "completed",
     "last_intent": "",
     "last_tool": "",
     "tool_count": 2,
     "duration_ms": 0,
     "parent": "",
     "detached": false,
     "session_file": "",
     "error": "",
     "task": "",
     "thinking": "",
     "requests": 0,
     "tokens": 1000,
     "cost": 0.0
    }
   ]
  },
  "expected": "1 running · 1 done · 5 tools · 1k tokens"
 },
 {
  "label": "group totals of an empty group",
  "fn": "group_totals",
  "args": {
   "group": []
  },
  "expected": ""
 },
 {
  "label": "group totals count one tool",
  "fn": "group_totals",
  "args": {
   "group": [
    {
     "name": "A",
     "agent": "task",
     "model": "",
     "status": "running",
     "last_intent": "",
     "last_tool": "",
     "tool_count": 1,
     "duration_ms": 0,
     "parent": "",
     "detached": false,
     "session_file": "",
     "error": "",
     "task": "",
     "thinking": "",
     "requests": 0,
     "tokens": 1,
     "cost": 0.0
    }
   ]
  },
  "expected": "1 running · 1 tool · 1 tokens"
 },
 {
  "label": "job details add a thinking level",
  "fn": "job_details",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "omniroute/coding-worker:xhigh",
    "status": "running",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 0,
    "duration_ms": 0,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "",
    "thinking": "xhigh",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": [
   [
    "Type",
    "task"
   ],
   [
    "Model",
    "omniroute/coding-worker:xhigh"
   ],
   [
    "Last action",
    "starting…"
   ]
  ]
 },
 {
  "label": "job details keep the model unknown",
  "fn": "job_details",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "",
    "status": "running",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 0,
    "duration_ms": 0,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "",
    "thinking": "",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": [
   [
    "Type",
    "task"
   ],
   [
    "Model",
    "?"
   ],
   [
    "Last action",
    "starting…"
   ]
  ]
 },
 {
  "label": "job details skip a thinking level the model already names",
  "fn": "job_details",
  "args": {
   "card": {
    "name": "CountPy",
    "agent": "task",
    "model": "m:xhigh",
    "status": "",
    "last_intent": "",
    "last_tool": "",
    "tool_count": 0,
    "duration_ms": 0,
    "parent": "",
    "detached": false,
    "session_file": "",
    "error": "",
    "task": "",
    "thinking": "xhigh",
    "requests": 0,
    "tokens": 0,
    "cost": 0.0
   }
  },
  "expected": [
   [
    "Type",
    "task"
   ],
   [
    "Model",
    "m:xhigh"
   ],
   [
    "Last action",
    "starting…"
   ]
  ]
 },
 {
  "label": "tool name of an xd device path",
  "fn": "tool_name",
  "args": {
   "kind": "read",
   "raw_input": {
    "path": "xd://computer/screenshot"
   },
   "named": ""
  },
  "expected": "computer"
 },
 {
  "label": "tool name of an xd root",
  "fn": "tool_name",
  "args": {
   "kind": "read",
   "raw_input": {
    "path": "xd://"
   },
   "named": ""
  },
  "expected": "device"
 },
 {
  "label": "tool name of omp's own name",
  "fn": "tool_name",
  "args": {
   "kind": "other",
   "raw_input": {},
   "named": "task"
  },
  "expected": "task"
 },
 {
  "label": "tool name of a task call",
  "fn": "tool_name",
  "args": {
   "kind": "other",
   "raw_input": {
    "tasks": [
     {
      "name": "x"
     }
    ]
   },
   "named": ""
  },
  "expected": "task"
 },
 {
  "label": "tool name of a think call",
  "fn": "tool_name",
  "args": {
   "kind": "think",
   "raw_input": {},
   "named": ""
  },
  "expected": "todo"
 },
 {
  "label": "tool name of a fetch call",
  "fn": "tool_name",
  "args": {
   "kind": "fetch",
   "raw_input": {},
   "named": ""
  },
  "expected": "web_search"
 },
 {
  "label": "tool name of an empty kind",
  "fn": "tool_name",
  "args": {
   "kind": "",
   "raw_input": {},
   "named": ""
  },
  "expected": "tool"
 },
 {
  "label": "tool name of an unknown kind",
  "fn": "tool_name",
  "args": {
   "kind": "mystery",
   "raw_input": {},
   "named": ""
  },
  "expected": "mystery"
 },
 {
  "label": "tool name of a non-string path",
  "fn": "tool_name",
  "args": {
   "kind": "read",
   "raw_input": {
    "path": 5
   },
   "named": ""
  },
  "expected": "read"
 },
 {
  "label": "background trace of a running job",
  "fn": "background_trace",
  "args": {
   "job": {
    "job_id": "job-7",
    "command": "npm test\nmore",
    "began": 1000.0,
    "state": "running",
    "output": "one\ntwo\nWall time: 3s\n",
    "wall_ms": 0
   },
   "now": 1003.5
  },
  "expected": {
   "kind": "bash",
   "tool": "bash",
   "command": "npm test",
   "output": "one\ntwo",
   "status": "job-7 · running · 3s"
  }
 },
 {
  "label": "background trace of a completed job",
  "fn": "background_trace",
  "args": {
   "job": {
    "job_id": "job-9",
    "command": " ",
    "began": 1000.0,
    "state": "completed",
    "output": "a\nb\nc\nd\n",
    "wall_ms": 2500
   },
   "now": 1003.5
  },
  "expected": {
   "kind": "bash",
   "tool": "bash",
   "command": "",
   "output": "b\nc\nd",
   "status": "job-9 · done · 2s"
  }
 },
 {
  "label": "background trace of an aborted job without a wall time",
  "fn": "background_trace",
  "args": {
   "job": {
    "job_id": "job-1",
    "command": "sleep 9",
    "began": 1000.0,
    "state": "aborted",
    "output": "",
    "wall_ms": 0
   },
   "now": 1003.5
  },
  "expected": {
   "kind": "bash",
   "tool": "bash",
   "command": "sleep 9",
   "output": "",
   "status": "job-1 · aborted · 3s"
  }
 }
]"####;

    fn text(args: &Value, key: &str) -> String {
        args.get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }

    fn rows(args: &Value, key: &str) -> Vec<(String, String)> {
        args.get(key)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|pair| {
                        let pair = pair.as_array().expect("a row is a pair");
                        (
                            pair[0].as_str().unwrap_or("").to_string(),
                            pair[1].as_str().unwrap_or("").to_string(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn strings(args: &Value, key: &str) -> Vec<String> {
        args.get(key)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|item| item.as_str().unwrap_or("").to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn job_card(value: &Value) -> JobCard {
        let text_of = |key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let number = |key: &str| value.get(key).and_then(Value::as_i64).unwrap_or(0);
        JobCard {
            name: text_of("name"),
            agent: text_of("agent"),
            model: text_of("model"),
            status: text_of("status"),
            last_intent: text_of("last_intent"),
            last_tool: text_of("last_tool"),
            tool_count: number("tool_count"),
            duration_ms: number("duration_ms"),
            current_tool: text_of("current_tool"),
            current_since_ms: number("current_since_ms"),
            parent: text_of("parent"),
            detached: value
                .get("detached")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            session_file: text_of("session_file"),
            error: text_of("error"),
            task: text_of("task"),
            thinking: text_of("thinking"),
            requests: number("requests"),
            tokens: number("tokens"),
            cost: value.get("cost").and_then(Value::as_f64).unwrap_or(0.0),
        }
    }

    fn plan_items(args: &Value) -> Vec<PlanItem> {
        args.get("items")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|item| PlanItem {
                        content: text(item, "content"),
                        status: text(item, "status"),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn pair_rows(items: Vec<(String, String)>) -> Value {
        Value::Array(
            items
                .into_iter()
                .map(|(key, value)| json!([key, value]))
                .collect(),
        )
    }

    fn run_case(case: &Value) -> Value {
        let args = &case["args"];
        match case["fn"].as_str().unwrap_or("") {
            "grid" => json!(grid(rows(args, "rows"))),
            "card" => json!(card(
                &text(args, "title"),
                &text(args, "subtitle"),
                rows(args, "rows"),
                &text(args, "footer")
            )),
            "change" => json!(change(
                &text(args, "label"),
                &text(args, "old"),
                &text(args, "new"),
                &text(args, "note")
            )),
            "tool_block" => json!(tool_block(
                &text(args, "tool"),
                &text(args, "title"),
                &text(args, "command"),
                &text(args, "output"),
                &text(args, "status"),
                &text(args, "subagent"),
                &strings(args, "steps"),
                &text(args, "brief")
            )),
            "plan_card" => json!(plan_card(&plan_items(args))),
            "job_block" => json!(job_block(&job_card(&args["card"]))),
            "job_group" => {
                let group: Vec<JobCard> = args["group"]
                    .as_array()
                    .map(|items| items.iter().map(job_card).collect())
                    .unwrap_or_default();
                json!(job_group(
                    &group,
                    args.get("spawned").and_then(Value::as_i64).unwrap_or(0)
                ))
            }
            "advisor_block" => {
                let notes: Vec<AdvisorNote> = args["notes"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .map(|item| AdvisorNote {
                                severity: text(item, "severity"),
                                note: text(item, "note"),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                json!(advisor_block(&notes))
            }
            "help_sections" => {
                let sections: Vec<HelpSection> = args["sections"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .map(|item| HelpSection {
                                heading: text(item, "heading"),
                                items: rows(item, "items"),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                json!(help_sections(&sections))
            }
            "run_card" => json!(run_card(
                &text(args, "title"),
                &text(args, "when"),
                &text(args, "status"),
                rows(args, "rows"),
                &text(args, "body_html"),
                &text(args, "footer")
            )),
            "run_status" => json!(run_status(
                args.get("ok").and_then(Value::as_bool).unwrap_or(false),
                &text(args, "word")
            )),
            "stats_rows" => pair_rows(stats_rows(&args["stats"])),
            "job_line" => json!(job_line(&job_card(&args["card"]))),
            "job_row" => json!(job_row(&job_card(&args["card"]))),
            "job_action" => json!(job_action(&job_card(&args["card"]))),
            "job_usage" => json!(job_usage(&job_card(&args["card"]))),
            "job_details" => pair_rows(job_details(&job_card(&args["card"]))),
            "group_totals" => {
                let group: Vec<JobCard> = args["group"]
                    .as_array()
                    .map(|items| items.iter().map(job_card).collect())
                    .unwrap_or_default();
                json!(group_totals(&group))
            }
            "job_duration" => json!(job_duration(
                args.get("ms").and_then(Value::as_i64).unwrap_or(0)
            )),
            "job_status" => json!(job_status(&text(args, "status"))),
            "tool_name" => json!(tool_name(
                &text(args, "kind"),
                &args["raw_input"],
                &text(args, "named")
            )),
            "background_trace" => {
                let job = &args["job"];
                let card = BackgroundJob {
                    job_id: text(job, "job_id"),
                    command: text(job, "command"),
                    began: job.get("began").and_then(Value::as_f64).unwrap_or(0.0),
                    state: text(job, "state"),
                    output: text(job, "output"),
                    wall_ms: job.get("wall_ms").and_then(Value::as_i64).unwrap_or(0),
                };
                let trace = background_trace(
                    &card,
                    args.get("now").and_then(Value::as_f64).unwrap_or(0.0),
                );
                json!({
                    "kind": trace.kind,
                    "tool": trace.tool,
                    "command": trace.command,
                    "output": trace.output,
                    "status": trace.status,
                })
            }
            other => panic!("unknown case kind {other}"),
        }
    }

    #[test]
    fn every_card_matches_the_python_output() {
        let cases: Vec<Value> = serde_json::from_str(PYTHON_CASES).expect("fixture json");
        assert!(cases.len() > 90, "the fixture holds {} cases", cases.len());
        for case in &cases {
            let expected = &case["expected"];
            assert_eq!(
                &run_case(case),
                expected,
                "case: {}",
                case["label"].as_str().unwrap_or("")
            );
        }
    }

    #[test]
    fn grid_pads_labels_and_escapes_values() {
        let block = grid([
            ("cwd".to_string(), "/home/you".to_string()),
            ("model".to_string(), "a<b".to_string()),
        ]);
        assert!(block.starts_with("<pre>") && block.ends_with("</pre>"));
        assert!(block.contains("cwd    /home/you"));
        assert!(block.contains("a&lt;b"));
    }

    #[test]
    fn card_and_change_render_html() {
        let rendered = card(
            "🟢 ompwire",
            "0.1.0",
            [("agent".to_string(), "omp 18.12.6".to_string())],
            "footer",
        );
        assert!(rendered.contains("<b>🟢 ompwire</b>"));
        assert!(rendered.contains("<pre>") && rendered.contains("footer"));
        let line = change("model", "old/model", "new/model", "note");
        assert!(line.contains("<s>old/model</s>") && line.contains("<code>new/model</code>"));
        assert!(line.contains("note"));
    }

    #[test]
    fn tool_block_fences_command_and_output_together() {
        let block = tool_block(
            "execute",
            "",
            "ls -1 | head -2",
            "a\nb",
            "completed",
            "",
            &[],
            "",
        );
        assert!(block.starts_with("🔧 <code>execute</code>"));
        assert_eq!(block.matches("<pre>").count(), 1); // one fenced block, not inline code plus output
        let body = block
            .split("<pre>")
            .nth(1)
            .unwrap()
            .split("</pre>")
            .next()
            .unwrap();
        assert_eq!(body.lines().next().unwrap(), "$ ls -1 | head -2");
        assert_eq!(body.lines().skip(1).collect::<Vec<_>>(), vec!["a", "b"]);
    }

    #[test]
    fn tool_block_keeps_multiline_commands_readable() {
        let command = "python3 - <<'PY'\nprint(1)\nPY";
        let block = tool_block("execute", "", command, "", "", "", &[], "");
        let body = block
            .split("<pre>")
            .nth(1)
            .unwrap()
            .split("</pre>")
            .next()
            .unwrap();
        assert_eq!(body.lines().next().unwrap(), "$ python3 - &lt;&lt;'PY'"); // escaped for HTML
        assert_eq!(body.lines().nth(1).unwrap(), "  print(1)");
    }

    #[test]
    fn tool_block_escapes_html_in_output() {
        let body = tool_block("execute", "", "echo '<b>'", "<b>x</b>", "", "", &[], "");
        assert!(body.contains("&lt;b&gt;"));
    }

    #[test]
    fn the_subagent_is_named_in_the_tool_block() {
        // omp runs subagents through the `task` tool; ACP has no event of its own for them
        let block = tool_block(
            "other",
            "Reading note.txt via subagent",
            "",
            "",
            "in_progress",
            "ReadNote (sonic)",
            &[],
            "",
        );
        assert!(block.contains("subagent: ReadNote (sonic)"));
    }

    #[test]
    fn a_scheduled_run_is_a_card_not_a_log_line() {
        let card = run_card(
            "morning",
            "every day at 07:00",
            &run_status(true, "done"),
            [
                ("took".to_string(), "12.4s".to_string()),
                ("sent to".to_string(), "telegram · ephemeral".to_string()),
            ],
            "<b>All clear</b>",
            "20:20:00 WIB · 12.4s · morning",
        );
        assert!(card.starts_with("🗓️ <b>morning</b>"));
        assert!(card.contains("✅ <b>done</b>"));
        assert!(card.contains("<pre>took"));
        assert!(card.ends_with("</i>"));
        assert!(!card.contains("schedule · "));
    }

    #[test]
    fn a_failed_run_says_so_in_the_card() {
        let card = run_card(
            "morning",
            "every day at 07:00",
            &run_status(false, "agent failed"),
            [("took".to_string(), "0.4s".to_string())],
            "<pre>ACP command not found: omp</pre>",
            "",
        );
        assert!(card.contains('⛔') && card.contains("agent failed"));
        assert!(card.contains("ACP command not found"));
    }

    #[test]
    fn durations_and_states_read_like_the_card() {
        assert_eq!(job_duration(0), "0s");
        assert_eq!(
            job_duration(420),
            "<1s",
            "a job that just started is not at 0s"
        );
        assert_eq!(job_duration(6_562), "6s");
        assert_eq!(job_duration(80_000), "1m20s");
        assert_eq!(job_duration(3_930_000), "1h05m");
        assert_eq!(job_status("started"), "running");
        assert_eq!(job_status("completed"), "✅ done");
        assert_eq!(job_status("failed"), "⛔ failed");
        assert_eq!(job_status("aborted"), "⛔ aborted");
    }

    #[test]
    fn the_status_line_counts_tools_and_stops_at_the_end() {
        let running = JobCard {
            name: "CountPy".to_string(),
            status: "running".to_string(),
            duration_ms: 80_000,
            tool_count: 3,
            ..JobCard::default()
        };
        assert_eq!(job_line(&running), "running · 1m20s · 3 tools");
        let one = JobCard {
            name: "CountPy".to_string(),
            status: "running".to_string(),
            duration_ms: 6_562,
            tool_count: 1,
            ..JobCard::default()
        };
        assert_eq!(job_line(&one), "running · 6s · 1 tool");
        let done = JobCard {
            name: "CountPy".to_string(),
            status: "completed".to_string(),
            duration_ms: 80_000,
            tool_count: 3,
            ..JobCard::default()
        };
        assert_eq!(job_line(&done), "✅ done");
    }

    #[test]
    fn a_progress_frame_without_tools_still_names_the_job() {
        let card = JobCard {
            name: "CountPy".to_string(),
            status: "running".to_string(),
            last_intent: "Counting py files".to_string(),
            ..JobCard::default()
        };
        assert!(card.last_tool.is_empty());
        assert_eq!(job_action(&card), "Counting py files");
    }

    #[test]
    fn a_finished_job_says_what_it_did_or_none() {
        let started = JobCard {
            name: "CountPy".to_string(),
            status: "started".to_string(),
            ..JobCard::default()
        };
        assert_eq!(job_action(&started), "starting…");
        let done = JobCard {
            name: "CountPy".to_string(),
            status: "completed".to_string(),
            ..JobCard::default()
        };
        assert_eq!(job_action(&done), "none");
    }

    #[test]
    fn a_failed_job_carries_its_reason_into_the_line() {
        let card = JobCard {
            name: "CountPy".to_string(),
            status: "failed".to_string(),
            error: "429 rate limit".to_string(),
            ..JobCard::default()
        };
        assert_eq!(job_line(&card), "⛔ failed · 429 rate limit");
    }

    #[test]
    fn a_plan_card_strikes_done_items_and_bolds_the_current_one() {
        let items = vec![
            PlanItem {
                content: "done one".to_string(),
                status: "completed".to_string(),
            },
            PlanItem {
                content: "doing".to_string(),
                status: "in_progress".to_string(),
            },
            PlanItem {
                content: "later".to_string(),
                status: "pending".to_string(),
            },
        ];
        let card = plan_card(&items);
        assert!(card.starts_with("📋 <b>Todo</b> · <i>1/3 done</i>"));
        assert!(card.contains("☑️ <s>done one</s>"));
        assert!(card.contains("▶️ <b>doing</b>"));
        assert!(card.contains("⬜ later"));
    }

    #[test]
    fn an_advisor_note_carries_the_mark_of_its_severity() {
        assert_eq!(severity_mark("blocker"), "🛑");
        assert_eq!(severity_mark("concern"), "⚠️");
        assert_eq!(severity_mark("nit"), "💡");
        assert_eq!(severity_mark("note"), "📝");
        let block = advisor_block(&[AdvisorNote {
            severity: "blocker".to_string(),
            note: "this loses a file".to_string(),
        }]);
        assert!(block.starts_with("⚖️ <b>advisor</b>"));
        assert!(block.contains("🛑 <i>blocker</i>\n<pre>this loses a file</pre>"));
    }

    #[test]
    fn a_group_totals_every_state_it_counts() {
        let group = vec![
            JobCard {
                name: "A".to_string(),
                status: "running".to_string(),
                tool_count: 1,
                tokens: 1_000,
                ..JobCard::default()
            },
            JobCard {
                name: "B".to_string(),
                status: "completed".to_string(),
                tool_count: 2,
                ..JobCard::default()
            },
            JobCard {
                name: "C".to_string(),
                status: "failed".to_string(),
                ..JobCard::default()
            },
        ];
        assert_eq!(
            group_totals(&group),
            "1 running · 1 done · 1 failed · 3 tools · 1k tokens"
        );
        assert_eq!(group_totals(&[]), "");
    }

    #[test]
    fn usage_reads_in_the_units_the_card_shows() {
        let card = JobCard {
            requests: 2,
            tokens: 7_274,
            cost: 0.25,
            ..JobCard::default()
        };
        assert_eq!(job_usage(&card), "2 requests · 7.27k tokens · $0.25");
        assert_eq!(job_usage(&JobCard::default()), "");
    }

    #[test]
    fn paginate_clamps_the_page_and_slices_it() {
        let items: Vec<i64> = (0..10).collect();
        assert_eq!(paginate(&items, 0, 4), (vec![0, 1, 2, 3], 0, 3));
        assert_eq!(paginate(&items, 2, 4), (vec![8, 9], 2, 3));
        assert_eq!(paginate(&items, 9, 4), (vec![8, 9], 2, 3)); // clamped to the last page
        assert_eq!(paginate(&items, -3, 4), (vec![0, 1, 2, 3], 0, 3));
        assert_eq!(paginate::<i64>(&[], 0, 4), (vec![], 0, 1));
    }

    #[test]
    fn two_columns_lays_buttons_out_in_pairs() {
        assert_eq!(
            two_columns(vec!["a", "b", "c"]),
            vec![vec!["a", "b"], vec!["c"]]
        );
        assert!(two_columns(Vec::<&str>::new()).is_empty());
    }

    #[test]
    fn the_tool_behind_a_call_is_named_from_the_wire() {
        assert_eq!(
            tool_name("read", &json!({"path": "xd://computer/shot"}), ""),
            "computer"
        );
        assert_eq!(tool_name("read", &json!({"path": "xd://"}), ""), "device");
        assert_eq!(tool_name("other", &json!({}), "task"), "task");
        assert_eq!(
            tool_name("other", &json!({"tasks": [{"name": "x"}]}), ""),
            "task"
        );
        assert_eq!(tool_name("think", &json!({}), ""), "todo");
        assert_eq!(tool_name("fetch", &json!({}), ""), "web_search");
        assert_eq!(tool_name("", &json!({}), ""), "tool");
        assert_eq!(tool_name("mystery", &json!({}), ""), "mystery");
    }

    #[test]
    fn a_background_job_reads_as_the_card_already_draws_it() {
        let job = BackgroundJob::new("job-7", "npm test", 1_000.0);
        let trace = background_trace(
            &BackgroundJob {
                output: "one\ntwo\nWall time: 3s\n".to_string(),
                ..job
            },
            1_003.5,
        );
        assert_eq!(trace.kind, "bash");
        assert_eq!(trace.tool, "bash");
        assert_eq!(trace.command, "npm test");
        assert_eq!(trace.output, "one\ntwo");
        assert_eq!(trace.status, "job-7 · running · 3s");
    }

    #[test]
    fn a_finished_background_job_says_how_it_ended() {
        let job = BackgroundJob {
            state: "completed".to_string(),
            wall_ms: 2_500,
            ..BackgroundJob::new("job-9", "make", 1_000.0)
        };
        assert_eq!(background_trace(&job, 2_000.0).status, "job-9 · done · 2s");
        let aborted = BackgroundJob {
            state: "aborted".to_string(),
            ..BackgroundJob::new("job-1", "sleep 9", 1_000.0)
        };
        assert_eq!(
            background_trace(&aborted, 1_004.0).status,
            "job-1 · aborted · 4s"
        );
    }

    #[test]
    fn help_sections_indent_nothing_and_end_clean() {
        let body = help_sections(&[HelpSection {
            heading: "session".to_string(),
            items: vec![("new".to_string(), "start over".to_string())],
        }]);
        assert_eq!(body, "<b>session</b>\n/new · <i>start over</i>");
    }

    #[test]
    fn angle_brackets_cannot_break_the_html() {
        assert_eq!(esc("<b>hi</b>"), "&lt;b&gt;hi&lt;/b&gt;");
    }

    #[test]
    fn quotes_are_left_alone() {
        // Telegram only needs <, > and & escaped; quote=False keeps commands readable
        assert_eq!(esc("grep \"x\""), "grep \"x\"");
    }

    #[test]
    fn ampersand_is_escaped() {
        assert_eq!(esc("a && b"), "a &amp;&amp; b");
    }
}
