//! The platform-neutral agent engine: one `ChatAgent` per conversation.
//!
//! This module owns everything a turn needs that is not platform I/O: the omp RPC subprocess and
//! its session, the drain of updates into traces, the pacing of outgoing messages, permission
//! asking, schedules, files and usage. A platform implements [`Surface`] and gets a working agent;
//! nothing here knows Telegram.
//!
//! A `ChatAgent` is shared: the transport's message handler, its callback handlers and the agent's
//! own background tasks (job polls, the quiet heartbeat, the run omp starts on its own) all hold the
//! same `Arc<ChatAgent>`, so every field lives behind a lock and every method takes `&self` — and no
//! lock is ever held across an `await`.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use crate::config::Config;
use crate::rpc::{APPROVE, AgentError, DENY, Update};
use crate::schedules::Proposal;
use crate::store::SessionStore;

// The cards are plain data the engine fills in and every surface renders, so the renderer that owns
// their text lives in `tg_html` and is re-exported here: a surface implements one trait from one
// place, and the engine's own tests read the same functions the chat shows.
pub use crate::tg_html::{
    AdvisorNote, BackgroundJob, JobCard, PlanItem, ToolTrace, background_trace, group_totals,
    job_action, job_details, job_duration, job_line, job_row, job_status, job_usage, severity_mark,
    tool_name,
};

// ------------------------------------------------------------------------------------ surface

/// A message id both platforms can carry: Telegram's `message_id`, WhatsApp's message key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SentId(pub Value);

impl SentId {
    pub fn id(value: i64) -> SentId {
        SentId(Value::from(value))
    }

    pub fn key(value: impl Into<String>) -> SentId {
        SentId(Value::from(value.into()))
    }

    pub fn as_i64(&self) -> Option<i64> {
        self.0.as_i64()
    }

    pub fn as_str(&self) -> Option<&str> {
        self.0.as_str()
    }
}

impl From<i64> for SentId {
    fn from(value: i64) -> SentId {
        SentId::id(value)
    }
}

impl From<String> for SentId {
    fn from(value: String) -> SentId {
        SentId::key(value)
    }
}

impl From<&str> for SentId {
    fn from(value: &str) -> SentId {
        SentId::key(value)
    }
}

/// The platform is rate limiting; `window` is how long to wait before sending again.
#[derive(Clone, Copy, Debug, PartialEq, thiserror::Error)]
#[error("flood control, wait {window:.0}s")]
pub struct FloodWait {
    pub window: f64,
}

impl FloodWait {
    pub fn new(window: f64) -> FloodWait {
        FloodWait { window }
    }
}

/// What one message is. `Text` carries raw agent markdown the surface converts; every other kind
/// arrives already rendered by this surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostKind {
    Text,
    Trace,
    Notice,
    Job,
    Advisor,
    Plan,
    Reasoning,
}

impl PostKind {
    pub fn as_str(self) -> &'static str {
        match self {
            PostKind::Text => "text",
            PostKind::Trace => "trace",
            PostKind::Notice => "notice",
            PostKind::Job => "job",
            PostKind::Advisor => "advisor",
            PostKind::Plan => "plan",
            PostKind::Reasoning => "reasoning",
        }
    }
}

/// Stops whatever keeps the platform's "typing…" indicator alive. Dropped when the turn ends.
pub struct TypingGuard {
    stop: Option<Box<dyn FnOnce() + Send>>,
}

impl TypingGuard {
    pub fn new(stop: impl FnOnce() + Send + 'static) -> TypingGuard {
        TypingGuard {
            stop: Some(Box::new(stop)),
        }
    }

    /// A guard for a surface that spawns its own loop and can abort it.
    pub fn from_handle(handle: tokio::task::JoinHandle<()>) -> TypingGuard {
        TypingGuard::new(move || handle.abort())
    }

    /// Nothing to stop: a surface without a typing indicator.
    pub fn none() -> TypingGuard {
        TypingGuard { stop: None }
    }
}

impl Drop for TypingGuard {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop();
        }
    }
}

/// What a conversation platform implements for the engine.
///
/// `post` sends one message: kind `Text` carries raw agent markdown the surface converts, the other
/// kinds arrive already rendered here. `trace`, `reasoning`, `advisor`, `plan`, `dropped` and `join`
/// are the renderers the engine calls before posting; `job` and `jobs` render the subagent cards,
/// each update posted as a message of its own like the rest of the chat.
#[async_trait]
pub trait Surface: Send + Sync {
    /// How the chat names itself in logs and cards.
    fn label(&self) -> &str;

    /// The longest body one message may carry, measured on the rendered text.
    fn limit(&self) -> usize;

    /// A surface without a rate limit (a terminal) can take the answer as it is written instead of
    /// one message per segment. A surface that sets it must implement both `stream` and
    /// `end_stream`.
    fn streams(&self) -> bool {
        false
    }

    /// Show a piece of answer text as it arrives; only called when [`Surface::streams`] is set.
    async fn stream(&self, _delta: &str) -> anyhow::Result<()> {
        anyhow::bail!("this surface does not stream")
    }

    /// The streamed text stops here: a tool call or the end of the turn follows.
    async fn end_stream(&self) -> anyhow::Result<()> {
        anyhow::bail!("this surface does not stream")
    }

    /// Send one message; `Err(FloodWait)` on rate limit, `Ok(None)` on any other failure.
    async fn post(&self, _body: &str, _kind: PostKind) -> Result<Option<SentId>, FloodWait>;

    fn trace(&self, trace: &ToolTrace) -> String;

    fn reasoning(&self, text: &str) -> String;

    /// The advisor model's notes on the turn: each a severity and the note itself.
    fn advisor(&self, notes: &[AdvisorNote]) -> String;

    /// The agent's todo list, posted again whenever it changes.
    fn plan(&self, items: &[PlanItem]) -> String;

    fn dropped(&self, count: i64) -> String;

    fn join(&self, blocks: &[String]) -> String;

    /// Keep the platform's "typing…" indicator alive until the guard drops.
    async fn typing(&self) -> TypingGuard;

    async fn offer_options(&self, options: &[String], question: &str) -> anyhow::Result<()>;

    /// The open question was answered; surfaces with buttons take them away.
    async fn retire_options(&self, _note: &str) -> anyhow::Result<()> {
        Ok(())
    }

    /// Post an approval card; the returned handle settles it later.
    async fn ask_permission(
        &self,
        token: &str,
        kind: &str,
        detail: &str,
        labels: &[String],
    ) -> anyhow::Result<Option<SentId>>;

    async fn settle_permission(
        &self,
        handle: Option<&SentId>,
        kind: &str,
        detail: &str,
        outcome: &str,
        expired: bool,
    ) -> anyhow::Result<()>;

    async fn send_file(&self, path: &std::path::Path, as_photo: bool) -> anyhow::Result<()>;

    async fn offer_schedule(
        &self,
        name: &str,
        expression: &str,
        gateway: &str,
        prompt: &str,
    ) -> anyhow::Result<()>;

    async fn notice(&self, text: &str) -> anyhow::Result<Option<SentId>>;

    /// One subagent as a card of its own: what it is, what it last did, how it is doing.
    fn job(&self, card: &JobCard) -> String;

    /// The card that opens a `task` call: one line per job it spawned.
    fn jobs(&self, group: &[JobCard], spawned: i64) -> String;

    /// Show one job card update as a new message.
    async fn job_card(&self, _key: &str, body: &str) -> anyhow::Result<Option<SentId>> {
        match self.post(body, PostKind::Job).await {
            Ok(sent) => Ok(sent),
            Err(flood) => Err(flood.into()),
        }
    }
}

// ------------------------------------------------------------------------------------- agent

/// The agent process as the engine drives it. `rpc::AgentClient` implements it; a test scripts one.
#[async_trait]
pub trait AgentConn: Send + Sync {
    fn alive(&self) -> bool;

    /// Whether omp accepted a subagent subscription; when it did, job cards cover a `task` call.
    fn subagent_frames(&self) -> bool {
        false
    }

    /// The agent's frames, taken once per process: the engine pumps them into `on_update`.
    fn take_updates(&self) -> Option<tokio::sync::mpsc::UnboundedReceiver<Update>> {
        None
    }

    async fn state(&self) -> Result<Value, AgentError>;
    async fn models(&self) -> Result<Vec<Value>, AgentError> {
        Err(AgentError::Failed("this client has no model list".into()))
    }
    async fn thinking_levels(&self) -> Result<Vec<String>, AgentError> {
        Err(AgentError::Failed(
            "this client has no thinking levels".into(),
        ))
    }
    async fn set_model(&self, provider: &str, model_id: &str) -> Result<Value, AgentError>;
    async fn set_thinking(&self, level: &str) -> Result<(), AgentError>;
    async fn fork(&self) -> Result<String, AgentError>;
    async fn compact(&self, instructions: &str) -> Result<Value, AgentError>;
    async fn abort(&self);
    /// Inject a message into the running turn: ("injected" | "promptRequired" | "failed", reason).
    async fn steer(&self, text: &str, images: Vec<Value>, timeout: Duration) -> (String, String);
    /// Queue a message to run after the current turn: same outcomes as `steer`.
    async fn follow_up(
        &self,
        text: &str,
        images: Vec<Value>,
        timeout: Duration,
    ) -> (String, String);
    async fn session_stats(&self) -> Result<Value, AgentError>;
    async fn set_session_name(&self, name: &str) -> Result<(), AgentError>;
    async fn export_html(&self, path: &str) -> Result<String, AgentError>;
    async fn btw(&self, question: &str) -> Result<Value, AgentError>;
    /// omp's registry of running subagents: one snapshot each, with its last progress.
    async fn subagents(&self) -> Result<Vec<Value>, AgentError> {
        Ok(Vec::new())
    }
    async fn handoff(&self, instructions: &str) -> Result<Value, AgentError>;
    async fn prompt(
        &self,
        text: &str,
        images: Vec<Value>,
        timeout: Duration,
    ) -> Result<crate::rpc::PromptResult, AgentError>;
    async fn close(&self);
}

/// Everything the engine needs to start one agent process. A test replaces the connector instead of
/// spawning omp, which is what Python did by monkeypatching `ensure`.
#[derive(Clone)]
pub struct ConnectRequest {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub env: HashMap<String, String>,
    pub startup_timeout: Duration,
    pub resume: String,
    pub agent: std::sync::Weak<ChatAgent>,
}

impl std::fmt::Debug for ConnectRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectRequest")
            .field("command", &self.command)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("resume", &self.resume)
            .finish_non_exhaustive()
    }
}

pub type Connector = Arc<
    dyn Fn(
            ConnectRequest,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<Arc<dyn AgentConn>>> + Send>>
        + Send
        + Sync,
>;

/// The context window as the chat shows it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ContextUsage {
    pub used: i64,
    pub size: i64,
}

/// The ask question a person owes an answer to.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PendingAsk {
    pub token: String,
    pub index: usize,
    pub questions: Vec<Value>,
}

/// What `/trace`, `/reasoning` and `/advisor` toggle for one chat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Display {
    Verbose,
    Reasoning,
    Advisor,
}

impl Display {
    pub fn pref_name(self) -> &'static str {
        match self {
            Display::Verbose => "verbose",
            Display::Reasoning => "reasoning",
            Display::Advisor => "advisor",
        }
    }
}

/// A future that finishes with no value: the shape every callback the engine awaits has.
pub type UnitFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
/// A clock the engine reads time from; a test replaces it so a minute of throttling costs one line.
pub type ClockFn = Arc<dyn Fn() -> f64 + Send + Sync>;
/// A sleep the engine waits on; a test replaces it so a recheck loop does not wait.
pub type SleepFn = Arc<dyn Fn(f64) -> UnitFuture + Send + Sync>;

// ------------------------------------------------------------------------------- vocabulary
//
// Constants, environment, arguments, notices and the cards every surface draws. Everything here is
// pure data or a best-effort read: a version probe is cached, a transcript read never fails a turn,
// and a card is plain strings.

use std::collections::BTreeMap;

use serde_json::Map;
use tracing::{info, warn};

use crate::config::{approval_policy, persona_label, truthy, value_text};
use crate::format::{TOOL_LINE_WIDTH, clip, tokens, wib_time};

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
pub const HARNESS_SECRETS: [&str; 3] = [
    "TELEGRAM_BOT_TOKEN",
    "HONCHO_API_KEY",
    "OMPWIRE_HONCHO_API_KEY",
];

/// Choices that belong to the chat, not to one agent session: /new must not reset them.
pub const PREF_KEYS: [&str; 3] = ["model", "mode", "thinking"];

/// The `--thinking` values omp accepts at startup; anything else would make it refuse to start.
pub const OMP_THINKING_LEVELS: [&str; 9] = [
    "off",
    "minimal",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "persistent",
    "auto",
];

/// Tools plan mode lets through without a button: they only look. Everything else is refused.
pub const PLAN_READ_TOOLS: [&str; 7] =
    ["read", "grep", "glob", "find", "lsp", "web_search", "todo"];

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

/// One interrupted turn: the chat key, the words the person sent, and how often it was resumed.
pub type Interrupted = Vec<(String, String, i64)>;

/// Interrupted turns of one transport, split into (resume, drop).
///
/// A transport owns its keys by prefix, so a gateway never picks up another one's turn. A turn
/// already resumed [`RESUME_LIMIT`] times died with the gateway that many times: it is dropped
/// instead of looping.
pub fn resume_plan(
    store_path: impl AsRef<std::path::Path>,
    prefix: &str,
) -> anyhow::Result<(Interrupted, Interrupted)> {
    let store = crate::store::SessionStore::open(store_path)?;
    let rows = store.interrupted(prefix)?;
    let (resume, drop): (Vec<_>, Vec<_>) = rows.into_iter().partition(|row| row.2 < RESUME_LIMIT);
    Ok((resume, drop))
}

/// A typed answer to a choice card that names none of its options, where no "Other" takes it.
#[derive(Clone, Debug, PartialEq)]
enum Pick {
    Value(Option<crate::ask_form::FormValue>),
    NotAnOption,
}

/// A form card's heading: the form text around the control, then its question.
fn form_title(context: &str, line: &str) -> String {
    let context = context.trim();
    let context: String = if context.chars().count() > 600 {
        let cut: String = context.chars().take(599).collect();
        format!("{}…", cut.trim_end())
    } else {
        context.to_string()
    };
    if context.is_empty() {
        line.to_string()
    } else {
        format!("{context}\n\n{line}")
    }
}

/// What one form control submits for the tapped option label or the typed text, as omp reads it.
fn form_value(item: &crate::ask_form::Field, picked: &str, text: &str) -> Pick {
    use crate::ask_form;
    if item.kind == "text" {
        return Pick::Value(Some(ask_form::text_value(item, text)));
    }
    if item.flag() {
        let answer = if picked.is_empty() { text } else { picked }
            .trim()
            .to_lowercase();
        if matches!(answer.as_str(), "yes" | "y" | "ya" | "true" | "1") {
            return Pick::Value(Some(ask_form::FormValue::Text(
                item.options[0].value.clone(),
            )));
        }
        if matches!(answer.as_str(), "no" | "n" | "tidak" | "false" | "0") {
            return Pick::Value(None);
        }
        return Pick::NotAnOption;
    }
    let labels: Vec<&str> = item
        .options
        .iter()
        .map(|option| option.label.as_str())
        .collect();
    if !picked.is_empty() {
        let index = labels.iter().position(|label| *label == picked);
        return Pick::Value(ask_form::choice_value(
            item,
            &index.into_iter().collect::<Vec<_>>(),
            "",
        ));
    }
    if item.array() {
        let mut checked: Vec<usize> = Vec::new();
        let mut others: Vec<String> = Vec::new();
        for part in text.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            match ask_form::match_option(item, part) {
                Some(index) => checked.push(index),
                None => others.push(part.to_string()),
            }
        }
        if !others.is_empty() && !item.other {
            return Pick::NotAnOption;
        }
        return Pick::Value(ask_form::choice_value(item, &checked, &others.join(", ")));
    }
    if let Some(index) = ask_form::match_option(item, text) {
        return Pick::Value(ask_form::choice_value(item, &[index], ""));
    }
    if item.other && !text.trim().is_empty() {
        return Pick::Value(ask_form::choice_value(item, &[], text));
    }
    Pick::NotAnOption
}

/// How one card of a form ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FormOutcome {
    Answered,
    Skipped,
    Timeout,
    Cancelled,
}

/// The reply omp gets when a card goes unanswered: the answers given so far with the presets of the
/// rest, unless a required field is still empty (omp then counts the form as unanswered).
fn as_it_stands(
    form: &crate::ask_form::Form,
    data: &std::collections::HashMap<String, crate::ask_form::FormValue>,
) -> Value {
    if form
        .fields
        .iter()
        .any(|item| !crate::ask_form::field_error(item, data.get(&item.name)).is_empty())
    {
        return serde_json::json!({"cancelled": true, "timedOut": true});
    }
    serde_json::json!({"data": crate::ask_form::data_json(data)})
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
    let mut names: Vec<String> = crate::setup::read_mcp_servers(None)
        .keys()
        .cloned()
        .collect();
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
    let mut cut = line
        .chars()
        .take(width)
        .collect::<String>()
        .trim_end()
        .to_string();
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
pub fn approval_gate(agent: &ChatAgent) -> String {
    if agent.yolo() {
        return "yolo · nothing asks".to_string();
    }
    let approval_mode = agent.config().str("agent", "approval_mode", "write");
    if agent.mode() == "plan" {
        return "always-ask · reads only (plan mode)".to_string();
    }
    let policy = agent.approval_policy();
    if policy == "allow" {
        return format!("{approval_mode} · auto-allow · nothing asks");
    }
    if policy == "deny" {
        return format!("{approval_mode} · auto-deny");
    }
    let timeout = agent
        .config()
        .f64("approval", "timeout", PERMISSION_TIMEOUT);
    format!("{approval_mode} · asks · {timeout:.0}s")
}

/// The agent's state as every card shows it: the start banner, /new and /status read the same rows,
/// so the three never disagree on what the chat is running.
pub fn agent_rows(agent: &ChatAgent) -> Vec<(String, String)> {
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
        &args
            .unwrap_or_default()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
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

// --------------------------------------------------------------------------------------- state

/// One approval request waiting for a person: the option they pick, the card that asked, and a
/// notification the dialog waits on.
struct PermSlot {
    option_id: std::sync::Mutex<Option<String>>,
    params: Value,
    handle: tokio::sync::Mutex<Option<SentId>>,
    changed: tokio::sync::Notify,
}

impl PermSlot {
    fn new(params: Value) -> PermSlot {
        PermSlot {
            option_id: std::sync::Mutex::new(None),
            params,
            handle: tokio::sync::Mutex::new(None),
            changed: tokio::sync::Notify::new(),
        }
    }
}

/// The final answer of one ask: whoever takes the sender decides the dialog.
struct AskSlot {
    answer: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<Value>>>,
}

impl AskSlot {
    fn resolve(&self, value: Value) {
        let sender = self
            .answer
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        if let Some(sender) = sender {
            let _ = sender.send(value);
        }
    }
}

/// One open ask, question by question.
struct AskState {
    token: String,
    questions: Vec<Value>,
    index: usize,
    answers: Vec<Value>,
    slot: Arc<AskSlot>,
}

/// What one run has counted so far: its tool calls, the traces a flood window dropped, and the last
/// answer message it posted.
#[derive(Default)]
struct RunStats {
    tools: i64,
    dropped: i64,
    /// essential messages the platform refused after its own retries
    undelivered: i64,
    text_msg: Option<SentId>,
}

/// The run's answer as it arrives: text since the last tool call, the whole answer, the reasoning
/// still unflushed, and the calls seen.
#[derive(Default)]
struct RunBuffer {
    segment: String,
    answer: String,
    thinking: String,
    trace: HashMap<String, ToolTrace>,
    inputs: HashMap<String, Value>,
    held_todo: Vec<ToolTrace>,
    posted: std::collections::HashSet<String>,
    message_id: String,
    shown_len: usize,
}

/// One message the sender has to put on the wire, in the order the turn produced it.
enum Out {
    Post {
        kind: PostKind,
        body: String,
        essential: bool,
    },
    Delta(String),
    EndStream,
    Trace(String),
}

/// One run's renderer: an outbox and the sender that drains it, so a slow platform never holds up
/// the frames (`drain` never waits on the network; the sender does).
struct Run {
    tx: std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<Out>>>,
    stats: std::sync::Mutex<RunStats>,
    buf: std::sync::Mutex<RunBuffer>,
    sender: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    typing: std::sync::Mutex<Option<TypingGuard>>,
    /// set once the run's last message is out; a turn's sender waits on the agent's own run first
    done: tokio::sync::watch::Sender<bool>,
}

impl Run {
    fn new(
        tx: tokio::sync::mpsc::UnboundedSender<Out>,
        done: tokio::sync::watch::Sender<bool>,
    ) -> Run {
        Run {
            tx: std::sync::Mutex::new(Some(tx)),
            stats: std::sync::Mutex::new(RunStats::default()),
            buf: std::sync::Mutex::new(RunBuffer::default()),
            sender: std::sync::Mutex::new(None),
            typing: std::sync::Mutex::new(None),
            done,
        }
    }

    fn enqueue(&self, item: Out) {
        let tx = self
            .tx
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        if let Some(tx) = tx {
            let _ = tx.send(item);
        }
    }

    /// Close the outbox: the sender posts what is left, then stops.
    fn close(&self) {
        let sender = self
            .tx
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        drop(sender);
    }

    fn post(&self, kind: PostKind, body: String, essential: bool) {
        self.enqueue(Out::Post {
            kind,
            body,
            essential,
        });
    }

    fn stats(&self) -> std::sync::MutexGuard<'_, RunStats> {
        self.stats
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn buf(&self) -> std::sync::MutexGuard<'_, RunBuffer> {
        self.buf.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}

/// Closes a run even when the future holding it is dropped (a turn cancelled by the gateway), so a
/// sender never waits on an outbox nobody will close. It also clears `busy` and `prompt_pending`
/// on every way out of a turn, the `finally` of the Python port: with `busy` left set, a run the
/// agent then started on its own routed its frames to a turn queue nobody drains, and the chat went
/// deaf until the next message (personal-agent-bot, 2026-12-11 07:53).
struct RunCloser {
    run: Arc<Run>,
    agent: std::sync::Weak<ChatAgent>,
}

impl Drop for RunCloser {
    fn drop(&mut self) {
        self.run.close();
        if let Some(agent) = self.agent.upgrade() {
            let mut state = agent.state();
            state.busy = false;
            state.prompt_pending = false;
        }
    }
}

/// What arrives on the agent's one ordered stream: a frame, or a barrier that says "everything
/// before this has been handled".
enum Incoming {
    Frame(Update),
    Barrier(tokio::sync::oneshot::Sender<()>),
}

/// What `/new` did: started a fresh process, or waits for the running turn to end.
pub enum NewSession {
    Started(String),
    Pending,
}

#[derive(Default)]
struct State {
    client: Option<Arc<dyn AgentConn>>,
    ingress: Option<tokio::sync::mpsc::UnboundedSender<Incoming>>,
    /// bumped per started pump and per retired process; a pump whose number is stale stops
    pump_generation: u64,
    session_id: String,
    cwd: String,
    agent_version: String,
    info: Value,
    options: Value,
    /// the `usage` object of the last prompt result; schedule_run's card reads it
    usage: Value,
    /// how the last turn ended (`end_turn`, `cancelled`, …), for a run card
    stop_reason: String,
    models: Vec<Value>,
    asked: std::collections::HashSet<(String, String)>,
    turns: i64,
    tools_used: i64,
    busy: bool,
    yolo: bool,
    verbose: bool,
    reasoning: bool,
    advisor: bool,
    last_used: f64,
    ask_slots: Vec<AskState>,
    /// (field title, text) typed on a select card, handed to the input omp opens for "Other"
    form_other: Option<(String, String)>,
    /// dialogs omp itself cancelled; a card still asking one closes instead of holding a message
    cancelled_dialogs: std::collections::HashSet<String>,
    plan_review: String,
    pending_schedules: BTreeMap<String, Proposal>,
    context: ContextUsage,
    context_good: Option<i64>,
    compactions_seen: Option<usize>,
    context_warned: bool,
    compact_turn: bool,
    user_cancel: bool,
    prompt_pending: bool,
    killing_jobs: bool,
    kill_jobs_after_turn: bool,
    last_plan: Vec<PlanItem>,
    pending_perm: HashMap<String, Arc<PermSlot>>,
    pending_wait: Option<tokio::task::JoinHandle<()>>,
    /// a `/new` that arrived while the chat was working; it starts when the work settles
    new_pending: bool,
    idle_run: Option<Arc<Run>>,
    turn_run: Option<Arc<Run>>,
    /// the run a mid-turn notice lands in, so it keeps its place among that run's messages
    notice_run: Option<Arc<Run>>,
    last_post: f64,
    frame_at: f64,
    last_action: String,
    jobs: HashMap<(String, String), JobCard>,
    job_groups: HashMap<String, Vec<String>>,
    job_spawned: HashMap<String, i64>,
    job_began: HashMap<(String, String), f64>,
    job_written: HashMap<String, f64>,
    job_body: HashMap<String, String>,
    job_opening: std::collections::HashSet<String>,
    background: HashMap<String, BackgroundJob>,
    advertised_commands: Vec<String>,
    btw_records: HashMap<String, Value>,
    btw_waiters: HashMap<String, tokio::sync::oneshot::Sender<Value>>,
    /// fire-and-forget work (a delayed job summary, a typing holder) a test can wait on
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// one subagent poll per chat while any job runs, and one background-job tick
    job_poll: Option<tokio::task::JoinHandle<()>>,
    background_poll: Option<tokio::task::JoinHandle<()>>,
    gateway_name: String,
    job_open_delay: f64,
}

/// One chat's omp agent: subprocess, session id, queue and counters.
pub struct ChatAgent {
    config: Config,
    key: String,
    surface: Arc<dyn Surface>,
    label: String,
    shared: bool,
    store: SessionStore,
    /// a policy `/approve` set while the process runs; the config file's value is the start-up one
    policy_override: std::sync::Mutex<Option<String>>,
    started: f64,
    state: std::sync::Mutex<State>,
    connector: std::sync::Mutex<Connector>,
    clock: std::sync::Mutex<ClockFn>,
    sleep: std::sync::Mutex<SleepFn>,
    me: std::sync::Weak<ChatAgent>,
}

impl ChatAgent {
    /// A chat's agent. `shared` marks a group or a channel, where other people read it.
    pub fn new(
        config: Config,
        key: impl Into<String>,
        surface: Arc<dyn Surface>,
    ) -> anyhow::Result<Arc<ChatAgent>> {
        Self::build(config, key.into(), surface, false)
    }

    pub fn shared(
        config: Config,
        key: impl Into<String>,
        surface: Arc<dyn Surface>,
    ) -> anyhow::Result<Arc<ChatAgent>> {
        Self::build(config, key.into(), surface, true)
    }

    fn build(
        config: Config,
        key: String,
        surface: Arc<dyn Surface>,
        shared: bool,
    ) -> anyhow::Result<Arc<ChatAgent>> {
        let store_path = crate::paths::expand(config.str("session", "store", ""));
        let store = SessionStore::open(&store_path)?;
        let label = surface.label().to_string();
        let stored = store.get(&key).unwrap_or(None);
        // /cwd is stored with the session; without reading it back a restart silently moved the
        // chat to the configured directory while still loading the session from the other one
        let configured = config.str("agent", "cwd", "~");
        let kept = stored.map(|record| record.cwd).unwrap_or_default();
        // a directory removed since then would make every turn fail to start; fall back
        let cwd = if !kept.is_empty() && crate::paths::expand(&kept).is_dir() {
            kept
        } else {
            configured
        };
        let prefs = store.prefs(&key).unwrap_or_default();
        let reasoning = pref(
            &prefs,
            "reasoning",
            !shared && config.bool("stream", "show_reasoning", false),
        );
        // the advisor's notes: on by default in a direct chat, since omp only sends them when its
        // advisor is enabled, and a correction the agent got is one the person should see
        let advisor = pref(
            &prefs,
            "advisor",
            !shared && config.bool("stream", "show_advisor", true),
        );
        let verbose = pref(
            &prefs,
            "verbose",
            !shared && config.bool("stream", "show_tool_calls", true),
        );
        // yolo survives /new: it is stored per chat, like model/mode/thinking. With no stored choice
        // the config decides, so setup can ship yolo on.
        let yolo = match prefs.get("yolo") {
            None => config.bool("agent", "yolo", false),
            Some(value) => value == "on",
        };
        // the ask died with the omp process that asked it; a card left from it would hold every new
        // message and turn a tap into a fresh prompt instead of an answer
        if stored_option_source(&store, &key) == "ask" {
            let _ = store.delete_pref(&key, "pending_options");
        }
        let context_size = prefs
            .get("context_size")
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0);
        let gateway_name = {
            let name = config.str("gateway", "name", "telegram");
            if name.is_empty() {
                "telegram".to_string()
            } else {
                name
            }
        };
        let now = wall_now();
        let state = State {
            cwd,
            agent_version: String::new(),
            info: Value::Object(serde_json::Map::new()),
            options: Value::Object(serde_json::Map::new()),
            yolo,
            verbose,
            reasoning,
            advisor,
            last_used: now,
            context: ContextUsage {
                used: 0,
                size: context_size,
            },
            gateway_name,
            job_open_delay: JOB_OPEN_DELAY,
            ..State::default()
        };
        let clock: ClockFn = Arc::new(monotonic_now);
        let sleep: SleepFn = Arc::new(|seconds| {
            Box::pin(async move {
                if seconds > 0.0 {
                    tokio::time::sleep(Duration::from_secs_f64(seconds)).await;
                } else {
                    tokio::task::yield_now().await;
                }
            })
        });
        Ok(Arc::new_cyclic(move |me| ChatAgent {
            config,
            key,
            surface,
            label,
            shared,
            store,
            policy_override: std::sync::Mutex::new(None),
            started: now,
            state: std::sync::Mutex::new(state),
            connector: std::sync::Mutex::new(default_connector()),
            clock: std::sync::Mutex::new(clock),
            sleep: std::sync::Mutex::new(sleep),
            me: me.clone(),
        }))
    }

    // ------------------------------------------------------------------- reading

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// The clock the chat shows elapsed times on; a test replaces it.
    fn now(&self) -> f64 {
        (self
            .clock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()))()
    }

    /// One wait in the engine's own loops; a test replaces it so a recheck does not sleep.
    async fn sleep(&self, seconds: f64) {
        let sleeper = self
            .sleep
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        sleeper(seconds).await
    }

    fn weak(&self) -> std::sync::Weak<ChatAgent> {
        self.me.clone()
    }

    fn me(&self) -> Option<Arc<ChatAgent>> {
        self.me.upgrade()
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn surface(&self) -> &Arc<dyn Surface> {
        &self.surface
    }

    pub fn store(&self) -> &SessionStore {
        &self.store
    }

    /// Whether the chat is a group or a channel, where other people read it.
    pub fn is_shared(&self) -> bool {
        self.shared
    }

    pub fn session_id(&self) -> String {
        self.state().session_id.clone()
    }

    pub fn set_session_id(&self, session_id: impl Into<String>) {
        self.state().session_id = session_id.into();
    }

    pub fn cwd(&self) -> String {
        self.state().cwd.clone()
    }

    pub fn set_cwd(&self, cwd: impl Into<String>) {
        self.state().cwd = cwd.into();
    }

    pub fn agent_version(&self) -> String {
        self.state().agent_version.clone()
    }

    pub fn info(&self) -> Value {
        self.state().info.clone()
    }

    pub fn turns(&self) -> i64 {
        self.state().turns
    }

    pub fn tools_used(&self) -> i64 {
        self.state().tools_used
    }

    pub fn started_at(&self) -> f64 {
        self.started
    }

    pub fn last_used(&self) -> f64 {
        self.state().last_used
    }

    pub fn busy(&self) -> bool {
        self.state().busy
    }

    pub fn set_busy(&self, busy: bool) {
        self.state().busy = busy;
    }

    /// Something of the agent's own is running right now, whoever started it.
    ///
    /// `busy` only follows a turn a message asked for. A run omp starts on its own — a background
    /// job reported back, a subagent woke the agent — leaves `busy` false while it works, so a check
    /// that read only `busy` evicted the process mid-run.
    pub fn working(&self) -> bool {
        let state = self.state();
        state.busy || state.idle_run.is_some() || state.pending_wait.is_some()
    }

    /// Whether the idle sweep may reclaim this chat's process: nothing of the agent's is running
    /// and its last visible message is older than `idle` seconds.
    ///
    /// One decision both transports ask, so neither can keep its own copy of the bug where a run
    /// omp started on its own (`busy` false) was evicted mid-flight.
    pub fn idle_expired(&self, idle: f64) -> bool {
        // `last_used` is set on the wall clock (the same clock the transports compare with)
        self.has_client() && !self.working() && wall_now() - self.last_used() > idle
    }

    pub fn yolo(&self) -> bool {
        self.state().yolo
    }

    /// ompwire's own mode; before omp first answers (a restart), the chat's stored choice.
    pub fn mode(&self) -> String {
        let current = self
            .state()
            .options
            .pointer("/mode/currentValue")
            .map(value_text)
            .unwrap_or_default();
        if !current.is_empty() {
            return current;
        }
        let stored = self.store.prefs(&self.key).unwrap_or_default();
        let mode = stored.get("mode").cloned().unwrap_or_default();
        if mode.is_empty() {
            "default".to_string()
        } else {
            mode
        }
    }

    pub fn verbose(&self) -> bool {
        self.state().verbose
    }

    pub fn reasoning(&self) -> bool {
        self.state().reasoning
    }

    pub fn advisor(&self) -> bool {
        self.state().advisor
    }

    pub fn context(&self) -> ContextUsage {
        self.state().context
    }

    /// The agent's choices in one shape for every picker (`model`, `thinking`, `mode`).
    pub fn options(&self) -> Value {
        self.state().options.clone()
    }

    pub fn set_options(&self, options: Value) {
        self.state().options = options;
    }

    /// The `usage` object of the last prompt result (`{}` before any turn).
    pub fn usage(&self) -> Value {
        self.state().usage.clone()
    }

    /// How the last turn ended (`end_turn`, `cancelled`, …); "" before any turn.
    pub fn last_stop_reason(&self) -> String {
        self.state().stop_reason.clone()
    }

    /// "provider/id" from the last `get_state`, "" when unknown.
    pub fn model_label(&self) -> String {
        self.state()
            .options
            .pointer("/model/currentValue")
            .map(value_text)
            .unwrap_or_default()
    }

    /// The thinking level from the last `get_state`, "" when unknown.
    pub fn thinking(&self) -> String {
        self.state()
            .options
            .pointer("/thinking/currentValue")
            .map(value_text)
            .unwrap_or_default()
    }

    /// "", "pending" or "revise".
    pub fn plan_review(&self) -> String {
        self.state().plan_review.clone()
    }

    pub fn pending_ask(&self) -> Option<PendingAsk> {
        let state = self.state();
        state.ask_slots.first().map(|ask| PendingAsk {
            token: ask.token.clone(),
            index: ask.index,
            questions: ask.questions.clone(),
        })
    }

    pub fn pending_options(&self) -> Vec<String> {
        stored_options(&self.store, &self.key).0
    }

    pub fn set_pending_options(&self, options: Vec<String>) {
        if options.is_empty() {
            let _ = self.store.delete_pref(&self.key, "pending_options");
            return;
        }
        // an ask lives in the omp process; a restart ends it, so its card must not outlive it
        let source = if self.pending_ask().is_some() {
            "ask"
        } else {
            "reply"
        };
        let body = serde_json::json!({"options": options, "source": source}).to_string();
        let _ = self.store.set_pref(&self.key, "pending_options", &body);
    }

    /// An ask as the chat sees it, for a test: `questions` questions, each offering `options`, and
    /// the receiver the agent's reader would be handed. `None` never arrives by itself; the test
    /// takes it with [`ChatAgent::close_ask_for_test`].
    #[cfg(test)]
    pub(crate) fn push_ask_for_test(
        &self,
        token: &str,
        questions: usize,
        options: &[&str],
    ) -> tokio::sync::oneshot::Receiver<Value> {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let labels: Vec<Value> = options
            .iter()
            .map(|label| serde_json::json!({"label": label}))
            .collect();
        let asked: Vec<Value> = (0..questions.max(1))
            .map(|index| {
                serde_json::json!({
                    "id": format!("q{index}"),
                    "question": "Minum apa?",
                    "options": labels,
                })
            })
            .collect();
        self.state().ask_slots.push(AskState {
            token: token.to_string(),
            questions: asked,
            index: 0,
            answers: Vec::new(),
            slot: Arc::new(AskSlot {
                answer: std::sync::Mutex::new(Some(sender)),
            }),
        });
        self.set_pending_options(options.iter().map(|label| label.to_string()).collect());
        receiver
    }

    /// Close the open ask the way the agent's reader does once the answer is handed over.
    #[cfg(test)]
    pub(crate) fn close_ask_for_test(&self) {
        self.state().ask_slots.clear();
        self.set_pending_options(Vec::new());
    }

    /// Proposals an agent offered and nobody has created or dropped yet.
    pub fn pending_schedules(&self) -> Vec<String> {
        self.state().pending_schedules.keys().cloned().collect()
    }

    pub fn take_pending_schedule(&self, name: &str) -> Option<Proposal> {
        self.state().pending_schedules.remove(name)
    }

    /// What a message means while a turn runs: steer | followup | queue.
    pub fn busy_mode(&self) -> String {
        let stored = self.store.prefs(&self.key).unwrap_or_default();
        if let Some(value) = stored.get("busy")
            && matches!(value.as_str(), "steer" | "followup" | "queue")
        {
            return value.clone();
        }
        let legacy = {
            let telegram = self.config.str("telegram", "busy_message", "");
            if telegram.is_empty() {
                self.config.str("whatsapp", "busy_message", "")
            } else {
                telegram
            }
        };
        if matches!(legacy.as_str(), "steer" | "followup" | "queue") {
            legacy
        } else {
            "steer".to_string()
        }
    }

    pub fn set_busy_mode(&self, value: &str) -> anyhow::Result<String> {
        if !matches!(value, "steer" | "followup" | "queue") {
            return Err(anyhow::Error::new(AgentError::Failed(format!(
                "unknown busy mode {value:?}; choose steer, followup or queue"
            ))));
        }
        self.store.set_pref(&self.key, "busy", value)?;
        Ok(value.to_string())
    }

    /// The approval policy this agent answers with: the config's, unless `/approve` replaced it while
    /// the process runs. A transport that writes the override file calls this so the running agent
    /// starts answering with the new policy without a respawn.
    pub fn approval_policy(&self) -> String {
        let override_value = self
            .policy_override
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        match override_value {
            Some(value) => value,
            None => approval_policy(&self.config),
        }
    }

    /// Replace the live approval policy (`ask` | `allow` | `deny`).
    pub fn set_approval_policy(&self, value: &str) {
        *self
            .policy_override
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(value.to_string());
    }

    /// Turn the tool trace, the reasoning or the advisor on or off for this chat only.
    ///
    /// Stored per chat key, so it survives /new and a restart, and one group asking for the trace
    /// does not turn it on in every other chat.
    pub fn set_display(&self, display: Display, on: bool) {
        {
            let mut state = self.state();
            match display {
                Display::Verbose => state.verbose = on,
                Display::Reasoning => state.reasoning = on,
                Display::Advisor => state.advisor = on,
            }
        }
        let _ = self.store.set_pref(
            &self.key,
            display.pref_name(),
            if on { "on" } else { "off" },
        );
    }

    pub fn has_client(&self) -> bool {
        self.state().client.is_some()
    }

    pub fn client(&self) -> Option<Arc<dyn AgentConn>> {
        self.state().client.clone()
    }

    pub fn set_client(&self, client: Option<Arc<dyn AgentConn>>) {
        self.state().client = client;
    }

    pub fn advertised_commands(&self) -> Vec<String> {
        self.state().advertised_commands.clone()
    }

    /// What omp advertised as a slash command, by its name.
    pub fn set_advertised_commands(&self, names: Vec<String>) {
        self.state().advertised_commands = names;
    }

    /// Replace the connector that builds the agent process (tests only: they script one instead of
    /// spawning omp).
    pub fn set_connector(&self, connector: Connector) {
        *self
            .connector
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = connector;
    }

    /// Replace the engine's clock (tests only).
    pub fn set_clock(&self, clock: ClockFn) {
        *self
            .clock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = clock;
    }

    /// Replace the engine's sleep (tests only).
    pub fn set_sleep(&self, sleep: SleepFn) {
        *self
            .sleep
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = sleep;
    }

    /// Change how long a `task` call's summary waits for the rest of its start frames (tests only).
    pub fn set_job_open_delay(&self, seconds: f64) {
        self.state().job_open_delay = seconds;
    }

    // ------------------------------------------------------------------ lifecycle

    pub async fn ensure(&self) -> anyhow::Result<()> {
        if let Some(client) = self.client()
            && client.alive()
        {
            return Ok(());
        }
        let record = self.store.get(&self.key).unwrap_or(None);
        let resume = record.map(|row| row.session_id).unwrap_or_default();
        // the chat's model and thinking ride on the command line, so the new process starts on
        // them instead of taking a set_model round trip after `ready`. omp refuses to start on a
        // model a provider has since dropped: then start without them, and the preference pass
        // below reports the failure the way a picked model always has.
        let first = match self.connect(&resume, true).await {
            Err(exc) if self.has_pref_flags() => {
                warn!(
                    "start with the stored model/thinking failed for {} ({exc}); starting without them",
                    self.label
                );
                self.close_client().await;
                self.connect(&resume, false).await
            }
            other => other,
        };
        let state = match first {
            Ok(state) => state,
            Err(exc) => {
                if resume.is_empty() {
                    return Err(exc);
                }
                // the transcript is gone (deleted, or another machine's): start fresh, say so
                warn!(
                    "resume {} failed for {} ({exc}); starting a new session",
                    short_id(&resume),
                    self.label
                );
                self.close_client().await;
                self.connect("", false).await?
            }
        };
        self.seed_context();
        self.apply_preferences().await;
        let _ = state;
        Ok(())
    }

    /// Start one process and adopt it: session id, options, the frame pump.
    async fn connect(&self, resume: &str, prefs: bool) -> anyhow::Result<Value> {
        let request = self.build_request(resume, prefs);
        let connector = {
            self.connector
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone()
        };
        let client = connector(request).await?;
        {
            let mut state = self.state();
            state.client = Some(client.clone());
        }
        if let Some(rx) = client.take_updates() {
            self.start_pump(rx);
        }
        let state = match client.state().await {
            Ok(state) => state,
            Err(exc) => {
                self.close_client().await;
                return Err(anyhow::Error::new(exc));
            }
        };
        let session_id = state.get("sessionId").map(value_text).unwrap_or_default();
        let version = {
            let current = self.agent_version();
            if current.is_empty() {
                omp_version(&self.config.str("acp", "command", "omp")).await
            } else {
                current
            }
        };
        let cwd = self.cwd();
        {
            let mut locked = self.state();
            locked.session_id = session_id.clone();
            locked.agent_version = version.clone();
            locked.info = serde_json::json!({"agentInfo": {"name": "omp", "version": version}});
        }
        let _ = self.store.put(&self.key, &session_id, &cwd);
        let _ = self
            .store
            .set_pref(&self.key, "context_size", &self.context().size.to_string());
        info!(
            "agent up for {}: omp {} (approval={}, session={}{})",
            self.label,
            if version.is_empty() { "?" } else { &version },
            if self.yolo() {
                "yolo".to_string()
            } else {
                self.config.str("agent", "approval_mode", "write")
            },
            short_id(&session_id),
            if resume == session_id {
                ", resumed"
            } else {
                ""
            }
        );
        self.rebuild_options(Some(state.clone()), false).await;
        // the model roster is the slowest answer omp gives at startup (~0.7 s); the chat does not
        // wait for it. Each process is still asked once, so a model a provider added shows up.
        if let Some(agent) = self.me() {
            let handle = tokio::spawn(async move { agent.load_models_for(&client).await });
            self.state().tasks.push(handle);
        }
        Ok(state)
    }

    /// The start command for a process, with the chat's stored model and thinking.
    #[cfg(test)]
    fn connect_request(&self, resume: &str) -> ConnectRequest {
        self.build_request(resume, true)
    }

    /// The model and thinking a new process starts on: the stored choice, else the config's, the
    /// same order `apply_preferences` reads. A model without its provider stays off the line.
    fn pref_flags(&self) -> Vec<String> {
        let stored = self.prefs();
        let pick = |key: &str| {
            let value = stored.get(key).cloned().unwrap_or_default();
            if value.is_empty() {
                self.config.str("agent", key, "")
            } else {
                value
            }
        };
        let mut flags = Vec::new();
        let model = pick("model");
        if model.contains('/') {
            flags.push(format!("--model={model}"));
        }
        let thinking = pick("thinking");
        if OMP_THINKING_LEVELS.contains(&thinking.as_str()) {
            flags.push(format!("--thinking={thinking}"));
        }
        flags
    }

    fn has_pref_flags(&self) -> bool {
        !self.pref_flags().is_empty()
    }

    fn build_request(&self, resume: &str, prefs: bool) -> ConnectRequest {
        let mut args = agent_args(&self.config);
        if prefs {
            args.extend(self.pref_flags());
        }
        let mut approval = if self.yolo() {
            "yolo".to_string()
        } else {
            self.config.str("agent", "approval_mode", "")
        };
        if self.mode() == "plan" {
            // every tool call asks, and the permission path refuses each write: plan mode only reads
            approval = "always-ask".to_string();
        }
        let hint = crate::config::system_prompt(&self.config, None);
        if !approval.is_empty() {
            args.push(format!("--approval-mode={approval}"));
        }
        if !hint.is_empty() {
            args.push("--append-system-prompt".to_string());
            args.push(hint);
        }
        if !resume.is_empty() {
            args.push("--resume".to_string());
            args.push(resume.to_string());
        }
        ConnectRequest {
            command: self.config.str("acp", "command", "omp"),
            args,
            cwd: self.cwd(),
            env: child_env(),
            startup_timeout: Duration::from_secs_f64(self.config.f64(
                "acp",
                "startup_timeout",
                60.0,
            )),
            resume: resume.to_string(),
            agent: self.weak(),
        }
    }

    /// Pump the agent's frames into the engine's one ordered stream, and answer barriers in order.
    fn start_pump(&self, mut rx: tokio::sync::mpsc::UnboundedReceiver<Update>) {
        let (tx, mut ingress) = tokio::sync::mpsc::unbounded_channel::<Incoming>();
        let generation = {
            let mut state = self.state();
            state.ingress = Some(tx.clone());
            state.pump_generation += 1;
            state.pump_generation
        };
        let Some(agent) = self.me() else {
            return;
        };
        let gate = agent.clone();
        tokio::spawn(async move {
            while let Some(update) = rx.recv().await {
                // a retired process keeps talking while it exits; the chat already belongs to the
                // next one, so its frames go nowhere
                if gate.state().pump_generation != generation {
                    break;
                }
                if tx.send(Incoming::Frame(update)).is_err() {
                    break;
                }
            }
        });
        tokio::spawn(async move {
            while let Some(item) = ingress.recv().await {
                match item {
                    Incoming::Frame(update) => agent.on_update(update).await,
                    Incoming::Barrier(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
    }

    /// Everything the agent has already said has been handled when this returns.
    async fn flush_ingress(&self) {
        let ingress = self.state().ingress.clone();
        let Some(ingress) = ingress else { return };
        let (tx, rx) = tokio::sync::oneshot::channel();
        if ingress.send(Incoming::Barrier(tx)).is_err() {
            return;
        }
        let _ = rx.await;
    }

    /// Close the agent process; the chat keeps its store and comes back on the next message.
    pub async fn stop_process(&self) -> anyhow::Result<()> {
        // the work it waited on dies with the process
        self.end_pending_wait();
        self.close_client().await;
        Ok(())
    }

    async fn close_client(&self) {
        if let Some(client) = self.take_client() {
            client.close().await;
        }
    }

    /// Hand the process over and forget it: ingress, model roster and client leave the chat state.
    fn take_client(&self) -> Option<Arc<dyn AgentConn>> {
        let mut state = self.state();
        state.ingress = None;
        // omp reads its model roster once, at startup: the list the picker kept belongs to the
        // process going away, so the next one is asked again. Without this a model added to a
        // provider never showed in /model until the whole gateway restarted.
        state.models.clear();
        state.client.take()
    }

    /// Close the process without waiting for it. Only for a process whose session nothing will
    /// resume (`/new`, `/cwd`): it flushes its own transcript while the next one starts, so a slow
    /// exit (up to 3 s per close stage) no longer holds the chat. A resume of the same session
    /// must use `close_client`, or two processes would write one transcript.
    fn retire_client(&self) {
        if let Some(client) = self.take_client() {
            self.state().pump_generation += 1;
            let handle = tokio::spawn(async move { client.close().await });
            self.state().tasks.push(handle);
        }
    }

    pub async fn shutdown(&self) -> anyhow::Result<()> {
        self.stop_process().await
    }

    pub async fn respawn(&self, yolo: bool) -> anyhow::Result<()> {
        self.state().yolo = yolo;
        let _ = self
            .store
            .set_pref(&self.key, "yolo", if yolo { "on" } else { "off" });
        self.forget_turn();
        self.close_client().await;
        self.ensure().await
    }

    /// `/model refresh`: re-read the provider rosters (omp's `models refresh`, which rewrites the
    /// shared model cache every omp process reads at startup), then restart this chat's process
    /// on the same session so it loads them. Refused while something of the agent's runs, like a
    /// mode change: a turn in flight is never cut. Returns how many models the new process offers.
    pub async fn reload_models(&self) -> anyhow::Result<usize> {
        if self.working() {
            anyhow::bail!("a turn is still running; try again when it ends");
        }
        let command = self.config.str("acp", "command", "omp");
        let refresh = tokio::process::Command::new(&command)
            .args(["models", "refresh"])
            .env_clear()
            .envs(child_env())
            .output();
        match tokio::time::timeout(Duration::from_secs(180), refresh).await {
            Ok(Ok(output)) if output.status.success() => {}
            Ok(Ok(output)) => {
                let tail = String::from_utf8_lossy(&output.stderr);
                let tail = tail.trim().lines().last().unwrap_or("").to_string();
                anyhow::bail!("omp models refresh failed: {tail}");
            }
            Ok(Err(exc)) => anyhow::bail!("omp models refresh did not start: {exc}"),
            Err(_) => anyhow::bail!("omp models refresh took longer than 3 minutes"),
        }
        self.close_client().await;
        self.ensure().await?;
        self.models_ready().await;
        Ok(self.state().models.len())
    }

    /// The person ended this turn on purpose; a restart must not bring it back.
    pub fn forget_turn(&self) {
        self.state().user_cancel = true;
        let _ = self.store.end_turn(&self.key);
    }

    // ------------------------------------------------------------------- context

    fn seed_context(&self) {
        // The first context read after a restart can be an unanchored sliver; the transcript knows
        // what the last real call carried, so that is the reference to hold it against.
        let seen = match crate::omp_sessions::usage(&self.session_id()) {
            Some(seen) => seen,
            None => return,
        };
        let mut state = self.state();
        if state.compactions_seen.is_none() {
            state.compactions_seen = Some(seen.compactions.len());
        }
        if state.context_good.is_none() && seen.context != 0 {
            state.context_good = Some(seen.context);
            state.context.used = seen.context;
        }
    }

    /// omp logs each compaction in its transcript, and that log is the source used here: it survives
    /// restarts, and the context number alone cannot tell a compaction apart from a report omp could
    /// not anchor. A new entry since the last turn gets one notice.
    async fn report_compaction(&self) {
        let Some(seen) = crate::omp_sessions::usage(&self.session_id()) else {
            return;
        };
        let (known, compact_turn, latest) = {
            let mut state = self.state();
            let known = state.compactions_seen;
            state.compactions_seen = Some(seen.compactions.len());
            let turn = state.compact_turn;
            (known, turn, seen.compactions.last().cloned())
        };
        let Some(latest) = latest else { return };
        let Some(known) = known else { return };
        if seen.compactions.len() <= known || compact_turn {
            return;
        }
        if latest.after != 0 {
            // the size right after compaction is the honest number until the next call reports
            let mut state = self.state();
            state.context_good = Some(latest.after);
        }
        self.context_notice(&format!(
            "🗜️ omp compacted the context at {} · {} → {}",
            at_wib(&latest.at),
            tokens(Some(latest.before)),
            tokens(Some(latest.after))
        ))
        .await;
    }

    async fn refresh_options(&self, state: Option<Value>) {
        self.rebuild_options(state, true).await;
    }

    /// The model roster for the process that just started, asked after the chat already has it.
    /// A list for a process the chat has since replaced is dropped.
    async fn load_models_for(&self, client: &Arc<dyn AgentConn>) {
        let current = self.client();
        if !current.is_some_and(|now| Arc::ptr_eq(&now, client)) || !self.state().models.is_empty()
        {
            return;
        }
        match client.models().await {
            Ok(models) => {
                let current = self.client();
                if !current.is_some_and(|now| Arc::ptr_eq(&now, client)) {
                    return;
                }
                self.state().models = models;
                self.rebuild_options(None, false).await;
            }
            Err(exc) => log_agent_error(&self.label, "model list", &exc),
        }
    }

    /// A picker about to show the model list: wait for the roster when the background load has not
    /// answered yet, so the first /model after /new is not empty.
    pub async fn models_ready(&self) {
        if self.has_client() && self.state().models.is_empty() {
            self.refresh_options(None).await;
        }
    }

    /// Rebuild `options` from `get_state`. `fetch_models` asks omp for the roster when the chat has
    /// none; without it the model list stays as known (empty until the background load lands).
    async fn rebuild_options(&self, state: Option<Value>, fetch_models: bool) {
        let Some(client) = self.client() else {
            return;
        };
        let state = match state {
            Some(value) => value,
            None => match client.state().await {
                Ok(value) => value,
                Err(exc) => {
                    log_agent_error(&self.label, "state", &exc);
                    return;
                }
            },
        };
        let models = {
            let known = self.state().models.clone();
            if !known.is_empty() || !fetch_models {
                known
            } else {
                match client.models().await {
                    Ok(models) => {
                        self.state().models = models.clone();
                        models
                    }
                    Err(exc) => {
                        log_agent_error(&self.label, "model list", &exc);
                        Vec::new()
                    }
                }
            }
        };
        let levels = client.thinking_levels().await.unwrap_or_default();
        let model = state.get("model").cloned().unwrap_or(Value::Null);
        let current_model = if model
            .get("id")
            .map(|id| !value_text(id).is_empty())
            .unwrap_or(false)
        {
            format!(
                "{}/{}",
                value_text(model.get("provider").unwrap_or(&Value::Null)),
                value_text(model.get("id").unwrap_or(&Value::Null))
            )
        } else {
            String::new()
        };
        let model_values: Vec<Value> = models
            .iter()
            .filter(|entry| entry.get("id").map(|id| !value_text(id).is_empty()).unwrap_or(false))
            .map(|entry| {
                let id = value_text(entry.get("id").unwrap_or(&Value::Null));
                let name = match entry.get("name") {
                    Some(value) if !value_text(value).is_empty() => value_text(value),
                    _ => id.clone(),
                };
                serde_json::json!({
                    "value": format!("{}/{}", value_text(entry.get("provider").unwrap_or(&Value::Null)), id),
                    "name": name,
                })
            })
            .collect();
        let mode = {
            let current = self
                .state()
                .options
                .pointer("/mode/currentValue")
                .map(value_text)
                .unwrap_or_default();
            if !current.is_empty() {
                current
            } else {
                let stored = self.store.prefs(&self.key).unwrap_or_default();
                let value = stored.get("mode").cloned().unwrap_or_default();
                if value.is_empty() {
                    "default".to_string()
                } else {
                    value
                }
            }
        };
        let thinking = state
            .get("thinkingLevel")
            .map(value_text)
            .unwrap_or_default();
        let options = serde_json::json!({
            "model": {"id": "model", "currentValue": current_model, "options": model_values},
            "thinking": {"id": "thinking", "currentValue": thinking,
                         "options": levels.iter().map(|level| serde_json::json!({"value": level, "name": level})).collect::<Vec<_>>()},
            "mode": {"id": "mode", "currentValue": mode,
                     "options": [{"value": "default", "name": "default"}, {"value": "plan", "name": "plan"}]},
        });
        self.state().options = options;
        let usage = state.get("contextUsage").cloned().unwrap_or(Value::Null);
        let window = int_value(usage.get("contextWindow"));
        if window > 0 {
            self.on_usage(
                usage
                    .get("tokens")
                    .map(|value| int_value(Some(value)))
                    .unwrap_or(0),
                window,
            );
        }
    }

    /// RPC sends no usage event: the context meter and its warning read `get_state` per turn.
    async fn read_context(&self) {
        let Some(client) = self.client() else { return };
        if !client.alive() {
            return;
        }
        let state = match client.state().await {
            Ok(state) => state,
            Err(exc) => {
                log_agent_error(&self.label, "context read", &exc);
                return;
            }
        };
        let usage = state.get("contextUsage").cloned().unwrap_or(Value::Null);
        let window = int_value(usage.get("contextWindow"));
        if window > 0 {
            self.on_usage(
                usage
                    .get("tokens")
                    .map(|value| int_value(Some(value)))
                    .unwrap_or(0),
                window,
            );
        }
    }

    fn prefs(&self) -> BTreeMap<String, String> {
        self.store.prefs(&self.key).unwrap_or_default()
    }

    /// Set one option and keep `options` current; every setter goes through here.
    ///
    /// model and thinking go to the agent; `mode` is ompwire's own (plan mode, see `ask`).
    pub async fn set_option(&self, config_id: &str, value: &str) -> anyhow::Result<Value> {
        if config_id == "mode" {
            if value != "default" && value != "plan" {
                return Err(anyhow::Error::new(AgentError::Failed(format!(
                    "unknown mode {value:?}; choose default or plan"
                ))));
            }
            let changed = value != self.mode();
            {
                let mut state = self.state();
                let mut options = state.options.clone();
                if !options.is_object() {
                    options = serde_json::json!({});
                }
                if let Some(entry) = options.get_mut("mode") {
                    entry["currentValue"] = Value::from(value);
                } else {
                    options["mode"] =
                        serde_json::json!({"id": "mode", "currentValue": value, "options": []});
                }
                state.options = options;
            }
            let _ = self.store.set_pref(&self.key, "mode", value);
            if changed && self.has_client() && !self.busy() {
                // the approval mode is a process argument: the same session resumes under it
                self.stop_process().await?;
                self.ensure().await?;
            }
            return Ok(self.options());
        }
        if !self.has_client() {
            return Err(anyhow::Error::new(AgentError::Failed(
                "the agent is not running".to_string(),
            )));
        }
        self.state()
            .asked
            .insert((config_id.to_string(), value.to_string()));
        let outcome = match config_id {
            "model" => {
                let (provider, model_id) = match value.split_once('/') {
                    Some((provider, model_id)) if !model_id.is_empty() => (provider, model_id),
                    _ => {
                        return Err(anyhow::Error::new(AgentError::Failed(format!(
                            "model {value:?} is not provider/id"
                        ))));
                    }
                };
                self.client()
                    .expect("checked above")
                    .set_model(provider, model_id)
                    .await
                    .map(|_| ())
            }
            "thinking" => {
                self.client()
                    .expect("checked above")
                    .set_thinking(value)
                    .await
            }
            other => Err(AgentError::Failed(format!("unknown option {other:?}"))),
        };
        // the echo arrives before the reply; once the reply is in, a later report carrying the same
        // value is someone else's change
        self.state()
            .asked
            .remove(&(config_id.to_string(), value.to_string()));
        outcome.map_err(anyhow::Error::new)?;
        self.refresh_options(None).await;
        Ok(self.options())
    }

    async fn apply_preferences(&self) {
        let stored = self.prefs();
        for config_id in PREF_KEYS {
            let mut value = stored.get(config_id).cloned().unwrap_or_default();
            if value.is_empty() {
                value = self.config.str("agent", config_id, "");
            }
            if value.is_empty() || !self.has_client() {
                continue;
            }
            if config_id == "model" && !value.contains('/') {
                continue; // an ACP-era id without its provider; the agent's default stands
            }
            let current = self
                .options()
                .pointer(&format!("/{config_id}/currentValue"))
                .map(value_text)
                .unwrap_or_default();
            if value == current {
                continue;
            }
            match Box::pin(self.set_option(config_id, &value)).await {
                Ok(options) => info!(
                    "preference applied {config_id}={value} (session={}, source={}, effective={})",
                    short_id(&self.session_id()),
                    if stored.contains_key(config_id) {
                        "store"
                    } else {
                        "config"
                    },
                    options
                        .pointer(&format!("/{config_id}/currentValue"))
                        .map(value_text)
                        .unwrap_or_default()
                ),
                Err(exc) => warn!("set {config_id}={value} failed: {exc}"),
            }
        }
    }

    // ------------------------------------------------------------------- usage

    /// The context window as omp reports it after a turn. `pub(crate)` for the transport tests,
    /// which have no live agent to read it from.
    pub(crate) fn on_usage(&self, used: i64, size: i64) {
        let mut state = self.state();
        let good = state.context_good;
        if let Some(good) = good
            && !state.compact_turn
            && !crate::omp_sessions::plausible_context(used, good)
        {
            // omp anchors the number on the last assistant message; a turn resumed after a
            // restart can anchor on ~400 tokens against a 700k context. Keep the last good value.
            info!(
                "context report {used} ignored (last good {good}) chat={}",
                self.label
            );
            return;
        }
        state.context_good = Some(used);
        let resized = size > 0 && size != state.context.size;
        state.context = ContextUsage { used, size };
        if resized {
            let _ = self
                .store
                .set_pref(&self.key, "context_size", &size.to_string());
        }
        let warn_at = self.config.f64("stream", "compaction_warn", 0.6);
        let crossed = size > 0 && (used as f64 / size as f64) >= warn_at;
        let warned = state.context_warned;
        if size <= 0 {
            return;
        }
        if crossed {
            if !warned {
                state.context_warned = true;
                drop(state);
                let text = self.warning_text(used, size);
                let agent = self.me();
                if let Some(agent) = agent {
                    tokio::spawn(async move { agent.context_notice(&text).await });
                }
            }
        } else {
            state.context_warned = false;
        }
    }

    fn warning_text(&self, used: i64, size: i64) -> String {
        let threshold = crate::omp_config::read_compaction()
            .get("thresholdPercent")
            .cloned();
        let pct = used * 100 / size.max(1);
        match threshold {
            Some(Value::Number(number)) => {
                let value = number.as_i64().unwrap_or(0);
                format!("⚠️ context at {pct}% · omp compacts at {value}%")
            }
            _ => format!("⚠️ context at {pct}% ({})", context_line(used, size)),
        }
    }

    /// A notice outside a turn: `surface.notice` goes straight to the platform, so it is safe to
    /// call while `ask` is not running. A quiet chat gets the answer and nothing else.
    async fn context_notice(&self, text: &str) {
        if !self.verbose() {
            return;
        }
        if let Err(exc) = self.surface.notice(text).await {
            warn!("context notice failed chat={}: {exc}", self.label);
        }
    }

    /// A rendered card that lands after the turn yielded, posted as-is.
    async fn post_between_turns(&self, body: &str, kind: PostKind) {
        if let Err(exc) = self.surface.post(body, kind).await {
            warn!("{} card failed chat={}: {exc}", kind.as_str(), self.label);
        }
    }

    // -------------------------------------------------------------- option echo

    // Option changes the chat should hear about when omp makes them on its own: a model falling back
    // to another. Thinking is left out; it moves with the model.
    const WATCHED_OPTIONS: [&'static str; 1] = ["model"];

    /// Keeps `options` current and names a change ompwire did not ask for.
    fn on_options(&self, updated: Value) {
        if !updated.is_object() {
            return;
        }
        let previous = self.options();
        let asked = self.state().asked.clone();
        let mut changes: Vec<(String, String, String)> = Vec::new();
        for config_id in Self::WATCHED_OPTIONS {
            let old = previous
                .pointer(&format!("/{config_id}/currentValue"))
                .map(value_text)
                .unwrap_or_default();
            let new = updated
                .pointer(&format!("/{config_id}/currentValue"))
                .map(value_text)
                .unwrap_or_default();
            // an empty `old` is the first report of a session, not a change
            if !old.is_empty()
                && !new.is_empty()
                && old != new
                && !asked.contains(&(config_id.to_string(), new.clone()))
            {
                changes.push((config_id.to_string(), old, new));
            }
        }
        self.state().options = updated.clone();
        for (config_id, old, new) in changes {
            info!(
                "option changed by omp {} {config_id}: {old} -> {new}",
                self.label
            );
            if !self.verbose() {
                continue;
            }
            let text = format!(
                "⚙️ omp switched {config_id}: {} → {}",
                option_name(&previous, &config_id, &old),
                option_name(&updated, &config_id, &new)
            );
            self.turn_notice(&text);
        }
    }

    /// A notice that must keep its place among the run's messages, when one is open.
    fn turn_notice(&self, text: &str) {
        let run = self.state().notice_run.clone();
        match run {
            // mid-turn the chat is still receiving this turn's messages; a notice sent straight to
            // the platform would land above traces still waiting to go out
            Some(run) => run.post(PostKind::Text, text.to_string(), true),
            None => {
                let agent = self.me();
                let text = text.to_string();
                if let Some(agent) = agent {
                    tokio::spawn(async move { agent.context_notice(&text).await });
                }
            }
        }
    }

    /// model_changed or thinking_level_changed: fold the reported value into `options`.
    fn on_option_update(&self, update: &Update) {
        let raw = &update.raw;
        let mut updated = self.options();
        let event = raw.get("event").map(value_text).unwrap_or_default();
        if event == "thinking_level_changed" {
            let level = raw.get("thinkingLevel").map(value_text).unwrap_or_default();
            if !level.is_empty() {
                if !updated
                    .get("thinking")
                    .map(Value::is_object)
                    .unwrap_or(false)
                {
                    updated["thinking"] = serde_json::json!({"id": "thinking", "options": []});
                }
                updated["thinking"]["currentValue"] = Value::from(level);
            }
        }
        let model = raw.get("model").cloned().unwrap_or(Value::Null);
        let model_id = model.get("id").map(value_text).unwrap_or_default();
        if event == "model_changed" && !model_id.is_empty() {
            if !updated.get("model").map(Value::is_object).unwrap_or(false) {
                updated["model"] = serde_json::json!({"id": "model", "options": []});
            }
            updated["model"]["currentValue"] = Value::from(format!(
                "{}/{}",
                value_text(model.get("provider").unwrap_or(&Value::Null)),
                model_id
            ));
        }
        self.on_options(updated);
    }

    // ------------------------------------------------------------------ dialogs

    /// A dialog the agent opened (an approval, an ask form); `None` answers "cancelled".
    pub async fn on_dialog(&self, frame: Value) -> Option<Value> {
        let method = frame.get("method").map(value_text).unwrap_or_default();
        if method == "ask" {
            return Some(self.on_ask(&frame).await);
        }
        if method == "form" {
            return Some(self.on_form(&frame).await);
        }
        if method == "cancel" {
            // omp closed a dialog of its own (an abort, its own timeout): a card still asking it
            // must close rather than wait for an answer nobody will read. Not answered.
            let target = frame.get("targetId").map(value_text).unwrap_or_default();
            self.state().cancelled_dialogs.insert(target);
            return None;
        }
        if crate::rpc::is_approval(&frame) {
            let option = self.on_permission(&frame).await;
            return Some(match option {
                Some(option) => serde_json::json!({"value": option}),
                None => serde_json::json!({"cancelled": true}),
            });
        }
        if FORM_DIALOGS.contains(&method.as_str()) {
            return Some(self.on_form_field(&frame).await);
        }
        let title = frame.get("title").map(value_text).unwrap_or_default();
        info!(
            "dialog cancelled chat={} method={} title={:?}",
            self.label,
            method,
            title.chars().take(120).collect::<String>()
        );
        None
    }

    /// The ask tool's questions, as omp sends them through `ui.askDialog`.
    async fn on_ask(&self, frame: &Value) -> Value {
        let questions: Vec<Value> = frame
            .get("questions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|question| question.is_object())
            .collect();
        if questions.is_empty() {
            return serde_json::json!({"cancelled": true});
        }
        self.ask_person(questions, "").await.0
    }

    /// The ask tool's whole HTML form, as omp 19 sends it to an RPC host.
    ///
    /// A chat has no form, so each named control is asked as its own question card and the answers
    /// go back together as `data`, the way a browser submits the form. omp waits on this request
    /// with no timeout of its own (ask.timeout 0, plan mode), so it must always get a reply: left
    /// unanswered, the turn stalls with nothing on screen. Skip keeps a field's preset.
    ///
    /// A card nobody answers ends the form with what it holds: the answers given so far and the
    /// presets of the rest, as omp's own field-by-field walk does. A `timedOut` reply would make omp
    /// submit only the presets and drop those answers, so it is sent only when the form cannot be
    /// submitted as it stands (a required field still empty).
    async fn on_form(&self, frame: &Value) -> Value {
        use crate::ask_form;
        let html = frame.get("html").map(value_text).unwrap_or_default();
        let form = ask_form::parse(&html);
        let mut data = ask_form::defaults(&form);
        let named: Vec<usize> = (0..form.fields.len())
            .filter(|index| !form.fields[*index].name.is_empty())
            .collect();
        let cards: Vec<usize> = (0..form.cards.len())
            .filter(|index| !form.cards[*index].name.is_empty())
            .collect();
        let dialog = frame.get("id").map(value_text).unwrap_or_default();
        info!(
            "ask form chat={} fields={} cards={}",
            self.label,
            named.len(),
            cards.len()
        );
        for index in named {
            let item = form.fields[index].clone();
            let (outcome, value) = self.ask_form_field(&form, &item, &dialog).await;
            match outcome {
                FormOutcome::Cancelled => return serde_json::json!({"cancelled": true}),
                FormOutcome::Timeout => return as_it_stands(&form, &data),
                FormOutcome::Skipped => {
                    if !ask_form::field_error(&item, data.get(&item.name)).is_empty() {
                        // a required field left empty: omp counts the form as unanswered
                        return serde_json::json!({"cancelled": true, "timedOut": true});
                    }
                    continue;
                }
                FormOutcome::Answered => match value {
                    None => {
                        data.remove(&item.name);
                    }
                    Some(value) => {
                        data.insert(item.name.clone(), value);
                    }
                },
            }
        }
        for index in cards {
            let card = form.cards[index].clone();
            let title = form_title(&card.context, &card.question);
            let (outcome, picked, text) = self
                .ask_form_question(
                    &card.name,
                    &title,
                    &[card.yes.clone(), card.no.clone()],
                    &dialog,
                )
                .await;
            if outcome == FormOutcome::Cancelled {
                return serde_json::json!({"cancelled": true});
            }
            if outcome == FormOutcome::Timeout {
                // an unanswered card submits nothing, as a skip does
                return as_it_stands(&form, &data);
            }
            let said = if picked.is_empty() { text } else { picked }
                .trim()
                .to_lowercase();
            if said == card.yes.to_lowercase() || matches!(said.as_str(), "yes" | "y" | "ya") {
                data.insert(card.name.clone(), ask_form::FormValue::Bool(true));
            } else if said == card.no.to_lowercase()
                || matches!(said.as_str(), "no" | "n" | "tidak")
            {
                data.insert(card.name.clone(), ask_form::FormValue::Bool(false));
            }
        }
        serde_json::json!({"data": ask_form::data_json(&data)})
    }

    /// Ask one form control until its answer is one omp accepts: the outcome and the value. omp
    /// fails the whole ask on an invalid value, with no second round, so a refused answer is asked
    /// again here instead.
    async fn ask_form_field(
        &self,
        form: &crate::ask_form::Form,
        item: &crate::ask_form::Field,
        dialog: &str,
    ) -> (FormOutcome, Option<crate::ask_form::FormValue>) {
        use crate::ask_form;
        let labels: Vec<String> = if item.flag() {
            vec!["Yes".to_string(), "No".to_string()]
        } else if item.kind == "choice" {
            item.options
                .iter()
                .filter(|option| !option.disabled)
                .map(|option| option.label.clone())
                .collect()
        } else {
            Vec::new()
        };
        let hint = if item.array() {
            "tap one, or type several separated by commas".to_string()
        } else if item.kind == "text" && !item.placeholder.is_empty() {
            format!("e.g. {}", item.placeholder)
        } else {
            String::new()
        };
        let mut problem = String::new();
        loop {
            let mut line = form.question(item).to_string();
            if !hint.is_empty() {
                line.push_str(&format!(" ({hint})"));
            }
            if !problem.is_empty() {
                line.push_str(&format!("\n⚠️ {problem}"));
            }
            let title = form_title(form.context(item), &line);
            let (outcome, picked, text) = self
                .ask_form_question(&item.name, &title, &labels, dialog)
                .await;
            if outcome != FormOutcome::Answered {
                return (outcome, None);
            }
            let value = form_value(item, &picked, &text);
            let (problem_now, submitted) = match value {
                Pick::NotAnOption => ("that is not one of the options".to_string(), None),
                Pick::Value(value) => (ask_form::field_error(item, value.as_ref()), value),
            };
            if problem_now.is_empty() {
                return (FormOutcome::Answered, submitted);
            }
            problem = problem_now;
            info!(
                "ask form answer refused chat={} field={}: {problem}",
                self.label, item.name
            );
        }
    }

    /// One card of a form: (outcome, picked option label, typed text).
    async fn ask_form_question(
        &self,
        name: &str,
        title: &str,
        labels: &[String],
        dialog: &str,
    ) -> (FormOutcome, String, String) {
        let question = serde_json::json!({
            "id": name,
            "question": title,
            "options": labels.iter().map(|label| serde_json::json!({"label": label}))
                .collect::<Vec<_>>(),
        });
        let (reply, timed_out) = self.ask_person(vec![question], dialog).await;
        if truthy(reply.get("cancelled").unwrap_or(&Value::Bool(false))) {
            if !dialog.is_empty() && self.state().cancelled_dialogs.contains(dialog) {
                return (FormOutcome::Cancelled, String::new(), String::new());
            }
            return (
                if timed_out {
                    FormOutcome::Timeout
                } else {
                    FormOutcome::Skipped
                },
                String::new(),
                String::new(),
            );
        }
        let answer = reply
            .get("answers")
            .and_then(Value::as_array)
            .and_then(|answers| answers.first())
            .cloned()
            .unwrap_or(Value::Null);
        let picked = answer
            .get("selectedOptions")
            .and_then(Value::as_array)
            .and_then(|options| options.first())
            .map(value_text)
            .unwrap_or_default();
        let text = answer
            .get("customInput")
            .map(value_text)
            .unwrap_or_default();
        (FormOutcome::Answered, picked, text)
    }

    /// One field of the ask tool's HTML form, asked by a host that has no form dialog (omp 18.19). Cancelling any of them makes omp fail the whole
    /// ask as "cancelled by the user" and end the turn.
    async fn on_form_field(&self, frame: &Value) -> Value {
        let method = frame.get("method").map(value_text).unwrap_or_default();
        let title = frame.get("title").map(value_text).unwrap_or_default();
        let carried = self.state().form_other.take();
        if method == "input"
            && let Some((other_title, text)) = carried
            && other_title == title
        {
            // the answer was typed on the select card; omp now asks for the Other text itself
            return serde_json::json!({"value": text});
        }
        let options: Vec<String> = if method == "select" {
            frame
                .get("options")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .iter()
                .map(value_text)
                .collect()
        } else {
            Vec::new()
        };
        let other = options
            .iter()
            .find(|option| option.ends_with(OTHER_SUFFIX))
            .cloned();
        // the card has its own Other button; omp's own Other option would be a second one
        let shown: Vec<String> = options
            .iter()
            .filter(|option| Some(*option) != other.as_ref())
            .cloned()
            .collect();
        let labels: Vec<Value> = shown
            .iter()
            .map(|option| serde_json::json!({"label": option}))
            .collect();
        let reply = self
            .ask_person(
                vec![serde_json::json!({
                    "id": "field",
                    "question": title,
                    "options": labels,
                })],
                "",
            )
            .await
            .0;
        if truthy(reply.get("cancelled").unwrap_or(&Value::Bool(false))) {
            if method == "editor" {
                // omp's editor dialog has no timeout path: a cancel ends the ask, while the prefill
                // is the field's own default, which is what Skip promises
                return serde_json::json!({
                    "value": frame.get("prefill").map(value_text).unwrap_or_default()
                });
            }
            return reply;
        }
        let answer = reply
            .get("answers")
            .and_then(Value::as_array)
            .and_then(|answers| answers.first())
            .cloned()
            .unwrap_or(Value::Null);
        let picked = answer
            .get("selectedOptions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if let Some(first) = picked.first() {
            return serde_json::json!({"value": value_text(first)});
        }
        let text = answer
            .get("customInput")
            .map(value_text)
            .unwrap_or_default();
        if method != "select" {
            return serde_json::json!({"value": text});
        }
        let typed = text.trim().to_lowercase();
        if let Some(found) = shown
            .iter()
            .find(|option| option.trim().to_lowercase() == typed)
        {
            return serde_json::json!({"value": found});
        }
        if let Some(other) = other {
            self.state().form_other = Some((title, text));
            return serde_json::json!({"value": other});
        }
        info!(
            "form answer fits no option chat={} title={:?}; the field keeps its default",
            self.label,
            title.chars().take(120).collect::<String>()
        );
        serde_json::json!({"cancelled": true, "timedOut": true})
    }

    /// Put questions to the chat one at a time through the options card and wait until they are
    /// answered. A question is not an approval: it always reaches a person, whatever the approval
    /// policy says.
    async fn ask_person(&self, questions: Vec<Value>, dialog: &str) -> (Value, bool) {
        let token = format!("ask-{}", uuid_short());
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let slot = Arc::new(AskSlot {
            answer: std::sync::Mutex::new(Some(sender)),
        });
        self.state().ask_slots.push(AskState {
            token: token.clone(),
            questions,
            index: 0,
            answers: Vec::new(),
            slot,
        });
        self.show_ask_question(&token).await;
        let timeout = self.config.f64("approval", "timeout", PERMISSION_TIMEOUT);
        let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(timeout);
        let mut receiver = receiver;
        let mut timed_out = false;
        let mut answer = serde_json::json!({"cancelled": true});
        let mut note = "answered";
        loop {
            if !dialog.is_empty() && self.state().cancelled_dialogs.contains(dialog) {
                // the agent withdrew the question; the card closes instead of taking the next
                // message as its answer
                note = "closed: the agent stopped asking";
                answer = serde_json::json!({"cancelled": true});
                break;
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                warn!("ask timed out chat={} ({timeout:.0}s)", self.label);
                note = "timed out";
                timed_out = true;
                answer = serde_json::json!({"cancelled": true, "timedOut": true});
                break;
            }
            let tick = tokio::time::sleep(left.min(Duration::from_millis(200)));
            tokio::select! {
                result = &mut receiver => {
                    answer = match result {
                        Ok(value) => value,
                        Err(_) => serde_json::json!({"cancelled": true}),
                    };
                    break;
                }
                _ = tick => continue,
            }
        }
        self.state().ask_slots.retain(|ask| ask.token != token);
        self.set_pending_options(Vec::new());
        let _ = self.surface.retire_options(note).await;
        (answer, timed_out)
    }

    /// The open question becomes the options card.
    async fn show_ask_question(&self, token: &str) {
        let (labels, text) = {
            let state = self.state();
            let Some(ask) = state.ask_slots.iter().find(|ask| ask.token == token) else {
                return;
            };
            let question = ask.questions[ask.index].clone();
            (
                question_labels(&question),
                question
                    .get("question")
                    .map(value_text)
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| question.get("header").map(value_text).unwrap_or_default()),
            )
        };
        self.set_pending_options(labels.clone());
        if let Err(exc) = self.surface.offer_options(&labels, &text).await {
            warn!("could not offer the ask card chat={}: {exc}", self.label);
        }
    }

    /// Consume a chat answer for the open ask question. True when it was ours to take.
    pub async fn answer_ask(
        &self,
        text: Option<&str>,
        option_index: Option<usize>,
        skip: bool,
    ) -> anyhow::Result<bool> {
        let mut next_token: Option<String> = None;
        let mut resolved: Option<(Arc<AskSlot>, Value)> = None;
        {
            let mut state = self.state();
            let Some(ask) = state.ask_slots.first_mut() else {
                return Ok(false);
            };
            let question = ask.questions[ask.index].clone();
            let options = question_labels(&question);
            if skip {
                // a bare `cancelled` makes omp abort the whole turn (measured on 18.12.6); with
                // `timedOut` it answers every question with its recommended option, else the first,
                // and the agent carries on, which is what Skip promises
                resolved = Some((
                    ask.slot.clone(),
                    serde_json::json!({"cancelled": true, "timedOut": true}),
                ));
            } else {
                let id = question.get("id").cloned().unwrap_or(Value::Null);
                let answer = match option_index {
                    Some(index) if index < options.len() => Some(serde_json::json!({
                        "answers": [{"id": id, "selectedOptions": [options[index]]}]
                    })),
                    Some(_) => None,
                    None => text.filter(|value| !value.is_empty()).map(|value| {
                        serde_json::json!({
                            "answers": [{"id": id, "selectedOptions": [], "customInput": value}]
                        })
                    }),
                };
                let Some(answer) = answer else {
                    return Ok(false);
                };
                ask.answers.push(answer.clone());
                if ask.index + 1 < ask.questions.len() {
                    ask.index += 1;
                    next_token = Some(ask.token.clone());
                } else {
                    let single = ask.questions.len() == 1;
                    let final_answer = if single {
                        answer
                    } else {
                        let answers: Vec<Value> = ask
                            .answers
                            .iter()
                            .filter_map(|answer| answer.get("answers")?.get(0).cloned())
                            .collect();
                        serde_json::json!({"answers": answers})
                    };
                    resolved = Some((ask.slot.clone(), final_answer));
                }
            }
        }
        if let Some((slot, value)) = resolved {
            slot.resolve(value);
            return Ok(true);
        }
        let _ = self.surface.retire_options("answered").await;
        if let Some(token) = next_token {
            self.show_ask_question(&token).await;
        }
        Ok(true)
    }

    /// The option to answer an approval with: "Approve", "Deny", or None to cancel.
    async fn on_permission(&self, frame: &Value) -> Option<String> {
        let (tool, command) = crate::rpc::approval_detail(frame);
        // A newline separates commands in a shell, but the lexer reads it as a space: `ls` then
        // `rm -rf` looks like one command's arguments. No classifier may decide on that text, so a
        // command that spans lines goes to a person in write mode and fails the read test in plan
        // mode.
        let single_line = !command.contains('\n');
        // The strictest rule wins: a "deny" policy refuses everything; plan mode promises the chat
        // only reads, so an "allow" policy must not turn that into writes. Plan mode runs with
        // always-ask, so its reads come here too.
        let policy = self.approval_policy();
        if policy == "deny" {
            info!("permission auto-deny chat={} tool={tool}", self.label);
            return Some(DENY.to_string());
        }
        if self.mode() == "plan" {
            let reads = PLAN_READ_TOOLS.contains(&tool.as_str())
                || (tool == "bash" && single_line && crate::allowlist::is_read_only(&command));
            info!(
                "permission {} in plan mode chat={} tool={tool}: {}",
                if reads { "allowed" } else { "denied" },
                self.label,
                command.chars().take(120).collect::<String>()
            );
            return Some(if reads { APPROVE } else { DENY }.to_string());
        }
        if policy == "allow" {
            info!("permission auto-allow chat={} tool={tool}", self.label);
            return Some(APPROVE.to_string());
        }
        // A read-only command is not worth a button. Asking for `git log` teaches the habit of
        // tapping Allow without reading, which is exactly what the gate exists to prevent.
        if tool == "bash"
            && single_line
            && !command.is_empty()
            && crate::allowlist::is_read_only(&command)
        {
            info!(
                "permission auto-allow chat={} (read-only): {}",
                self.label,
                command.chars().take(120).collect::<String>()
            );
            return Some(APPROVE.to_string());
        }
        let token = format!("perm-{}", uuid_short()); // two requests can land in the same millisecond
        let params = serde_json::json!({
            "tool": tool,
            "command": command,
            "options": frame.get("options").cloned().unwrap_or_else(|| serde_json::json!([])),
        });
        let slot = Arc::new(PermSlot::new(params.clone()));
        self.state()
            .pending_perm
            .insert(token.clone(), slot.clone());
        let options = slot
            .params
            .get("options")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(value_text)
            .collect::<Vec<_>>();
        let labels: Vec<String> = options
            .iter()
            .map(|option| self.option_label(option))
            .collect();
        let (kind, detail) = permission_detail(&slot.params);
        match self
            .surface
            .ask_permission(&token, &kind, &detail, &labels)
            .await
        {
            Ok(handle) => *slot.handle.lock().await = handle,
            Err(exc) => warn!("could not send approval prompt: {exc}"),
        }
        info!(
            "permission requested chat={} tool={kind}: {}",
            self.label,
            detail.chars().take(120).collect::<String>()
        );
        let timeout = self.config.f64("approval", "timeout", PERMISSION_TIMEOUT);
        let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(timeout);
        loop {
            if let Some(option) = slot
                .option_id
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone()
            {
                self.state().pending_perm.remove(&token);
                return Some(option);
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                break;
            }
            let _ = tokio::time::timeout(left, slot.changed.notified()).await;
        }
        warn!(
            "permission timed out chat={} tool={kind} (denied)",
            self.label
        );
        // the slot goes before the card is rewritten: a timed-out request that stayed in the table
        // made every later read of it say a person was still deciding
        self.state().pending_perm.remove(&token);
        self.expire_permission(&slot).await;
        None
    }

    fn option_label(&self, option: &str) -> String {
        if option.starts_with(&format!("{APPROVE} ")) && option.contains("session") {
            return "✅ Allow for this session".to_string(); // omp's "Approve write for this session"
        }
        match option {
            APPROVE => "✅ Allow".to_string(),
            DENY => "⛔ Deny".to_string(),
            other => other.to_string(),
        }
    }

    /// Record the user's choice, then let the surface rewrite the prompt into the decision.
    pub async fn answer_permission(&self, token: &str, index: usize) -> Option<String> {
        let slot = {
            let state = self.state();
            state.pending_perm.get(token).cloned()?
        };
        let options = slot
            .params
            .get("options")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(value_text)
            .collect::<Vec<_>>();
        let option = options.get(index)?.clone();
        *slot
            .option_id
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(option.clone());
        let label = self.option_label(&option);
        info!("permission answered {} choice={label}", self.label);
        let (kind, detail) = permission_detail(&slot.params);
        if let Some(handle) = slot.handle.lock().await.clone() {
            let _ = self
                .surface
                .settle_permission(Some(&handle), &kind, &detail, &label, false)
                .await;
        }
        slot.changed.notify_one();
        Some(label)
    }

    /// Mark the approval card expired. The slot is handed in: the caller has already removed it from
    /// the table, and a lookup by token would find nothing to edit.
    async fn expire_permission(&self, slot: &Arc<PermSlot>) {
        let (kind, detail) = permission_detail(&slot.params);
        if let Some(handle) = slot.handle.lock().await.clone() {
            let _ = self
                .surface
                .settle_permission(Some(&handle), &kind, &detail, "", true)
                .await;
        }
    }

    // -------------------------------------------------------------------- turn

    /// Turn one run's updates into chat messages: a drain that reads the frames and a sender that
    /// posts in order, both started here. `ask` opens one per prompt; a run omp starts on its own (a
    /// background job woke the agent) opens one between turns, so its messages go out as they happen.
    ///
    /// Every message is posted once and never edited, so its timestamp is when that step happened.
    /// Answer text is cut into segments at each tool call; each tool call is its own message, posted
    /// when it finishes so it carries its output.
    ///
    /// Telegram allows roughly one message a second per chat. The drain never waits on the network:
    /// it appends to an outbox, and one sender posts it in order, at least `stream.min_gap` apart.
    /// Tool traces that pile up while the sender waits (pacing or a flood window) go out together as
    /// one message, and a trace dropped after flood control is counted and named in the chat.
    fn open_run(&self, wait_on_idle: bool) -> Arc<Run> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (done, _) = tokio::sync::watch::channel(false);
        let run = Arc::new(Run::new(tx, done));
        let Some(agent) = self.me() else {
            return run;
        };
        let task_run = run.clone();
        let handle = tokio::spawn(async move {
            ChatAgent::run_sender(agent, task_run, rx, wait_on_idle).await;
        });
        *run.sender
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(handle);
        self.state().notice_run = Some(run.clone());
        run
    }

    async fn run_sender(
        agent: Arc<ChatAgent>,
        run: Arc<Run>,
        mut rx: tokio::sync::mpsc::UnboundedReceiver<Out>,
        wait_on_idle: bool,
    ) {
        // a run the agent started on its own that this turn follows posts all of its messages first;
        // the two runs' messages never interleave
        if wait_on_idle {
            agent.wait_for_idle_close().await;
        }
        let mut pending: Option<Out> = None;
        loop {
            let item = match pending.take() {
                Some(item) => item,
                None => match rx.recv().await {
                    Some(item) => item,
                    None => break,
                },
            };
            match item {
                Out::Delta(body) => {
                    if let Err(exc) = agent.surface.stream(&body).await {
                        warn!("stream failed chat={}: {exc}", agent.label);
                    }
                }
                Out::EndStream => {
                    if let Err(exc) = agent.surface.end_stream().await {
                        warn!("end_stream failed chat={}: {exc}", agent.label);
                    }
                }
                Out::Post {
                    kind,
                    body,
                    essential,
                } => {
                    let sent = agent.post_paced(&body, kind, essential).await;
                    match sent {
                        Some(sent) if kind == PostKind::Text => {
                            run.stats().text_msg = Some(sent);
                        }
                        Some(_) => {}
                        None if essential => {
                            // the platform refused it after its own retries; the turn goes on and
                            // the loss is said once at its end
                            run.stats().undelivered += 1;
                        }
                        None => {}
                    }
                }
                Out::Trace(body) => {
                    // every trace waiting at the head of the outbox goes out as one message
                    let dropped = run.stats().dropped;
                    let mut blocks: Vec<String> = Vec::new();
                    if dropped > 0 {
                        blocks.push(agent.surface.dropped(dropped));
                    }
                    blocks.push(body);
                    let mut taken = 1;
                    loop {
                        match rx.try_recv() {
                            Ok(Out::Trace(next)) => {
                                let mut candidate = blocks.clone();
                                candidate.push(next.clone());
                                if taken > 0
                                    && agent.surface.join(&candidate).chars().count()
                                        > agent.surface.limit()
                                {
                                    pending = Some(Out::Trace(next));
                                    break;
                                }
                                blocks.push(next);
                                taken += 1;
                            }
                            Ok(other) => {
                                pending = Some(other);
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    let body = agent.surface.join(&blocks);
                    if agent
                        .post_paced(&body, PostKind::Trace, false)
                        .await
                        .is_none()
                    {
                        run.stats().dropped += taken;
                    } else {
                        run.stats().dropped = 0;
                    }
                }
            }
        }
        let dropped = run.stats().dropped;
        if dropped > 0 && agent.verbose() {
            let body = agent.surface.dropped(dropped);
            agent.post_paced(&body, PostKind::Notice, true).await;
        }
    }

    /// A run the agent started on its own closed: a turn's sender may go.
    async fn wait_for_idle_close(&self) {
        loop {
            let open = {
                let state = self.state();
                state.idle_run.clone()
            };
            match open {
                None => return,
                Some(run) => {
                    let mut done = run.done.subscribe();
                    if *done.borrow() {
                        return;
                    }
                    let _ = done.wait_for(|closed| *closed).await;
                }
            }
        }
    }

    /// One new message. A flood window is waited out for the answer, not for a trace.
    async fn post_paced(&self, body: &str, kind: PostKind, essential: bool) -> Option<SentId> {
        let min_gap = self.config.f64("stream", "min_gap", 1.0);
        for attempt in 0..2 {
            let wait = {
                let state = self.state();
                state.last_post + min_gap - monotonic_now()
            };
            if wait > 0.0 {
                self.sleep(wait).await;
            }
            match self.surface.post(body, kind).await {
                Ok(sent) => {
                    let now = monotonic_now();
                    {
                        let mut state = self.state();
                        state.last_post = now;
                        // "last activity" is a message the person can see, not a frame the agent
                        // streamed into a card that never changed
                        state.frame_at = self.now();
                    }
                    if sent.is_none() {
                        warn!("message not delivered {}", self.label);
                    }
                    return sent;
                }
                Err(flood) => {
                    {
                        let mut state = self.state();
                        state.last_post = monotonic_now() + flood.window;
                    }
                    let tolerance = if essential { 60.0 } else { 10.0 };
                    if attempt > 0 || flood.window > tolerance {
                        warn!(
                            "message dropped {} after flood control ({:.0}s)",
                            self.label, flood.window
                        );
                        return None;
                    }
                }
            }
        }
        None
    }

    fn flush_thinking(&self, run: &Arc<Run>) {
        let shown = {
            let mut buf = run.buf();
            let shown = buf.thinking.trim().to_string();
            buf.thinking.clear();
            shown
        };
        if !self.reasoning() || shown.is_empty() {
            return;
        }
        let mut body = shown;
        if body.chars().count() > REASONING_CHARS {
            body = format!(
                "…\n{}",
                body.chars()
                    .rev()
                    .take(REASONING_CHARS)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect::<String>()
            );
        }
        // prose, so not a code block: monospace reads badly on a phone and a <pre> cannot collapse.
        // An expandable quote stays one line until tapped.
        run.post(PostKind::Reasoning, self.surface.reasoning(&body), false);
    }

    fn flush_segment(&self, run: &Arc<Run>) {
        let streams = self.surface.streams();
        if streams {
            let has_segment = {
                let buf = run.buf();
                !buf.segment.is_empty()
            };
            if has_segment {
                self.stream_delta(run, true);
                run.enqueue(Out::EndStream);
            }
            let mut buf = run.buf();
            buf.segment.clear();
            buf.shown_len = 0;
            return;
        }
        let text = {
            let mut buf = run.buf();
            let raw = std::mem::take(&mut buf.segment);
            self.clean(&raw, true)
        };
        if text.trim().is_empty() {
            return;
        }
        for part in crate::mdrender::split_markdown(&text, 3600) {
            run.post(PostKind::Text, part, true);
        }
    }

    /// Queue the part of the segment that is safe to show and has not been shown yet.
    fn stream_delta(&self, run: &Arc<Run>, final_pass: bool) {
        let (segment, shown_len) = {
            let buf = run.buf();
            (buf.segment.clone(), buf.shown_len)
        };
        let mut visible = self.clean(&segment, final_pass);
        // a marker may still be open: hold back from its `<<` until it is complete
        if !final_pass
            && let Some(cut) = visible.rfind("<<")
            && !visible[cut..].contains(">>")
        {
            visible = visible[..cut].to_string();
        }
        let shown = visible.chars().count();
        if shown > shown_len {
            let delta: String = visible.chars().skip(shown_len).collect();
            run.enqueue(Out::Delta(delta));
            run.buf().shown_len = shown;
        }
    }

    /// Everything the chat must not see mid-stream: agent noise, half-written markers.
    fn clean(&self, text: &str, final_pass: bool) -> String {
        let text = crate::format::humanize_token_report(&crate::mdrender::strip_agent_noise(text));
        let text = crate::attachments::hide_partial(
            &crate::questions::hide_partial(&text, final_pass),
            final_pass,
        );
        crate::schedules::hide_partial(&text, final_pass)
    }

    fn post_tool(&self, run: &Arc<Run>, call_id: &str) {
        let (entry, inputs) = {
            let buf = run.buf();
            let Some(entry) = buf.trace.get(call_id).cloned() else {
                return;
            };
            (
                entry,
                buf.inputs.get(call_id).cloned().unwrap_or(Value::Null),
            )
        };
        run.buf().posted.insert(call_id.to_string());
        let mut entry = entry;
        if entry.kind != "subagent" {
            // the device path beats omp's name: "read" says less than "github"
            entry.tool = tool_name(&entry.kind, &inputs, &entry.tool);
        }
        // the start line logs the guess; this one logs the name the chat shows
        info!(
            "tool done {} tool={} status={} {:?}",
            self.label,
            entry.tool,
            if entry.status.is_empty() {
                "-"
            } else {
                &entry.status
            },
            entry.title.chars().take(80).collect::<String>()
        );
        if entry.tool == "todo" && entry.status == "completed" {
            // omp sends the list a todo call produced right after the call ends, and that checklist
            // says more than the trace. Hold the trace until the next update shows whether the list
            // came; an omp that sends none still gets the trace.
            run.buf().held_todo.push(entry);
            return;
        }
        if entry.kind == "subagent" && self.has_job_cards(call_id) {
            // the job cards already show this call: a summary with every job, then a card each; the
            // trace would be a second "spawned" message saying less
            return;
        }
        self.show_tool(run, &entry);
    }

    fn show_tool(&self, run: &Arc<Run>, entry: &ToolTrace) {
        if !self.verbose() {
            return;
        }
        let mut body = self.surface.trace(entry);
        if body.chars().count() > self.surface.limit() {
            let mut trimmed = entry.clone();
            trimmed.output = "(output too long for one message)".to_string();
            body = self.surface.trace(&trimmed);
        }
        run.enqueue(Out::Trace(body));
    }

    fn release_todo(&self, run: &Arc<Run>) {
        loop {
            let held = {
                let mut buf = run.buf();
                if buf.held_todo.is_empty() {
                    None
                } else {
                    Some(buf.held_todo.remove(0))
                }
            };
            match held {
                Some(entry) => self.show_tool(run, &entry),
                None => return,
            }
        }
    }

    fn post_plan(&self, run: &Arc<Run>, raw: &Value) {
        let items = plan_items(raw);
        // an emptied list (omp clears it once all is done) and a reminder repeating the last one
        // carry nothing new; a todo call behind them keeps its own trace
        let unchanged = items.is_empty() || items == self.state().last_plan;
        if unchanged {
            self.release_todo(run);
            return;
        }
        {
            // the checklist stands in for the todo call that changed it
            let mut buf = run.buf();
            buf.held_todo.clear();
        }
        self.state().last_plan = items.clone();
        if self.verbose() {
            let body = self.surface.plan(&items);
            run.post(PostKind::Plan, body, true);
        }
    }

    /// The drain: one frame from the agent, rendered in arrival order.
    fn drain_update(&self, run: &Arc<Run>, update: &Update) {
        if update.kind != "plan" {
            self.release_todo(run); // no list followed the todo call, so its trace is the news
        }
        match update.kind.as_str() {
            "agent_thought_chunk" => {
                let text = update.text();
                if !text.is_empty() {
                    run.buf().thinking.push_str(&text);
                }
            }
            "agent_message_chunk" => {
                let text = update.text();
                if text.is_empty() {
                    return;
                }
                self.flush_thinking(run);
                // omp tags every chunk with the assistant message it belongs to. A steered turn
                // holds several messages; without a cut at the boundary the first ended in `…>>`
                // and the next began on the same line, and both landed in one message.
                let current = update
                    .raw
                    .get("messageId")
                    .map(value_text)
                    .unwrap_or_default();
                let crossed = {
                    let buf = run.buf();
                    !current.is_empty() && !buf.message_id.is_empty() && current != buf.message_id
                };
                if crossed {
                    self.flush_segment(run);
                    run.buf().answer.push_str("\n\n"); // the markers read the whole answer at the end
                }
                {
                    let mut buf = run.buf();
                    if !current.is_empty() {
                        buf.message_id = current;
                    }
                    buf.segment.push_str(&text);
                    buf.answer.push_str(&text);
                }
                if self.surface.streams() {
                    self.stream_delta(run, false);
                }
            }
            "config_option_update" => {
                self.flush_thinking(run);
                self.flush_segment(run);
                self.on_option_update(update);
            }
            "retry" | "notice" | "compaction" => {
                if !self.verbose() {
                    return; // a quiet chat hears the answer and nothing else
                }
                self.flush_thinking(run);
                self.flush_segment(run);
                if self.state().notice_run.is_some() {
                    let text = event_text(update);
                    if !text.is_empty() {
                        self.turn_notice(&text);
                    }
                }
            }
            "advisor" => {
                let body = self.advisor_body(update);
                if !body.is_empty() {
                    self.flush_thinking(run);
                    self.flush_segment(run);
                    run.post(PostKind::Advisor, body, false);
                }
            }
            "plan" => {
                self.flush_thinking(run);
                self.flush_segment(run);
                let raw = update.raw.get("entries").cloned().unwrap_or(Value::Null);
                let mut raw = raw;
                if !raw.is_object() {
                    raw = serde_json::json!({"entries": raw});
                }
                self.post_plan(run, &raw);
            }
            "tool_call" | "tool_call_update" => self.drain_tool_call(run, update),
            _ => {}
        }
    }

    fn drain_tool_call(&self, run: &Arc<Run>, update: &Update) {
        let raw = &update.raw;
        let anon = format!("anon{}", run.buf().trace.len());
        let call_id = match raw.get("toolCallId") {
            Some(value) if !value_text(value).is_empty() => value_text(value),
            _ => anon,
        };
        if update.kind == "tool_call_update" && !run.buf().trace.contains_key(&call_id) {
            // an update of a call this run never started (a background job of an earlier turn): a
            // card for it would say "running" about nothing here
            return;
        }
        {
            let mut buf = run.buf();
            if !buf.trace.contains_key(&call_id) {
                buf.trace.insert(call_id.clone(), ToolTrace::default());
            }
        }
        if update.kind == "tool_call" {
            // the text before a tool call is a finished thought: post it now
            self.flush_thinking(run);
            self.flush_segment(run);
            let title = raw.get("title").map(value_text).unwrap_or_default();
            if is_waiting(&title) {
                run.buf().posted.insert(call_id);
                return;
            }
            let kind = raw.get("kind").map(value_text).unwrap_or_default();
            let named = raw.get("toolName").map(value_text).unwrap_or_default();
            let raw_input = match raw.get("rawInput") {
                Some(Value::Object(map)) => Value::Object(map.clone()),
                _ => serde_json::json!({}),
            };
            let tool = tool_name(&kind, &raw_input, &named);
            let mut command = raw_input.get("command").map(value_text).unwrap_or_default();
            if SKILL_TOOLS.contains(&named.as_str())
                && let Some(name) = raw_input
                    .get("name")
                    .map(value_text)
                    .filter(|v| !v.is_empty())
            {
                // the intent says why; the action and the skill say what changed
                command = [
                    raw_input.get("action").map(value_text).unwrap_or_default(),
                    name,
                ]
                .iter()
                .filter(|part| !part.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            }
            let tasks: Vec<Value> = raw_input
                .get("tasks")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|task| task.is_object())
                .collect();
            let mut entry = ToolTrace {
                kind: if kind.is_empty() {
                    "tool".to_string()
                } else {
                    kind
                },
                title: title.clone(),
                command: command.clone(),
                tool: tool.clone(),
                ..ToolTrace::default()
            };
            if !tasks.is_empty() {
                entry.kind = "subagent".to_string();
                entry.tool = "subagent".to_string();
                // the trace names the jobs this call spawned; their progress has cards of its own
                entry.subagent = tasks
                    .iter()
                    .map(|task| {
                        format!(
                            "{} ({})",
                            task.get("name")
                                .map(value_text)
                                .unwrap_or_else(|| "?".into()),
                            task.get("agent")
                                .map(value_text)
                                .unwrap_or_else(|| "task".into())
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
                    .chars()
                    .take(80)
                    .collect();
                let first = tasks.first().cloned().unwrap_or(Value::Null);
                let mut brief = task_brief(&first.get("task").map(value_text).unwrap_or_default());
                if let Some(tools) = first.get("tools").and_then(Value::as_array)
                    && !tools.is_empty()
                {
                    brief = format!(
                        "{brief} · tools: {}",
                        tools.iter().map(value_text).collect::<Vec<_>>().join(", ")
                    )
                    .chars()
                    .take(160)
                    .collect();
                }
                entry.brief = brief;
            }
            info!(
                "tool call {} tool={} kind={} command={:?}",
                self.label,
                entry.tool,
                entry.kind,
                entry.command.chars().take(120).collect::<String>()
            );
            {
                let mut buf = run.buf();
                let traced = buf.trace.entry(call_id.clone()).or_default();
                *traced = entry.clone();
                buf.inputs.insert(call_id.clone(), raw_input.clone());
            }
            // the start line is per turn: `tools_used` is the session's lifetime total
            {
                let mut stats = run.stats();
                stats.tools += 1;
            }
            self.state().tools_used += 1;
            let said = short_action(
                if entry.command.is_empty() {
                    &entry.title
                } else {
                    &entry.command
                },
                40,
            );
            let tool_label = if entry.tool.is_empty() {
                entry.kind.clone()
            } else {
                entry.tool.clone()
            };
            self.state().last_action = if said.is_empty() {
                tool_label
            } else {
                format!("{tool_label} · {said}")
            };
        }
        if run.buf().posted.contains(&call_id) {
            return;
        }
        let mut entry = run.buf().trace.get(&call_id).cloned().unwrap_or_default();
        entry.status = {
            let status = raw.get("status").map(value_text).unwrap_or_default();
            if status.is_empty() {
                entry.status.clone()
            } else {
                status
            }
        };
        let steps: Vec<String> = raw
            .get("content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(|item| item.get("text").map(value_text))
            .filter(|text| !text.is_empty())
            .collect();
        if !steps.is_empty() {
            for step in steps {
                let clean: String = step
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(110)
                    .collect();
                if !clean.is_empty() && !entry.steps.contains(&clean) {
                    entry.steps.push(clean);
                }
            }
            let keep = entry.steps.len().saturating_sub(4);
            entry.steps.drain(..keep);
        }
        let chunks: Vec<String> = raw
            .get("rawOutput")
            .and_then(|output| output.get("content"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(|item| item.get("text").map(value_text))
            .collect();
        if chunks.iter().any(|chunk| !chunk.is_empty()) {
            entry.output = chunks.join("\n");
        }
        {
            run.buf().trace.insert(call_id.clone(), entry.clone());
        }
        if entry.status == "completed" || entry.status == "failed" {
            self.post_tool(run, &call_id);
        }
    }

    fn advisor_body(&self, update: &Update) -> String {
        if !(self.verbose() && self.advisor()) {
            return String::new();
        }
        let notes = advisor_notes(&update.raw);
        if notes.is_empty() {
            return String::new();
        }
        self.surface.advisor(&notes)
    }

    /// End of a run: whatever is still buffered, then the markers in the whole answer.
    async fn finish_run(&self, run: &Arc<Run>) {
        self.flush_thinking(run);
        self.flush_segment(run);
        let unposted: Vec<String> = {
            let buf = run.buf();
            buf.trace
                .keys()
                .filter(|call_id| !buf.posted.contains(*call_id))
                .cloned()
                .collect()
        };
        for call_id in unposted {
            self.post_tool(run, &call_id);
        }
        self.release_todo(run);
        // from here a notice goes straight to the platform: this outbox is no longer read
        {
            let mut state = self.state();
            if state
                .notice_run
                .as_ref()
                .map(|open| Arc::ptr_eq(open, run))
                .unwrap_or(false)
            {
                state.notice_run = None;
            }
        }
        run.close();
        let handle = run
            .sender
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
        let undelivered = run.stats().undelivered;
        if undelivered > 0 {
            // the network may still be down; a lost answer is not worth failing the turn
            let _ = self
                .surface
                .notice(&format!(
                    "⚠️ {undelivered} message(s) of this answer did not reach the chat (network error). The work is done; ask to see it again."
                ))
                .await;
        }
        drop(
            run.typing
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .take(),
        );
        let raw = run.buf().answer.clone();
        let (_, mut options) = crate::questions::extract(&raw);
        let mut question = crate::questions::question_of(&raw);
        if self.mode() == "plan" && !raw.trim().is_empty() && !self.state().user_cancel {
            // the plan's own question buttons would bypass the review; the review replaces them
            options = PLAN_OPTIONS
                .iter()
                .map(|option| option.to_string())
                .collect();
            question = String::new();
            self.state().plan_review = "pending".to_string();
        }
        if !options.is_empty() && self.offer_options(&options, &question).await.is_err() {
            warn!("could not offer options chat={}", self.label);
        }
        self.deliver_files(&raw).await;
        let (_, proposals) = crate::schedules::extract(&raw);
        if !proposals.is_empty() {
            let _ = self.offer_schedules(&proposals).await;
        }
        let _ = run.done.send(true);
    }

    fn waiting_on_person(&self) -> bool {
        if !self.state().ask_slots.is_empty() {
            return true;
        }
        !self.state().pending_perm.is_empty()
    }

    pub async fn ask(
        &self,
        text: &str,
        images: &[Value],
        resumes: i64,
        record: Option<&str>,
    ) -> anyhow::Result<String> {
        let text = self.plan_turn(text).await?;
        if text.is_empty() {
            return Ok(String::new());
        }
        self.ensure().await?;
        {
            let mut state = self.state();
            state.busy = true;
            state.prompt_pending = true;
            state.compact_turn = text.trim() == "/compact";
            state.user_cancel = false;
            state.last_used = wall_now();
            state.turns += 1;
        }
        let started = wall_now();
        // written before the prompt goes out, deleted only when the turn really ends: a gateway
        // restart in between leaves the row, and the next start picks the turn back up. A resume
        // records the person's words, not the resume wrapper, so a second restart does not nest it.
        let _ = self
            .store
            .begin_turn(&self.key, record.unwrap_or(&text), resumes);
        info!(
            "turn start chat={} session={} input_chars={}",
            self.label,
            short_id(&self.session_id()),
            text.chars().count()
        );
        let run = self.open_run(true);
        let _closer = RunCloser {
            run: run.clone(),
            agent: self.me.clone(),
        };
        self.state().turn_run = Some(run.clone());
        let quiet_after = self.config.f64("stream", "quiet_minutes", 5.0) * 60.0;
        {
            let mut state = self.state();
            let now = monotonic_now();
            state.frame_at = now;
            state.last_action.clear();
        }
        let turn_began = monotonic_now();
        let quiet = if quiet_after > 0.0 {
            match self.me() {
                Some(agent) => {
                    let task_run = run.clone();
                    Some(tokio::spawn(async move {
                        agent.quiet_notice(turn_began, task_run, quiet_after).await
                    }))
                }
                None => None,
            }
        } else {
            None
        };
        let typing = self.surface.typing().await;
        let timeout = Duration::from_secs_f64(self.config.f64("acp", "turn_timeout", 900.0));
        let client = self.client().expect("ensure() installed one");
        let outcome = client.prompt(&text, images.to_vec(), timeout).await;
        drop(typing);
        if let Some(quiet) = quiet {
            quiet.abort();
        }
        let result = match outcome {
            Ok(result) => result,
            Err(exc) => {
                // A silent turn is abandoned here, so stop it in omp too: left running, its late
                // chunks land in the next turn's stream and the chat sees the answer twice.
                if client.alive() {
                    client.abort().await;
                }
                // the barrier, not an immediate call: the sentinel must queue behind frames already
                // handed to the loop, or the last of a turn is dropped
                self.flush_ingress().await;
                self.finish_run(&run).await; // what did arrive is still worth showing
                {
                    let mut state = self.state();
                    state.busy = false;
                    state.prompt_pending = false;
                }
                if self.state().kill_jobs_after_turn {
                    self.state().kill_jobs_after_turn = false;
                    self.kill_jobs().await;
                }
                // A crash or shutdown cut keeps the row, so the next start resumes it. A deliberate
                // stop and a silence timeout do not: the person has already been told it failed.
                if self.state().user_cancel || exc.is_timeout() {
                    let _ = self.store.end_turn(&self.key);
                }
                // the turn's closer writes busy=false on drop; a restart before it would race the
                // new process's first frames
                drop(_closer);
                self.run_pending_new().await;
                return Err(anyhow::Error::new(exc));
            }
        };
        self.flush_ingress().await;
        self.finish_run(&run).await;
        {
            let mut state = self.state();
            state.busy = false;
            state.prompt_pending = false;
            state.turn_run = None;
        }
        if self.state().kill_jobs_after_turn {
            // /stop during this turn: the turn is gone now, so the command cannot land in it
            self.state().kill_jobs_after_turn = false;
            self.kill_jobs().await;
        }
        // a job or subagent the turn left running keeps the chat typing until it reports back
        self.wait_on_pending_work().await;
        self.report_compaction().await;
        self.read_context().await;
        self.state().compact_turn = false;
        let _ = self.store.touch(&self.key);
        // A cancel nobody asked for is the gateway going down (systemd signals the agent too). Keep
        // the row so the next start resumes; /stop, /kill and /new clear it.
        if result.stop_reason != "cancelled" || self.state().user_cancel {
            self.settle_turn_record(false);
        }
        let usage = result.usage.clone();
        {
            let mut state = self.state();
            state.usage = usage.clone();
            state.stop_reason = result.stop_reason.clone();
        }
        let tools = run.stats().tools;
        info!(
            "turn end chat={} stop={} tools={} in={} out={} cached={} duration={:.1}s",
            self.label,
            result.stop_reason,
            tools,
            value_text(usage.get("inputTokens").unwrap_or(&serde_json::Value::Null)),
            value_text(
                usage
                    .get("outputTokens")
                    .unwrap_or(&serde_json::Value::Null)
            ),
            value_text(
                usage
                    .get("cachedReadTokens")
                    .unwrap_or(&serde_json::Value::Null)
            ),
            wall_now() - started
        );
        if self.verbose() && self.config.bool("stream", "show_usage", true) {
            let line = format!(
                "{} · in {} out {} cached {}",
                result.stop_reason,
                tokens(Some(int_value(usage.get("inputTokens")))),
                tokens(Some(int_value(usage.get("outputTokens")))),
                tokens(Some(int_value(usage.get("cachedReadTokens")))),
            );
            if let Err(exc) = self.surface.notice(&line).await {
                // a missing usage line is cosmetic, but a surface that cannot post one is not
                warn!("usage notice failed chat={}: {exc}", self.label);
            }
        }
        drop(_closer);
        self.run_pending_new().await;
        Ok(result.text)
    }

    /// The quiet-turn heartbeat: every window of silence says the turn is alive and what it is
    /// doing, because a chat that shows only a typing dot cannot tell a long build from a wedged
    /// agent.
    async fn quiet_notice(&self, turn_began: f64, run: Arc<Run>, quiet_after: f64) {
        let mut last = self.now();
        let mut paused = false;
        while self.busy() {
            self.sleep(quiet_after).await;
            let now = self.now();
            if now - last < 0.001 {
                // a sleep that does not actually wait (a patched harness) would spin
                self.settle_frame_clock(now);
                return;
            }
            last = now;
            if self.busy() {
                let waiting = self.waiting_on_person();
                if waiting || paused {
                    // A question or an approval is on screen and nothing runs behind it. The card
                    // already says the run is paused, so a heartbeat here would report work that is
                    // not happening, once per window, until somebody answers. The tick that sees the
                    // answer restarts the clock too: quiet is counted from the answer.
                    paused = waiting;
                    self.settle_frame_clock(now);
                    continue;
                }
                let quiet_for = now - self.state().frame_at;
                if quiet_for < quiet_after {
                    continue;
                }
                let mut parts = vec![format!(
                    "⏳ still working · {}",
                    job_duration(((now - turn_began) * 1000.0) as i64)
                )];
                // this turn's calls, not `tools_used`: that counter is the session's lifetime total
                let tools = run.stats().tools;
                if tools > 0 {
                    parts.push(format!("{tools} tool{}", if tools > 1 { "s" } else { "" }));
                }
                let action = self.state().last_action.clone();
                if !action.is_empty() {
                    parts.push(action);
                }
                info!("quiet notice chat={} quiet_for={quiet_for:.0}s", self.label);
                // a notice is sent as HTML: a command carrying & or < would otherwise be refused by
                // the platform's parser and die as an unretrieved task exception
                let body = escape_html(&parts.join(" · "));
                if let Err(exc) = self.surface.post(&body, PostKind::Notice).await {
                    // a lost notice is not worth failing the turn
                    info!("quiet notice failed chat={}: {exc}", self.label);
                }
            }
        }
    }

    fn settle_frame_clock(&self, now: f64) {
        self.state().frame_at = now;
    }

    /// `/stop`: the running turn, and every bash job and subagent the session left running.
    ///
    /// omp's abort ends the turn only; its background work keeps going and wakes the agent again
    /// later. `/jobs kill all` stops that work without invoking the model. Sent mid-turn it would
    /// queue behind the dying run and replay as a prompt, so a running turn sends it once it ended.
    pub async fn cancel(&self) -> anyhow::Result<bool> {
        let Some(client) = self.client() else {
            return Ok(false);
        };
        if self.session_id().is_empty() {
            return Ok(false);
        }
        self.forget_turn();
        self.end_pending_wait();
        if self.busy() {
            self.state().kill_jobs_after_turn = true;
            client.abort().await;
            return Ok(true);
        }
        let idle = self.state().idle_run.is_some();
        if idle {
            client.abort().await; // the run the agent started on its own; its agent_end closes it
        }
        let killed = self.kill_jobs().await;
        Ok(killed || self.state().idle_run.is_some())
    }

    /// Stop every background job and subagent; true when any was running.
    async fn kill_jobs(&self) -> bool {
        let Some(client) = self.client() else {
            return false;
        };
        if !client.alive() || !self.has_pending_work().await {
            return false;
        }
        self.state().killing_jobs = true;
        let outcome = client
            .prompt("/jobs kill all", Vec::new(), Duration::from_secs(30))
            .await;
        // the answer reaches the engine through the ordered stream; clearing the flag after it is
        // handled puts it behind those frames, not ahead of them
        self.flush_ingress().await;
        self.state().killing_jobs = false;
        match outcome {
            Ok(_) => {
                info!("background jobs killed chat={}", self.label);
                true
            }
            Err(exc) => {
                warn!("killing background jobs failed chat={}: {exc}", self.label);
                false
            }
        }
    }

    /// Hand a message to the running turn: (outcome, reason). `promptRequired` = idle.
    pub async fn steer(&self, text: &str, images: &[Value]) -> (String, String) {
        let Some(client) = self.client() else {
            return ("promptRequired".to_string(), String::new());
        };
        if !client.alive() || self.session_id().is_empty() {
            return ("promptRequired".to_string(), String::new());
        }
        let timeout = Duration::from_secs_f64(self.config.f64("acp", "steer_timeout", 15.0));
        let (outcome, reason) = client.steer(text, images.to_vec(), timeout).await;
        info!(
            "steer chat={} outcome={} chars={} reason={}",
            self.label,
            outcome,
            text.chars().count(),
            if reason.is_empty() { "-" } else { &reason }
        );
        (outcome, reason)
    }

    /// Queue a message to run after the current turn: same outcomes as `steer`.
    pub async fn follow_up(&self, text: &str, images: &[Value]) -> (String, String) {
        let Some(client) = self.client() else {
            return ("promptRequired".to_string(), String::new());
        };
        if !client.alive() || self.session_id().is_empty() {
            return ("promptRequired".to_string(), String::new());
        }
        let timeout = Duration::from_secs_f64(self.config.f64("acp", "steer_timeout", 15.0));
        let (outcome, reason) = client.follow_up(text, images.to_vec(), timeout).await;
        info!(
            "follow_up chat={} outcome={} chars={}",
            self.label,
            outcome,
            text.chars().count()
        );
        (outcome, reason)
    }

    async fn has_pending_work(&self) -> bool {
        let Some(client) = self.client() else {
            return false;
        };
        if !client.alive() {
            return false;
        }
        match client.state().await {
            Ok(state) => truthy(
                state
                    .get("hasPendingAsyncWork")
                    .unwrap_or(&Value::Bool(false)),
            ),
            Err(exc) => {
                log_agent_error(&self.label, "pending-work check", &exc);
                false
            }
        }
    }

    /// A run ended, but it left work behind that will wake the agent again: a bash job or a subagent
    /// it did not wait for. The agent is still working on the person's request, so the chat keeps
    /// showing typing until that work reports back or omp says nothing is left. omp has one flag for
    /// both, `hasPendingAsyncWork`; it is read again every [`PENDING_RECHECK`] seconds in case a frame
    /// that ends the wait was lost.
    async fn wait_on_pending_work(&self) {
        {
            let state = self.state();
            if state
                .pending_wait
                .as_ref()
                .map(|handle| !handle.is_finished())
                .unwrap_or(false)
            {
                return;
            }
        }
        self.state().pending_wait = None;
        if !self.has_pending_work().await {
            return;
        }
        let Some(agent) = self.me() else { return };
        info!("waiting on background work chat={}", self.label);
        let handle = tokio::spawn(async move {
            let _typing = agent.surface.typing().await;
            loop {
                agent.sleep(PENDING_RECHECK).await;
                if agent.busy() || agent.state().idle_run.is_some() {
                    break;
                }
                if !agent.has_pending_work().await {
                    // the work the turn left behind reported back: nothing is left to resume
                    agent.state().pending_wait = None;
                    agent.settle_turn_record(true);
                    agent.run_pending_new().await;
                    break;
                }
            }
            info!("background work done chat={}", agent.label);
        });
        let mut state = self.state();
        // a previous wait finished while this one was being set up: keep the new one
        if let Some(old) = state.pending_wait.replace(handle)
            && !old.is_finished()
        {
            old.abort();
        }
    }

    fn end_pending_wait(&self) {
        let handle = self.state().pending_wait.take();
        if let Some(handle) = handle {
            handle.abort();
        }
    }

    /// The turn's record goes once nothing of it is still running.
    ///
    /// A turn that ends while a subagent or a bash job it started keeps working is not finished:
    /// a gateway restart in that window kills the work with the omp process, and without the row
    /// the next start had nothing to resume (personal-agent-bot, 2026-12-11 23:06: two subagents
    /// cut mid-run, never picked up). The row is kept while the wait for that work runs and goes
    /// when the work reports back or a new turn takes the chat.
    fn settle_turn_record(&self, from_wait: bool) {
        let held = {
            let state = self.state();
            state.busy
                || state.idle_run.is_some()
                // the wait itself settles from inside its own task, which is not finished yet
                || (!from_wait
                    && state
                        .pending_wait
                        .as_ref()
                        .map(|handle| !handle.is_finished())
                        .unwrap_or(false))
        };
        if !held {
            let _ = self.store.end_turn(&self.key);
        }
    }

    /// Until every job has ended, ask omp for its subagents once a minute and refresh their cards.
    async fn poll_jobs(&self) {
        loop {
            let running = self
                .state()
                .jobs
                .values()
                .any(|job| !JOB_FINAL.contains(&job.status.as_str()));
            if !running {
                return;
            }
            self.sleep(JOB_EDIT_GAP).await;
            let Some(client) = self.client() else {
                return;
            };
            if !client.alive() {
                return;
            }
            let rows = match client.subagents().await {
                Ok(rows) => rows,
                Err(exc) => {
                    log_agent_error(&self.label, "subagent poll", &exc);
                    continue;
                }
            };
            let mut listed: std::collections::HashSet<(String, String)> = Default::default();
            for row in rows {
                let mut progress = row
                    .get("progress")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                if !progress.contains_key("id") {
                    progress.insert(
                        "id".to_string(),
                        row.get("id").cloned().unwrap_or(Value::Null),
                    );
                }
                if !progress.contains_key("agent") {
                    progress.insert(
                        "agent".to_string(),
                        row.get("agent").cloned().unwrap_or(Value::Null),
                    );
                }
                if !progress.contains_key("status") {
                    progress.insert(
                        "status".to_string(),
                        row.get("status").cloned().unwrap_or(Value::Null),
                    );
                }
                let frame = serde_json::json!({
                    "type": "subagent_progress",
                    "payload": {
                        "parentToolCallId": row.get("parentToolCallId").cloned().unwrap_or(Value::Null),
                        "agent": row.get("agent").cloned().unwrap_or(Value::Null),
                        "progress": Value::Object(progress),
                    },
                });
                if let Some(job) = job_from_frame(&frame)
                    && !job.name.is_empty()
                {
                    listed.insert((job.parent.clone(), job.name.clone()));
                    let update = Update {
                        kind: "subagent".to_string(),
                        session_id: self.session_id(),
                        raw: frame,
                    };
                    self.on_subagent(&update, true).await;
                }
            }
            // omp lists only running subagents; one that left the list without an end frame (the
            // process restarted, a frame was lost) ended without saying how
            let gone: Vec<(String, String)> = {
                let state = self.state();
                state
                    .jobs
                    .iter()
                    .filter(|(key, job)| {
                        !JOB_FINAL.contains(&job.status.as_str()) && !listed.contains(*key)
                    })
                    .map(|(key, _)| key.clone())
                    .collect()
            };
            for (parent, name) in gone {
                let agent_name = {
                    let state = self.state();
                    state
                        .jobs
                        .get(&(parent.clone(), name.clone()))
                        .map(|job| job.agent.clone())
                        .unwrap_or_default()
                };
                info!("subagent {name} job={name} gone from omp's list");
                let frame = serde_json::json!({
                    "type": "subagent_lifecycle",
                    "payload": {"id": name, "parentToolCallId": parent, "agent": agent_name,
                                "status": "completed"},
                });
                let update = Update {
                    kind: "subagent".to_string(),
                    session_id: self.session_id(),
                    raw: frame,
                };
                self.on_subagent(&update, false).await;
            }
        }
    }

    // ------------------------------------------------------------- subagent jobs

    /// Whether job cards account for this `task` call. A call's trace can finish before its jobs'
    /// first frame arrives, so an omp that took the subagent subscription counts as covered; one
    /// that refused it (or a call with no jobs reported) keeps the trace.
    fn has_job_cards(&self, call_id: &str) -> bool {
        if !self.verbose() {
            return false;
        }
        if self
            .client()
            .map(|client| client.subagent_frames())
            .unwrap_or(false)
        {
            return true;
        }
        let state = self.state();
        state
            .job_groups
            .keys()
            .any(|parent| parent.split('|').next().unwrap_or("") == call_id)
    }

    /// omp reports every subagent the `task` tool spawns: a lifecycle frame when it starts and one
    /// when it ends, and progress frames in between. Each job becomes a card of its own under one
    /// summary card per `task` call; a chat that shows no tool calls shows none of this.
    async fn on_subagent(&self, update: &Update, polled: bool) {
        if !self.verbose() {
            return;
        }
        let raw = &update.raw;
        let Some(fresh) = job_from_frame(raw) else {
            return;
        };
        if fresh.name.is_empty() {
            return;
        }
        let key = (fresh.parent.clone(), fresh.name.clone());
        let mut write_job = false;
        let mut write_group: Option<String> = None;
        let mut open: Option<String> = None;
        let mut start_poll = false;
        let held: bool;
        {
            let mut state = self.state();
            let previous = state.jobs.get(&key).map(|job| job.status.clone());
            if previous.is_none() {
                let began = self.now() - fresh.duration_ms as f64 / 1000.0;
                state.jobs.insert(key.clone(), fresh.clone());
                state
                    .job_groups
                    .entry(fresh.parent.clone())
                    .or_default()
                    .push(fresh.name.clone());
                // when this chat first heard of the job, minus what omp says it already ran: the
                // card's age keeps counting while omp's durationMs stands still
                state.job_began.insert(key.clone(), began);
            } else {
                let job = state.jobs.get_mut(&key).expect("checked above");
                if !fresh.agent.is_empty() {
                    job.agent = fresh.agent.clone();
                }
                if !fresh.model.is_empty() {
                    job.model = fresh.model.clone();
                }
                if !fresh.status.is_empty() {
                    job.status = fresh.status.clone();
                }
                if !fresh.last_intent.is_empty() {
                    job.last_intent = fresh.last_intent.clone();
                }
                if !fresh.last_tool.is_empty() {
                    job.last_tool = fresh.last_tool.clone();
                }
                job.tool_count = job.tool_count.max(fresh.tool_count);
                job.detached = job.detached || fresh.detached;
                if !fresh.session_file.is_empty() {
                    job.session_file = fresh.session_file.clone();
                }
                if !fresh.task.is_empty() {
                    job.task = fresh.task.clone();
                }
                if !fresh.thinking.is_empty() {
                    job.thinking = fresh.thinking.clone();
                }
                job.requests = job.requests.max(fresh.requests);
                job.tokens = job.tokens.max(fresh.tokens);
                job.cost = if fresh.cost > job.cost {
                    fresh.cost
                } else {
                    job.cost
                };
                if value_text(raw.get("type").unwrap_or(&Value::Null)) == "subagent_progress" {
                    job.current_tool = fresh.current_tool.clone();
                    job.current_since_ms = fresh.current_since_ms;
                }
            }
            let failed_now = {
                let job = state.jobs.get(&key).expect("inserted above");
                job.status == "failed"
                    && previous.as_deref() != Some("failed")
                    && job.error.is_empty()
            };
            let session_file = state
                .jobs
                .get(&key)
                .map(|job| job.session_file.clone())
                .unwrap_or_default();
            if failed_now {
                let error = job_error(&session_file);
                if let Some(job) = state.jobs.get_mut(&key) {
                    job.error = error;
                }
            }
            let status = state
                .jobs
                .get(&key)
                .map(|job| job.status.clone())
                .unwrap_or_default();
            if !JOB_FINAL.contains(&status.as_str()) {
                let began = state.job_began.get(&key).copied().unwrap_or(self.now());
                let elapsed = ((self.now() - began) * 1000.0) as i64;
                if let Some(job) = state.jobs.get_mut(&key) {
                    job.duration_ms = job.duration_ms.max(fresh.duration_ms).max(elapsed);
                }
            }
            if previous.as_deref() != Some(status.as_str()) {
                info!(
                    "subagent {} job={} status={} tools={}",
                    self.label,
                    fresh.name,
                    if status.is_empty() { "-" } else { &status },
                    state.jobs.get(&key).map(|job| job.tool_count).unwrap_or(0)
                );
                let opening = state.job_opening.contains(&fresh.parent);
                let grouped = state
                    .job_body
                    .contains_key(&format!("group:{}", fresh.parent));
                let final_state = JOB_FINAL.contains(&status.as_str());
                if grouped || final_state {
                    write_group = Some(fresh.parent.clone());
                } else if !opening {
                    // omp starts a call's jobs one frame apart; the summary waits a moment so its
                    // first post already counts all of them instead of "spawned 1"
                    state.job_opening.insert(fresh.parent.clone());
                    open = Some(fresh.parent.clone());
                }
            }
            // A lifecycle start frame only says the job exists. Its card opens on the first frame
            // that shows the work (or on the end of a job that never reported any), so nobody is
            // left looking at a card whose last action is nothing.
            let reported = previous.is_some()
                || value_text(raw.get("type").unwrap_or(&Value::Null)) == "subagent_progress";
            let final_state = JOB_FINAL.contains(&status.as_str());
            if !final_state {
                start_poll = true;
            }
            // the summary goes first; this card follows when it opens
            held = state.job_opening.contains(&fresh.parent);
            if !held && (reported || final_state) {
                // the end of a job goes out at once: the minute between edits is for the steps in
                // between, and the frame that ends a job is the one a person is waiting for
                write_job = true;
            }
        }
        if let Some(parent) = open {
            let delay = self.state().job_open_delay;
            let agent = self.me();
            if let Some(agent) = agent {
                let handle = tokio::spawn(async move {
                    if delay > 0.0 {
                        tokio::time::sleep(Duration::from_secs_f64(delay)).await;
                    }
                    agent.open_group(&parent).await;
                });
                self.state().tasks.push(handle);
            }
        }
        if let Some(parent) = write_group {
            self.write_group(&parent).await;
        }
        if start_poll {
            self.start_job_poll();
        }
        if held {
            return;
        }
        if write_job {
            let body = {
                let state = self.state();
                let job = state.jobs.get(&key).cloned().unwrap_or_default();
                self.surface.job(&job)
            };
            let card_key = format!("job:{}:{}", key.0, key.1);
            let force = polled
                || JOB_FINAL.contains(
                    &self
                        .state()
                        .jobs
                        .get(&key)
                        .map(|job| job.status.clone())
                        .unwrap_or_default()
                        .as_str(),
                );
            self.job_write(&card_key, &body, force).await;
        }
    }

    fn start_job_poll(&self) {
        {
            let mut state = self.state();
            match state.job_poll.as_ref() {
                Some(handle) if !handle.is_finished() => return,
                _ => state.job_poll = None,
            }
        }
        let Some(agent) = self.me() else { return };
        let handle = tokio::spawn(async move { agent.poll_jobs().await });
        self.state().job_poll = Some(handle);
    }

    async fn open_group(&self, parent: &str) {
        self.state().job_opening.remove(parent);
        self.write_group(parent).await;
        // the cards held while the summary waited, in the order their jobs started
        let names: Vec<String> = {
            let state = self.state();
            state.job_groups.get(parent).cloned().unwrap_or_default()
        };
        for name in names {
            let job = {
                let state = self.state();
                state
                    .jobs
                    .get(&(parent.to_string(), name.clone()))
                    .cloned()
                    .unwrap_or_default()
            };
            if job.model.is_empty()
                && job.last_intent.is_empty()
                && !JOB_FINAL.contains(&job.status.as_str())
            {
                continue;
            }
            let body = self.surface.job(&job);
            self.job_write(&format!("job:{parent}:{name}"), &body, true)
                .await;
        }
    }

    async fn write_group(&self, parent: &str) {
        let (group, spawned) = {
            let state = self.state();
            let names = state.job_groups.get(parent).cloned().unwrap_or_default();
            if names.is_empty() {
                return;
            }
            let group: Vec<JobCard> = names
                .iter()
                .filter_map(|name| state.jobs.get(&(parent.to_string(), name.clone())).cloned())
                .collect();
            // omp's parentToolCallId is "<call id>|fc_<call id>"; the trace knows the first part
            let spawned = state
                .job_spawned
                .get(parent.split('|').next().unwrap_or(""))
                .copied()
                .unwrap_or(0);
            let count = group.len() as i64;
            (group, spawned.max(count))
        };
        let body = self.surface.jobs(&group, spawned);
        self.job_write(&format!("group:{parent}"), &body, true)
            .await;
    }

    /// One card, at most once a minute unless `force`. Each card is a new message, so one that would
    /// say exactly what the last said is not sent again.
    async fn job_write(&self, key: &str, body: &str, force: bool) {
        let now = self.now();
        {
            let mut state = self.state();
            if state.job_body.get(key).map(String::as_str) == Some(body) {
                return;
            }
            let last = state.job_written.get(key).copied();
            if let Some(last) = last
                && !force
                && now - last < JOB_EDIT_GAP
            {
                return;
            }
            state.job_written.insert(key.to_string(), now);
            state.job_body.insert(key.to_string(), body.to_string());
        }
        match self.surface.job_card(key, body).await {
            Ok(_) => {
                // a job card IS something the person sees
                self.state().frame_at = self.now();
            }
            Err(exc) => {
                // a card is a progress report; a platform refusing one must not stop the work
                warn!("job card failed chat={} key={key}: {exc}", self.label);
            }
        }
    }

    // --------------------------------------------------------- background jobs

    /// A bash call omp moved to the background: the call's end frame opens the job, progress frames
    /// carry its output so far, and the frame with state completed or failed closes it. One card per
    /// job, at most one a minute while it runs, the end at once.
    async fn on_background(&self, update: &Update) {
        let raw = &update.raw;
        let frame = raw.get("asyncJob").cloned().unwrap_or(Value::Null);
        let call_id = raw.get("toolCallId").map(value_text).unwrap_or_default();
        if call_id.is_empty() {
            return;
        }
        let mut close = false;
        let write: bool;
        let mut force = false;
        let verbose = self.verbose();
        {
            let mut state = self.state();
            let began = self.now();
            let job = state.background.entry(call_id.clone()).or_insert_with(|| {
                // usually the call's end frame; a progress frame first means the chat missed the
                // start (a gateway restart in between), and the job is timed from now
                let job = BackgroundJob::new(
                    {
                        let id = frame.get("id").map(value_text).unwrap_or_default();
                        if id.is_empty() { "job".to_string() } else { id }
                    },
                    frame.get("command").map(value_text).unwrap_or_default(),
                    began,
                );
                info!("background job {} job={} started", self.label, job.job_id);
                job
            });
            let command = frame.get("command").map(value_text).unwrap_or_default();
            if !command.is_empty() {
                job.command = command;
            }
            let output: String = raw
                .get("rawOutput")
                .and_then(|output| output.get("content"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .iter()
                .filter_map(|item| item.get("text").map(value_text))
                .collect();
            if value_text(raw.get("status").unwrap_or(&Value::Null)) == "in_progress"
                && !output.is_empty()
            {
                job.output = output; // the end frame's text is the "Backgrounded as …" notice
            }
            let job_state = frame.get("state").map(value_text).unwrap_or_default();
            if matches!(
                job_state.as_str(),
                "completed" | "failed" | "aborted" | "cancelled"
            ) {
                job.state = job_state;
                // a cancelled job's frame carries no wall time; it ran until now
                job.wall_ms = {
                    let wall = int_value(frame.get("wallMs"));
                    if wall != 0 {
                        wall
                    } else {
                        ((self.now() - job.began) * 1000.0) as i64
                    }
                };
            }
            let running = job.state == "running";
            if !running {
                close = true;
                force = true;
            }
            write = verbose;
            if !verbose && !running {
                state.background.remove(&call_id);
            }
        }
        if !write {
            return;
        }
        self.write_background(&call_id, force).await;
        if close {
            let job_id = {
                let mut state = self.state();
                let job_id = state
                    .background
                    .get(&call_id)
                    .map(|job| job.job_id.clone())
                    .unwrap_or_default();
                let job_state = state
                    .background
                    .get(&call_id)
                    .map(|job| job.state.clone())
                    .unwrap_or_default();
                info!("background job {} job={job_id} {job_state}", self.label);
                state.background.remove(&call_id);
                job_id
            };
            let _ = job_id;
        } else {
            self.start_background_tick();
        }
    }

    async fn write_background(&self, call_id: &str, force: bool) {
        let now = self.now();
        let body = {
            let state = self.state();
            let Some(job) = state.background.get(call_id) else {
                return;
            };
            self.surface.trace(&background_trace(job, now))
        };
        self.job_write(&format!("background:{call_id}"), &body, force)
            .await;
    }

    /// While a job runs and says nothing (a `sleep`, a quiet build), its card still moves once a
    /// minute so the elapsed time shows it is alive.
    ///
    /// The tick also watches the process that owns the jobs: when omp is gone (a restart, a crash)
    /// nothing will ever report those jobs again, so their cards are closed instead of ticking
    /// `running` for hours after the work died with the process.
    async fn tick_background(&self) {
        loop {
            if self.state().background.is_empty() {
                return;
            }
            self.sleep(JOB_EDIT_GAP).await;
            match self.client() {
                Some(client) if client.alive() => {}
                // the process a job ran in is gone: the job went with it
                _ => {
                    self.close_background_gone("aborted").await;
                    return;
                }
            }
            let running: Vec<String> = {
                let state = self.state();
                state
                    .background
                    .iter()
                    .filter(|(_, job)| job.state == "running")
                    .map(|(call_id, _)| call_id.clone())
                    .collect()
            };
            for call_id in running {
                self.write_background(&call_id, false).await;
            }
        }
    }

    /// Close every running background job's card with `state_word` and forget it.
    ///
    /// omp lists only work it still owns: a job that left that list without an end frame (a session
    /// that settled, a gateway restart) is over, and a card stuck on `running` is worse than one
    /// that says it ended. Returns how many cards were closed.
    async fn close_background_gone(&self, state_word: &str) -> usize {
        let running: Vec<String> = {
            let state = self.state();
            state
                .background
                .iter()
                .filter(|(_, job)| job.state == "running")
                .map(|(call_id, _)| call_id.clone())
                .collect()
        };
        for call_id in &running {
            let now = self.now();
            let job_id = {
                let mut state = self.state();
                let Some(job) = state.background.get_mut(call_id) else {
                    continue;
                };
                job.state = state_word.to_string();
                // the frame that would have carried the wall time never came: the clock decides
                job.wall_ms = ((now - job.began) * 1000.0) as i64;
                job.job_id.clone()
            };
            info!(
                "background job {} job={job_id} gone from omp ({state_word})",
                self.label
            );
            self.write_background(call_id, true).await;
            self.state().background.remove(call_id);
        }
        running.len()
    }

    fn start_background_tick(&self) {
        {
            let mut state = self.state();
            match state.background_poll.as_ref() {
                Some(handle) if !handle.is_finished() => return,
                _ => state.background_poll = None,
            }
        }
        let Some(agent) = self.me() else { return };
        let handle = tokio::spawn(async move { agent.tick_background().await });
        self.state().background_poll = Some(handle);
    }

    // ------------------------------------------------------------------- btw

    const BTW_FINAL: [&'static str; 3] = ["complete", "error", "cancelled"];

    /// Every `btw_record` is kept by record id; a waiter is settled only by a final one, since omp
    /// announces the record as `running` before it answers. `btw_delta` streams text nobody renders.
    fn on_btw(&self, update: &Update) {
        if value_text(update.raw.get("type").unwrap_or(&Value::Null)) != "btw_record" {
            return;
        }
        let record = update.raw.get("record").cloned().unwrap_or(Value::Null);
        let record_id = record.get("id").map(value_text).unwrap_or_default();
        if record_id.is_empty() {
            return;
        }
        let status = record.get("status").map(value_text).unwrap_or_default();
        let final_record = Self::BTW_FINAL.contains(&status.as_str());
        let waiter = {
            let mut state = self.state();
            state.btw_records.insert(record_id.clone(), record.clone());
            if final_record {
                state.btw_waiters.remove(&record_id)
            } else {
                None
            }
        };
        if let Some(waiter) = waiter {
            let _ = waiter.send(record);
        }
    }

    /// Ask omp's side question: it does not enter the session context and runs while the main turn
    /// runs. Returns the answer, or a short failure line.
    pub async fn btw(&self, question: &str) -> anyhow::Result<String> {
        if !self.client().map(|client| client.alive()).unwrap_or(false) {
            self.ensure().await?;
        }
        let client = self.client().expect("ensure() installed one");
        let record = match client.btw(question).await {
            Ok(record) => record,
            Err(exc) => return Err(anyhow::Error::new(exc)),
        };
        let inner = record
            .get("record")
            .cloned()
            .unwrap_or_else(|| record.clone());
        let record_id = inner.get("id").map(value_text).unwrap_or_default();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let landed = {
            let mut state = self.state();
            let landed = state.btw_records.get(&record_id).cloned();
            let final_status = landed
                .as_ref()
                .map(|record| value_text(record.get("status").unwrap_or(&Value::Null)))
                .unwrap_or_default();
            match landed {
                // a fast answer can land before the waiter exists; its record is already kept
                Some(record) if Self::BTW_FINAL.contains(&final_status.as_str()) => Some(record),
                _ => {
                    state.btw_waiters.insert(record_id.clone(), sender);
                    None
                }
            }
        };
        let done = match landed {
            Some(record) => record, // a fast answer can land before the waiter exists
            None => match tokio::time::timeout(Duration::from_secs_f64(120.0), receiver).await {
                Ok(Ok(record)) => record,
                _ => {
                    self.state().btw_waiters.remove(&record_id);
                    self.state().btw_records.remove(&record_id);
                    return Ok("the side question timed out".to_string());
                }
            },
        };
        self.state().btw_records.remove(&record_id);
        let status = done.get("status").map(value_text).unwrap_or_default();
        if status == "error" {
            return Ok("the side question failed".to_string());
        }
        let answer = done
            .get("answer")
            .map(value_text)
            .unwrap_or_default()
            .trim()
            .to_string();
        Ok(if answer.is_empty() {
            "no answer came back".to_string()
        } else {
            answer
        })
    }

    // ----------------------------------------------------------------- dispatch

    /// One frame from the agent, in the order the reader saw it.
    pub async fn on_update(&self, update: Update) {
        // Any frame is the agent doing something. `last_used` used to move only in ask(), so a long
        // turn followed by the agent's own run looked 30 minutes idle and was evicted.
        self.state().last_used = wall_now();
        match update.kind.as_str() {
            "available_commands_update" => {
                let names: Vec<String> = update
                    .raw
                    .get("commands")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .map(|command| {
                        format!(
                            "/{}",
                            command.get("name").map(value_text).unwrap_or_default()
                        )
                    })
                    .collect();
                self.state().advertised_commands = names;
                return;
            }
            "btw" => {
                // a side question runs next to the turn; its frames must not touch the turn queue
                self.on_btw(&update);
                return;
            }
            "subagent" => {
                // a subagent runs next to the turn and can outlive it; its frames are cards of their
                // own, never part of the turn's outbox
                self.on_subagent(&update, false).await;
                return;
            }
            _ => {}
        }
        let job_frame = if update.kind == "tool_call_update" {
            update.raw.get("asyncJob").cloned()
        } else {
            None
        };
        if job_frame.map(|frame| frame.is_object()).unwrap_or(false) {
            self.on_background(&update).await;
            if value_text(update.raw.get("status").unwrap_or(&Value::Null)) == "in_progress" {
                // a background job's progress: its own card shows it, the run's trace does not
                return;
            }
        }
        if update.kind == "tool_call" {
            let tasks = update
                .raw
                .get("rawInput")
                .and_then(|input| input.get("tasks"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if !tasks.is_empty() {
                // the jobs' own frames overtake the turn's drain, so how many the call spawns is
                // noted here, in arrival order, before the first job reports
                let call_id = update
                    .raw
                    .get("toolCallId")
                    .map(value_text)
                    .unwrap_or_default();
                let spawned = tasks.iter().filter(|task| task.is_object()).count() as i64;
                self.state().job_spawned.insert(call_id, spawned);
            }
        }
        if matches!(update.kind.as_str(), "retry" | "notice" | "compaction") && !self.busy() {
            // outside a turn nothing reads the turn queue; a straight notice keeps its place.
            // Mid-turn they fall through, so the drain renders them in order.
            if self.verbose() {
                let text = event_text(&update);
                if !text.is_empty() {
                    self.context_notice(&text).await;
                }
            }
            return;
        }
        if update.kind == "agent_start" || update.kind == "agent_end" {
            // The boundaries of every run, whoever started it. A run omp starts on its own is told
            // apart by these and nothing else: its frames belong to it from its agent_start until
            // the agent_end after it, even when a prompt arrives meanwhile.
            self.run_boundary(&update).await;
            return;
        }
        if update.kind == "session_settled" {
            // omp says nothing is left: no run, no background job, no subagent
            self.end_pending_wait();
            // nothing is left to resume either
            self.settle_turn_record(false);
            // a job whose end frame was lost would tick `running` for hours after it was over
            self.close_background_gone("completed").await;
            self.run_pending_new().await;
            return;
        }
        if update.kind == "queue_update" {
            return;
        }
        if update.kind == "advisor" && !self.busy() {
            // a card can land after the turn yielded; nothing reads the turn queue then
            let body = self.advisor_body(&update);
            if !body.is_empty() {
                self.post_between_turns(&body, PostKind::Advisor).await;
            }
            return;
        }
        if update.kind == "config_option_update" && !self.busy() {
            // between turns nothing reads the turn queue; mid-turn they take it, so a notice lands
            // after the messages that came before it
            self.on_option_update(&update);
            return;
        }
        self.route_update(update).await;
    }

    /// An update goes to the run it belongs to. Order matters here, so every update of a run passes
    /// this one function, in the order the reader saw them.
    async fn route_update(&self, update: Update) {
        if self.state().killing_jobs && update.kind == "agent_message_chunk" {
            // "/jobs kill all" answers "Cancelled 1 background job." with no run around it; as a
            // frame between runs it opened a run that nothing closed, typing until the next turn
            return;
        }
        let idle = {
            let state = self.state();
            state.idle_run.clone()
        };
        if let Some(run) = idle {
            self.drain_update(&run, &update);
            return;
        }
        let (busy, prompt_pending) = {
            let state = self.state();
            (state.busy, state.prompt_pending)
        };
        if busy || prompt_pending {
            let run = self.state().turn_run.clone();
            if let Some(run) = run {
                self.drain_update(&run, &update);
            }
            return;
        }
        if update.kind == "tool_call_update" {
            // an update of a call no run is showing: each one opened a run that posted the same
            // "running" card again. A background job's progress has a card of its own.
            return;
        }
        // nobody prompted and no run said it started: still a run of the agent's own (an agent_start
        // can be missed across a reconnect), so it gets the same renderer
        let run = self.open_idle_run();
        self.drain_update(&run, &update);
    }

    fn open_idle_run(&self) -> Arc<Run> {
        info!("run started by the agent chat={}", self.label);
        let run = self.open_run(false);
        if let Some(agent) = self.me() {
            let typing_run = run.clone();
            let handle = tokio::spawn(async move {
                // the person sees the agent working, the same as in a turn they started
                let guard = agent.surface.typing().await;
                *typing_run
                    .typing
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner()) = Some(guard);
            });
            self.state().tasks.push(handle);
        }
        self.state().idle_run = Some(run.clone());
        run
    }

    async fn run_boundary(&self, update: &Update) {
        if update.kind == "agent_start" {
            // the work the chat was waiting on woke the agent; the run shows typing itself
            self.end_pending_wait();
            if self.state().idle_run.is_some() {
                // a new run starts, so the agent's own run before it is over even if its agent_end
                // was missed; what it still has to post goes out first
                self.close_idle_run().await;
            }
            let prompt_pending = {
                let mut state = self.state();
                let pending = state.prompt_pending;
                if pending {
                    // the run the prompt asked for; its frames are the turn's
                    state.prompt_pending = false;
                }
                pending
            };
            if prompt_pending {
                return;
            }
            if self.busy() {
                return; // a continuation of the prompt's run (a steer, a follow-up)
            }
            self.open_idle_run();
            return;
        }
        if self.state().idle_run.is_some() {
            // agent_end of the agent's own run: it ends here, terminal or not, and a later wake is a
            // new run with an agent_start of its own
            self.close_idle_run().await;
        }
        // the prompt's run ended; its turn closes when the prompt returns
    }

    async fn close_idle_run(&self) {
        let run = self.state().idle_run.take();
        let Some(run) = run else { return };
        self.finish_run(&run).await;
        info!(
            "run started by the agent ended chat={} tools={}",
            self.label,
            run.stats().tools
        );
        let idle_gone = self.state().idle_run.is_none();
        if idle_gone && !self.busy() {
            self.wait_on_pending_work().await;
            // a turn whose work woke the agent is over once that run left nothing running
            self.settle_turn_record(false);
            self.run_pending_new().await;
        }
    }

    // ---------------------------------------------------------------- asking

    /// The agent offered answers; the surface turns them into buttons.
    pub async fn offer_options(&self, options: &[String], question: &str) -> anyhow::Result<()> {
        self.set_pending_options(options.to_vec());
        info!(
            "question offered {} options={options:?} question={:?}",
            self.label,
            question.chars().take(80).collect::<String>()
        );
        let sent = self.surface.offer_options(options, question).await;
        if sent.is_err() {
            // An options card has no timeout: left pending after a failed send, it holds every
            // later message behind a question nobody can see (2026-12-11 09:18).
            self.set_pending_options(Vec::new());
        }
        sent
    }

    /// Upload the files the agent marked, and say what was dropped.
    ///
    /// The marker never reaches the chat, so a path that does not work would otherwise disappear
    /// without a trace. One short line names what was skipped and why.
    pub async fn deliver_files(&self, raw: &str) {
        let max_mb = self.config.f64("files", "max_mb", 20.0);
        let cwd = self.cwd();
        let (_, files, mut rejected) = crate::attachments::extract(raw, &cwd, max_mb);
        for item in files {
            let as_photo = item.as_photo();
            match self.surface.send_file(&item.path, as_photo).await {
                Ok(()) => info!(
                    "file sent {} path={} bytes={}",
                    self.label,
                    item.path.display(),
                    item.size
                ),
                Err(exc) => {
                    // a send failure must not end the turn
                    warn!(
                        "file send failed {} path={}: {exc}",
                        self.label,
                        item.path.display()
                    );
                    let name = item
                        .path
                        .file_name()
                        .map(|name| name.to_string_lossy().to_string())
                        .unwrap_or_default();
                    rejected.push(format!("{name}: {exc}"));
                }
            }
        }
        if !rejected.is_empty() {
            info!("files rejected {}: {}", self.label, rejected.join("; "));
            let shown: Vec<String> = rejected.iter().take(4).cloned().collect();
            let more = if rejected.len() > 4 {
                format!(" (+{} more)", rejected.len() - 4)
            } else {
                String::new()
            };
            let _ = self
                .surface
                .notice(&format!("skipped a file · {}{more}", shown.join(" · ")))
                .await;
        }
    }

    // -------------------------------------------------------------- schedules

    /// A readable name from the prompt, unique among what already exists.
    fn schedule_name(&self, proposal: &Proposal) -> String {
        let words: Vec<String> = {
            let mut found = Vec::new();
            let mut current = String::new();
            for ch in proposal.prompt.to_lowercase().chars() {
                if ch.is_ascii_alphanumeric() {
                    current.push(ch);
                } else if !current.is_empty() {
                    found.push(std::mem::take(&mut current));
                    if found.len() >= 3 {
                        break;
                    }
                }
            }
            if found.len() < 3 && !current.is_empty() {
                found.push(current);
            }
            found
        };
        let joined = words.join("-");
        let base = if joined.is_empty() {
            "scheduled".to_string()
        } else {
            joined.chars().take(24).collect()
        };
        let existing: std::collections::BTreeSet<String> = crate::schedules::load()
            .unwrap_or_default()
            .keys()
            .cloned()
            .collect();
        if !existing.contains(&base) {
            return base;
        }
        for index in 2..100 {
            let candidate = format!("{base}-{index}");
            if !existing.contains(&candidate) {
                return candidate;
            }
        }
        format!("{base}-{}", existing.len() + 1)
    }

    /// A marker is a proposal: nothing is installed until a button is pressed.
    pub async fn offer_schedules(&self, proposals: &[Proposal]) -> anyhow::Result<()> {
        let known: Vec<String> = crate::gateways::load()
            .unwrap_or_default()
            .into_iter()
            .map(|gateway| gateway.name)
            .collect();
        for proposal in proposals {
            let gateway = if proposal.gateway.is_empty() {
                self.state().gateway_name.clone()
            } else {
                proposal.gateway.clone()
            };
            let expression = proposal.expression();
            let mut problem = String::new();
            if !known.is_empty() && !known.contains(&gateway) {
                problem = format!("unknown gateway '{gateway}'");
            }
            if problem.is_empty()
                && let Err(exc) = crate::schedules::validate_calendar(&format!(
                    "{expression} {}",
                    crate::schedules::DEFAULT_TIMEZONE
                ))
            {
                problem = exc.to_string();
            }
            if !problem.is_empty() {
                let _ = self
                    .surface
                    .notice(&format!("schedule rejected · {problem}"))
                    .await;
                continue;
            }
            let name = self.schedule_name(proposal);
            self.state()
                .pending_schedules
                .insert(name.clone(), proposal.clone());
            self.surface
                .offer_schedule(&name, &expression, &gateway, &proposal.prompt)
                .await?;
        }
        Ok(())
    }

    pub async fn schedule_run(&self, name: &str) -> anyhow::Result<()> {
        let _ = self.surface.notice(&format!("running {name} now…")).await;
        // The timer's unit runs `ompwire schedule _run <name>`; the callback runs the same thing in
        // its own process, so a long run cannot hold the gateway's event loop.
        let exe = std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("ompwire"));
        let outcome = tokio::process::Command::new(exe)
            .args(["schedule", "_run", name])
            .status()
            .await;
        match outcome {
            Ok(status) if status.success() => Ok(()),
            Ok(status) => {
                let code = status.code().unwrap_or(-1);
                let _ = self
                    .surface
                    .notice(&format!(
                        "{name} exited with code {code}; /schedule shows the status"
                    ))
                    .await;
                Ok(())
            }
            Err(exc) => {
                let _ = self
                    .surface
                    .notice(&format!("could not run {name} · {exc}"))
                    .await;
                Ok(())
            }
        }
    }

    pub async fn schedule_remove(&self, name: &str) -> anyhow::Result<()> {
        crate::schedules::uninstall(name);
        match crate::schedules::remove(name) {
            Ok(item) => {
                let _ = self
                    .surface
                    .notice(&format!("schedule {} removed, timer included", item.name))
                    .await;
                Ok(())
            }
            Err(exc) => {
                let _ = self
                    .surface
                    .notice(&format!("could not remove · {exc}"))
                    .await;
                Ok(())
            }
        }
    }

    pub async fn schedule_create(&self, name: &str) -> anyhow::Result<()> {
        let Some(proposal) = self.state().pending_schedules.remove(name) else {
            let _ = self
                .surface
                .notice("that proposal is gone; ask again")
                .await;
            return Ok(());
        };
        let gateway = if proposal.gateway.is_empty() {
            self.state().gateway_name.clone()
        } else {
            proposal.gateway.clone()
        };
        let mut options = crate::schedules::AddOptions::new(name, &proposal.cron);
        options.calendar = &proposal.calendar;
        options.prompt = &proposal.prompt;
        options.gateway = &gateway;
        let item = match crate::schedules::add(&options) {
            Ok(item) => item,
            Err(exc) => {
                let _ = self
                    .surface
                    .notice(&format!("could not create the schedule · {exc}"))
                    .await;
                return Ok(());
            }
        };
        if let Err(exc) = crate::schedules::install(&item) {
            let _ = self
                .surface
                .notice(&format!("could not create the schedule · {exc}"))
                .await;
            return Ok(());
        }
        if let Err(exc) = crate::schedules::enable(name) {
            let _ = self
                .surface
                .notice(&format!("could not create the schedule · {exc}"))
                .await;
            return Ok(());
        }
        let next = {
            let value = crate::schedules::next_elapse(name);
            if value.is_empty() {
                "see systemctl --user list-timers".to_string()
            } else {
                value
            }
        };
        let _ = self
            .surface
            .notice(&format!(
                "schedule {name} created · {} → {gateway}\nnext: {next}",
                item.on_calendar()
            ))
            .await;
        Ok(())
    }

    /// Join every detached task this chat spawned (a delayed job summary, a poller). Tests use it to
    /// let the frames they fed settle; a chat that is idle has nothing to join.
    pub async fn join_background(&self) {
        loop {
            let handles: Vec<tokio::task::JoinHandle<()>> = {
                let mut state = self.state();
                let mut handles = std::mem::take(&mut state.tasks);
                handles.extend(state.job_poll.take());
                handles.extend(state.background_poll.take());
                handles
            };
            if handles.is_empty() {
                return;
            }
            for handle in handles {
                let _ = handle.await;
            }
        }
    }

    // ------------------------------------------------------------------ rest

    pub async fn session_stats(&self) -> anyhow::Result<Value> {
        self.ensure().await?;
        let client = self.client().expect("ensure() installed one");
        client.session_stats().await.map_err(anyhow::Error::new)
    }

    pub async fn rename(&self, name: &str) -> anyhow::Result<()> {
        self.ensure().await?;
        let client = self.client().expect("ensure() installed one");
        client
            .set_session_name(name)
            .await
            .map_err(anyhow::Error::new)
    }

    pub async fn export_html(&self) -> anyhow::Result<std::path::PathBuf> {
        self.ensure().await?;
        let configured = self.config.str(
            "files",
            "incoming_dir",
            &crate::paths::state_dir().join("files").to_string_lossy(),
        );
        let base = crate::paths::expand(&configured);
        let parent = base
            .parent()
            .map(|path| path.to_path_buf())
            .unwrap_or_else(crate::paths::state_dir);
        let session = self.session_id();
        let name = if session.is_empty() {
            "session"
        } else {
            &session
        };
        let target = parent.join("exports").join(format!("{name}.html"));
        if let Some(folder) = target.parent() {
            std::fs::create_dir_all(folder)?;
        }
        let client = self.client().expect("ensure() installed one");
        let written = client
            .export_html(&target.to_string_lossy())
            .await
            .map_err(anyhow::Error::new)?;
        Ok(std::path::PathBuf::from(written))
    }

    pub async fn handoff(&self, instructions: &str) -> anyhow::Result<Value> {
        self.ensure().await?;
        let client = self.client().expect("ensure() installed one");
        let result = client
            .handoff(instructions)
            .await
            .map_err(anyhow::Error::new)?;
        // the session id stays the same, but its title and options may have moved
        let state = client.state().await.map_err(anyhow::Error::new)?;
        let session_id = {
            let current = state.get("sessionId").map(value_text).unwrap_or_default();
            if current.is_empty() {
                self.session_id()
            } else {
                current
            }
        };
        let cwd = self.cwd();
        self.state().session_id = session_id.clone();
        let _ = self.store.put(&self.key, &session_id, &cwd);
        self.refresh_options(Some(state)).await;
        Ok(result)
    }

    /// What a message means in plan mode; "" when it was handled without a turn.
    ///
    /// Approve leaves plan mode and implements the plan. Deny asks for feedback, and the message
    /// after it revises the plan. Anything else typed while a plan waits is feedback too, so a
    /// review never blocks the chat.
    async fn plan_turn(&self, text: &str) -> anyhow::Result<String> {
        if self.mode() != "plan" {
            self.state().plan_review.clear();
            return Ok(text.to_string());
        }
        let review = self.plan_review();
        if text == PLAN_OPTIONS[0] && review == "pending" {
            self.state().plan_review.clear();
            self.set_option("mode", "default").await?;
            let _ = self
                .surface
                .notice("✅ plan approved · plan mode off, implementing")
                .await;
            info!("plan approved chat={}", self.label);
            return Ok(PLAN_APPROVED.to_string());
        }
        if text == PLAN_OPTIONS[1] && review == "pending" {
            self.state().plan_review = "revise".to_string();
            let _ = self
                .surface
                .notice("✏️ what should change? Your next message revises the plan.")
                .await;
            return Ok(String::new());
        }
        if review == "pending" || review == "revise" {
            self.state().plan_review.clear();
            info!(
                "plan feedback chat={} chars={}",
                self.label,
                text.chars().count()
            );
            return Ok(PLAN_FEEDBACK.replace("{feedback}", text));
        }
        Ok(PLAN_PROMPT.replace("{prompt}", text))
    }

    pub async fn new_session(&self) -> anyhow::Result<NewSession> {
        if self.working() {
            match self
                .config
                .str("session", "new_on_busy", "next_turn")
                .as_str()
            {
                "block" => anyhow::bail!("a turn is still running; /stop it first"),
                "force" => {}
                _ => {
                    self.state().new_pending = true;
                    return Ok(NewSession::Pending);
                }
            }
        }
        self.restart_fresh().await.map(NewSession::Started)
    }

    /// A new session in a fresh omp process: the old turn record, the background work the chat
    /// waited on and the process go, then one process starts from the chat's cwd. `/new` and
    /// `/cwd` both land here.
    pub async fn restart_fresh(&self) -> anyhow::Result<String> {
        self.forget_turn();
        self.end_pending_wait(); // the old session's jobs no longer report to this chat
        {
            // the old context numbers belong to the old session; the next get_state re-reads them
            let mut state = self.state();
            state.compactions_seen = None;
            state.last_plan.clear();
            state.context_good = None;
            state.context_warned = false;
            state.turn_run = None;
        }
        // the old session is never resumed, so its process can finish exiting on its own time
        self.retire_client();
        let _ = self.store.clear(&self.key);
        self.ensure().await?;
        Ok(self.session_id())
    }

    /// A `/new` that waited for the turn to end, run where the turn's work settles; a no-op while
    /// anything still runs. Only one caller takes the flag, so the restart happens once.
    async fn run_pending_new(&self) {
        if self.working() {
            return;
        }
        let pending = std::mem::take(&mut self.state().new_pending);
        if !pending {
            return;
        }
        info!("deferred /new chat={} starts now", self.label);
        if let Err(exc) = self.restart_fresh().await {
            warn!("deferred /new failed chat={}: {exc}", self.label);
        }
    }

    pub async fn load(&self, session_id: &str) -> anyhow::Result<()> {
        // the turn on record belongs to the session being left; a resume would ask it of a
        // transcript that never carried it
        self.forget_turn();
        self.close_client().await;
        {
            let mut state = self.state();
            state.compactions_seen = None;
            state.last_plan.clear();
            state.context_good = None;
            state.context_warned = false;
        }
        let cwd = self.cwd();
        let _ = self.store.put(&self.key, session_id, &cwd);
        self.ensure().await
    }

    pub async fn fork(&self) -> anyhow::Result<String> {
        self.ensure().await?;
        {
            let mut state = self.state();
            state.compactions_seen = None;
            state.context_warned = false;
        }
        let client = self.client().expect("ensure() installed one");
        let session_id = client.fork().await.map_err(anyhow::Error::new)?;
        if !session_id.is_empty() {
            let cwd = self.cwd();
            self.state().session_id = session_id.clone();
            let _ = self.store.put(&self.key, &session_id, &cwd);
        }
        Ok(session_id)
    }

    /// omp's `compact` command; returns its summary. The context numbers re-read after.
    pub async fn compact(&self) -> anyhow::Result<Value> {
        self.ensure().await?;
        let client = self.client().expect("ensure() installed one");
        let result = client.compact("").await.map_err(anyhow::Error::new)?;
        self.refresh_options(None).await;
        Ok(result)
    }

    /// This cwd's omp transcripts, newest first: sessionId, updatedAt, size.
    pub fn list_sessions(&self) -> Vec<crate::omp_sessions::SessionListing> {
        crate::omp_sessions::listing(&self.cwd(), 50)
    }
}

// ------------------------------------------------------------------------------------- clock

static EPOCH: std::sync::LazyLock<std::time::Instant> =
    std::sync::LazyLock::new(std::time::Instant::now);

/// The clock elapsed times are measured on: monotonic, so a wall-clock step cannot move it.
pub fn monotonic_now() -> f64 {
    EPOCH.elapsed().as_secs_f64()
}

/// The clock a "when did this chat last speak" question is answered on.
pub fn wall_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

fn short_id(value: &str) -> String {
    value.chars().take(8).collect()
}

fn uuid_short() -> String {
    let text = uuid::Uuid::new_v4().simple().to_string();
    text.chars().take(12).collect()
}

/// Python's `html.escape(..., quote=False)`.
fn escape_html(text: &str) -> String {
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

fn question_labels(question: &Value) -> Vec<String> {
    question
        .get("options")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|option| option.get("label").map(value_text).unwrap_or_default())
        .collect()
}

/// (headline, monospace body): the tool and what it will run.
fn permission_detail(params: &Value) -> (String, String) {
    (
        {
            let tool = params.get("tool").map(value_text).unwrap_or_default();
            if tool.is_empty() {
                "tool".to_string()
            } else {
                tool
            }
        },
        params.get("command").map(value_text).unwrap_or_default(),
    )
}

/// (text options, source) of the options card left open, read back per chat.
fn stored_options(store: &SessionStore, key: &str) -> (Vec<String>, String) {
    let raw = store
        .prefs(key)
        .unwrap_or_default()
        .get("pending_options")
        .cloned()
        .unwrap_or_default();
    if raw.is_empty() {
        return (Vec::new(), String::new());
    }
    let Ok(data) = serde_json::from_str::<Value>(&raw) else {
        return (Vec::new(), String::new());
    };
    let Some(options) = data.get("options").and_then(Value::as_array) else {
        return (Vec::new(), String::new());
    };
    (
        options.iter().map(value_text).collect(),
        data.get("source").map(value_text).unwrap_or_default(),
    )
}

fn stored_option_source(store: &SessionStore, key: &str) -> String {
    stored_options(store, key).1
}

/// The default connector: spawn `omp --mode rpc-ui` and wire its dialogs to the chat.
pub fn default_connector() -> Connector {
    Arc::new(|request: ConnectRequest| {
        Box::pin(async move {
            let client = crate::rpc::AgentClient::new(crate::rpc::ClientOptions {
                command: request.command.clone(),
                args: request.args.clone(),
                cwd: Some(crate::paths::expand(&request.cwd)),
                env: Some(request.env.clone()),
                startup_timeout: request.startup_timeout,
            });
            let weak = request.agent.clone();
            client.set_dialog_handler(Arc::new(move |frame: Value| {
                let weak = weak.clone();
                Box::pin(async move {
                    match weak.upgrade() {
                        Some(agent) => agent.on_dialog(frame).await,
                        None => None,
                    }
                })
            }));
            client.start().await.map_err(anyhow::Error::new)?;
            Ok(Arc::new(client) as Arc<dyn AgentConn>)
        })
    })
}

/// The rpc client behind the engine's trait. Inherent methods are called explicitly: a bare
/// `self.alive()` here would recurse into this impl.
#[async_trait]
impl AgentConn for crate::rpc::AgentClient {
    fn alive(&self) -> bool {
        crate::rpc::AgentClient::alive(self)
    }

    fn take_updates(&self) -> Option<tokio::sync::mpsc::UnboundedReceiver<Update>> {
        Some(crate::rpc::AgentClient::updates(self))
    }

    fn subagent_frames(&self) -> bool {
        crate::rpc::AgentClient::subagent_frames(self)
    }

    async fn state(&self) -> Result<Value, AgentError> {
        crate::rpc::AgentClient::state(self).await
    }

    async fn models(&self) -> Result<Vec<Value>, AgentError> {
        crate::rpc::AgentClient::models(self).await
    }

    async fn thinking_levels(&self) -> Result<Vec<String>, AgentError> {
        crate::rpc::AgentClient::thinking_levels(self).await
    }

    async fn set_model(&self, provider: &str, model_id: &str) -> Result<Value, AgentError> {
        crate::rpc::AgentClient::set_model(self, provider, model_id).await
    }

    async fn set_thinking(&self, level: &str) -> Result<(), AgentError> {
        crate::rpc::AgentClient::set_thinking(self, level).await
    }

    async fn fork(&self) -> Result<String, AgentError> {
        crate::rpc::AgentClient::fork(self).await
    }

    async fn compact(&self, instructions: &str) -> Result<Value, AgentError> {
        crate::rpc::AgentClient::compact(self, instructions).await
    }

    async fn abort(&self) {
        crate::rpc::AgentClient::abort(self).await
    }

    async fn steer(&self, text: &str, images: Vec<Value>, timeout: Duration) -> (String, String) {
        crate::rpc::AgentClient::steer(self, text, images, timeout).await
    }

    async fn follow_up(
        &self,
        text: &str,
        images: Vec<Value>,
        timeout: Duration,
    ) -> (String, String) {
        crate::rpc::AgentClient::follow_up(self, text, images, timeout).await
    }

    async fn session_stats(&self) -> Result<Value, AgentError> {
        crate::rpc::AgentClient::session_stats(self).await
    }

    async fn set_session_name(&self, name: &str) -> Result<(), AgentError> {
        crate::rpc::AgentClient::set_session_name(self, name).await
    }

    async fn export_html(&self, path: &str) -> Result<String, AgentError> {
        crate::rpc::AgentClient::export_html(self, path).await
    }

    async fn btw(&self, question: &str) -> Result<Value, AgentError> {
        crate::rpc::AgentClient::btw(self, question).await
    }

    async fn subagents(&self) -> Result<Vec<Value>, AgentError> {
        crate::rpc::AgentClient::subagents(self).await
    }

    async fn handoff(&self, instructions: &str) -> Result<Value, AgentError> {
        crate::rpc::AgentClient::handoff(self, instructions).await
    }

    async fn prompt(
        &self,
        text: &str,
        images: Vec<Value>,
        timeout: Duration,
    ) -> Result<crate::rpc::PromptResult, AgentError> {
        crate::rpc::AgentClient::prompt(self, text, images, timeout).await
    }

    async fn close(&self) {
        crate::rpc::AgentClient::close(self).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc;
    use serde_json::json;
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    // ------------------------------------------------------------------ harness

    fn test_config(dir: &Path) -> Config {
        let mut config = Config {
            data: crate::config::defaults(),
            path: None,
            warnings: Vec::new(),
            overrides_path: None,
        };
        config.set(
            "session",
            "store",
            json!(dir.join("s.db").to_string_lossy()),
        );
        config.set("stream", "min_gap", json!(0.0));
        config.set("acp", "command", json!("omp"));
        config
    }

    /// A surface that records what the chat showed instead of showing it.
    #[derive(Default)]
    struct FakeSurface {
        label: String,
        limit: usize,
        streams: bool,
        posted: Mutex<Vec<(PostKind, String)>>,
        traces: Mutex<Vec<ToolTrace>>,
        plans: Mutex<Vec<Vec<PlanItem>>>,
        reasonings: Mutex<Vec<String>>,
        advisors: Mutex<Vec<Vec<AdvisorNote>>>,
        cards: Mutex<Vec<(String, String)>>,
        groups: Mutex<Vec<(Vec<JobCard>, i64)>>,
        job_cards: Mutex<Vec<JobCard>>,
        dropped: Mutex<Vec<i64>>,
        retired: Mutex<Vec<String>>,
        options: Mutex<Vec<(Vec<String>, String)>>,
        notices: Mutex<Vec<String>>,
        settled: Mutex<Vec<(String, bool)>>,
        permissions: Mutex<Vec<(String, String, Vec<String>)>>,
        files: Mutex<Vec<(std::path::PathBuf, bool)>>,
        schedules: Mutex<Vec<(String, String, String, String)>>,
        typing: AtomicUsize,
        /// refuse the n-th post of this kind with a flood window of that many seconds
        flood: Mutex<Option<(PostKind, f64)>>,
        /// refuse every trace post with a flood window
        flood_traces: AtomicBool,
        /// refuse every options card, as a Telegram timeout did
        fail_options: AtomicBool,
        /// refuse every text post, as a send that timed out did
        fail_text: AtomicBool,
        /// stamps of every `post`, for the pacing test
        stamps: Mutex<Vec<f64>>,
    }

    impl FakeSurface {
        fn new() -> Arc<FakeSurface> {
            Arc::new(FakeSurface {
                label: "test".to_string(),
                limit: 4000,
                ..FakeSurface::default()
            })
        }

        fn bodies(&self, kind: PostKind) -> Vec<String> {
            self.posted
                .lock()
                .unwrap()
                .iter()
                .filter(|(item, _)| *item == kind)
                .map(|(_, body)| body.clone())
                .collect()
        }

        fn texts(&self) -> Vec<String> {
            self.bodies(PostKind::Text)
        }

        fn trace_bodies(&self) -> Vec<String> {
            self.bodies(PostKind::Trace)
        }

        fn everything(&self) -> Vec<String> {
            self.posted
                .lock()
                .unwrap()
                .iter()
                .map(|(_, body)| body.clone())
                .collect()
        }
    }

    #[async_trait]
    impl Surface for FakeSurface {
        fn label(&self) -> &str {
            &self.label
        }

        fn limit(&self) -> usize {
            self.limit
        }

        fn streams(&self) -> bool {
            self.streams
        }

        async fn stream(&self, delta: &str) -> anyhow::Result<()> {
            self.post(delta, PostKind::Text)
                .await
                .map(|_| ())
                .map_err(|flood| flood.into())
        }

        async fn end_stream(&self) -> anyhow::Result<()> {
            Ok(())
        }

        async fn post(&self, body: &str, kind: PostKind) -> Result<Option<SentId>, FloodWait> {
            self.stamps.lock().unwrap().push(monotonic_now());
            if self.fail_text.load(Ordering::SeqCst) && kind == PostKind::Text {
                // the network gave up: the message never reached the chat
                return Ok(None);
            }
            if self.flood_traces.load(Ordering::SeqCst) && kind == PostKind::Trace {
                return Err(FloodWait::new(30.0));
            }
            let pending = {
                let mut flood = self.flood.lock().unwrap();
                if flood
                    .as_ref()
                    .map(|(refused, _)| *refused == kind)
                    .unwrap_or(false)
                {
                    flood.take()
                } else {
                    None
                }
            };
            if let Some((_, window)) = pending {
                return Err(FloodWait::new(window));
            }
            self.posted.lock().unwrap().push((kind, body.to_string()));
            Ok(Some(SentId::key(format!("m{}", monotonic_now()))))
        }

        fn trace(&self, trace: &ToolTrace) -> String {
            self.traces.lock().unwrap().push(trace.clone());
            format!(
                "trace {}|{}|{}|{}",
                trace.tool, trace.title, trace.status, trace.output
            )
        }

        fn reasoning(&self, text: &str) -> String {
            self.reasonings.lock().unwrap().push(text.to_string());
            format!("reasoning {text}")
        }

        fn advisor(&self, notes: &[AdvisorNote]) -> String {
            self.advisors.lock().unwrap().push(notes.to_vec());
            format!(
                "advisor {}",
                notes
                    .iter()
                    .map(|note| format!("{}:{}", note.severity, note.note))
                    .collect::<Vec<_>>()
                    .join(" · ")
            )
        }

        fn plan(&self, items: &[PlanItem]) -> String {
            self.plans.lock().unwrap().push(items.to_vec());
            format!("plan {}", items.len())
        }

        fn dropped(&self, count: i64) -> String {
            self.dropped.lock().unwrap().push(count);
            format!("dropped {count} tool call(s) not shown")
        }

        fn join(&self, blocks: &[String]) -> String {
            blocks.join("\n\n")
        }

        async fn typing(&self) -> TypingGuard {
            self.typing.fetch_add(1, Ordering::SeqCst);
            TypingGuard::none()
        }

        async fn offer_options(&self, options: &[String], question: &str) -> anyhow::Result<()> {
            if self.fail_options.load(Ordering::SeqCst) {
                anyhow::bail!("timed out");
            }
            self.options
                .lock()
                .unwrap()
                .push((options.to_vec(), question.to_string()));
            Ok(())
        }

        async fn retire_options(&self, note: &str) -> anyhow::Result<()> {
            self.retired.lock().unwrap().push(note.to_string());
            Ok(())
        }

        async fn ask_permission(
            &self,
            token: &str,
            kind: &str,
            _detail: &str,
            labels: &[String],
        ) -> anyhow::Result<Option<SentId>> {
            self.permissions.lock().unwrap().push((
                token.to_string(),
                kind.to_string(),
                labels.to_vec(),
            ));
            Ok(Some(SentId::key("perm-card")))
        }

        async fn settle_permission(
            &self,
            _handle: Option<&SentId>,
            _kind: &str,
            _detail: &str,
            outcome: &str,
            expired: bool,
        ) -> anyhow::Result<()> {
            self.settled
                .lock()
                .unwrap()
                .push((outcome.to_string(), expired));
            Ok(())
        }

        async fn send_file(&self, path: &std::path::Path, as_photo: bool) -> anyhow::Result<()> {
            self.files
                .lock()
                .unwrap()
                .push((path.to_path_buf(), as_photo));
            Ok(())
        }

        async fn offer_schedule(
            &self,
            name: &str,
            expression: &str,
            gateway: &str,
            prompt: &str,
        ) -> anyhow::Result<()> {
            self.schedules.lock().unwrap().push((
                name.to_string(),
                expression.to_string(),
                gateway.to_string(),
                prompt.to_string(),
            ));
            Ok(())
        }

        async fn notice(&self, text: &str) -> anyhow::Result<Option<SentId>> {
            self.notices.lock().unwrap().push(text.to_string());
            Ok(None)
        }

        fn job(&self, card: &JobCard) -> String {
            self.job_cards.lock().unwrap().push(card.clone());
            format!("job {}|{}|{}", card.name, job_line(card), job_action(card))
        }

        fn jobs(&self, group: &[JobCard], spawned: i64) -> String {
            self.groups.lock().unwrap().push((group.to_vec(), spawned));
            format!(
                "spawned {spawned}: {}",
                group.iter().map(job_row).collect::<Vec<_>>().join(", ")
            )
        }

        async fn job_card(&self, key: &str, body: &str) -> anyhow::Result<Option<SentId>> {
            self.cards
                .lock()
                .unwrap()
                .push((key.to_string(), body.to_string()));
            Ok(None)
        }
    }

    type Feed = Arc<dyn Fn(Update) -> UnitFuture + Send + Sync>;
    type Hook = Arc<dyn Fn() -> UnitFuture + Send + Sync>;
    type Dialog = rpc::DialogFn;

    /// A scripted agent: `prompt` feeds its frames through the engine, a dialog blocks until the
    /// test answers it, and the counters record what the engine sent.
    struct ScriptClient {
        alive: AtomicBool,
        /// sleep inside `close`, seconds: a process that is slow to exit
        close_delay: Mutex<f64>,
        /// `close` ran to its end
        closed: AtomicBool,
        /// how many times `get_available_models` was asked
        model_calls: AtomicUsize,
        script: Mutex<Vec<Update>>,
        /// frames handed to the dialog handler, in order, during `prompt`
        dialogs: Mutex<Vec<Value>>,
        /// sleep before frame i, seconds (0 when missing)
        delays: Mutex<Vec<f64>>,
        /// sleep after the dialogs are answered, seconds
        after_dialog: Mutex<f64>,
        /// every dialog body the fake answered, in order
        bodies: Mutex<Vec<Option<Value>>>,
        /// sleep before every frame, when `delays` runs out
        pause: Mutex<f64>,
        /// awaited inside `prompt`, before the frames (a turn-time callback)
        hook: Mutex<Option<Hook>>,
        /// emit the `model_changed` echo `set_model` produces when a chat asks for a model
        echo_model: AtomicBool,
        feed: Mutex<Option<Feed>>,
        dialog: Mutex<Option<Dialog>>,
        state: Mutex<Value>,
        stop_reason: Mutex<String>,
        steer_outcome: Mutex<String>,
        follow_outcome: Mutex<String>,
        prompts: Mutex<Vec<String>>,
        steered: Mutex<Vec<String>>,
        followed: Mutex<Vec<String>>,
        calls: Mutex<Vec<String>>,
        subagents: Mutex<Vec<Vec<Value>>>,
        pending: AtomicBool,
        /// a turn is running: only then can a message be injected
        turn_running: AtomicBool,
        /// what `get_available_models` answers
        models: Mutex<Vec<Value>>,
    }

    impl Default for ScriptClient {
        fn default() -> Self {
            ScriptClient {
                alive: AtomicBool::new(true),
                close_delay: Mutex::new(0.0),
                closed: AtomicBool::new(false),
                model_calls: AtomicUsize::new(0),
                script: Mutex::new(Vec::new()),
                dialogs: Mutex::new(Vec::new()),
                delays: Mutex::new(Vec::new()),
                after_dialog: Mutex::new(0.0),
                bodies: Mutex::new(Vec::new()),
                pause: Mutex::new(0.0),
                hook: Mutex::new(None),
                echo_model: AtomicBool::new(false),
                feed: Mutex::new(None),
                dialog: Mutex::new(None),
                state: Mutex::new(json!({})),
                stop_reason: Mutex::new("end_turn".to_string()),
                steer_outcome: Mutex::new("injected".to_string()),
                follow_outcome: Mutex::new("injected".to_string()),
                prompts: Mutex::new(Vec::new()),
                steered: Mutex::new(Vec::new()),
                followed: Mutex::new(Vec::new()),
                calls: Mutex::new(Vec::new()),
                subagents: Mutex::new(Vec::new()),
                pending: AtomicBool::new(false),
                turn_running: AtomicBool::new(false),
                models: Mutex::new(Vec::new()),
            }
        }
    }

    impl ScriptClient {
        fn scripted(updates: Vec<Update>) -> Arc<ScriptClient> {
            let client = Arc::new(ScriptClient::default());
            *client.script.lock().unwrap() = updates;
            client
        }

        /// Wire the agent into the fake: frames the fake produces go through the engine's handler,
        /// exactly like rpc's reader task would call it.
        fn attach(&self, agent: &Arc<ChatAgent>) {
            let weak = Arc::downgrade(agent);
            *self.feed.lock().unwrap() = Some(Arc::new(move |update: Update| {
                let weak = weak.clone();
                Box::pin(async move {
                    if let Some(agent) = weak.upgrade() {
                        agent.on_update(update).await;
                    }
                })
            }));
            let weak = Arc::downgrade(agent);
            *self.dialog.lock().unwrap() = Some(Arc::new(move |frame: Value| {
                let weak = weak.clone();
                Box::pin(async move {
                    match weak.upgrade() {
                        Some(agent) => agent.on_dialog(frame).await,
                        None => None,
                    }
                })
            }));
        }

        async fn emit(&self, update: Update) {
            let feed = self.feed.lock().unwrap().clone();
            if let Some(feed) = feed {
                feed(update).await;
            }
        }

        fn prompts(&self) -> Vec<String> {
            self.prompts.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl AgentConn for ScriptClient {
        fn alive(&self) -> bool {
            self.alive.load(Ordering::SeqCst)
        }

        async fn state(&self) -> Result<Value, AgentError> {
            Ok(self.state.lock().unwrap().clone())
        }

        async fn models(&self) -> Result<Vec<Value>, AgentError> {
            self.model_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.models.lock().unwrap().clone())
        }

        async fn thinking_levels(&self) -> Result<Vec<String>, AgentError> {
            Ok(Vec::new())
        }

        async fn set_model(&self, provider: &str, model_id: &str) -> Result<Value, AgentError> {
            if self.echo_model.load(Ordering::SeqCst) {
                self.emit(Update {
                    kind: "config_option_update".into(),
                    session_id: "s".into(),
                    raw: json!({"event": "model_changed",
                                "model": {"provider": provider, "id": model_id}}),
                })
                .await;
            }
            Ok(json!({"provider": provider, "id": model_id}))
        }

        async fn set_thinking(&self, _level: &str) -> Result<(), AgentError> {
            Ok(())
        }

        async fn fork(&self) -> Result<String, AgentError> {
            Ok("forked".to_string())
        }

        async fn compact(&self, _instructions: &str) -> Result<Value, AgentError> {
            Ok(json!({}))
        }

        async fn abort(&self) {
            self.calls.lock().unwrap().push("abort".to_string());
        }

        async fn steer(
            &self,
            text: &str,
            _images: Vec<Value>,
            _timeout: Duration,
        ) -> (String, String) {
            self.steered.lock().unwrap().push(text.to_string());
            if !self.turn_running.load(Ordering::SeqCst) {
                return ("promptRequired".to_string(), String::new());
            }
            (self.steer_outcome.lock().unwrap().clone(), String::new())
        }

        async fn follow_up(
            &self,
            text: &str,
            _images: Vec<Value>,
            _timeout: Duration,
        ) -> (String, String) {
            self.followed.lock().unwrap().push(text.to_string());
            if !self.turn_running.load(Ordering::SeqCst) {
                return ("promptRequired".to_string(), String::new());
            }
            (self.follow_outcome.lock().unwrap().clone(), String::new())
        }

        async fn session_stats(&self) -> Result<Value, AgentError> {
            Ok(json!({}))
        }

        async fn set_session_name(&self, _name: &str) -> Result<(), AgentError> {
            Ok(())
        }

        async fn export_html(&self, path: &str) -> Result<String, AgentError> {
            Ok(path.to_string())
        }

        async fn btw(&self, question: &str) -> Result<Value, AgentError> {
            let _ = question;
            Ok(json!({"record": {"id": "r1", "status": "running", "answer": ""}}))
        }

        async fn subagents(&self) -> Result<Vec<Value>, AgentError> {
            let mut snapshots = self.subagents.lock().unwrap();
            if snapshots.is_empty() {
                return Ok(Vec::new());
            }
            Ok(snapshots.remove(0))
        }

        async fn handoff(&self, _instructions: &str) -> Result<Value, AgentError> {
            Ok(json!({}))
        }

        async fn prompt(
            &self,
            text: &str,
            _images: Vec<Value>,
            _timeout: Duration,
        ) -> Result<rpc::PromptResult, AgentError> {
            if text == "/jobs kill all" {
                self.calls.lock().unwrap().push(text.to_string());
                self.pending.store(false, Ordering::SeqCst);
                *self.state.lock().unwrap() = json!({"hasPendingAsyncWork": false});
                self.emit(super::tests::message("Cancelled 1 background job."))
                    .await;
                return Ok(rpc::PromptResult::default());
            }
            self.prompts.lock().unwrap().push(text.to_string());
            self.calls.lock().unwrap().push(text.to_string());
            self.turn_running.store(true, Ordering::SeqCst);
            let hook = self.hook.lock().unwrap().clone();
            if let Some(hook) = hook {
                hook().await;
            }
            let frames = self.script.lock().unwrap().clone();
            for (index, frame) in frames.iter().enumerate() {
                let delay = self
                    .delays
                    .lock()
                    .unwrap()
                    .get(index)
                    .copied()
                    .unwrap_or(*self.pause.lock().unwrap());
                if delay > 0.0 {
                    tokio::time::sleep(Duration::from_secs_f64(delay)).await;
                }
                self.emit(frame.clone()).await;
            }
            let dialogs = self.dialogs.lock().unwrap().clone();
            for frame in dialogs {
                let handler = self.dialog.lock().unwrap().clone();
                if let Some(handler) = handler {
                    let body = handler(frame.clone()).await;
                    self.bodies.lock().unwrap().push(body.clone());
                    // omp's select-with-Other is followed by its own `input` for the typed text
                    let other = frame
                        .get("options")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .find(|option| value_text(option).ends_with(OTHER_SUFFIX));
                    if let (Some(other), Some(body)) = (other, body.as_ref())
                        && body.get("value").map(value_text) == Some(value_text(&other))
                    {
                        let title = frame.get("title").cloned().unwrap_or(Value::Null);
                        let follow = json!({"method": "input", "title": title});
                        let body = handler(follow).await;
                        self.bodies.lock().unwrap().push(body);
                    }
                }
            }
            let after = *self.after_dialog.lock().unwrap();
            if after > 0.0 {
                tokio::time::sleep(Duration::from_secs_f64(after)).await;
            }
            self.turn_running.store(false, Ordering::SeqCst);
            let text = frames
                .iter()
                .filter(|frame| frame.kind == "agent_message_chunk")
                .map(Update::text)
                .collect::<String>();
            Ok(rpc::PromptResult {
                stop_reason: self.stop_reason.lock().unwrap().clone(),
                usage: json!({}),
                text,
                updates: Vec::new(),
            })
        }

        async fn close(&self) {
            let delay = *self.close_delay.lock().unwrap();
            if delay > 0.0 {
                tokio::time::sleep(Duration::from_secs_f64(delay)).await;
            }
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    // ------------------------------------------------------------------- frames

    fn thought(text: &str) -> Update {
        Update {
            kind: "agent_thought_chunk".into(),
            session_id: "s".into(),
            raw: json!({"sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": text}}),
        }
    }

    fn message(text: &str) -> Update {
        Update {
            kind: "agent_message_chunk".into(),
            session_id: "s".into(),
            raw: json!({"sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": text}}),
        }
    }

    fn tool_progress(call_id: &str, text: &str, status: &str) -> Update {
        Update {
            kind: "tool_call_update".into(),
            session_id: "s".into(),
            raw: json!({"sessionUpdate": "tool_call_update", "toolCallId": call_id,
                        "status": status, "content": [{"type": "text", "text": text}]}),
        }
    }

    fn tool_call(call_id: &str, title: &str, tasks: Option<Value>, command: &str) -> Update {
        let mut raw = json!({"sessionUpdate": "tool_call", "toolCallId": call_id, "kind": "other",
                             "title": title, "status": "in_progress", "rawInput": {}});
        if !command.is_empty() {
            raw["rawInput"]["command"] = json!(command);
        }
        if let Some(tasks) = tasks {
            raw["rawInput"]["tasks"] = tasks;
        }
        Update {
            kind: "tool_call".into(),
            session_id: "s".into(),
            raw,
        }
    }

    fn kinded_call(call_id: &str, kind: &str, title: &str, input: Value, name: &str) -> Update {
        let mut raw = json!({"toolCallId": call_id, "kind": kind, "title": title,
                             "status": "pending", "rawInput": input});
        if !name.is_empty() {
            raw["toolName"] = json!(name);
        }
        Update {
            kind: "tool_call".into(),
            session_id: "s".into(),
            raw,
        }
    }

    fn plan_frame(items: &[(&str, &str)]) -> Update {
        Update {
            kind: "plan".into(),
            session_id: "s".into(),
            raw: json!({"sessionUpdate": "plan",
                        "entries": items.iter().map(|(content, status)| json!({
                            "content": content, "status": status, "priority": "medium"
                        })).collect::<Vec<_>>()}),
        }
    }

    fn agent_start() -> Update {
        Update {
            kind: "agent_start".into(),
            session_id: "s".into(),
            raw: json!({}),
        }
    }

    fn agent_end() -> Update {
        Update {
            kind: "agent_end".into(),
            session_id: "s".into(),
            raw: json!({"isTerminal": true, "yielded": true}),
        }
    }

    fn retry_event() -> Update {
        Update {
            kind: "retry".into(),
            session_id: "s".into(),
            raw: json!({"type": "auto_retry_start", "attempt": 2, "maxAttempts": 3,
                        "delayMs": 5000, "errorMessage": "boom"}),
        }
    }

    fn advice(severity: &str, note: &str) -> Update {
        Update {
            kind: "advisor".into(),
            session_id: "s".into(),
            raw: json!({"notes": [{"severity": severity, "note": note}]}),
        }
    }

    // --------------------------------------------------------------- build agent

    fn build(dir: &Path, surface: Arc<FakeSurface>, client: Arc<ScriptClient>) -> Arc<ChatAgent> {
        let agent = ChatAgent::new(test_config(dir), "test", surface).expect("agent");
        client.attach(&agent);
        agent.set_client(Some(client));
        agent.set_session_id("s");
        agent
    }

    /// A connector that hands back the same scripted client, for the paths that restart a process.
    fn reconnect(agent: &Arc<ChatAgent>, client: Arc<ScriptClient>) {
        agent.set_connector(Arc::new(move |_request| {
            let client = client.clone();
            Box::pin(async move { Ok(client as Arc<dyn AgentConn>) })
        }));
    }

    struct Sandboxed {
        _sandbox: crate::paths::Sandbox,
        dir: std::path::PathBuf,
    }

    fn sandbox() -> Sandboxed {
        let holder = crate::paths::Sandbox::new();
        // the sandbox's root exists; give every test its own folder inside it
        let dir = holder
            .path()
            .join(format!("case-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).expect("case dir");
        Sandboxed {
            _sandbox: holder,
            dir,
        }
    }

    // ------------------------------------------------------------------- render

    async fn render(
        dir: &Path,
        updates: Vec<Update>,
        reasoning: bool,
        verbose: bool,
    ) -> (Arc<FakeSurface>, Arc<ScriptClient>) {
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(updates);
        let agent = build(dir, surface.clone(), client.clone());
        agent.set_display(Display::Verbose, verbose);
        agent.set_display(Display::Reasoning, reasoning);
        let outcome = agent.ask("halo", &[], 0, None).await;
        assert!(outcome.is_ok(), "{outcome:?}");
        flush(&agent).await;
        (surface, client)
    }

    #[tokio::test]
    async fn the_answer_is_sent() {
        let box_ = sandbox();
        let (surface, _client) =
            render(&box_.dir, vec![message("jawaban singkat")], false, true).await;
        assert!(
            surface
                .texts()
                .iter()
                .any(|body| body.contains("jawaban singkat"))
        );
    }

    #[tokio::test]
    async fn reasoning_is_hidden_until_it_is_asked_for() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![thought("mari saya hitung"), message("42")],
            false,
            true,
        )
        .await;
        assert!(surface.reasonings.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn reasoning_is_rendered_when_it_is_on() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![thought("mari saya hitung dulu"), message("42")],
            true,
            true,
        )
        .await;
        let shown = surface.reasonings.lock().unwrap().clone();
        assert_eq!(shown.len(), 1, "{shown:?}");
        assert!(shown[0].contains("mari saya hitung"));
    }

    #[tokio::test]
    async fn a_long_reasoning_stream_is_cut_to_its_tail() {
        let box_ = sandbox();
        let long = format!("{}EKOR", "x".repeat(REASONING_CHARS + 500));
        let (surface, _client) = render(
            &box_.dir,
            vec![thought(&long), message("selesai")],
            true,
            true,
        )
        .await;
        let shown = surface.reasonings.lock().unwrap().clone();
        assert!(shown[0].ends_with("EKOR"), "{}", &shown[0][..20]);
        assert!(shown[0].chars().count() < long.chars().count());
    }

    #[tokio::test]
    async fn a_subagent_is_named_in_the_trace() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![
                tool_call(
                    "t1",
                    "Reading note.txt via subagent",
                    Some(json!([{"name": "ReadNote", "agent": "sonic"}])),
                    "",
                ),
                message("selesai"),
            ],
            false,
            true,
        )
        .await;
        let traces = surface.traces.lock().unwrap().clone();
        assert_eq!(traces.len(), 1, "{traces:?}");
        assert_eq!(traces[0].kind, "subagent");
        assert_eq!(traces[0].subagent, "ReadNote (sonic)");
        assert_eq!(traces[0].tool, "subagent");
    }

    #[tokio::test]
    async fn what_the_subagent_is_doing_is_shown() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![
                tool_call(
                    "t1",
                    "Reading note.txt via subagent",
                    Some(json!([{"name": "ReadNote", "agent": "sonic"}])),
                    "",
                ),
                tool_progress("t1", "Spawned agent ReadNote", "in_progress"),
                tool_progress("t1", "Running agent ReadNote", "completed"),
                message("done"),
            ],
            false,
            true,
        )
        .await;
        let traces = surface.traces.lock().unwrap().clone();
        assert_eq!(
            traces[0].steps,
            vec![
                "Spawned agent ReadNote".to_string(),
                "Running agent ReadNote".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn a_waiting_call_is_not_shown_as_a_step() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![
                tool_call(
                    "t1",
                    "Reading note.txt via subagent",
                    Some(json!([{"name": "ReadNote", "agent": "sonic"}])),
                    "",
                ),
                tool_call("t2", "Waiting for ReadNote result", None, ""),
                message("done"),
            ],
            false,
            true,
        )
        .await;
        let traces = surface.traces.lock().unwrap().clone();
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].tool, "subagent");
    }

    #[tokio::test]
    async fn the_subagent_brief_is_shown_so_you_know_what_it_was_asked() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![
                tool_call(
                    "t1",
                    "Reading a.txt via subagent",
                    Some(json!([{
                        "name": "ReadNote", "agent": "sonic",
                        "task": "# Target\nFile: a.txt in the working directory and report its contents.\n",
                        "tools": ["read", "shell"],
                    }])),
                    "",
                ),
                message("done"),
            ],
            false,
            true,
        )
        .await;
        let traces = surface.traces.lock().unwrap().clone();
        assert!(
            traces[0]
                .brief
                .starts_with("File: a.txt in the working directory"),
            "{:?}",
            traces[0].brief
        );
        assert!(
            traces[0].brief.contains("tools: read, shell"),
            "{:?}",
            traces[0].brief
        );
    }

    #[test]
    fn a_brief_skips_markdown_labels() {
        assert_eq!(
            task_brief("# Target\nFile: a.txt and report it.\n# Acceptance"),
            "File: a.txt and report it."
        );
        assert_eq!(task_brief(""), "");
        assert_eq!(task_brief("```\ncode\n```"), "code");
    }

    #[tokio::test]
    async fn a_read_only_command_does_not_wait_for_a_click() {
        // Forty approvals for `git log` trains the tap-without-reading habit the gate exists to stop.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::default();
        let agent = build(&box_.dir, surface.clone(), Arc::new(client));
        let frame = json!({"method": "select", "title": "Allow tool: bash\nCommand: git log --oneline -3",
                           "options": ["Approve", "Deny"]});
        let answer = agent.on_dialog(frame).await;
        assert_eq!(answer, Some(json!({"value": "Approve"})));
        assert!(
            surface.permissions.lock().unwrap().is_empty(),
            "no button was posted"
        );
    }

    #[tokio::test]
    async fn a_command_split_over_lines_is_never_decided_by_the_classifier() {
        // The lexer cannot tell a newline from a space, so `ls` then `rm -rf` reads as one argument
        // list. The same text must reach a person in write mode and fail the read test in plan mode.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::default();
        let agent = build(&box_.dir, surface.clone(), Arc::new(client));
        let frame = json!({"method": "select",
                           "title": "Allow tool: bash\nCommand: ls\nrm -rf /tmp/x",
                           "options": ["Approve", "Deny"]});
        let answerer = tokio::spawn({
            let agent = agent.clone();
            let surface = surface.clone();
            async move {
                for _ in 0..400 {
                    if !surface.permissions.lock().unwrap().is_empty() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let token = surface.permissions.lock().unwrap()[0].0.clone();
                assert_eq!(
                    agent.answer_permission(&token, 1).await,
                    Some("⛔ Deny".to_string())
                );
            }
        });
        let answer = agent.on_dialog(frame.clone()).await;
        answerer.await.unwrap();
        assert_eq!(answer, Some(json!({"value": "Deny"})));
        assert_eq!(
            surface.permissions.lock().unwrap().len(),
            1,
            "a person was asked instead of the classifier deciding"
        );
        agent.set_options(json!({"mode": {"currentValue": "plan"}}));
        assert_eq!(agent.on_dialog(frame).await, Some(json!({"value": "Deny"})));
    }

    #[tokio::test]
    async fn the_strictest_of_policy_and_plan_mode_decides() {
        for (policy, expected) in [
            ("allow", ["Deny", "Approve", "Approve"]),
            ("deny", ["Deny", "Deny", "Deny"]),
        ] {
            let box_ = sandbox();
            let mut config = test_config(&box_.dir);
            config.set("approval", "policy", json!(policy));
            let agent =
                ChatAgent::new(config, format!("plan-{policy}"), FakeSurface::new()).unwrap();
            agent.set_options(json!({"mode": {"currentValue": "plan"}}));
            let write = json!({"method": "select", "title": "Allow tool: write\nPath: /tmp/x.txt",
                               "options": ["Approve", "Deny"]});
            let read = json!({"method": "select", "title": "Allow tool: read\nPath: /tmp/x.txt",
                              "options": ["Approve", "Deny"]});
            let mut answers = vec![
                agent.on_dialog(write.clone()).await,
                agent.on_dialog(read).await,
            ];
            agent.set_options(json!({"mode": {"currentValue": "default"}}));
            answers.push(agent.on_dialog(write).await);
            let values: Vec<String> = answers
                .into_iter()
                .map(|answer| {
                    answer
                        .and_then(|body| body.get("value").map(value_text))
                        .unwrap_or_default()
                })
                .collect();
            assert_eq!(values, expected, "policy {policy}");
        }
    }

    #[tokio::test]
    async fn text_is_cut_at_each_tool_call_into_separate_messages() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![
                message("aku cek dulu."),
                tool_call("t1", "ls", None, ""),
                tool_progress("t1", "", "completed"),
                message("ketemu, ini jawabannya."),
            ],
            false,
            true,
        )
        .await;
        let order: Vec<&str> = surface
            .posted
            .lock()
            .unwrap()
            .iter()
            .map(|(kind, body)| match kind {
                PostKind::Trace => "tool",
                PostKind::Text if body.contains("aku cek dulu") => "cek",
                PostKind::Text if body.contains("ketemu") => "answer",
                _ => "?",
            })
            .collect();
        assert_eq!(order, vec!["cek", "tool", "answer"], "{order:?}");
    }

    #[tokio::test]
    async fn each_tool_call_is_its_own_message_posted_once() {
        let surface = FakeSurface::new();
        let box_ = sandbox();
        let client = ScriptClient::scripted(vec![
            tool_call("t1", "first", None, ""),
            tool_progress("t1", "half", "in_progress"),
            tool_progress("t1", "", "completed"),
            tool_call("t2", "second", None, ""),
            tool_progress("t2", "", "failed"),
            message("selesai"),
        ]);
        // a live agent spaces its frames; the sender posts each trace before the next arrives
        *client.pause.lock().unwrap() = 0.05;
        let agent = build(&box_.dir, surface.clone(), client);
        agent.ask("halo", &[], 0, None).await.unwrap();
        flush(&agent).await;
        let traces = surface.traces.lock().unwrap().clone();
        assert_eq!(
            traces.len(),
            2,
            "one render per call, not one per progress update: {traces:?}"
        );
        assert_eq!(traces[0].title, "first");
        assert_eq!(traces[1].title, "second");
        assert_eq!(traces[1].status, "failed");
        let posted = surface.trace_bodies().join("\n");
        assert_eq!(posted.matches("trace other|first").count(), 1, "{posted}");
        assert_eq!(posted.matches("trace other|second").count(), 1, "{posted}");
    }

    #[tokio::test]
    async fn messages_are_paced_and_traces_that_pile_up_are_merged() {
        let box_ = sandbox();
        let mut config = test_config(&box_.dir);
        config.set("stream", "min_gap", json!(0.3));
        let surface = FakeSurface::new();
        let mut updates = vec![message("mulai.")];
        for index in 0..5 {
            updates.push(tool_call(
                &format!("t{index}"),
                &format!("grep {index}"),
                None,
                "",
            ));
            updates.push(tool_progress(&format!("t{index}"), "", "completed"));
        }
        updates.push(message("selesai."));
        let client = ScriptClient::scripted(updates);
        *client.pause.lock().unwrap() = 0.01;
        let agent = ChatAgent::new(config, "paced", surface.clone()).unwrap();
        client.attach(&agent);
        agent.set_client(Some(client));
        agent.set_session_id("s");
        agent.ask("halo", &[], 0, None).await.unwrap();
        flush(&agent).await;
        let stamps = surface.stamps.lock().unwrap().clone();
        let gaps: Vec<f64> = stamps.windows(2).map(|pair| pair[1] - pair[0]).collect();
        assert!(gaps.iter().all(|gap| *gap >= 0.25), "{gaps:?}");
        let traces = surface.trace_bodies();
        assert!(traces.len() < 5, "merged, not five messages: {traces:?}");
        assert_eq!(
            traces.join("\n").matches("trace ").count(),
            5,
            "and none lost"
        );
        let texts = surface.texts();
        assert_eq!(texts[0], "mulai.");
        assert!(texts.last().unwrap().contains("selesai"));
    }

    #[tokio::test]
    async fn a_trace_dropped_by_flood_control_is_named_in_the_chat() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        surface.flood_traces.store(true, Ordering::SeqCst);
        let client = ScriptClient::scripted(vec![
            tool_call("t1", "a", None, ""),
            tool_progress("t1", "", "completed"),
            message("jawaban"),
        ]);
        let agent = build(&box_.dir, surface.clone(), client);
        // the 30 s flood window, without waiting 30 s
        agent.set_sleep(Arc::new(|seconds| {
            Box::pin(async move {
                tokio::time::sleep(Duration::from_secs_f64(seconds.min(0.01))).await;
            })
        }));
        agent.ask("halo", &[], 0, None).await.unwrap();
        flush(&agent).await;
        assert!(surface.texts().iter().any(|body| body.contains("jawaban")));
        assert_eq!(*surface.dropped.lock().unwrap(), vec![1]);
        assert!(
            surface
                .bodies(PostKind::Notice)
                .iter()
                .any(|body| body.contains("1 tool call(s) not shown"))
        );
    }

    #[tokio::test]
    async fn a_tool_call_that_never_finishes_is_still_shown_at_the_end() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![tool_call("t1", "long job", None, ""), message("selesai")],
            false,
            true,
        )
        .await;
        assert!(
            surface
                .trace_bodies()
                .iter()
                .any(|body| body.contains("long job"))
        );
    }

    #[tokio::test]
    async fn a_flood_window_on_the_answer_is_waited_out() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        *surface.flood.lock().unwrap() = Some((PostKind::Text, 1.0));
        let client = ScriptClient::scripted(vec![message("jawaban lengkap")]);
        let agent = build(&box_.dir, surface.clone(), client);
        agent.set_sleep(Arc::new(|_seconds| Box::pin(async {})));
        agent.ask("halo", &[], 0, None).await.unwrap();
        flush(&agent).await;
        assert!(
            surface
                .texts()
                .iter()
                .any(|body| body.contains("jawaban lengkap"))
        );
    }

    #[tokio::test]
    async fn a_long_answer_is_split_into_messages_once() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![message(&"a".repeat(3700)), message(" ekor")],
            false,
            true,
        )
        .await;
        let answer: Vec<String> = surface
            .texts()
            .into_iter()
            .filter(|body| body.contains("aaaa") || body.contains("ekor"))
            .collect();
        assert_eq!(answer.len(), 2, "{answer:?}");
        assert_eq!(answer.concat().matches('a').count(), 3700);
    }

    #[tokio::test]
    async fn the_todo_list_is_posted_as_a_checklist_each_time_it_changes() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![
                kinded_call("t1", "think", "Planning", json!({"op": "init"}), ""),
                tool_progress("t1", "", "completed"),
                plan_frame(&[("tulis tes", "in_progress"), ("rilis", "pending")]),
                kinded_call(
                    "t2",
                    "think",
                    "Marking item 1 done",
                    json!({"op": "done"}),
                    "",
                ),
                tool_progress("t2", "", "completed"),
                plan_frame(&[("tulis tes", "completed"), ("rilis", "in_progress")]),
                plan_frame(&[("tulis tes", "completed"), ("rilis", "in_progress")]),
                plan_frame(&[]),
                message("selesai"),
            ],
            false,
            true,
        )
        .await;
        let plans = surface.plans.lock().unwrap().clone();
        assert_eq!(plans.len(), 2, "{plans:?}");
        assert_eq!(plans[0][1].content, "rilis");
        assert_eq!(plans[1][0].status, "completed");
        // the checklist replaces the todo call itself, which said only "Marking item 1 done"
        let tools: Vec<String> = surface
            .traces
            .lock()
            .unwrap()
            .iter()
            .map(|t| t.tool.clone())
            .collect();
        assert!(!tools.contains(&"todo".to_string()), "{tools:?}");
    }

    #[tokio::test]
    async fn a_todo_call_with_no_list_after_it_still_shows() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![
                kinded_call(
                    "t1",
                    "think",
                    "Marking item 1 done",
                    json!({"op": "done"}),
                    "",
                ),
                tool_progress("t1", "", "completed"),
                message("selesai"),
            ],
            false,
            true,
        )
        .await;
        let tools: Vec<String> = surface
            .traces
            .lock()
            .unwrap()
            .iter()
            .map(|t| t.tool.clone())
            .collect();
        assert_eq!(tools, vec!["todo".to_string()], "{tools:?}");
    }

    #[tokio::test]
    async fn a_tool_is_named_by_omp_not_by_its_kind() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![
                kinded_call("t1", "other", "Collecting suite result", json!({}), "wait"),
                tool_progress("t1", "3 passed", "completed"),
                kinded_call(
                    "t2",
                    "other",
                    "Reading the ticket",
                    json!({"id": "x"}),
                    "mcp__kaneo_get_task",
                ),
                tool_progress("t2", "", "completed"),
                kinded_call(
                    "t3",
                    "other",
                    "Listing devices",
                    json!({"path": "xd://github/pulls"}),
                    "read",
                ),
                tool_progress("t3", "", "completed"),
                message("selesai"),
            ],
            false,
            true,
        )
        .await;
        let tools: Vec<String> = surface
            .traces
            .lock()
            .unwrap()
            .iter()
            .map(|t| t.tool.clone())
            .collect();
        assert_eq!(
            tools,
            vec![
                "wait".to_string(),
                "mcp__kaneo_get_task".to_string(),
                "github".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn a_todo_call_that_changes_nothing_keeps_its_trace() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![
                plan_frame(&[("tulis tes", "in_progress")]),
                kinded_call("t1", "think", "Reading the list", json!({"op": "view"}), ""),
                tool_progress("t1", "", "completed"),
                plan_frame(&[("tulis tes", "in_progress")]),
                message("selesai"),
            ],
            false,
            true,
        )
        .await;
        assert_eq!(surface.plans.lock().unwrap().len(), 1);
        let tools: Vec<String> = surface
            .traces
            .lock()
            .unwrap()
            .iter()
            .map(|t| t.tool.clone())
            .collect();
        assert_eq!(tools, vec!["todo".to_string()], "{tools:?}");
    }

    #[tokio::test]
    async fn a_model_switch_mid_turn_lands_in_order_with_its_name() {
        // A notice sent straight to the platform jumped ahead of traces still waiting to go out.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(vec![
            kinded_call("t1", "execute", "ls", json!({"command": "ls"}), ""),
            tool_progress("t1", "", "completed"),
            Update {
                kind: "config_option_update".into(),
                session_id: "s".into(),
                raw: json!({"event": "model_changed", "model": {"provider": "a", "id": "two"}}),
            },
            message("selesai"),
        ]);
        let agent = build(&box_.dir, surface.clone(), client);
        agent.set_options(
            json!({"model": {"id": "model", "currentValue": "a/one", "options": [
            {"value": "a/one", "name": "Model One"}, {"value": "a/two", "name": "Model Two"}]}}),
        );
        agent.ask("halo", &[], 0, None).await.unwrap();
        flush(&agent).await;
        let posted = surface.posted.lock().unwrap().clone();
        let tool_at = posted
            .iter()
            .position(|(kind, _)| *kind == PostKind::Trace)
            .expect("a trace");
        let switch_at = posted
            .iter()
            .position(|(_, body)| body.contains("omp switched model"))
            .expect("the switch notice");
        assert!(tool_at < switch_at, "{posted:?}");
        assert!(posted[switch_at].1.contains("Model One"));
        assert!(posted[switch_at].1.contains("Model Two"));
    }

    #[tokio::test]
    async fn a_quiet_chat_gets_the_answer_and_nothing_else() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![
                thought("mari saya cek"),
                kinded_call("t1", "think", "Planning", json!({"op": "init"}), ""),
                tool_progress("t1", "", "completed"),
                plan_frame(&[("cek server", "in_progress")]),
                tool_call("c1", "Running ls", None, ""),
                tool_progress("c1", "ok", "completed"),
                message("server aman"),
            ],
            false,
            false,
        )
        .await;
        assert_eq!(surface.everything(), vec!["server aman".to_string()]);
    }

    // ------------------------------------------------------------ quiet notice

    fn quiet_config(dir: &Path, seconds: f64, timeout: f64) -> Config {
        let mut config = test_config(dir);
        config.set("stream", "quiet_minutes", json!(seconds));
        config.set("approval", "timeout", json!(timeout));
        config
    }

    #[tokio::test]
    async fn quiet_notice_fires_during_silence_with_last_action() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(vec![
            tool_call("c1", "running tests", None, "pytest -q && echo <done>"),
            message("done"),
        ]);
        *client.delays.lock().unwrap() = vec![0.3, 1.6];
        let agent = ChatAgent::new(
            quiet_config(&box_.dir, 0.01, 30.0),
            "quiet",
            surface.clone(),
        )
        .unwrap();
        client.attach(&agent);
        agent.set_client(Some(client));
        agent.set_session_id("s");
        agent.ask("halo", &[], 0, None).await.unwrap();
        let notices = surface.bodies(PostKind::Notice);
        assert!(!notices.is_empty(), "{notices:?}");
        assert!(
            notices[0].contains("pytest -q &amp;&amp; echo &lt;done&gt;"),
            "{}",
            notices[0]
        );
        assert!(
            !notices[0]
                .replace("&amp;", "")
                .replace("&lt;", "")
                .replace("&gt;", "")
                .contains('&')
        );
    }

    #[tokio::test]
    async fn quiet_notice_stays_silent_while_frames_flow() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(vec![
            tool_call("c1", "step", None, ""),
            tool_progress("c1", "step", "in_progress"),
            tool_progress("c1", "step", "in_progress"),
            message("done"),
        ]);
        *client.pause.lock().unwrap() = 0.05;
        let agent =
            ChatAgent::new(quiet_config(&box_.dir, 0.01, 30.0), "busy", surface.clone()).unwrap();
        client.attach(&agent);
        agent.set_client(Some(client));
        agent.set_session_id("s");
        agent.ask("halo", &[], 0, None).await.unwrap();
        let notices = surface.bodies(PostKind::Notice);
        assert!(notices.is_empty(), "{notices:?}");
    }

    #[tokio::test]
    async fn the_quiet_notice_is_a_heartbeat_that_keeps_reporting() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client =
            ScriptClient::scripted(vec![tool_call("c1", "waiting", None, ""), message("done")]);
        *client.delays.lock().unwrap() = vec![0.0, 2.4];
        let agent = ChatAgent::new(
            quiet_config(&box_.dir, 0.01, 30.0),
            "stretch",
            surface.clone(),
        )
        .unwrap();
        client.attach(&agent);
        agent.set_client(Some(client));
        agent.set_session_id("s");
        agent.ask("halo", &[], 0, None).await.unwrap();
        let notices = surface.bodies(PostKind::Notice);
        assert!(notices.len() >= 2, "{notices:?}");
        assert!(
            notices.iter().all(|notice| notice.contains("tool")),
            "{notices:?}"
        );
        assert_ne!(notices[0], *notices.last().unwrap());
    }

    type Tap =
        Box<dyn Fn(Arc<ChatAgent>) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

    fn tap_option(index: usize) -> Tap {
        Box::new(move |agent: Arc<ChatAgent>| {
            Box::pin(async move {
                agent.answer_ask(None, Some(index), false).await.unwrap();
            })
        })
    }

    fn tap_text(text: &'static str) -> Tap {
        Box::new(move |agent: Arc<ChatAgent>| {
            Box::pin(async move {
                agent.answer_ask(Some(text), None, false).await.unwrap();
            })
        })
    }

    fn tap_skip() -> Tap {
        Box::new(|agent: Arc<ChatAgent>| {
            Box::pin(async move {
                agent.answer_ask(None, None, true).await.unwrap();
            })
        })
    }

    fn default_questions() -> Value {
        json!([{"id": "q1", "question": "which one?",
                "options": [{"label": "alpha"}, {"label": "beta"}]}])
    }

    /// One turn whose ask is answered by `tap` once the card shows.
    async fn run_ask(
        dir: &Path,
        questions: Value,
        timeout: f64,
        tap: Tap,
    ) -> (Vec<Option<Value>>, Arc<FakeSurface>) {
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        *client.dialogs.lock().unwrap() = vec![json!({"method": "ask", "questions": questions})];
        let agent =
            ChatAgent::new(quiet_config(dir, 5.0, timeout), "test", surface.clone()).unwrap();
        client.attach(&agent);
        agent.set_client(Some(client.clone()));
        agent.set_session_id("s");
        let answerer = tokio::spawn({
            let agent = agent.clone();
            async move {
                for _ in 0..500 {
                    if agent.pending_ask().is_some() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                // the card is offered on the loop; let it land
                tokio::time::sleep(Duration::from_millis(20)).await;
                tap(agent).await;
            }
        });
        agent.ask("choose", &[], 0, None).await.unwrap();
        answerer.await.unwrap();
        flush(&agent).await;
        let bodies = client.bodies.lock().unwrap().clone();
        (bodies, surface)
    }

    #[tokio::test]
    async fn ask_answered_by_option_sends_selected_option() {
        let box_ = sandbox();
        let (bodies, surface) = run_ask(&box_.dir, default_questions(), 2.0, tap_option(1)).await;
        assert_eq!(
            bodies,
            vec![Some(
                json!({"answers": [{"id": "q1", "selectedOptions": ["beta"]}]})
            )]
        );
        let cards = surface.options.lock().unwrap().clone();
        assert_eq!(cards[0].0, vec!["alpha".to_string(), "beta".to_string()]);
        assert_eq!(cards[0].1, "which one?");
        assert!(
            !surface.retired.lock().unwrap().is_empty(),
            "the card must be retired"
        );
    }

    #[tokio::test]
    async fn ask_answered_by_free_text_sends_custom_input() {
        let box_ = sandbox();
        let (bodies, _surface) =
            run_ask(&box_.dir, default_questions(), 2.0, tap_text("lain saja")).await;
        assert_eq!(
            bodies,
            vec![Some(json!({"answers": [{"id": "q1", "selectedOptions": [],
                                           "customInput": "lain saja"}]}))]
        );
    }

    #[tokio::test]
    async fn ask_skipped_takes_the_recommended_option_and_keeps_the_turn() {
        // Measured on omp 18.12.6: a bare `cancelled` aborts the whole turn, while `cancelled` +
        // `timedOut` makes omp answer with the recommended option and carry on.
        let box_ = sandbox();
        let (bodies, _surface) = run_ask(&box_.dir, default_questions(), 2.0, tap_skip()).await;
        assert_eq!(
            bodies,
            vec![Some(json!({"cancelled": true, "timedOut": true}))]
        );
    }

    #[tokio::test]
    async fn ask_timed_out_reports_timedout() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        *client.dialogs.lock().unwrap() =
            vec![json!({"method": "ask", "questions": default_questions()})];
        let agent = AgentChatBuilder::new(&box_.dir, surface.clone(), client.clone())
            .timeout(0.4)
            .build();
        agent.ask("choose", &[], 0, None).await.unwrap();
        let bodies = client.bodies.lock().unwrap().clone();
        assert_eq!(
            bodies,
            vec![Some(json!({"cancelled": true, "timedOut": true}))]
        );
        assert!(!surface.retired.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn multi_question_ask_answers_each_in_order() {
        // Answer question one, then question two's card shows and is answered too.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        let questions = json!([
            {"id": "q1", "question": "first?", "options": [{"label": "alpha"}]},
            {"id": "q2", "question": "second?", "options": [{"label": "beta"}]},
        ]);
        *client.dialogs.lock().unwrap() = vec![json!({"method": "ask", "questions": questions})];
        let agent =
            ChatAgent::new(quiet_config(&box_.dir, 5.0, 2.0), "test", surface.clone()).unwrap();
        client.attach(&agent);
        agent.set_client(Some(client.clone()));
        agent.set_session_id("s");
        let answerer = tokio::spawn({
            let agent = agent.clone();
            async move {
                for _ in 0..500 {
                    if agent.pending_ask().is_some() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
                agent.answer_ask(None, Some(0), false).await.unwrap();
                for _ in 0..200 {
                    let pending = agent.pending_ask();
                    if pending.map(|ask| ask.index) == Some(1) {
                        agent
                            .answer_ask(Some("teks kedua"), None, false)
                            .await
                            .unwrap();
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        });
        agent.ask("choose", &[], 0, None).await.unwrap();
        answerer.await.unwrap();
        let bodies = client.bodies.lock().unwrap().clone();
        assert_eq!(
            bodies,
            vec![Some(json!({"answers": [
                {"id": "q1", "selectedOptions": ["alpha"]},
                {"id": "q2", "selectedOptions": [], "customInput": "teks kedua"},
            ]}))]
        );
    }

    // ----------------------------------------------------------- ask form fields

    const TARGET_OPTIONS: [&str; 3] = ["ompwire", "clone", "Other (type your own)"];

    fn target_field() -> Value {
        json!({"method": "select", "title": "Target", "options": TARGET_OPTIONS})
    }

    /// Answer each card with the next of `answers`: an int taps an option, a str is typed, None
    /// skips. Returns (bodies, surface).
    async fn run_fields(
        dir: &Path,
        frames: Vec<Value>,
        answers: Vec<Option<Value>>,
    ) -> (Vec<Option<Value>>, Arc<FakeSurface>) {
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        *client.dialogs.lock().unwrap() = frames;
        let agent = ChatAgent::new(quiet_config(dir, 5.0, 2.0), "test", surface.clone()).unwrap();
        client.attach(&agent);
        agent.set_client(Some(client.clone()));
        agent.set_session_id("s");
        let answerer = tokio::spawn({
            let agent = agent.clone();
            async move {
                for answer in answers {
                    // wait for a card nobody has answered yet
                    for _ in 0..500 {
                        if agent.pending_ask().is_some() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    match answer {
                        None => {
                            agent.answer_ask(None, None, true).await.unwrap();
                        }
                        Some(Value::Number(number)) => {
                            let index = number.as_u64().unwrap_or(0) as usize;
                            agent.answer_ask(None, Some(index), false).await.unwrap();
                        }
                        Some(Value::String(text)) => {
                            agent.answer_ask(Some(&text), None, false).await.unwrap();
                        }
                        _ => {}
                    }
                    // let the next field's card open
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        });
        agent.ask("choose", &[], 0, None).await.unwrap();
        answerer.await.unwrap();
        let bodies = client.bodies.lock().unwrap().clone();
        (bodies, surface)
    }

    #[tokio::test]
    async fn a_form_radio_group_reaches_the_chat_instead_of_failing_the_ask() {
        // omp 18.19 sends the ask tool's form as a plain `select` per field. It used to be cancelled
        // on sight, and omp then failed the ask as "cancelled by the user".
        let box_ = sandbox();
        let (bodies, surface) =
            run_fields(&box_.dir, vec![target_field()], vec![Some(json!(1))]).await;
        assert_eq!(bodies, vec![Some(json!({"value": "clone"}))]);
        let cards = surface.options.lock().unwrap().clone();
        assert_eq!(
            cards[0].0,
            vec!["ompwire".to_string(), "clone".to_string()],
            "omp's own Other option is the card's Other button, not a second one"
        );
        assert_eq!(cards[0].1, "Target");
    }

    #[tokio::test]
    async fn text_typed_on_a_form_group_answers_through_omps_other_option() {
        let box_ = sandbox();
        let (bodies, _surface) = run_fields(
            &box_.dir,
            vec![target_field()],
            vec![Some(json!("game anak"))],
        )
        .await;
        assert_eq!(
            bodies,
            vec![
                Some(json!({"value": "Other (type your own)"})),
                Some(json!({"value": "game anak"})),
            ]
        );
    }

    #[tokio::test]
    async fn text_that_names_an_option_picks_it() {
        let box_ = sandbox();
        let (bodies, _surface) =
            run_fields(&box_.dir, vec![target_field()], vec![Some(json!("Clone "))]).await;
        assert_eq!(bodies, vec![Some(json!({"value": "clone"}))]);
    }

    #[tokio::test]
    async fn skipping_a_form_field_keeps_the_turn() {
        let box_ = sandbox();
        let (bodies, _surface) = run_fields(&box_.dir, vec![target_field()], vec![None]).await;
        assert_eq!(
            bodies,
            vec![Some(json!({"cancelled": true, "timedOut": true}))]
        );
    }

    #[tokio::test]
    async fn form_text_fields_take_the_typed_answer() {
        let box_ = sandbox();
        let frames = vec![
            json!({"method": "input", "title": "Lifetime (days)"}),
            json!({"method": "editor", "title": "Notes", "prefill": "draft"}),
        ];
        let (bodies, surface) = run_fields(
            &box_.dir,
            frames,
            vec![Some(json!("30")), Some(json!("rewrite it"))],
        )
        .await;
        assert_eq!(
            bodies,
            vec![
                Some(json!({"value": "30"})),
                Some(json!({"value": "rewrite it"}))
            ]
        );
        let cards = surface.options.lock().unwrap().clone();
        assert!(cards[0].0.is_empty());
        assert_eq!(cards[0].1, "Lifetime (days)");
    }

    #[tokio::test]
    async fn skipping_a_form_editor_keeps_its_prefill() {
        // omp's editor dialog has no timeout path: any cancel would end the ask.
        let box_ = sandbox();
        let frames = vec![json!({"method": "editor", "title": "Notes", "prefill": "draft"})];
        let (bodies, _surface) = run_fields(&box_.dir, frames, vec![None]).await;
        assert_eq!(bodies, vec![Some(json!({"value": "draft"}))]);
    }

    #[tokio::test]
    async fn an_approval_select_still_goes_to_the_approval_path() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        let mut config = test_config(&box_.dir);
        config.set("approval", "timeout", json!(2.0));
        let agent = ChatAgent::new(config, "test", surface.clone()).unwrap();
        client.attach(&agent);
        agent.set_client(Some(client));
        agent.set_session_id("s");
        let answerer = tokio::spawn({
            let agent = agent.clone();
            let surface = surface.clone();
            async move {
                for _ in 0..400 {
                    if !surface.permissions.lock().unwrap().is_empty() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let token = surface.permissions.lock().unwrap()[0].0.clone();
                let label = agent.answer_permission(&token, 1).await;
                assert_eq!(label, Some("⛔ Deny".to_string()));
            }
        });
        let frame = json!({"method": "select", "title": "Allow tool: bash",
                           "options": ["Approve", "Deny"]});
        let answer = agent.on_dialog(frame).await;
        answerer.await.unwrap();
        assert_eq!(answer, Some(json!({"value": "Deny"})));
        assert!(
            surface.options.lock().unwrap().is_empty(),
            "the ask card path was not taken"
        );
    }

    #[tokio::test]
    async fn follow_up_when_idle_reports_prompt_required() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::default();
        let agent = build(&box_.dir, surface, Arc::new(client));
        assert_eq!(
            agent.follow_up("nanti", &[]).await,
            ("promptRequired".to_string(), String::new())
        );
    }

    #[tokio::test]
    async fn a_retry_event_shows_in_a_verbose_chat_in_order() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![message("sebentar"), retry_event(), message("selesai")],
            false,
            true,
        )
        .await;
        let notices: Vec<String> = surface
            .everything()
            .into_iter()
            .filter(|body| body.contains("🔁 retry 2/3 in 5s · boom"))
            .collect();
        assert_eq!(notices.len(), 1, "{notices:?}");
        let posted = surface.posted.lock().unwrap().clone();
        let notice_at = posted
            .iter()
            .position(|(_, body)| body.contains("retry 2/3"))
            .expect("the retry notice");
        assert!(notice_at > 0, "the notice lands after the text before it");
    }

    #[tokio::test]
    async fn a_retry_event_is_silent_in_a_quiet_chat() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![message("sebentar"), retry_event(), message("selesai")],
            false,
            false,
        )
        .await;
        assert!(
            !surface
                .everything()
                .iter()
                .any(|body| body.contains("retry"))
        );
    }

    #[tokio::test]
    async fn an_advisor_note_shows_in_order_between_the_text_around_it() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![
                message("sebentar"),
                advice("concern", "the 400 is from your own <probe>"),
                message("selesai"),
            ],
            false,
            true,
        )
        .await;
        let posted = surface.posted.lock().unwrap().clone();
        let card = posted
            .iter()
            .position(|(kind, _)| *kind == PostKind::Advisor)
            .expect("an advisor card");
        assert!(card > 0 && card < posted.len() - 1, "{posted:?}");
        let notes = surface.advisors.lock().unwrap().clone();
        assert_eq!(notes[0][0].severity, "concern");
        assert_eq!(notes[0][0].note, "the 400 is from your own <probe>");
    }

    #[tokio::test]
    async fn advisor_off_hides_the_notes() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(vec![message("ok"), advice("nit", "x")]);
        let agent = build(&box_.dir, surface.clone(), client);
        agent.set_display(Display::Verbose, true);
        agent.set_display(Display::Advisor, false);
        agent.ask("halo", &[], 0, None).await.unwrap();
        flush(&agent).await;
        assert!(surface.advisors.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_skill_change_names_the_action_and_the_skill() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![
                Update {
                    kind: "tool_call".into(),
                    session_id: "s".into(),
                    raw: json!({"toolCallId": "t1", "toolName": "manage_skill", "kind": "manage_skill",
                                "title": "Recording the deploy findings",
                                "rawInput": {"action": "update", "name": "superset-embed", "body": "..."},
                                "status": "in_progress"}),
                },
                Update {
                    kind: "tool_call_update".into(),
                    session_id: "s".into(),
                    raw: json!({"toolCallId": "t1", "toolName": "manage_skill", "status": "completed",
                                "rawOutput": {"content": [{"type": "text", "text": "Updated managed skill"}]}}),
                },
                message("done"),
            ],
            false,
            true,
        )
        .await;
        let traces = surface.traces.lock().unwrap().clone();
        let skill = traces
            .iter()
            .find(|trace| trace.tool == "manage_skill")
            .expect("a skill trace");
        assert_eq!(skill.command, "update superset-embed");
    }

    #[tokio::test]
    async fn btw_updates_never_reach_the_turn_renderer() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![
                message("jawaban"),
                Update {
                    kind: "btw".into(),
                    session_id: "s".into(),
                    raw: json!({"type": "btw_record",
                                "record": {"id": "r1", "status": "complete", "answer": "side answer"}}),
                },
            ],
            false,
            true,
        )
        .await;
        assert!(
            !surface
                .everything()
                .iter()
                .any(|body| body.contains("side answer"))
        );
    }

    #[tokio::test]
    async fn btw_waits_for_the_final_record_not_the_running_one() {
        // omp sends btw_record twice: `running` with an empty answer, then `complete`.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        let agent = build(&box_.dir, surface, client.clone());
        let emitter = {
            let client = client.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                client
                    .emit(Update {
                        kind: "btw".into(),
                        session_id: "s".into(),
                        raw: json!({"type": "btw_record",
                                    "record": {"id": "r1", "status": "complete", "answer": "Four"}}),
                    })
                    .await;
            }
        };
        client
            .emit(Update {
                kind: "btw".into(),
                session_id: "s".into(),
                raw: json!({"type": "btw_record",
                            "record": {"id": "r1", "status": "running", "answer": ""}}),
            })
            .await;
        let (answer, ()) = tokio::join!(agent.btw("2+2?"), emitter);
        assert_eq!(answer.unwrap(), "Four");
    }

    /// Builds a chat whose client, timeout and display are set the way a test needs.
    struct AgentChatBuilder {
        config: Config,
        surface: Arc<FakeSurface>,
        client: Arc<ScriptClient>,
        verbose: bool,
    }

    impl AgentChatBuilder {
        fn new(
            dir: &Path,
            surface: Arc<FakeSurface>,
            client: Arc<ScriptClient>,
        ) -> AgentChatBuilder {
            AgentChatBuilder {
                config: test_config(dir),
                surface,
                client,
                verbose: true,
            }
        }

        fn timeout(mut self, seconds: f64) -> AgentChatBuilder {
            self.config.set("approval", "timeout", json!(seconds));
            self
        }

        fn build(self) -> Arc<ChatAgent> {
            let agent = ChatAgent::new(self.config, "test", self.surface).unwrap();
            self.client.attach(&agent);
            agent.set_client(Some(self.client));
            agent.set_session_id("s");
            agent.set_display(Display::Verbose, self.verbose);
            agent
        }
    }

    // -------------------------------------------------------- runs between turns

    fn tool_progress_frame(call_id: &str, text: &str) -> Update {
        // a background job's progress with no run going: the shape rpc forwards for
        // `tool_execution_update` without async details
        Update {
            kind: "tool_call_update".into(),
            session_id: "s".into(),
            raw: json!({"toolCallId": call_id, "toolName": "bash",
                        "partialResult": {"content": [{"type": "text", "text": text}]}}),
        }
    }

    type ProgressFrame = Box<dyn Fn(&str, &str, i64) -> Update>;

    fn background_frames(command: &str) -> (Vec<Update>, ProgressFrame) {
        let call = "call_1|fc_call_1";
        let command = command.to_string();
        let start = vec![
            Update {
                kind: "tool_call".into(),
                session_id: "s".into(),
                raw: json!({"toolCallId": call, "toolName": "bash", "kind": "bash",
                            "title": "bash", "status": "in_progress",
                            "rawInput": {"async": true, "command": command}}),
            },
            Update {
                kind: "tool_call_update".into(),
                session_id: "s".into(),
                raw: json!({"toolCallId": call, "toolName": "bash", "status": "completed",
                            "rawOutput": {"content": [{"type": "text", "text": "Backgrounded as job bg_1"}]},
                            "asyncJob": {"state": "running", "id": "bg_1", "command": command}}),
            },
        ];
        let progress = Box::new(move |text: &str, state: &str, wall_ms: i64| Update {
            kind: "tool_call_update".into(),
            session_id: "s".into(),
            raw: json!({"toolCallId": call, "toolName": "bash", "status": "in_progress",
                        "rawOutput": {"content": [{"type": "text", "text": text}]},
                        "asyncJob": {"state": state, "id": "bg_1", "command": command,
                                     "wallMs": wall_ms}}),
        });
        (start, progress)
    }

    async fn flush(agent: &Arc<ChatAgent>) {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        let _ = agent;
    }

    #[tokio::test]
    async fn a_run_the_agent_starts_on_its_own_posts_while_it_runs() {
        // A background job's result woke the agent between turns. Its messages waited, first for
        // the person's next message (a burst of old tool cards), then for the run to end.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(vec![message("jawaban baru")]);
        let agent = build(&box_.dir, surface.clone(), client.clone());
        agent.on_update(agent_start()).await;
        agent.on_update(message("hasil job")).await;
        agent
            .on_update(tool_call(
                "bg1",
                "echo from-the-job",
                None,
                "echo from-the-job",
            ))
            .await;
        agent.on_update(tool_progress("bg1", "", "completed")).await;
        flush(&agent).await;
        let while_running = surface.everything();
        assert!(
            while_running.iter().any(|body| body.contains("hasil job")),
            "text posted before the run ended: {while_running:?}"
        );
        assert!(
            while_running
                .iter()
                .any(|body| body.contains("from-the-job")),
            "tool card posted before it ended: {while_running:?}"
        );
        assert!(
            surface.typing.load(Ordering::SeqCst) > 0,
            "the chat shows the agent working"
        );
        agent.on_update(agent_end()).await;
        flush(&agent).await;
        agent.ask("pesan berikutnya", &[], 0, None).await.unwrap();
        assert_eq!(surface.texts().last().unwrap(), "jawaban baru");
        assert_eq!(
            surface
                .texts()
                .iter()
                .filter(|body| body.contains("jawaban baru"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn a_background_jobs_progress_posts_nothing_and_the_run_it_wakes_shows_typing() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(Vec::new());
        let agent = build(&box_.dir, surface.clone(), client);
        let opened = Arc::new(AtomicUsize::new(0));
        for _ in 0..3 {
            agent
                .on_update(tool_progress_frame("job", "probe-done"))
                .await;
        }
        flush(&agent).await;
        assert!(
            surface.everything().is_empty(),
            "progress of a job nobody is running a turn for posts nothing"
        );
        assert!(!agent.working(), "no run was opened");
        let _ = &opened;
        agent.on_update(agent_start()).await;
        agent
            .on_update(tool_progress_frame("job", "probe-done"))
            .await;
        agent.on_update(message("mengecek")).await;
        flush(&agent).await;
        assert!(agent.working(), "the run it woke keeps the chat working");
        assert!(surface.typing.load(Ordering::SeqCst) > 0);
        agent.on_update(agent_end()).await;
        flush(&agent).await;
        assert_eq!(surface.texts(), vec!["mengecek".to_string()]);
        assert!(!agent.working());
    }

    #[tokio::test]
    async fn work_left_running_keeps_the_chat_typing_until_it_reports_back() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(vec![message("mulai")]);
        *client.state.lock().unwrap() = json!({"hasPendingAsyncWork": true});
        let agent = build(&box_.dir, surface.clone(), client);
        agent.set_sleep(Arc::new(|_seconds| {
            Box::pin(async { tokio::task::yield_now().await })
        }));
        agent
            .ask("jalankan di background", &[], 0, None)
            .await
            .unwrap();
        flush(&agent).await;
        assert!(
            agent.working(),
            "typing holds after the turn while the job runs"
        );
        assert!(surface.typing.load(Ordering::SeqCst) > 0);
        agent.on_update(agent_start()).await;
        agent.on_update(message("sls")).await;
        agent.on_update(agent_end()).await;
        flush(&agent).await;
        assert_eq!(
            surface.texts(),
            vec!["mulai".to_string(), "sls".to_string()]
        );
    }

    #[tokio::test]
    async fn a_turn_that_leaves_nothing_running_does_not_hold_typing() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(vec![message("ok")]);
        *client.state.lock().unwrap() = json!({"hasPendingAsyncWork": false});
        let agent = build(&box_.dir, surface, client);
        agent.ask("halo", &[], 0, None).await.unwrap();
        assert!(!agent.working());
    }

    #[tokio::test]
    async fn a_background_job_has_one_card_that_moves_while_it_runs_and_closes_when_it_ends() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(Vec::new());
        let agent = build(&box_.dir, surface.clone(), client);
        let now = Arc::new(Mutex::new(0.0_f64));
        agent.set_clock({
            let now = now.clone();
            Arc::new(move || *now.lock().unwrap())
        });
        // the ticker parks here: nothing in this test advances it
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        agent.set_sleep({
            let gate = gate.clone();
            Arc::new(move |_seconds| {
                let gate = gate.clone();
                Box::pin(async move {
                    if let Ok(permit) = gate.acquire().await {
                        permit.forget();
                    }
                })
            })
        });
        let (start, progress) = background_frames("./build.sh");
        agent.set_busy(true);
        for frame in &start {
            agent.on_update(frame.clone()).await;
        }
        flush(&agent).await;
        agent.set_busy(false);
        let opened: Vec<String> = surface
            .cards
            .lock()
            .unwrap()
            .iter()
            .map(|(_, body)| body.clone())
            .collect();
        assert_eq!(opened.len(), 1, "{opened:?}");
        assert!(opened[0].contains("bg_1 · running · 0s"), "{}", opened[0]);
        *now.lock().unwrap() = 30.0;
        agent
            .on_update(progress("compiling 3/10", "running", 0))
            .await;
        flush(&agent).await;
        let within_a_minute: Vec<String> = surface
            .cards
            .lock()
            .unwrap()
            .iter()
            .map(|(_, body)| body.clone())
            .collect();
        assert_eq!(
            within_a_minute, opened,
            "a running card moves at most once a minute"
        );
        *now.lock().unwrap() = 65.0;
        agent
            .on_update(progress("compiling 9/10", "running", 0))
            .await;
        flush(&agent).await;
        let after: Vec<String> = surface
            .cards
            .lock()
            .unwrap()
            .iter()
            .map(|(_, body)| body.clone())
            .collect();
        assert!(
            after.last().unwrap().contains("compiling 9/10"),
            "{after:?}"
        );
        assert!(
            after.last().unwrap().contains("running · 1m05s"),
            "{after:?}"
        );
        *now.lock().unwrap() = 95.0;
        agent
            .on_update(progress(
                "compiling 10/10\nok\n\n\nWall time: 95.00 seconds",
                "completed",
                95_000,
            ))
            .await;
        flush(&agent).await;
        let cards: Vec<String> = surface
            .cards
            .lock()
            .unwrap()
            .iter()
            .map(|(_, body)| body.clone())
            .collect();
        let last = cards.last().unwrap();
        assert!(last.contains("bg_1 · done · 1m35s"), "{last}");
        assert!(last.contains("ok"), "{last}");
        assert!(
            !last.contains("Wall time"),
            "the status line already says how long it ran"
        );
        assert_eq!(cards.len(), 3, "{cards:?}");
        assert!(agent.state().background.is_empty());
        assert!(!agent.working(), "job frames never open a run of their own");
    }

    #[tokio::test]
    async fn a_background_job_shows_no_card_in_a_quiet_chat() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(Vec::new());
        let agent = build(&box_.dir, surface.clone(), client);
        agent.set_display(Display::Verbose, false);
        let (start, progress) = background_frames("sleep 5");
        for frame in start
            .into_iter()
            .chain(std::iter::once(progress("x", "completed", 5_000)))
        {
            agent.on_update(frame).await;
        }
        flush(&agent).await;
        assert!(
            !surface
                .cards
                .lock()
                .unwrap()
                .iter()
                .any(|(_, body)| body.contains("sleep 5"))
        );
        assert!(agent.state().background.is_empty());
    }

    fn jobs_client(pending: bool) -> Arc<ScriptClient> {
        let client = Arc::new(ScriptClient::default());
        *client.state.lock().unwrap() = json!({"hasPendingAsyncWork": pending});
        *client.script.lock().unwrap() = vec![message("mulai kerja")];
        client
    }

    #[tokio::test]
    async fn stop_between_turns_stops_the_background_jobs_and_subagents() {
        // omp's abort ends a turn only; a job the agent left running kept going, kept the chat
        // typing and woke the agent again after /stop.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = jobs_client(true);
        let agent = build(&box_.dir, surface.clone(), client.clone());
        agent.set_sleep(Arc::new(|_seconds| {
            Box::pin(async { tokio::task::yield_now().await })
        }));
        agent.wait_on_pending_work().await;
        flush(&agent).await;
        assert!(agent.working(), "typing holds for the jobs");
        let stopped = agent.cancel().await.unwrap();
        flush(&agent).await;
        assert!(stopped);
        assert_eq!(
            client.calls.lock().unwrap().clone(),
            vec!["/jobs kill all".to_string()]
        );
        assert!(
            !agent.working(),
            "the typing held for the jobs stops with them"
        );
        assert!(
            !surface
                .texts()
                .iter()
                .any(|body| body.contains("Cancelled"))
        );
    }

    #[tokio::test]
    async fn stop_mid_turn_kills_the_jobs_only_after_the_turn_has_ended() {
        // Sent while the turn still runs, the command queues behind it and comes back as a prompt;
        // it has to wait for the turn to be gone.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = jobs_client(true);
        *client.script.lock().unwrap() = vec![message("kerja")];
        let agent = build(&box_.dir, surface, client.clone());
        let weak = Arc::downgrade(&agent);
        *client.hook.lock().unwrap() = Some(Arc::new(move || {
            let weak = weak.clone();
            Box::pin(async move {
                if let Some(agent) = weak.upgrade() {
                    let _ = agent.cancel().await;
                }
            })
        }));
        agent.set_sleep(Arc::new(|_seconds| {
            Box::pin(async { tokio::task::yield_now().await })
        }));
        agent.ask("mulai kerja", &[], 0, None).await.unwrap();
        flush(&agent).await;
        assert_eq!(
            client.calls.lock().unwrap().clone(),
            vec![
                "mulai kerja".to_string(),
                "abort".to_string(),
                "/jobs kill all".to_string()
            ]
        );
        assert!(!agent.state().kill_jobs_after_turn);
        assert!(!agent.working(), "nothing is left to show typing for");
    }

    #[tokio::test]
    async fn stop_with_nothing_running_reports_nothing() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = jobs_client(false);
        let agent = build(&box_.dir, surface, client.clone());
        let stopped = agent.cancel().await.unwrap();
        assert!(!stopped);
        assert!(client.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_non_terminal_end_closes_the_run_and_the_next_wake_opens_another() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(Vec::new());
        let agent = build(&box_.dir, surface.clone(), client);
        agent.on_update(agent_start()).await;
        agent.on_update(message("run satu")).await;
        agent
            .on_update(Update {
                kind: "agent_end".into(),
                session_id: "s".into(),
                raw: json!({"isTerminal": false, "yielded": true}),
            })
            .await;
        flush(&agent).await;
        assert_eq!(surface.everything(), vec!["run satu".to_string()]);
        agent.on_update(agent_start()).await;
        agent.on_update(message("run dua")).await;
        agent.on_update(agent_end()).await;
        flush(&agent).await;
        assert_eq!(
            surface.everything(),
            vec!["run satu".to_string(), "run dua".to_string()]
        );
        assert!(!agent.working());
    }

    // ------------------------------------------------------------- subagent cards

    const PARENT: &str = "toolu_parent";
    const MODEL: &str = "omniroute/coding-worker:xhigh";

    fn lifecycle(name: &str, status: &str, parent: &str) -> Update {
        Update {
            kind: "subagent".into(),
            session_id: "s".into(),
            raw: json!({"type": "subagent_lifecycle",
                        "payload": {"id": name, "agent": "task", "agentSource": "bundled",
                                    "status": status, "parentToolCallId": parent, "detached": true,
                                    "sessionFile": "/tmp/omp/session.jsonl", "index": 0}}),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn progress(
        name: &str,
        parent: &str,
        status: &str,
        intent: &str,
        tool: &str,
        args: &str,
        tools: i64,
        ms: i64,
    ) -> Update {
        Update {
            kind: "subagent".into(),
            session_id: "s".into(),
            raw: json!({"type": "subagent_progress",
                        "payload": {"index": 0, "agent": "task", "task": "count the python files",
                                    "assignment": "count", "parentToolCallId": parent,
                                    "progress": {"id": name, "agent": "task", "status": status,
                                                 "lastIntent": intent,
                                                 "recentTools": [{"tool": tool, "args": args,
                                                                  "intent": intent, "isError": false,
                                                                  "endMs": 1}],
                                                 "recentOutput": ["6"], "toolCount": tools,
                                                 "requests": 2, "tokens": 7274, "cost": 0,
                                                 "durationMs": ms, "resolvedModel": MODEL,
                                                 "resolvedModelIdentity": "omniroute/coding-worker",
                                                 "resolvedThinkingLevel": "xhigh",
                                                 "modelRole": "task"}}}),
        }
    }

    struct JobChat {
        agent: Arc<ChatAgent>,
        surface: Arc<FakeSurface>,
        now: Arc<Mutex<f64>>,
        _sandbox: crate::paths::Sandbox,
    }

    impl JobChat {
        async fn feed(&self, frames: &[Update]) {
            for frame in frames {
                self.agent.on_update(frame.clone()).await;
            }
            flush(&self.agent).await;
        }

        fn tick(&self, seconds: f64) {
            *self.now.lock().unwrap() += seconds;
        }

        fn cards(&self, key: &str) -> Vec<String> {
            self.surface
                .cards
                .lock()
                .unwrap()
                .iter()
                .filter(|(card_key, _)| card_key == key)
                .map(|(_, body)| body.clone())
                .collect()
        }

        fn keys(&self) -> Vec<String> {
            self.surface
                .cards
                .lock()
                .unwrap()
                .iter()
                .map(|(key, _)| key.clone())
                .collect()
        }
    }

    fn job_chat(verbose: bool) -> JobChat {
        let holder = crate::paths::Sandbox::new();
        let dir = holder
            .path()
            .join(format!("jobs-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).expect("case dir");
        let surface = FakeSurface::new();
        let agent = ChatAgent::new(test_config(&dir), "test", surface.clone()).unwrap();
        agent.set_display(Display::Verbose, verbose);
        let now = Arc::new(Mutex::new(1000.0_f64));
        agent.set_clock({
            let now = now.clone();
            Arc::new(move || *now.lock().unwrap())
        });
        agent.set_job_open_delay(0.0);
        JobChat {
            agent,
            surface,
            now,
            _sandbox: holder,
        }
    }

    #[tokio::test]
    async fn two_subagents_get_one_summary_and_a_card_each() {
        let chat = job_chat(true);
        chat.feed(&[lifecycle("CountPy", "started", PARENT)]).await;
        assert_eq!(
            chat.cards(&format!("group:{PARENT}")),
            vec!["spawned 1: CountPy · task · running".to_string()]
        );
        assert_eq!(
            chat.keys(),
            vec![format!("group:{PARENT}")],
            "a start frame opens the summary, not a card with nothing on it yet"
        );
        chat.feed(&[lifecycle("DateNow", "started", PARENT)]).await;
        assert_eq!(
            chat.cards(&format!("group:{PARENT}")).last().unwrap(),
            "spawned 2: CountPy · task · running, DateNow · task · running"
        );
        chat.tick(61.0);
        chat.feed(&[
            progress(
                "CountPy",
                PARENT,
                "running",
                "Counting py files",
                "bash",
                "find . -name '*.py'",
                1,
                6562,
            ),
            progress(
                "DateNow",
                PARENT,
                "running",
                "Reading the date",
                "bash",
                "date -u",
                1,
                6562,
            ),
        ])
        .await;
        let keys = chat.keys();
        assert_eq!(
            keys[0],
            format!("group:{PARENT}"),
            "the summary has to open the group"
        );
        let card = chat.cards(&format!("job:{PARENT}:CountPy"));
        let last = card.last().unwrap();
        assert!(last.starts_with("job CountPy|"), "{last}");
        assert!(last.contains("running · 1m01s · 1 tool"), "{last}");
        assert!(
            last.contains("Counting py files · bash: find . -name '*.py'"),
            "{last}"
        );
        assert!(
            chat.cards(&format!("job:{PARENT}:DateNow"))
                .last()
                .unwrap()
                .contains("Reading the date · bash: date -u")
        );
    }

    #[tokio::test]
    async fn the_summary_waits_for_the_call_and_goes_out_before_its_cards() {
        let chat = job_chat(true);
        chat.agent.set_job_open_delay(0.05);
        chat.feed(&[
            lifecycle("CountPy", "started", PARENT),
            progress(
                "CountPy",
                PARENT,
                "running",
                "Counting py files",
                "bash",
                "find .",
                1,
                6000,
            ),
            lifecycle("DateNow", "started", PARENT),
            progress(
                "DateNow",
                PARENT,
                "running",
                "Reading the date",
                "bash",
                "date -u",
                1,
                6000,
            ),
        ])
        .await;
        assert!(
            chat.keys().is_empty(),
            "nothing goes out while the summary waits"
        );
        tokio::time::sleep(Duration::from_millis(120)).await;
        flush(&chat.agent).await;
        let keys = chat.keys();
        assert_eq!(
            keys,
            vec![
                format!("group:{PARENT}"),
                format!("job:{PARENT}:CountPy"),
                format!("job:{PARENT}:DateNow")
            ]
        );
        let summary = chat.cards(&format!("group:{PARENT}"));
        assert_eq!(summary.len(), 1);
        assert!(
            summary[0].starts_with("spawned 2: CountPy"),
            "{}",
            summary[0]
        );
        assert!(
            summary[0].contains("DateNow · task · running"),
            "{}",
            summary[0]
        );
    }

    #[tokio::test]
    async fn a_running_card_is_rewritten_at_most_once_a_minute() {
        let chat = job_chat(true);
        let key = format!("job:{PARENT}:CountPy");
        chat.feed(&[progress(
            "CountPy",
            PARENT,
            "running",
            "Counting py files",
            "bash",
            "find .",
            1,
            6000,
        )])
        .await;
        assert_eq!(chat.cards(&key).len(), 1);
        chat.tick(30.0);
        chat.feed(&[progress(
            "CountPy",
            PARENT,
            "running",
            "Still counting",
            "bash",
            "find .",
            3,
            36000,
        )])
        .await;
        assert_eq!(
            chat.cards(&key).len(),
            1,
            "a card was rewritten inside the minute"
        );
        chat.tick(31.0);
        chat.feed(&[progress(
            "CountPy",
            PARENT,
            "running",
            "Almost done",
            "bash",
            "find .",
            4,
            67000,
        )])
        .await;
        let bodies = chat.cards(&key);
        assert_eq!(bodies.len(), 2, "{bodies:?}");
        assert!(
            bodies[1].contains("running · 1m07s · 4 tools"),
            "{}",
            bodies[1]
        );
        assert!(bodies[1].contains("Almost done"), "{}", bodies[1]);
    }

    #[tokio::test]
    async fn a_card_that_says_nothing_new_is_not_sent_again() {
        let chat = job_chat(true);
        chat.feed(&[progress(
            "CountPy",
            PARENT,
            "running",
            "Counting py files",
            "bash",
            "find .",
            1,
            6000,
        )])
        .await;
        chat.feed(&[progress(
            "CountPy",
            PARENT,
            "running",
            "Counting py files",
            "bash",
            "find .",
            1,
            6000,
        )])
        .await;
        assert_eq!(chat.cards(&format!("job:{PARENT}:CountPy")).len(), 1);
        assert_eq!(chat.cards(&format!("group:{PARENT}")).len(), 1);
    }

    #[tokio::test]
    async fn a_card_keeps_counting_while_omp_is_quiet() {
        // omp's durationMs stands still while a job sits on one long call; the card's age must not.
        let chat = job_chat(true);
        chat.feed(&[progress(
            "CountPy",
            PARENT,
            "running",
            "Counting py files",
            "bash",
            "find .",
            1,
            5_000,
        )])
        .await;
        chat.tick(120.0);
        chat.feed(&[progress(
            "CountPy",
            PARENT,
            "running",
            "Counting py files",
            "bash",
            "find .",
            1,
            5_000,
        )])
        .await;
        let bodies = chat.cards(&format!("job:{PARENT}:CountPy"));
        assert!(bodies[0].contains("running · 5s"), "{}", bodies[0]);
        assert!(
            bodies.last().unwrap().contains("running · 2m05s"),
            "{:?}",
            bodies
        );
    }

    #[tokio::test]
    async fn the_end_of_a_job_is_shown_at_once() {
        let chat = job_chat(true);
        let key = format!("job:{PARENT}:CountPy");
        chat.feed(&[progress(
            "CountPy",
            PARENT,
            "running",
            "Counting py files",
            "bash",
            "find .",
            1,
            6000,
        )])
        .await;
        assert_eq!(chat.cards(&key).len(), 1);
        chat.tick(5.0); // well inside the minute: the end still goes out
        chat.feed(&[lifecycle("CountPy", "completed", PARENT)])
            .await;
        let bodies = chat.cards(&key);
        assert_eq!(bodies.len(), 2, "{bodies:?}");
        assert!(bodies[1].contains("✅ done"), "{}", bodies[1]);
        assert!(
            chat.cards(&format!("group:{PARENT}"))
                .last()
                .unwrap()
                .contains("CountPy · task · ✅ done")
        );
    }

    #[tokio::test]
    async fn a_failed_job_says_so() {
        let chat = job_chat(true);
        chat.feed(&[
            lifecycle("CountPy", "started", PARENT),
            lifecycle("CountPy", "failed", PARENT),
        ])
        .await;
        assert!(
            chat.cards(&format!("job:{PARENT}:CountPy"))
                .last()
                .unwrap()
                .contains("⛔ failed")
        );
    }

    #[tokio::test]
    async fn a_failed_job_says_why_from_its_transcript() {
        // Seen live: two cards said only "⛔ failed"; the job's transcript held a 429 limit.
        let holder = crate::paths::Sandbox::new();
        let dir = holder
            .path()
            .join(format!("job-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let transcript = dir.join("CountPy.jsonl");
        std::fs::write(
            &transcript,
            "{\"type\": \"session_init\"}\n{\"type\": \"message\", \"message\": {\"role\": \"assistant\", \"stopReason\": \"error\", \"errorMessage\": \"429 [zai/glm-5.3-flash] [429]: Usage limit reached for 5 hour.\"}}\n",
        )
        .unwrap();
        let surface = FakeSurface::new();
        let agent = ChatAgent::new(test_config(&dir), "test", surface.clone()).unwrap();
        agent.set_display(Display::Verbose, true);
        agent.set_job_open_delay(0.0);
        let mut started = lifecycle("CountPy", "started", PARENT);
        started.raw["payload"]["sessionFile"] = json!(transcript.to_string_lossy());
        let mut failed = lifecycle("CountPy", "failed", PARENT);
        failed.raw["payload"]["sessionFile"] = json!(transcript.to_string_lossy());
        for frame in [started, failed] {
            agent.on_update(frame).await;
        }
        flush(&agent).await;
        let card = surface
            .cards
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, _)| key == &format!("job:{PARENT}:CountPy"))
            .map(|(_, body)| body.clone())
            .next_back()
            .unwrap();
        assert!(
            card.contains(
                "⛔ failed · 429 [zai/glm-5.3-flash] [429]: Usage limit reached for 5 hour."
            ),
            "{card}"
        );
    }

    #[tokio::test]
    async fn a_quiet_chat_shows_no_job_cards() {
        let chat = job_chat(false);
        chat.feed(&[
            lifecycle("CountPy", "started", PARENT),
            progress(
                "CountPy",
                PARENT,
                "running",
                "Counting py files",
                "bash",
                "find .",
                1,
                6000,
            ),
            lifecycle("CountPy", "completed", PARENT),
        ])
        .await;
        assert!(chat.keys().is_empty());
        assert!(chat.surface.everything().is_empty());
    }

    #[tokio::test]
    async fn a_group_is_opened_once_and_named_with_its_call() {
        // Two `task` calls spawn separate groups: each gets its own summary.
        let chat = job_chat(true);
        chat.feed(&[
            lifecycle("CountPy", "started", "toolu_a"),
            lifecycle("Other", "started", "toolu_b"),
        ])
        .await;
        assert_eq!(
            chat.cards("group:toolu_a"),
            vec!["spawned 1: CountPy · task · running".to_string()]
        );
        assert_eq!(
            chat.cards("group:toolu_b"),
            vec!["spawned 1: Other · task · running".to_string()]
        );
    }

    #[tokio::test]
    async fn the_summary_counts_what_the_task_call_asked_for() {
        // omp's parentToolCallId is "<call id>|fc_<call id>"; the task call's own id is the first part.
        let chat = job_chat(true);
        {
            let mut state = chat.agent.state();
            state.job_spawned.insert("toolu_x".to_string(), 2);
        }
        chat.feed(&[lifecycle("CountPy", "started", "toolu_x|fc_toolu_x")])
            .await;
        assert_eq!(
            chat.cards("group:toolu_x|fc_toolu_x"),
            vec!["spawned 2: CountPy · task · running".to_string()]
        );
    }

    #[test]
    fn a_frame_says_only_what_it_carries() {
        let started = job_from_frame(&lifecycle("CountPy", "started", PARENT).raw).unwrap();
        assert_eq!(started.name, "CountPy");
        assert_eq!(started.agent, "task");
        assert_eq!(started.status, "started");
        assert_eq!(started.parent, PARENT);
        assert!(started.detached);
        assert_eq!(started.session_file, "/tmp/omp/session.jsonl");
        let running = job_from_frame(
            &progress(
                "CountPy",
                PARENT,
                "running",
                "Counting py files",
                "bash",
                "find . -name '*.py'",
                1,
                6562,
            )
            .raw,
        )
        .unwrap();
        assert_eq!(running.model, MODEL);
        assert_eq!(running.tool_count, 1);
        assert_eq!(running.duration_ms, 6562);
        assert_eq!(running.last_tool, "bash: find . -name '*.py'");
    }

    #[test]
    fn a_progress_frame_without_tools_still_names_the_job() {
        let mut raw = progress(
            "CountPy",
            PARENT,
            "running",
            "Counting py files",
            "bash",
            "find .",
            1,
            6562,
        )
        .raw;
        raw["payload"]["progress"]["recentTools"] = json!([]);
        let card = job_from_frame(&raw).unwrap();
        assert_eq!(card.last_tool, "");
        assert_eq!(card.last_intent, "Counting py files");
        assert_eq!(job_action(&card), "Counting py files");
    }

    #[test]
    fn an_unknown_frame_is_not_a_job() {
        assert!(job_from_frame(&json!({"type": "queue_update", "payload": {}})).is_none());
        assert!(job_from_frame(&json!({"type": "subagent_progress"})).is_none());
    }

    #[test]
    fn a_long_tool_call_is_clipped_to_one_line() {
        let card = job_from_frame(
            &progress(
                "CountPy",
                PARENT,
                "running",
                "Counting py files",
                "bash",
                &"x".repeat(400),
                1,
                6562,
            )
            .raw,
        )
        .unwrap();
        assert!(!card.last_tool.contains('\n'));
        assert!(card.last_tool.chars().count() <= crate::format::TOOL_LINE_WIDTH);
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
            name: "CountPy".into(),
            status: "running".into(),
            duration_ms: 80_000,
            tool_count: 3,
            ..JobCard::default()
        };
        assert_eq!(job_line(&running), "running · 1m20s · 3 tools");
        let one = JobCard {
            status: "running".into(),
            duration_ms: 6_562,
            tool_count: 1,
            ..JobCard::default()
        };
        assert_eq!(job_line(&one), "running · 6s · 1 tool");
        let done = JobCard {
            status: "completed".into(),
            duration_ms: 80_000,
            tool_count: 3,
            ..JobCard::default()
        };
        assert_eq!(job_line(&done), "✅ done");
    }

    fn task_call_frame(call_id: &str) -> Update {
        Update {
            kind: "tool_call".into(),
            session_id: "s".into(),
            raw: json!({"toolCallId": call_id, "toolName": "task", "kind": "task",
                        "title": "Spawning jobs", "status": "in_progress",
                        "rawInput": {"tasks": [{"name": "CountPy", "agent": "task", "task": "count"}]}}),
        }
    }

    fn task_done_frame(call_id: &str) -> Update {
        Update {
            kind: "tool_call_update".into(),
            session_id: "s".into(),
            raw: json!({"toolCallId": call_id, "status": "completed",
                        "rawOutput": {"content": [{"type": "text", "text": "Spawned 1 background agent"}]}}),
        }
    }

    #[tokio::test]
    async fn the_task_trace_gives_way_to_the_job_cards() {
        // Seen live: the trace's "Spawned 1 background agent" and the summary card both opened the
        // call. When omp reports the jobs, the cards are the one account of it.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(vec![
            task_call_frame(PARENT),
            lifecycle("CountPy", "started", &format!("{PARENT}|fc_{PARENT}")),
            task_done_frame(PARENT),
            message("selesai"),
        ]);
        let agent = build(&box_.dir, surface.clone(), client);
        agent.set_job_open_delay(0.0);
        agent.ask("halo", &[], 0, None).await.unwrap();
        flush(&agent).await;
        assert!(
            !surface
                .traces
                .lock()
                .unwrap()
                .iter()
                .any(|trace| trace.kind == "subagent"),
            "the job cards are the account of the call"
        );
        assert!(!surface.cards.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_task_trace_stays_when_omp_sends_no_job_frames() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(vec![
            task_call_frame(PARENT),
            task_done_frame(PARENT),
            message("selesai"),
        ]);
        let agent = build(&box_.dir, surface.clone(), client);
        agent.ask("halo", &[], 0, None).await.unwrap();
        flush(&agent).await;
        assert!(
            surface
                .traces
                .lock()
                .unwrap()
                .iter()
                .any(|trace| trace.kind == "subagent")
        );
    }

    #[tokio::test]
    async fn a_background_job_that_ends_after_the_turn_still_reports() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(vec![
            lifecycle("CountPy", "started", PARENT),
            progress(
                "CountPy",
                PARENT,
                "running",
                "Counting py files",
                "bash",
                "find .",
                1,
                6000,
            ),
            message("selesai"),
        ]);
        let agent = build(&box_.dir, surface.clone(), client);
        agent.set_job_open_delay(0.0);
        agent.ask("halo", &[], 0, None).await.unwrap();
        flush(&agent).await;
        let key = format!("job:{PARENT}:CountPy");
        let seen = surface.cards.lock().unwrap().clone();
        assert!(
            !seen
                .iter()
                .rev()
                .find(|(card_key, _)| *card_key == key)
                .unwrap()
                .1
                .contains("✅ done")
        );
        // the turn is over; the detached job finishes later and its card still moves
        agent
            .on_update(lifecycle("CountPy", "completed", PARENT))
            .await;
        flush(&agent).await;
        let later = surface.cards.lock().unwrap().clone();
        assert!(
            later
                .iter()
                .rev()
                .find(|(card_key, _)| *card_key == key)
                .unwrap()
                .1
                .contains("✅ done")
        );
    }

    fn registry(snapshots: Vec<Vec<Value>>) -> Arc<ScriptClient> {
        let client = Arc::new(ScriptClient::default());
        *client.subagents.lock().unwrap() = snapshots;
        client
    }

    fn snapshot(name: &str, intent: &str, duration_ms: i64) -> Value {
        json!({"id": name, "agent": "task", "status": "running", "parentToolCallId": PARENT,
               "progress": {"id": name, "agent": "task", "status": "running",
                            "lastIntent": intent, "durationMs": duration_ms,
                            "resolvedModel": "m/one"}})
    }

    #[tokio::test]
    async fn a_running_job_is_polled_every_minute_even_when_omp_is_silent() {
        // A job waiting on a long tool sends no progress; the card still moves once a minute.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = registry(vec![
            vec![snapshot("CountPy", "Reading the tree", 61_000)],
            vec![snapshot("CountPy", "Counting files", 121_000)],
        ]);
        let agent = build(&box_.dir, surface.clone(), client.clone());
        agent.set_job_open_delay(0.0);
        let now = Arc::new(Mutex::new(1000.0_f64));
        agent.set_clock({
            let now = now.clone();
            Arc::new(move || *now.lock().unwrap())
        });
        let minutes = Arc::new(Mutex::new(Vec::new()));
        agent.set_sleep({
            let minutes = minutes.clone();
            let now = now.clone();
            let agent = Arc::downgrade(&agent);
            Arc::new(move |seconds| {
                minutes.lock().unwrap().push(seconds);
                *now.lock().unwrap() += seconds;
                let _ = agent.upgrade();
                Box::pin(async { tokio::task::yield_now().await })
            })
        });
        agent
            .on_update(lifecycle("CountPy", "started", PARENT))
            .await;
        agent
            .on_update(progress(
                "CountPy", PARENT, "running", "Starting", "bash", "find .", 1, 1000,
            ))
            .await;
        flush(&agent).await;
        agent.join_background().await;
        flush(&agent).await;
        let gaps = minutes.lock().unwrap().clone();
        assert!(
            !gaps.is_empty() && gaps.iter().all(|gap| *gap == 60.0),
            "{gaps:?}"
        );
        assert_eq!(
            client.subagents.lock().unwrap().len(),
            0,
            "two snapshots, then an empty list"
        );
        let bodies: Vec<String> = surface
            .cards
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, _)| key == &format!("job:{PARENT}:CountPy"))
            .map(|(_, body)| body.clone())
            .collect();
        assert!(
            bodies.iter().any(|body| body.contains("Reading the tree")),
            "{bodies:?}"
        );
        assert!(
            bodies.iter().any(|body| body.contains("Counting files")),
            "{bodies:?}"
        );
        assert!(
            bodies.last().unwrap().contains("done"),
            "a job that left omp's list is shown as ended: {:?}",
            bodies
        );
    }

    #[tokio::test]
    async fn polling_stops_once_every_job_has_ended() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = registry(Vec::new());
        let agent = build(&box_.dir, surface, client.clone());
        agent.set_sleep(Arc::new(|_seconds| {
            Box::pin(async { tokio::task::yield_now().await })
        }));
        agent
            .on_update(lifecycle("CountPy", "started", PARENT))
            .await;
        agent
            .on_update(progress(
                "CountPy", PARENT, "running", "Counting", "bash", "find .", 1, 1000,
            ))
            .await;
        agent
            .on_update(lifecycle("CountPy", "completed", PARENT))
            .await;
        flush(&agent).await;
        agent.join_background().await;
        assert!(
            client.subagents.lock().unwrap().is_empty(),
            "no poll was needed"
        );
    }

    #[tokio::test]
    async fn subagent_frames_never_reach_the_turn_renderer() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(vec![
            lifecycle("CountPy", "started", PARENT),
            progress(
                "CountPy", PARENT, "running", "Counting", "bash", "find .", 1, 1000,
            ),
            lifecycle("CountPy", "completed", PARENT),
            message("selesai"),
        ]);
        let agent = build(&box_.dir, surface.clone(), client);
        agent.set_job_open_delay(0.0);
        agent.ask("halo", &[], 0, None).await.unwrap();
        flush(&agent).await;
        let texts = surface.texts();
        assert_eq!(texts, vec!["selesai".to_string()]);
        assert!(
            surface.trace_bodies().is_empty(),
            "no subagent trace in the turn"
        );
        assert!(!surface.cards.lock().unwrap().is_empty());
    }

    // ------------------------------------------------------------------ context

    async fn yield_until_notice(surface: &Arc<FakeSurface>, needle: &str) -> Vec<String> {
        for _ in 0..200 {
            let found: Vec<String> = surface
                .notices
                .lock()
                .unwrap()
                .iter()
                .filter(|body| body.contains(needle))
                .cloned()
                .collect();
            if !found.is_empty() {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        surface.notices.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn the_context_is_read_after_every_turn_and_warns_on_crossing() {
        // RPC sends no usage event, so the meter and the warning come from get_state.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(vec![message("ok")]);
        *client.state.lock().unwrap() =
            json!({"contextUsage": {"tokens": 700_000, "contextWindow": 1_000_000}});
        let agent = build(&box_.dir, surface.clone(), client);
        agent.ask("halo", &[], 0, None).await.unwrap();
        assert_eq!(
            agent.context(),
            ContextUsage {
                used: 700_000,
                size: 1_000_000
            }
        );
        let notices = yield_until_notice(&surface, "context at 70%").await;
        assert!(
            notices.iter().any(|body| body.contains("context at 70%")),
            "{notices:?}"
        );
    }

    #[test]
    fn context_line_formats_k_m_and_percent() {
        assert_eq!(context_line(124_000, 1_000_000), "124k / 1M (12%)");
        assert_eq!(context_line(0, 0), "unknown");
        assert_eq!(context_line(100, 0), "unknown");
    }

    #[tokio::test]
    async fn warning_fires_once_on_crossing_and_re_arms() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::default();
        let agent = build(&box_.dir, surface.clone(), Arc::new(client));
        agent.on_usage(500_000, 1_000_000); // at 50%: no warning
        agent.on_usage(700_000, 1_000_000); // crossing: one warning
        agent.on_usage(750_000, 1_000_000); // still above: silent
        agent.on_usage(100_000, 1_000_000); // back below: re-arm
        agent.on_usage(700_000, 1_000_000); // crossing again: one more warning
        let warnings = yield_until_notice(&surface, "context at 70%").await;
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings.iter().all(|body| body.contains("context at 70%")));
    }

    #[tokio::test]
    async fn no_warning_before_size_is_known() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::default();
        let agent = build(&box_.dir, surface.clone(), Arc::new(client));
        agent.on_usage(0, 0);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(surface.everything().is_empty());
    }

    fn transcript(session_id: &str, entries: &[Value]) {
        use std::io::Write;
        let folder = crate::paths::omp_sessions_dir().join("-");
        std::fs::create_dir_all(&folder).expect("sessions folder");
        let path = folder.join(format!("2026-10-24T15-09-06-491Z_{session_id}.jsonl"));
        let mut handle = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("transcript");
        for entry in entries {
            writeln!(handle, "{entry}").expect("append");
        }
    }

    fn usage_call(input: i64, output: i64, cache_read: i64) -> Value {
        json!({"type": "message", "message": {"role": "assistant", "usage": {
            "input": input, "output": output, "cacheRead": cache_read, "cacheWrite": 0}}})
    }

    fn compaction_entry(before: i64, after: i64) -> Value {
        json!({"type": "compaction", "timestamp": "2026-10-25T03:41:30.184Z",
               "tokensBefore": before, "tokensAfter": after})
    }

    #[tokio::test]
    async fn a_collapsed_report_after_a_restart_keeps_the_context_and_says_nothing() {
        let box_ = sandbox();
        crate::omp_sessions::clear_cache();
        transcript("s", &[usage_call(103, 544, 718_041)]);
        let surface = FakeSurface::new();
        let client = ScriptClient::default();
        let agent = build(&box_.dir, surface.clone(), Arc::new(client));
        agent.seed_context(); // what ensure() does after session/load
        agent.on_usage(395, 1_048_576);
        tokio::time::sleep(Duration::from_millis(10)).await;
        agent.on_usage(726_490, 1_048_576);
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(agent.context().used, 726_490);
        assert!(
            !surface
                .everything()
                .iter()
                .any(|body| body.contains("compacted"))
        );
    }

    #[tokio::test]
    async fn a_compaction_omp_logged_during_a_turn_gets_one_notice() {
        let box_ = sandbox();
        crate::omp_sessions::clear_cache();
        transcript("s", &[usage_call(100, 500, 734_000)]);
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(vec![message("ok")]);
        let agent = build(&box_.dir, surface.clone(), client);
        agent.seed_context();
        agent.ask("first", &[], 0, None).await.unwrap(); // nothing new in the transcript: silent
        transcript(
            "s",
            &[
                compaction_entry(735_061, 68_185),
                usage_call(30_000, 900, 100_000),
            ],
        );
        agent.ask("second", &[], 0, None).await.unwrap();
        agent.ask("third", &[], 0, None).await.unwrap(); // the same compaction is not reported twice
        let notices: Vec<String> = surface
            .notices
            .lock()
            .unwrap()
            .iter()
            .filter(|body| body.contains("compacted"))
            .cloned()
            .collect();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains("735.1k → 68.2k"), "{}", notices[0]);
        assert!(notices[0].contains("WIB"), "{}", notices[0]);
    }

    #[tokio::test]
    async fn compactions_already_in_the_transcript_are_not_announced_after_a_restart() {
        let box_ = sandbox();
        crate::omp_sessions::clear_cache();
        transcript(
            "s",
            &[
                usage_call(100, 500, 734_000),
                compaction_entry(735_061, 68_185),
                usage_call(30_000, 900, 100_000),
            ],
        );
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(vec![message("ok")]);
        let agent = build(&box_.dir, surface.clone(), client);
        agent.seed_context();
        agent.ask("hello", &[], 0, None).await.unwrap();
        assert!(
            !surface
                .everything()
                .iter()
                .any(|body| body.contains("compacted"))
        );
    }

    #[tokio::test]
    async fn a_compact_turn_does_not_repeat_omps_own_report() {
        let box_ = sandbox();
        crate::omp_sessions::clear_cache();
        transcript("s", &[usage_call(100, 500, 734_000)]);
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(vec![message("Compaction complete.")]);
        let agent = build(&box_.dir, surface.clone(), client);
        agent.seed_context();
        transcript("s", &[compaction_entry(734_600, 60_000)]);
        agent.ask("/compact", &[], 0, None).await.unwrap();
        assert!(
            !surface
                .everything()
                .iter()
                .any(|body| body.contains("omp compacted"))
        );
    }

    #[tokio::test]
    async fn the_context_limit_is_remembered_across_a_restart() {
        let box_ = sandbox();
        let dir = box_.dir.clone();
        {
            let surface = FakeSurface::new();
            let agent = build(&dir, surface, Arc::new(ScriptClient::default()));
            agent.on_usage(200_000, 1_048_576);
        }
        let surface = FakeSurface::new();
        let agent = build(&dir, surface, Arc::new(ScriptClient::default()));
        assert_eq!(agent.context().size, 1_048_576);
    }

    #[tokio::test]
    async fn a_model_switch_made_by_omp_is_told_to_the_chat() {
        // omp can change model itself (a fallback); it used to happen silently.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(Vec::new());
        let agent = build(&box_.dir, surface.clone(), client);
        agent.set_options(options_of("a/one"));
        agent
            .on_update(Update {
                kind: "config_option_update".into(),
                session_id: "s".into(),
                raw: json!({"event": "model_changed", "model": {"provider": "a", "id": "two"}}),
            })
            .await;
        let notices = yield_until_notice(&surface, "a/one").await;
        assert!(!notices.is_empty(), "{notices:?}");
        assert!(
            notices[0].contains("a/one") && notices[0].contains("a/two"),
            "{notices:?}"
        );
        assert_eq!(
            agent
                .options()
                .pointer("/model/currentValue")
                .map(value_text),
            Some("a/two".to_string())
        );
    }

    fn options_of(model: &str) -> Value {
        json!({
            "model": {"id": "model", "currentValue": model,
                      "options": [{"value": "a/one", "name": "Model One"},
                                  {"value": "a/two", "name": "Model Two"}]},
            "mode": {"id": "mode", "currentValue": "default", "options": []},
            "thinking": {"id": "thinking", "currentValue": "high", "options": []},
        })
    }

    #[tokio::test]
    async fn a_switch_the_chat_asked_for_is_not_reported_back() {
        // omp reports /model as model_changed before set_model replies; that is not omp's own change.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        client.echo_model.store(true, Ordering::SeqCst);
        *client.state.lock().unwrap() = json!({"model": {"provider": "a", "id": "two"},
                                               "thinkingLevel": "high"});
        let agent = build(&box_.dir, surface.clone(), client);
        agent.set_options(options_of("a/one"));
        agent.set_option("model", "a/two").await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(
            agent
                .options()
                .pointer("/model/currentValue")
                .map(value_text),
            Some("a/two".to_string())
        );
        assert!(
            !surface
                .everything()
                .iter()
                .any(|body| body.contains("switched"))
        );
    }

    // -------------------------------------------------------- store and restart

    fn pending_turns(dir: &Path) -> Vec<(String, String, i64)> {
        let store = SessionStore::open(dir.join("s.db")).unwrap();
        store.interrupted("test").unwrap()
    }

    #[tokio::test]
    async fn a_turn_that_left_work_running_stays_on_record_until_the_work_reports_back() {
        // personal-agent-bot, 2026-12-11 23:06: the turn ended with two subagents still running,
        // the gateway restarted, the subagents died with omp, and with the row already gone the
        // next start resumed nothing.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = jobs_client(true);
        let agent = build(&box_.dir, surface, client.clone());
        agent.set_sleep(Arc::new(|_seconds| {
            Box::pin(async { tokio::task::yield_now().await })
        }));
        agent.ask("audit the code", &[], 0, None).await.unwrap();
        assert_eq!(
            pending_turns(&box_.dir),
            vec![("test".to_string(), "audit the code".to_string(), 0)],
            "a restart now must find the turn to resume"
        );

        *client.state.lock().unwrap() = json!({"hasPendingAsyncWork": false});
        flush(&agent).await;
        assert!(
            pending_turns(&box_.dir).is_empty(),
            "the work reported back: nothing is left to resume"
        );
    }

    #[tokio::test]
    async fn a_turn_cut_by_a_restart_stays_on_record() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        *client.stop_reason.lock().unwrap() = "cancelled".to_string();
        let agent = build(&box_.dir, surface, client);
        agent.ask("deploy the thing", &[], 0, None).await.unwrap();
        assert_eq!(
            pending_turns(&box_.dir),
            vec![("test".to_string(), "deploy the thing".to_string(), 0)]
        );
    }

    #[tokio::test]
    async fn a_session_switch_drops_the_turn_record_it_would_otherwise_resume() {
        // The prompt belongs to the session that was closed. Keeping the row across a picker
        // switch made the next start ask that prompt of a transcript that never carried it.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        *client.stop_reason.lock().unwrap() = "cancelled".to_string();
        let agent = build(&box_.dir, surface, client.clone());
        agent.ask("deploy the thing", &[], 0, None).await.unwrap();
        assert_eq!(pending_turns(&box_.dir).len(), 1, "the turn is on record");

        reconnect(&agent, client);
        agent.load("another-session").await.unwrap();
        assert!(
            pending_turns(&box_.dir).is_empty(),
            "the closed session's turn must not be resumed in the new one"
        );
    }

    #[tokio::test]
    async fn a_turn_dropped_mid_flight_keeps_its_record_and_leaves_the_chat_free() {
        // The gateway shutting down drops the running ask() future. The inflight row must stay
        // (the next start resumes the turn), and `busy` must not stay set: with it set, a run the
        // agent then started on its own went to a queue nobody drains and the chat went deaf.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(vec![chunk("working on it", "m1")]);
        *client.delays.lock().unwrap() = vec![30.0];
        let agent = build(&box_.dir, surface, client);
        let turn = tokio::spawn({
            let agent = agent.clone();
            async move { agent.ask("deploy the thing", &[], 0, None).await }
        });
        for _ in 0..200 {
            if agent.busy() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(agent.busy(), "the turn never started");
        turn.abort();
        let _ = turn.await;
        assert!(!agent.busy(), "a dropped turn must not leave the chat busy");
        assert_eq!(
            pending_turns(&box_.dir),
            vec![("test".to_string(), "deploy the thing".to_string(), 0)],
            "the next start must find the turn to resume"
        );
    }

    #[tokio::test]
    async fn a_finished_turn_leaves_nothing_to_resume() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let agent = build(&box_.dir, surface, Arc::new(ScriptClient::default()));
        agent.ask("halo", &[], 0, None).await.unwrap();
        assert!(pending_turns(&box_.dir).is_empty());
    }

    #[tokio::test]
    async fn a_stop_from_the_person_is_not_resumed() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        *client.stop_reason.lock().unwrap() = "cancelled".to_string();
        let agent = build(&box_.dir, surface, client);
        agent.ask("long job", &[], 0, None).await.unwrap();
        // /stop arrives as the cancel; simulate the order the handler produces
        agent.store().begin_turn("test", "long job", 0).unwrap();
        agent.cancel().await.unwrap();
        assert!(pending_turns(&box_.dir).is_empty());
    }

    #[tokio::test]
    async fn a_resume_records_the_original_words_not_the_wrapper() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        *client.stop_reason.lock().unwrap() = "cancelled".to_string();
        let agent = build(&box_.dir, surface, client);
        let wrapper = RESUME_PROMPT.replace("{prompt}", "fix it");
        agent.ask(&wrapper, &[], 1, Some("fix it")).await.unwrap();
        assert_eq!(
            pending_turns(&box_.dir),
            vec![("test".to_string(), "fix it".to_string(), 1)]
        );
    }

    #[test]
    fn resume_plan_drops_a_turn_that_kept_dying() {
        let holder = crate::paths::Sandbox::new();
        let dir = holder
            .path()
            .join(format!("resume-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.db");
        let store = SessionStore::open(&path).unwrap();
        store.begin_turn("tg:a", "first", 0).unwrap();
        store.begin_turn("tg:b", "second", 1).unwrap();
        store.begin_turn("tg:c", "third", 2).unwrap();
        store.begin_turn("wa:d", "other transport", 0).unwrap();
        drop(store);
        let (resume, drop) = resume_plan(&path, "tg:").unwrap();
        assert_eq!(
            resume,
            vec![
                ("tg:a".to_string(), "first".to_string(), 0),
                ("tg:b".to_string(), "second".to_string(), 1)
            ]
        );
        assert_eq!(drop, vec![("tg:c".to_string(), "third".to_string(), 2)]);
    }

    #[tokio::test]
    async fn new_while_busy_defers_the_restart_to_the_turn_end() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        let agent = build(&box_.dir, surface, client.clone());
        reconnect(&agent, client);
        agent.set_busy(true);
        assert!(matches!(
            agent.new_session().await.unwrap(),
            NewSession::Pending
        ));
        assert!(
            agent.state().new_pending,
            "the request is held for the turn's end"
        );
        // a restart trigger while the turn still runs leaves it for later
        agent.run_pending_new().await;
        assert!(agent.state().new_pending);
        agent.set_busy(false);
        agent.run_pending_new().await;
        assert!(
            !agent.state().new_pending,
            "the held /new ran once the turn ended"
        );
    }

    #[tokio::test]
    async fn new_while_busy_can_block_or_force() {
        let box_ = sandbox();
        let mut config = test_config(&box_.dir);
        config.set("session", "new_on_busy", json!("block"));
        let client = Arc::new(ScriptClient::default());
        let agent = ChatAgent::new(config, "test", FakeSurface::new()).unwrap();
        client.attach(&agent);
        agent.set_client(Some(client.clone()));
        agent.set_busy(true);
        assert!(
            agent.new_session().await.is_err(),
            "block refuses the running turn"
        );
        assert!(!agent.state().new_pending);

        let mut config = test_config(&box_.dir);
        config.set("session", "new_on_busy", json!("force"));
        let client = Arc::new(ScriptClient::default());
        let agent = ChatAgent::new(config, "test", FakeSurface::new()).unwrap();
        client.attach(&agent);
        agent.set_client(Some(client.clone()));
        reconnect(&agent, client);
        agent.set_busy(true);
        assert!(matches!(
            agent.new_session().await.unwrap(),
            NewSession::Started(_)
        ));
        assert!(!agent.state().new_pending, "force restarts without waiting");
    }

    #[tokio::test]
    async fn a_cwd_change_respawns_in_the_new_directory() {
        let box_ = sandbox();
        let work = box_.dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        let agent = build(&box_.dir, surface, client.clone());
        reconnect(&agent, client);
        agent.set_cwd(work.to_string_lossy().to_string());
        agent.restart_fresh().await.unwrap();
        assert_eq!(
            agent.connect_request("").cwd,
            work.to_string_lossy().to_string(),
            "the next process must start in the directory /cwd set"
        );
    }

    /// Every process a test connector started: its arguments and the fake behind it.
    type Started = Arc<Mutex<Vec<(Vec<String>, Arc<ScriptClient>)>>>;

    /// A connector that records every start command and hands out a fresh scripted client each time.
    fn counting_connector(agent: &Arc<ChatAgent>, models: Vec<Value>) -> Started {
        let started: Started = Arc::default();
        let log = started.clone();
        let weak = Arc::downgrade(agent);
        agent.set_connector(Arc::new(move |request: ConnectRequest| {
            let client = Arc::new(ScriptClient::default());
            *client.models.lock().unwrap() = models.clone();
            if let Some(agent) = weak.upgrade() {
                client.attach(&agent);
            }
            log.lock()
                .unwrap()
                .push((request.args.clone(), client.clone()));
            Box::pin(async move { Ok(client as Arc<dyn AgentConn>) })
        }));
        started
    }

    #[tokio::test]
    async fn new_does_not_wait_for_the_old_process_to_exit() {
        // The old omp sometimes ignores the stdin close and only goes on SIGTERM after the 3 s
        // grace; /new waited for all of it before starting the next process (seen at 5-6 s).
        let box_ = sandbox();
        let old = Arc::new(ScriptClient::default());
        *old.close_delay.lock().unwrap() = 3.0;
        let agent = build(&box_.dir, FakeSurface::new(), old.clone());
        let started = counting_connector(&agent, Vec::new());

        let began = std::time::Instant::now();
        agent.restart_fresh().await.unwrap();
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "/new took {:?}: it waited for the old process",
            began.elapsed()
        );
        assert_eq!(started.lock().unwrap().len(), 1, "one new process");
        assert!(
            !old.closed.load(Ordering::SeqCst),
            "the old one is still closing"
        );
        agent.join_background().await;
        assert!(
            old.closed.load(Ordering::SeqCst),
            "the old process is still closed, only not waited on"
        );
    }

    #[tokio::test]
    async fn a_retired_process_no_longer_reaches_the_chat() {
        // the old omp may still print while it exits; its frames must not land in the new session
        let box_ = sandbox();
        let agent = build(
            &box_.dir,
            FakeSurface::new(),
            Arc::new(ScriptClient::default()),
        );
        let (old_tx, old_rx) = tokio::sync::mpsc::unbounded_channel::<Update>();
        agent.start_pump(old_rx);
        agent.retire_client();
        let _ = old_tx.send(message("from the old process"));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            old_tx.is_closed(),
            "the retired pump dropped its stream instead of forwarding the frame"
        );
    }

    #[tokio::test]
    async fn the_stored_model_and_thinking_ride_on_the_start_command() {
        let box_ = sandbox();
        let agent = build(
            &box_.dir,
            FakeSurface::new(),
            Arc::new(ScriptClient::default()),
        );
        agent
            .store()
            .set_pref("test", "model", "omniroute/coding-max")
            .unwrap();
        agent.store().set_pref("test", "thinking", "high").unwrap();
        let args = agent.connect_request("").args;
        assert!(
            args.contains(&"--model=omniroute/coding-max".to_string()),
            "{args:?}"
        );
        assert!(args.contains(&"--thinking=high".to_string()), "{args:?}");

        // values omp would refuse at startup stay off the line: a model without its provider
        // and a level omp does not know
        agent
            .store()
            .set_pref("test", "model", "coding-max")
            .unwrap();
        agent.store().set_pref("test", "thinking", "bogus").unwrap();
        let args = agent.connect_request("").args;
        assert!(
            !args
                .iter()
                .any(|a| a.starts_with("--model") || a.starts_with("--thinking")),
            "{args:?}"
        );
    }

    #[tokio::test]
    async fn a_start_refused_on_the_stored_model_retries_without_it() {
        // a model a provider dropped makes omp exit at startup; the chat must still come up
        let box_ = sandbox();
        let agent = build(
            &box_.dir,
            FakeSurface::new(),
            Arc::new(ScriptClient::default()),
        );
        agent
            .store()
            .set_pref("test", "model", "gone/old-model")
            .unwrap();
        let started: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
        let log = started.clone();
        agent.set_connector(Arc::new(move |request: ConnectRequest| {
            log.lock().unwrap().push(request.args.clone());
            let refuse = request.args.iter().any(|a| a.starts_with("--model="));
            Box::pin(async move {
                if refuse {
                    anyhow::bail!("agent exited at startup (model not found)");
                }
                Ok(Arc::new(ScriptClient::default()) as Arc<dyn AgentConn>)
            })
        }));
        agent.restart_fresh().await.unwrap();
        let started = started.lock().unwrap().clone();
        assert_eq!(started.len(), 2, "{started:?}");
        assert!(started[0].contains(&"--model=gone/old-model".to_string()));
        assert!(!started[1].iter().any(|a| a.starts_with("--model=")));
    }

    #[tokio::test]
    async fn each_new_process_loads_its_own_model_list_without_holding_the_start() {
        // #55: omp reads its roster at startup, so every process is asked again. The answer now
        // lands after the chat is up instead of in front of it.
        let box_ = sandbox();
        let agent = build(
            &box_.dir,
            FakeSurface::new(),
            Arc::new(ScriptClient::default()),
        );
        let first = vec![json!({"provider": "p", "id": "a"})];
        let started = counting_connector(&agent, first);
        agent.restart_fresh().await.unwrap();
        agent.join_background().await;
        assert_eq!(agent.state().models.len(), 1);
        let picker_ids = |agent: &ChatAgent| -> Vec<String> {
            agent
                .options()
                .pointer("/model/options")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .iter()
                .map(|o| value_text(o.get("value").unwrap_or(&Value::Null)))
                .collect()
        };
        assert_eq!(picker_ids(&agent), ["p/a"], "the picker got the late list");

        let second = vec![
            json!({"provider": "p", "id": "a"}),
            json!({"provider": "p", "id": "b"}),
        ];
        let started2 = counting_connector(&agent, second);
        agent.restart_fresh().await.unwrap();
        agent.join_background().await;
        assert_eq!(
            picker_ids(&agent),
            ["p/a", "p/b"],
            "a model a provider added shows up"
        );
        let client = started2.lock().unwrap()[0].1.clone();
        assert_eq!(
            client.model_calls.load(Ordering::SeqCst),
            1,
            "asked once per process"
        );
        drop(started);
    }

    #[tokio::test]
    async fn a_picker_opened_before_the_late_list_waits_for_it() {
        let box_ = sandbox();
        let client = Arc::new(ScriptClient::default());
        *client.models.lock().unwrap() = vec![json!({"provider": "p", "id": "a"})];
        let agent = build(&box_.dir, FakeSurface::new(), client);
        assert!(agent.state().models.is_empty());
        agent.models_ready().await;
        assert_eq!(agent.state().models.len(), 1);
    }

    #[tokio::test]
    async fn cwd_survives_a_restart() {
        let box_ = sandbox();
        let work = box_.dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        {
            let surface = FakeSurface::new();
            let agent = build(&box_.dir, surface, Arc::new(ScriptClient::default()));
            agent
                .store()
                .put("test", "sess", &work.to_string_lossy())
                .unwrap();
        }
        let surface = FakeSurface::new();
        let agent = build(&box_.dir, surface, Arc::new(ScriptClient::default()));
        assert_eq!(agent.cwd(), work.to_string_lossy().to_string());
    }

    #[tokio::test]
    async fn a_removed_cwd_falls_back_to_the_config() {
        let box_ = sandbox();
        let mut config = test_config(&box_.dir);
        config.set("agent", "cwd", json!(box_.dir.to_string_lossy()));
        {
            let agent = ChatAgent::new(config.clone(), "test", FakeSurface::new()).unwrap();
            agent
                .store()
                .put("test", "sess", &box_.dir.join("gone").to_string_lossy())
                .unwrap();
        }
        let agent = ChatAgent::new(config, "test", FakeSurface::new()).unwrap();
        assert_eq!(agent.cwd(), box_.dir.to_string_lossy().to_string());
    }

    fn chunk(text: &str, message_id: &str) -> Update {
        Update {
            kind: "agent_message_chunk".into(),
            session_id: "s".into(),
            raw: json!({"sessionUpdate": "agent_message_chunk", "messageId": message_id,
                        "content": {"type": "text", "text": text}}),
        }
    }

    #[tokio::test]
    async fn two_answers_in_one_turn_stay_two_messages() {
        // A steered turn held two answers; the second began right after the first's `>>`.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(vec![
            chunk("first answer\n<<options: a | b>>", "m1"),
            chunk("second answer\n<<options: c | d>>", "m2"),
        ]);
        let agent = build(&box_.dir, surface.clone(), client);
        agent.ask("x", &[], 0, None).await.unwrap();
        let answers: Vec<String> = surface
            .texts()
            .into_iter()
            .filter(|body| body.ends_with("answer"))
            .collect();
        assert_eq!(answers.len(), 2, "{answers:?}");
        assert!(surface.texts().iter().all(|body| !body.contains("<<")));
        assert_eq!(
            agent.pending_options(),
            vec!["c".to_string(), "d".to_string()]
        );
    }

    #[tokio::test]
    async fn an_options_card_that_never_arrives_leaves_no_question_open() {
        // 2026-12-11 09:18: the card timed out on the way to Telegram, the options stayed pending,
        // and every later message was held behind a question the person never saw.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        surface.fail_options.store(true, Ordering::SeqCst);
        let client = ScriptClient::scripted(vec![chunk("pick one\n<<options: a | b>>", "m1")]);
        let agent = build(&box_.dir, surface.clone(), client);
        agent.ask("x", &[], 0, None).await.unwrap();
        assert!(
            agent.pending_options().is_empty(),
            "a card that never reached the chat must not hold the next message"
        );
    }

    #[tokio::test]
    async fn an_option_offered_before_a_restart_still_answers_after_it() {
        // Seen live: the bot asked with options, the gateway restarted, and the tap said "that option
        // expired" because the choices lived only in memory.
        let box_ = sandbox();
        {
            let surface = FakeSurface::new();
            let agent = build(&box_.dir, surface, Arc::new(ScriptClient::default()));
            agent
                .offer_options(&["postgres".to_string(), "mysql".to_string()], "")
                .await
                .unwrap();
        }
        let surface = FakeSurface::new();
        let agent = build(&box_.dir, surface, Arc::new(ScriptClient::default()));
        assert_eq!(
            agent.pending_options(),
            vec!["postgres".to_string(), "mysql".to_string()]
        );
    }

    #[tokio::test]
    async fn an_ask_card_does_not_outlive_the_restart_that_ended_its_ask() {
        // omp's ask lives in the process a restart kills; its card must not hold the next message.
        let box_ = sandbox();
        {
            let surface = FakeSurface::new();
            let agent = build(&box_.dir, surface, Arc::new(ScriptClient::default()));
            let (sender, _receiver) = tokio::sync::oneshot::channel();
            agent.state().ask_slots.push(AskState {
                token: "ask-1".into(),
                questions: vec![json!({"id": "q"})],
                index: 0,
                answers: Vec::new(),
                slot: Arc::new(AskSlot {
                    answer: Mutex::new(Some(sender)),
                }),
            });
            agent.set_pending_options(vec!["red".into(), "blue".into()]);
            assert_eq!(agent.pending_options().len(), 2);
        }
        let surface = FakeSurface::new();
        let agent = build(&box_.dir, surface, Arc::new(ScriptClient::default()));
        assert!(
            agent.pending_options().is_empty(),
            "the card is gone with the ask"
        );
    }

    #[tokio::test]
    async fn a_message_sent_mid_turn_steers_it() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        client.turn_running.store(true, Ordering::SeqCst);
        let agent = build(&box_.dir, surface, client.clone());
        assert_eq!(
            agent.steer("use staging, not prod", &[]).await,
            ("injected".to_string(), String::new())
        );
        assert_eq!(
            *client.steered.lock().unwrap(),
            vec!["use staging, not prod".to_string()]
        );
    }

    #[tokio::test]
    async fn a_steer_the_agent_declines_reports_failure() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        *client.steer_outcome.lock().unwrap() = "failed".to_string();
        client.turn_running.store(true, Ordering::SeqCst);
        let agent = build(&box_.dir, surface, client);
        let (outcome, _reason) = agent.steer("later", &[]).await;
        assert_eq!(outcome, "failed");
    }

    #[tokio::test]
    async fn followup_mode_hands_the_message_to_the_next_turn() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        client.turn_running.store(true, Ordering::SeqCst);
        let agent = build(&box_.dir, surface, client.clone());
        agent.store().set_pref("test", "busy", "followup").unwrap();
        assert_eq!(agent.busy_mode(), "followup");
        assert_eq!(
            agent.follow_up("and then run the tests", &[]).await,
            ("injected".to_string(), String::new())
        );
        assert_eq!(
            *client.followed.lock().unwrap(),
            vec!["and then run the tests".to_string()]
        );
        assert!(client.steered.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_chat_preference_beats_the_old_busy_message_setting() {
        let box_ = sandbox();
        let mut config = test_config(&box_.dir);
        config.set("telegram", "busy_message", json!("steer"));
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        let agent = ChatAgent::new(config, "test", surface).unwrap();
        client.attach(&agent);
        client.turn_running.store(true, Ordering::SeqCst);
        agent.set_client(Some(client.clone()));
        agent.set_session_id("s");
        agent.store().set_pref("test", "busy", "followup").unwrap();
        assert_eq!(agent.busy_mode(), "followup");
        agent.follow_up("after this turn", &[]).await;
        assert_eq!(
            *client.followed.lock().unwrap(),
            vec!["after this turn".to_string()]
        );
        assert!(client.steered.lock().unwrap().is_empty());
    }

    // ------------------------------------------------------------------ plan mode

    fn planner() -> Arc<ScriptClient> {
        let client = Arc::new(ScriptClient::default());
        *client.script.lock().unwrap() = vec![message("1. do it")];
        client
    }

    #[tokio::test]
    async fn plan_mode_ends_with_review_buttons_and_approve_implements() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = planner();
        let agent = build(&box_.dir, surface, client.clone());
        reconnect(&agent, client.clone());
        agent.set_options(json!({"mode": {"currentValue": "plan"}}));
        agent.ask("add a readme", &[], 0, None).await.unwrap();
        let offered = agent.pending_options();
        let second = agent.ask(PLAN_OPTIONS[0], &[], 0, None).await.unwrap();
        let prompts = client.prompts();
        assert_eq!(
            offered,
            PLAN_OPTIONS
                .iter()
                .map(|option| option.to_string())
                .collect::<Vec<_>>()
        );
        assert!(prompts[0].contains("Plan mode is on") && prompts[0].contains("add a readme"));
        assert_eq!(prompts[1], PLAN_APPROVED);
        let _ = second;
        assert_eq!(agent.mode(), "default");
    }

    #[tokio::test]
    async fn deny_takes_the_next_message_as_feedback_and_stays_in_plan_mode() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = planner();
        let agent = build(&box_.dir, surface.clone(), client.clone());
        reconnect(&agent, client.clone());
        agent.set_options(json!({"mode": {"currentValue": "plan"}}));
        agent.ask("add a readme", &[], 0, None).await.unwrap();
        agent.ask(PLAN_OPTIONS[1], &[], 0, None).await.unwrap(); // Deny: no turn, it asks what to change
        agent.ask("also add a license", &[], 0, None).await.unwrap();
        let prompts = client.prompts();
        assert_eq!(prompts.len(), 2, "{prompts:?}");
        assert!(
            prompts[1].contains("also add a license") && prompts[1].contains("Revise the plan")
        );
        assert_eq!(agent.mode(), "plan");
        assert_eq!(agent.plan_review(), "pending");
        assert!(
            surface
                .notices
                .lock()
                .unwrap()
                .iter()
                .any(|body| body.contains("what should change"))
        );
    }

    #[tokio::test]
    async fn a_restart_in_plan_mode_starts_the_agent_read_only() {
        // After a restart the options are empty until omp answers; the stored mode must decide.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let agent = build(&box_.dir, surface, Arc::new(ScriptClient::default()));
        agent.store().set_pref("test", "mode", "plan").unwrap();
        agent.set_options(json!({}));
        let request = agent.connect_request("");
        assert!(
            request
                .args
                .contains(&"--approval-mode=always-ask".to_string()),
            "{:?}",
            request.args
        );
    }

    #[tokio::test]
    async fn an_idle_evicted_chat_still_works_on_the_next_message() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        let agent = build(&box_.dir, surface, client);
        agent.stop_process().await.unwrap();
        assert!(!agent.has_client());
        let next = Arc::new(ScriptClient::default());
        next.attach(&agent);
        agent.set_client(Some(next));
        agent.ask("after eviction", &[], 0, None).await.unwrap();
        assert!(pending_turns(&box_.dir).is_empty());
    }

    #[tokio::test]
    async fn every_agent_frame_refreshes_last_used() {
        // A long turn used to leave `last_used` at its start, so the chat looked idle mid-work.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let agent = build(&box_.dir, surface, Arc::new(ScriptClient::default()));
        let before = agent.last_used() - 9999.0;
        agent.state().last_used = before;
        agent.on_update(message("x")).await;
        assert!(agent.last_used() > before);
    }

    #[tokio::test]
    async fn agent_args_maps_every_older_mode_to_rpc_ui() {
        let box_ = sandbox();
        let mut config = test_config(&box_.dir);
        for (older, want) in [
            (json!(["--mode", "rpc"]), vec!["--mode", "rpc-ui"]),
            (json!(["--mode", "acp"]), vec!["--mode", "rpc-ui"]),
            (json!(["--mode=acp"]), vec!["--mode=rpc-ui"]),
            (json!(["--mode=rpc"]), vec!["--mode=rpc-ui"]),
        ] {
            config.set("acp", "args", older.clone());
            assert_eq!(
                agent_args(&config),
                want.iter().map(|part| part.to_string()).collect::<Vec<_>>(),
                "{older}"
            );
        }
        config.set("acp", "args", json!([]));
        assert_eq!(
            agent_args(&config),
            vec!["--mode".to_string(), "rpc-ui".to_string()]
        );
        config.set("acp", "args", json!(["--mode", "rpc-ui", "--no-session"]));
        assert_eq!(
            agent_args(&config),
            vec![
                "--mode".to_string(),
                "rpc-ui".to_string(),
                "--no-session".to_string()
            ]
        );
        config.set("acp", "args", json!("--no-session"));
        assert_eq!(
            agent_args(&config),
            vec![
                "--mode".to_string(),
                "rpc-ui".to_string(),
                "--no-session".to_string()
            ]
        );
    }

    #[test]
    fn child_env_drops_the_credentials_the_harness_runs_on() {
        // SAFETY: single-threaded test body, and the variables are restored by the test harness's own
        // process isolation in CI; the assertion only reads what the function returned.
        let env = child_env();
        for name in HARNESS_SECRETS {
            assert!(!env.contains_key(name));
        }
        assert!(
            !env.keys()
                .any(|key| key.starts_with("OMPWIRE_GATEWAY_") && key.ends_with("_TOKEN"))
        );
    }

    #[test]
    fn mcp_label_names_a_short_list_and_counts_a_long_one() {
        assert_eq!(
            mcp_label(&["obsidian".to_string(), "context7".to_string()]),
            "obsidian, context7"
        );
        assert_eq!(mcp_label(&[]), "none");
        let long: Vec<String> = (0..9).map(|index| format!("s{index}")).collect();
        let label = mcp_label(&long);
        assert!(label.ends_with(" +3"), "{label}");
        assert_eq!(label.matches(',').count(), 5, "{label}");
    }

    #[test]
    fn the_agent_rows_read_like_the_banner_new_and_status() {
        let holder = crate::paths::Sandbox::new();
        let dir = holder
            .path()
            .join(format!("rows-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let agent = ChatAgent::new(test_config(&dir), "test", FakeSurface::new()).unwrap();
        agent.set_options(json!({"model": {"currentValue": "a/one"},
                                 "thinking": {"currentValue": "high"},
                                 "mode": {"currentValue": "plan"}}));
        let rows: std::collections::BTreeMap<String, String> =
            agent_rows(&agent).into_iter().collect();
        assert_eq!(rows["model"], "a/one");
        assert_eq!(rows["thinking"], "high");
        assert_eq!(rows["mode"], "plan");
        assert!(
            rows["approval"].starts_with("always-ask"),
            "{:?}",
            rows["approval"]
        );
        assert_eq!(rows["session"], "-");
        assert_eq!(rows["trace"], "verbose");
    }

    #[test]
    fn short_actions_cut_a_command_without_leaving_a_quote_open() {
        // a cut that leaves the quote open reads like a bug, so the quoted tail goes first
        assert_eq!(
            short_action("sleep 90; echo \"selesai sekarang besok lusa", 20),
            "sleep 90; echo…"
        );
        assert_eq!(short_action("ls", 40), "ls");
        assert_eq!(short_action("", 40), "");
        let long = "a".repeat(60);
        assert_eq!(short_action(&long, 10).chars().count(), 11);
    }

    // -------------------------------------------------- heartbeats around an ask

    /// A turn whose ask is answered after `answer_after`, then `after_seconds` of model silence.
    async fn ask_turn(
        dir: &Path,
        answer_after: f64,
        after_seconds: f64,
    ) -> (Arc<FakeSurface>, Arc<ChatAgent>) {
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        *client.script.lock().unwrap() = vec![tool_call("c1", "waiting", None, "")];
        *client.dialogs.lock().unwrap() = vec![json!({"method": "ask", "questions": [
            {"id": "q1", "question": "Choosing reference code format",
             "options": [{"label": "Full random 12"}, {"label": "NOOV + 8 random"}]}]})];
        *client.after_dialog.lock().unwrap() = after_seconds;
        let agent = ChatAgent::new(quiet_config(dir, 0.01, 30.0), "test", surface.clone()).unwrap();
        client.attach(&agent);
        agent.set_client(Some(client));
        agent.set_session_id("s");
        let answerer = tokio::spawn({
            let agent = agent.clone();
            async move {
                for _ in 0..2000 {
                    if agent.pending_ask().is_some() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                tokio::time::sleep(Duration::from_secs_f64(answer_after)).await;
                agent.answer_ask(None, Some(0), false).await.unwrap();
            }
        });
        agent.ask("halo", &[], 0, None).await.unwrap();
        answerer.await.unwrap();
        (surface, agent)
    }

    #[tokio::test]
    async fn no_heartbeat_while_the_turn_waits_for_an_answer() {
        // A question card on screen means nothing is running behind it, so ⏳ still working is a lie
        // that repeats the same line every window until somebody answers.
        let box_ = sandbox();
        // four windows pass with the card on screen, then the answer ends the turn straight away
        let (surface, _agent) = ask_turn(&box_.dir, 2.4, 0.2).await;
        let notices = surface.bodies(PostKind::Notice);
        assert!(notices.is_empty(), "{notices:?}");
        assert!(
            surface
                .options
                .lock()
                .unwrap()
                .iter()
                .any(|(_, question)| question.contains("Choosing reference code format"))
        );
    }

    #[tokio::test]
    async fn the_heartbeat_comes_back_once_the_answer_is_in() {
        // The wait is not silence to report on, and it must not poison the clock either.
        let box_ = sandbox();
        let (surface, _agent) = ask_turn(&box_.dir, 0.3, 2.4).await;
        let notices = surface.bodies(PostKind::Notice);
        assert!(
            notices.iter().any(|body| body.contains("still working")),
            "{notices:?}"
        );
    }

    #[tokio::test]
    async fn a_timed_out_approval_leaves_nothing_waiting() {
        // The slot stayed in the table after the deadline, so every later read said a person was
        // still deciding: the heartbeat it gates would never come back.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let mut config = test_config(&box_.dir);
        config.set("approval", "timeout", json!(0.3));
        let agent = ChatAgent::new(config, "perm-timeout", surface.clone()).unwrap();
        agent.set_options(json!({"mode": {"currentValue": "default"}}));
        let frame = json!({"method": "select", "title": "Allow tool: write\nPath: /tmp/x.txt",
                           "options": ["Approve", "Deny"]});
        let answer = agent.on_dialog(frame).await;
        assert_eq!(answer, Some(json!({"cancelled": true}))); // a timeout denies
        assert!(agent.state().pending_perm.is_empty());
        assert_eq!(
            *surface.settled.lock().unwrap(),
            vec![(String::new(), true)]
        );
        assert!(!agent.waiting_on_person());
    }

    #[tokio::test]
    async fn the_heartbeat_counts_this_turn_not_the_session() {
        // `tools_used` is the session's lifetime total, so a turn that had done one thing reported
        // "94 tools" and read like work nobody had started.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(vec![
            tool_call("c1", "running tests", None, ""),
            message("done"),
        ]);
        *client.delays.lock().unwrap() = vec![0.0, 1.6];
        let agent = ChatAgent::new(
            quiet_config(&box_.dir, 0.01, 30.0),
            "per-turn",
            surface.clone(),
        )
        .unwrap();
        client.attach(&agent);
        agent.set_client(Some(client));
        agent.set_session_id("s");
        agent.state().tools_used = 94; // what earlier turns in this session spent
        agent.ask("halo", &[], 0, None).await.unwrap();
        let notices = surface.bodies(PostKind::Notice);
        assert!(!notices.is_empty(), "the heartbeat must still fire");
        assert!(!notices[0].contains("94 tools"), "{}", notices[0]);
        assert!(notices[0].contains("1 tool"), "{}", notices[0]);
    }

    // ------------------------------------------------- files and schedule markers

    #[tokio::test]
    async fn a_marked_file_is_sent_and_a_refused_one_is_named() {
        let box_ = sandbox();
        // the chat's cwd is the agent's configured `~`, which the sandbox points at its own home
        std::fs::write(crate::paths::home().join("note.png"), b"\x89PNG\r\n").unwrap();
        std::fs::write(crate::paths::home().join("big.bin"), vec![0u8; 64]).unwrap();
        let surface = FakeSurface::new();
        // a marker carries a path the agent can read; one outside the working directory is refused
        let note = crate::paths::home().join("note.png");
        let big = crate::paths::home().join("big.bin");
        let answer = format!(
            "ini filenya\n<<files: {}>>\n<<files: /etc/hostname | {}>>",
            note.display(),
            big.display()
        );
        let client = ScriptClient::scripted(vec![message(&answer)]);
        let agent = build(&box_.dir, surface.clone(), client);
        agent.ask("kirim filenya", &[], 0, None).await.unwrap();
        let sent = surface.files.lock().unwrap().clone();
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert!(
            sent.iter()
                .any(|(path, photo)| path.ends_with("note.png") && *photo)
        );
        assert!(sent.iter().any(|(path, _)| path.ends_with("big.bin")));
        // the marker never reaches the chat, and the refused path is named instead of vanishing
        assert!(!surface.texts().iter().any(|body| body.contains("<<files")));
        assert!(
            surface
                .notices
                .lock()
                .unwrap()
                .iter()
                .any(|body| body.contains("skipped a file")),
            "{:?}",
            surface.notices.lock().unwrap()
        );
    }

    #[tokio::test]
    async fn a_schedule_marker_becomes_a_proposal_nobody_has_created_yet() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(vec![message(
            "siap\n<<schedule: 0 7 * * * | ringkas repo semalam>>",
        )]);
        let agent = build(&box_.dir, surface.clone(), client);
        agent.ask("buat jadwal", &[], 0, None).await.unwrap();
        let offered = surface.schedules.lock().unwrap().clone();
        assert_eq!(offered.len(), 1, "{offered:?}");
        assert_eq!(offered[0].0, "ringkas-repo-semalam");
        assert_eq!(offered[0].2, "telegram");
        assert_eq!(offered[0].3, "ringkas repo semalam");
        assert_eq!(
            agent.pending_schedules(),
            vec!["ringkas-repo-semalam".to_string()]
        );
        assert!(
            !surface
                .texts()
                .iter()
                .any(|body| body.contains("<<schedule"))
        );
    }

    // ------------------------------------------------------ omp 19's whole form

    const FORM_HTML: &str = r#"
<form>
  <p>Sessions live in memory and are lost on restart.</p>
  <fieldset>
    <legend>Session store</legend>
    <label><input type="radio" name="store" value="sqlite" checked> SQLite: one file</label>
    <label><input type="radio" name="store" value="redis"> Redis: shared</label>
  </fieldset>
  <label>Session lifetime (days) <input type="number" name="ttl_days" value="30" min="1"></label>
  <p>Which extras?</p>
  <label><input type="checkbox" name="extras" value="ci"> CI</label>
  <label><input type="checkbox" name="extras" value="docs"> Docs</label>
  <input type="hidden" name="ticket" value="APP-1">
</form>
"#;

    /// One `form` request, answered card by card with the next of `answers`.
    async fn run_form(
        dir: &Path,
        html: &str,
        answers: Vec<Option<Value>>,
        timeout: f64,
    ) -> (Vec<Option<Value>>, Arc<FakeSurface>) {
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        *client.dialogs.lock().unwrap() = vec![json!({"method": "form", "id": "f1", "html": html})];
        let agent =
            ChatAgent::new(quiet_config(dir, 5.0, timeout), "test", surface.clone()).unwrap();
        client.attach(&agent);
        agent.set_client(Some(client.clone()));
        agent.set_session_id("s");
        let answerer = tokio::spawn({
            let agent = agent.clone();
            async move {
                for answer in answers {
                    for _ in 0..500 {
                        if agent.pending_ask().is_some() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    match answer {
                        None => {
                            agent.answer_ask(None, None, true).await.unwrap();
                        }
                        Some(Value::Number(number)) => {
                            let index = number.as_u64().unwrap_or(0) as usize;
                            agent.answer_ask(None, Some(index), false).await.unwrap();
                        }
                        Some(Value::String(text)) => {
                            agent.answer_ask(Some(&text), None, false).await.unwrap();
                        }
                        _ => {}
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        });
        agent.ask("choose", &[], 0, None).await.unwrap();
        answerer.await.unwrap();
        let bodies = client.bodies.lock().unwrap().clone();
        (bodies, surface)
    }

    #[tokio::test]
    async fn a_form_is_asked_card_by_card_and_submitted_as_data() {
        // omp 19 sent `form`, ompwire never answered, and the turn waited forever with nothing on
        // screen. Each control now reaches the chat as a card.
        let box_ = sandbox();
        let (bodies, surface) = run_form(
            &box_.dir,
            FORM_HTML,
            vec![Some(json!(1)), Some(json!("14")), Some(json!("ci, Docs"))],
            2.0,
        )
        .await;
        assert_eq!(
            bodies,
            vec![Some(json!({"data": {"ticket": "APP-1", "store": "redis",
                                       "ttl_days": 14, "extras": ["ci", "docs"]}}))]
        );
        let cards = surface.options.lock().unwrap().clone();
        assert_eq!(cards[0].0, vec!["SQLite: one file", "Redis: shared"]);
        assert!(cards[0].1.ends_with("Session store"), "{}", cards[0].1);
        assert!(
            cards[0].1.contains("Sessions live in memory"),
            "{}",
            cards[0].1
        );
        assert_eq!(cards[2].0, vec!["CI", "Docs"]);
    }

    #[tokio::test]
    async fn a_form_card_that_times_out_keeps_the_answers_already_given() {
        // A `timedOut` reply makes omp submit the presets only, dropping what was answered.
        let box_ = sandbox();
        let (bodies, _surface) = run_form(&box_.dir, FORM_HTML, vec![Some(json!(1))], 0.6).await;
        assert_eq!(
            bodies,
            vec![Some(json!({"data": {"ticket": "APP-1", "store": "redis",
                                       "ttl_days": 30, "extras": []}}))]
        );
    }

    #[tokio::test]
    async fn skipping_keeps_the_preset_and_other_text_answers_a_group() {
        let box_ = sandbox();
        let (bodies, _surface) = run_form(
            &box_.dir,
            FORM_HTML,
            vec![Some(json!("MySQL 8")), None, None],
            2.0,
        )
        .await;
        assert_eq!(
            bodies,
            vec![Some(json!({"data": {"ticket": "APP-1", "store": "MySQL 8",
                                       "ttl_days": 30, "extras": []}}))]
        );
    }

    #[tokio::test]
    async fn an_invalid_answer_is_asked_again_instead_of_failing_the_ask() {
        // omp fails the whole ask on a value it refuses, with no second round.
        let box_ = sandbox();
        let html =
            r#"<form><label>Days <input type="number" name="d" min="1" required></label></form>"#;
        let (bodies, surface) = run_form(
            &box_.dir,
            html,
            vec![Some(json!("0")), Some(json!("seven")), Some(json!("7"))],
            2.0,
        )
        .await;
        assert_eq!(bodies, vec![Some(json!({"data": {"d": 7}}))]);
        let cards = surface.options.lock().unwrap().clone();
        assert!(cards[1].1.contains("must be at least 1"), "{}", cards[1].1);
        assert!(cards[2].1.contains("enter a number"), "{}", cards[2].1);
    }

    #[tokio::test]
    async fn skipping_a_required_empty_field_reports_it_unanswered() {
        let box_ = sandbox();
        let html = r#"<form><label>Name <input name="who" required></label></form>"#;
        let (bodies, _surface) = run_form(&box_.dir, html, vec![None], 2.0).await;
        assert_eq!(
            bodies,
            vec![Some(json!({"cancelled": true, "timedOut": true}))]
        );
    }

    #[tokio::test]
    async fn booldeck_cards_answer_true_false_or_nothing() {
        let box_ = sandbox();
        let html = r#"<form><booldeck><card name="a"><p>Fix A?</p></card>
      <card name="b"><p>Fix B?</p></card><card name="c"><p>Fix C?</p></card></booldeck></form>"#;
        let (bodies, surface) = run_form(
            &box_.dir,
            html,
            vec![Some(json!(0)), Some(json!("no")), None],
            2.0,
        )
        .await;
        assert_eq!(bodies, vec![Some(json!({"data": {"a": true, "b": false}}))]);
        let cards = surface.options.lock().unwrap().clone();
        assert_eq!(
            cards[0],
            (
                vec!["Yes".to_string(), "No".to_string()],
                "Fix A?".to_string()
            )
        );
    }

    #[tokio::test]
    async fn a_timeout_on_a_required_empty_field_reports_it_unanswered() {
        let box_ = sandbox();
        let html = r#"<form><label>Name <input name="who" required></label></form>"#;
        let (bodies, _surface) = run_form(&box_.dir, html, vec![], 0.4).await;
        assert_eq!(
            bodies,
            vec![Some(json!({"cancelled": true, "timedOut": true}))]
        );
    }

    #[tokio::test]
    async fn omps_cancel_closes_the_open_card() {
        // /stop aborts the turn and omp withdraws the form with `cancel`; the card must close,
        // or the next message would be taken as the answer to a question nobody reads.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        *client.dialogs.lock().unwrap() =
            vec![json!({"method": "form", "id": "f1", "html": FORM_HTML})];
        let agent =
            ChatAgent::new(quiet_config(&box_.dir, 5.0, 30.0), "test", surface.clone()).unwrap();
        client.attach(&agent);
        agent.set_client(Some(client.clone()));
        agent.set_session_id("s");
        let canceller = tokio::spawn({
            let agent = agent.clone();
            async move {
                for _ in 0..500 {
                    if agent.pending_ask().is_some() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                assert!(
                    agent.pending_ask().is_some(),
                    "the card never reached the chat"
                );
                let reply = agent
                    .on_dialog(json!({"method": "cancel", "targetId": "f1"}))
                    .await;
                assert!(reply.is_none(), "a cancel is not answered");
            }
        });
        tokio::time::timeout(Duration::from_secs(5), agent.ask("x", &[], 0, None))
            .await
            .expect("the form must end once omp cancels it")
            .unwrap();
        canceller.await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(agent.pending_ask().is_none());
        assert_eq!(
            client.bodies.lock().unwrap().clone(),
            vec![Some(json!({"cancelled": true}))]
        );
        assert!(!surface.retired.lock().unwrap().is_empty());
    }

    // ------------------------------------------------------- what omp is started with

    /// The `--append-system-prompt` body of one agent's start command.
    fn appended_prompt(agent: &ChatAgent) -> String {
        let args = agent.connect_request("").args;
        let at = args
            .iter()
            .position(|arg| arg == "--append-system-prompt")
            .expect("the hint rides on the command line");
        args[at + 1].clone()
    }

    #[tokio::test]
    async fn chat_formatting_hint_is_forwarded_to_the_agent() {
        // without the hint the model writes commands inline; omp needs to be told
        let box_ = sandbox();
        let agent = build(
            &box_.dir,
            FakeSurface::new(),
            Arc::new(ScriptClient::default()),
        );
        let args = agent.connect_request("").args;
        let head: Vec<&str> = args[..2].iter().map(String::as_str).collect();
        assert_eq!(head, ["--mode", "rpc-ui"]);
        assert!(appended_prompt(&agent).contains("fenced blocks"));
    }

    #[tokio::test]
    async fn the_marker_protocol_is_always_described() {
        // there is no switch: an upgraded install keeps its old config prose, so the markers
        // cannot live there
        let box_ = sandbox();
        let mut config = test_config(&box_.dir);
        config.set("agent", "chat_format_hint", json!(""));
        let agent = ChatAgent::new(config, "test", FakeSurface::new()).unwrap();
        let hint = appended_prompt(&agent);
        assert!(
            hint.contains("<<file:") && hint.contains("<<options:"),
            "{hint}"
        );
    }

    #[tokio::test]
    async fn plan_mode_starts_the_agent_asking_before_every_tool() {
        // plan mode only reads: every call must come through the approval hook to be refused
        let box_ = sandbox();
        let agent = build(
            &box_.dir,
            FakeSurface::new(),
            Arc::new(ScriptClient::default()),
        );
        let asked = |agent: &ChatAgent| {
            agent
                .connect_request("")
                .args
                .contains(&"--approval-mode=always-ask".to_string())
        };
        assert!(!asked(&agent));
        agent.store().set_pref("test", "mode", "plan").unwrap();
        agent.set_options(json!({}));
        assert!(asked(&agent));
    }

    #[tokio::test]
    async fn a_leftover_enabled_key_cannot_turn_attachments_off() {
        // there is no switch: a config written before the key was removed still sends files
        let box_ = sandbox();
        let work = box_.dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let chart = work.join("chart.png");
        std::fs::write(&chart, vec![b'x'; 64]).unwrap();
        let target = box_.dir.join("config.toml");
        std::fs::write(
            &target,
            format!(
                "[agent]\ncwd = \"{}\"\n[files]\nenabled = false\nmax_mb = 20\n\
                 [session]\nstore = \"{}\"\n",
                work.display(),
                box_.dir.join("sessions.db").display()
            ),
        )
        .unwrap();
        let config = crate::config::load_config(Some(&target)).unwrap();
        assert!(
            !config.bool("files", "enabled", true),
            "the old key is still read from the file"
        );

        let surface = FakeSurface::new();
        let agent = ChatAgent::new(config, "test", surface.clone()).unwrap();
        agent
            .deliver_files(&format!("<<file: {}>>", chart.display()))
            .await;

        let sent = surface.files.lock().unwrap().clone();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].1, "a png goes as a photo");
    }

    // ------------------------------------- the idle sweep (test_idle_eviction.py)

    /// An agent whose last visible frame is `age` seconds old, with nothing running.
    fn aged(dir: &Path, client: Arc<ScriptClient>, age: f64) -> Arc<ChatAgent> {
        let agent = build(dir, FakeSurface::new(), client);
        agent.state().last_used = wall_now() - age;
        agent
    }

    #[tokio::test]
    async fn a_stopped_process_takes_its_model_list_with_it() {
        // omp reads its model roster at startup. The picker kept the first list for the chat's
        // life, so a model a provider added never showed in /model, not even after /kill: only a
        // gateway restart dropped it.
        let box_ = sandbox();
        let old = Arc::new(ScriptClient::default());
        *old.models.lock().unwrap() = vec![json!({"provider": "ollama-cloud", "id": "glm-5.2"})];
        let agent = build(&box_.dir, FakeSurface::new(), old);
        agent.refresh_options(None).await;
        assert_eq!(agent.state().models.len(), 1);

        agent.stop_process().await.unwrap();
        let new = Arc::new(ScriptClient::default());
        *new.models.lock().unwrap() = vec![
            json!({"provider": "ollama-cloud", "id": "glm-5.2"}),
            json!({"provider": "ollama-cloud", "id": "deepseek-v4.2-flash"}),
        ];
        agent.set_client(Some(new));
        agent.refresh_options(None).await;
        let ids: Vec<String> = agent
            .state()
            .models
            .iter()
            .map(|m| m["id"].as_str().unwrap_or("").to_string())
            .collect();
        assert_eq!(
            ids,
            ["glm-5.2", "deepseek-v4.2-flash"],
            "the new process is asked again"
        );
    }

    #[tokio::test]
    async fn a_model_refresh_waits_for_the_running_turn() {
        let box_ = sandbox();
        let agent = build(
            &box_.dir,
            FakeSurface::new(),
            Arc::new(ScriptClient::default()),
        );
        agent.set_busy(true);
        let error = agent.reload_models().await.unwrap_err();
        assert!(
            error.to_string().contains("turn is still running"),
            "{error}"
        );
        assert!(agent.has_client(), "the running process is left alone");
    }

    #[test]
    fn a_genuinely_idle_agent_is_evicted() {
        let box_ = sandbox();
        let agent = aged(&box_.dir, Arc::new(ScriptClient::default()), 120.0);
        assert!(
            agent.idle_expired(60.0),
            "an idle agent must still be reclaimed"
        );
        assert!(!agent.idle_expired(600.0), "not before its timeout");
    }

    #[tokio::test]
    async fn an_agents_own_run_is_not_evicted() {
        // The bug: `busy` is False during a run omp started itself, and the sweep killed it.
        let box_ = sandbox();
        let agent = aged(&box_.dir, Arc::new(ScriptClient::default()), 120.0);
        agent.open_idle_run();
        assert!(agent.working());
        assert!(!agent.idle_expired(60.0));
    }

    #[tokio::test]
    async fn a_pending_wait_is_not_evicted() {
        // Background work the agent is waiting on counts as working, not as idle.
        let box_ = sandbox();
        let agent = aged(&box_.dir, Arc::new(ScriptClient::default()), 120.0);
        let parked = tokio::spawn(std::future::pending::<()>());
        agent.state().pending_wait = Some(parked);
        assert!(agent.working());
        assert!(!agent.idle_expired(60.0));
    }

    #[test]
    fn a_working_agent_is_not_evicted_however_old_the_last_message() {
        // Even a turn the person started long ago must survive while it is still running.
        let box_ = sandbox();
        let agent = aged(&box_.dir, Arc::new(ScriptClient::default()), 9999.0);
        agent.set_busy(true);
        assert!(!agent.idle_expired(60.0));
    }

    #[test]
    fn both_workers_judge_working_not_busy() {
        // WhatsApp carried the identical line; neither transport may keep its own copy of the bug.
        for (name, source) in [
            ("telegram", include_str!("telegram.rs")),
            ("whatsapp", include_str!("whatsapp.rs")),
        ] {
            assert!(
                source.contains("agent.idle_expired("),
                "{name} no longer asks the agent whether it is idle"
            );
            assert!(
                !source.contains("agent.working()"),
                "{name} keeps its own working check instead of the shared one"
            );
        }
    }

    // ------------------------------------- the terminal streams (test_cli_surface.py)

    #[tokio::test]
    async fn the_answer_is_streamed_as_it_arrives_and_markers_never_show() {
        // A terminal has no rate limit: text is printed piece by piece, not per segment, and a
        // half-written `<<options:>>` marker is held back instead of flashing in the output.
        let box_ = sandbox();
        let surface = Arc::new(FakeSurface {
            label: "test".to_string(),
            limit: 4000,
            streams: true,
            ..FakeSurface::default()
        });
        let client = ScriptClient::scripted(vec![
            message("satu "),
            message("dua "),
            tool_call("t1", "ls", None, "ls"),
            tool_progress("t1", "x", "completed"),
            message("tiga\n<<options: a | "),
            message("b>>\nempat"),
        ]);
        let agent = build(&box_.dir, surface.clone(), client);
        agent.ask("halo", &[], 0, None).await.unwrap();
        flush(&agent).await;

        let texts = surface.texts();
        assert!(
            texts.len() >= 3,
            "pieces, not one block per segment: {texts:?}"
        );
        assert_eq!(texts[0].trim(), "satu");
        let everything = surface.everything();
        assert!(
            !everything
                .iter()
                .any(|body| body.contains("<<") || body.contains("options:")),
            "a marker must never reach the terminal: {everything:?}"
        );
        let joined = texts.join("");
        assert!(joined.contains("satu dua"), "{joined:?}");
        assert!(
            joined.contains("tiga") && joined.contains("empat"),
            "{joined:?}"
        );
        let tool = everything
            .iter()
            .position(|body| body.starts_with("trace "))
            .expect("the tool card was printed");
        let before = everything[..tool].join("");
        let after = everything[tool + 1..].join("");
        assert!(before.contains("satu dua"), "{everything:?}");
        assert!(after.contains("tiga"), "{everything:?}");
        // the options card still carried the question the marker held
        assert_eq!(surface.options.lock().unwrap().clone()[0].0, vec!["a", "b"]);
    }

    // ------------------------------------- ask flow (test_ask_flow.py)

    #[tokio::test]
    async fn marker_options_carry_their_question_onto_the_card() {
        // The card said "pick an answer", and the question was somewhere up the chat.
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![message("Two ways.\n\nWhich one?\n<<options: a | b>>")],
            false,
            false,
        )
        .await;
        let cards = surface.options.lock().unwrap().clone();
        assert_eq!(cards.len(), 1, "{cards:?}");
        assert_eq!(cards[0].0, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(cards[0].1, "Which one?");
    }

    #[tokio::test]
    async fn a_frame_of_the_agents_own_run_during_a_prompts_hand_over_is_not_lost() {
        // The person writes while the agent's own run streams; omp queues the prompt behind that
        // run, so the run's last frames arrive while ask() is already under way. Those frames
        // belong to the old run: the prompt's answer must not be glued to them or dropped.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        let agent = build(&box_.dir, surface.clone(), client.clone());
        agent.on_update(agent_start()).await;
        agent.on_update(message("awal job")).await;
        flush(&agent).await;
        *client.hook.lock().unwrap() = Some(Arc::new({
            let client = client.clone();
            move || {
                let client = client.clone();
                Box::pin(async move {
                    for frame in [
                        message(" ekor job"),
                        tool_call("bg2", "echo tail", None, "echo tail"),
                        tool_progress("bg2", "", "completed"),
                        agent_end(),
                        agent_start(),
                        message("jawaban baru"),
                        agent_end(),
                    ] {
                        client.emit(frame).await;
                    }
                })
            }
        }));
        agent.ask("pesan berikutnya", &[], 0, None).await.unwrap();
        flush(&agent).await;
        let texts = surface.texts();
        assert_eq!(
            texts.last().map(String::as_str),
            Some("jawaban baru"),
            "{texts:?}"
        );
        assert!(
            texts[..texts.len() - 1]
                .iter()
                .any(|body| body.contains("ekor job")),
            "{texts:?}"
        );
        assert!(
            surface
                .everything()
                .iter()
                .any(|body| body.contains("tail")),
            "{:?}",
            surface.everything()
        );
        assert!(agent.state().idle_run.is_none(), "the old run is closed");
    }

    #[tokio::test]
    async fn an_answer_telegram_times_out_on_does_not_leave_the_chat_deaf() {
        // personal-agent-bot, 2026-12-11 07:53: the answer timed out three times, `busy` stayed
        // True, and the run the agent then started on its own fed a queue nobody read.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        surface.fail_text.store(true, Ordering::SeqCst);
        let client = ScriptClient::scripted(vec![message("jawaban hilang")]);
        let agent = build(&box_.dir, surface.clone(), client);
        agent.ask("plan dong", &[], 0, None).await.unwrap();
        assert!(!agent.busy(), "a turn whose answer was lost is still over");
        assert!(
            surface
                .notices
                .lock()
                .unwrap()
                .iter()
                .any(|body| body.contains("did not reach the chat")),
            "the loss is said: {:?}",
            surface.notices.lock().unwrap()
        );
        surface.fail_text.store(false, Ordering::SeqCst);
        agent.on_update(agent_start()).await;
        agent.on_update(message("hasil job")).await;
        agent.on_update(agent_end()).await;
        flush(&agent).await;
        assert!(
            surface
                .texts()
                .iter()
                .any(|body| body.contains("hasil job")),
            "the agent's next run still posts: {:?}",
            surface.texts()
        );
    }

    // ------------------------------- a background job omp no longer owns

    #[tokio::test]
    async fn a_background_job_that_left_omps_list_stops_ticking_running() {
        // Live: a card read "GateFix · running · 1h31m" hours after the gateway restart had killed
        // the job, because only a frame omp never sent could close it.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(Vec::new());
        let agent = build(&box_.dir, surface.clone(), client);
        let now = Arc::new(Mutex::new(0.0_f64));
        agent.set_clock({
            let now = now.clone();
            Arc::new(move || *now.lock().unwrap())
        });
        // the ticker parks here: this test moves the clock itself
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        agent.set_sleep({
            let gate = gate.clone();
            Arc::new(move |_seconds| {
                let gate = gate.clone();
                Box::pin(async move {
                    if let Ok(permit) = gate.acquire().await {
                        permit.forget();
                    }
                })
            })
        });
        let (start, _progress) = background_frames("./build.sh");
        for frame in &start {
            agent.on_update(frame.clone()).await;
        }
        flush(&agent).await;
        let key = "background:call_1|fc_call_1".to_string();
        let opened: Vec<String> = surface
            .cards
            .lock()
            .unwrap()
            .iter()
            .filter(|(card_key, _)| *card_key == key)
            .map(|(_, body)| body.clone())
            .collect();
        assert_eq!(opened.len(), 1, "{opened:?}");
        assert!(opened[0].contains("bg_1 · running · 0s"), "{}", opened[0]);

        *now.lock().unwrap() = 5_460.0; // 1h31m later
        // omp says nothing is left: no run, no background job, no subagent
        agent
            .on_update(Update {
                kind: "session_settled".into(),
                session_id: "s".into(),
                raw: json!({}),
            })
            .await;
        flush(&agent).await;
        let closed: Vec<String> = surface
            .cards
            .lock()
            .unwrap()
            .iter()
            .filter(|(card_key, _)| *card_key == key)
            .map(|(_, body)| body.clone())
            .collect();
        assert_eq!(
            closed.len(),
            2,
            "the card closed instead of ticking: {closed:?}"
        );
        assert!(closed[1].contains("bg_1 · done · 1h31m"), "{}", closed[1]);
        assert!(
            agent.state().background.is_empty(),
            "a closed job is forgotten"
        );
    }

    #[tokio::test]
    async fn a_background_job_whose_omp_died_is_closed_as_aborted() {
        // A gateway restart takes the process the job ran in with it; nothing will report it again.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(Vec::new());
        let agent = build(&box_.dir, surface.clone(), client.clone());
        agent.set_sleep(Arc::new(|_seconds| {
            Box::pin(async { tokio::task::yield_now().await })
        }));
        let (start, _progress) = background_frames("./build.sh");
        for frame in &start {
            agent.on_update(frame.clone()).await;
        }
        client.alive.store(false, Ordering::SeqCst);
        agent.join_background().await;
        flush(&agent).await;
        let bodies: Vec<String> = surface
            .cards
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, _)| key == "background:call_1|fc_call_1")
            .map(|(_, body)| body.clone())
            .collect();
        assert!(
            bodies.last().unwrap().contains("bg_1 · aborted"),
            "{bodies:?}"
        );
        assert!(agent.state().background.is_empty(), "{bodies:?}");
    }
}
