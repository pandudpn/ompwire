//! The platform-neutral agent engine: one `ChatAgent` per conversation.
//!
//! This module owns everything a turn needs that is not platform I/O: the omp RPC subprocess and
//! its session, the drain of updates into traces, the pacing of outgoing messages, permission
//! asking, schedules, files and usage. A platform implements [`Surface`] and gets a working agent;
//! nothing here knows Telegram.
//!
//! A `ChatAgent` is shared: the transport's message handler, its callback handlers and the agent's
//! own background tasks (job polls, the quiet heartbeat, the run omp starts on its own) all hold
//! the same `Arc<ChatAgent>`, so every field lives behind a lock and every method takes `&self`.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use crate::config::Config;
use crate::rpc::{AgentError, Update};
use crate::schedules::Proposal;
use crate::store::SessionStore;
use crate::tg_html::{AdvisorNote, BackgroundJob, JobCard, PlanItem, ToolTrace};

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
/// The turn a restart cut off, wrapped as the next prompt. `{prompt}` is replaced.
pub const RESUME_PROMPT: &str = "The chat gateway restarted while you were working on the request \
below, and your previous turn was cut off. Everything you did before the cut is in this session's \
history. Check what is already done, do not repeat finished steps, and finish the request.\n\n\
Original request:\n{prompt}";
/// Credentials the harness runs on; the agent must not be able to print them.
pub const HARNESS_SECRETS: [&str; 3] = ["TELEGRAM_BOT_TOKEN", "HONCHO_API_KEY", "OMPWIRE_HONCHO_API_KEY"];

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

    /// A guard for the surface that spawns its own loop and can abort it.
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

/// The agent process as the engine drives it. `rpc::AgentClient` implements it; tests script one.
#[async_trait]
pub trait AgentConn: Send + Sync {
    fn alive(&self) -> bool;

    /// Whether omp accepted a subagent subscription; when it did, job cards cover a `task` call.
    fn subagent_frames(&self) -> bool {
        false
    }

    async fn state(&self) -> Result<Value, AgentError>;
    async fn models(&self) -> Result<Vec<Value>, AgentError> {
        Err(AgentError::Failed("this client has no model list".into()))
    }
    async fn thinking_levels(&self) -> Result<Vec<String>, AgentError> {
        Err(AgentError::Failed("this client has no thinking levels".into()))
    }
    async fn set_model(&self, provider: &str, model_id: &str) -> Result<Value, AgentError>;
    async fn set_thinking(&self, level: &str) -> Result<(), AgentError>;
    async fn new_session(&self) -> Result<String, AgentError>;
    async fn fork(&self) -> Result<String, AgentError>;
    async fn compact(&self, instructions: &str) -> Result<Value, AgentError>;
    async fn abort(&self);
    /// Inject a message into the running turn: ("injected" | "promptRequired" | "failed", reason).
    async fn steer(&self, text: &str, images: Vec<Value>, timeout: Duration) -> (String, String);
    /// Queue a message to run after the current turn: same outcomes as `steer`.
    async fn follow_up(&self, text: &str, images: Vec<Value>, timeout: Duration)
    -> (String, String);
    async fn session_stats(&self) -> Result<Value, AgentError>;
    async fn set_session_name(&self, name: &str) -> Result<(), AgentError>;
    async fn export_html(&self, path: &str) -> Result<String, AgentError>;
    async fn btw(&self, question: &str) -> Result<Value, AgentError>;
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

/// A clock the engine reads time from; tests replace it.
pub type ClockFn = Arc<dyn Fn() -> f64 + Send + Sync>;
/// A sleep the engine waits on; tests replace it.
pub type SleepFn =
    Arc<dyn Fn(f64) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// One chat's omp agent: subprocess, session id, queue and counters.
pub struct ChatAgent {
    config: Config,
    key: String,
    surface: Arc<dyn Surface>,
    label: String,
    shared: bool,
}

impl ChatAgent {
    /// A chat's agent. `shared` marks a group or a channel, where other people read it.
    pub fn new(
        config: Config,
        key: impl Into<String>,
        surface: Arc<dyn Surface>,
    ) -> anyhow::Result<Arc<ChatAgent>> {
        todo!()
    }

    pub fn shared(
        config: Config,
        key: impl Into<String>,
        surface: Arc<dyn Surface>,
    ) -> anyhow::Result<Arc<ChatAgent>> {
        todo!()
    }

    pub fn key(&self) -> &str {
        todo!()
    }

    pub fn label(&self) -> &str {
        todo!()
    }

    pub fn config(&self) -> &Config {
        todo!()
    }

    pub fn surface(&self) -> &Arc<dyn Surface> {
        todo!()
    }

    pub fn store(&self) -> &SessionStore {
        todo!()
    }

    pub fn session_id(&self) -> String {
        todo!()
    }

    pub fn set_session_id(&self, session_id: impl Into<String>) {
        todo!()
    }

    pub fn cwd(&self) -> String {
        todo!()
    }

    pub fn set_cwd(&self, cwd: impl Into<String>) {
        todo!()
    }

    pub fn agent_version(&self) -> String {
        todo!()
    }

    pub fn info(&self) -> Value {
        todo!()
    }

    pub fn turns(&self) -> i64 {
        todo!()
    }

    pub fn tools_used(&self) -> i64 {
        todo!()
    }

    pub fn started_at(&self) -> f64 {
        todo!()
    }

    pub fn last_used(&self) -> f64 {
        todo!()
    }

    pub fn busy(&self) -> bool {
        todo!()
    }

    pub fn set_busy(&self, busy: bool) {
        todo!()
    }

    /// Something of the agent's own is running right now, whoever started it.
    pub fn working(&self) -> bool {
        todo!()
    }

    pub fn yolo(&self) -> bool {
        todo!()
    }

    /// ompwire's own mode (`default` | `plan`).
    pub fn mode(&self) -> String {
        todo!()
    }

    pub fn verbose(&self) -> bool {
        todo!()
    }

    pub fn reasoning(&self) -> bool {
        todo!()
    }

    pub fn advisor(&self) -> bool {
        todo!()
    }

    pub fn context(&self) -> ContextUsage {
        todo!()
    }

    /// The agent's choices in one shape for every picker (`model`, `thinking`, `mode`).
    pub fn options(&self) -> Value {
        todo!()
    }

    pub fn set_options(&self, options: Value) {
        todo!()
    }

    /// "", "pending" or "revise".
    pub fn plan_review(&self) -> String {
        todo!()
    }

    pub fn pending_ask(&self) -> Option<PendingAsk> {
        todo!()
    }

    pub fn pending_options(&self) -> Vec<String> {
        todo!()
    }

    pub fn set_pending_options(&self, options: Vec<String>) {
        todo!()
    }

    /// Proposals an agent offered and nobody has created or dropped yet.
    pub fn pending_schedules(&self) -> Vec<String> {
        todo!()
    }

    pub fn take_pending_schedule(&self, name: &str) -> Option<Proposal> {
        todo!()
    }

    /// What a message means while a turn runs: steer | followup | queue.
    pub fn busy_mode(&self) -> String {
        todo!()
    }

    pub fn set_busy_mode(&self, value: &str) -> anyhow::Result<String> {
        todo!()
    }

    /// Turn the tool trace, the reasoning or the advisor on or off for this chat only.
    pub fn set_display(&self, display: Display, on: bool) {
        todo!()
    }

    pub fn has_client(&self) -> bool {
        todo!()
    }

    pub fn client(&self) -> Option<Arc<dyn AgentConn>> {
        todo!()
    }

    pub fn set_client(&self, client: Option<Arc<dyn AgentConn>>) {
        todo!()
    }

    // ------------------------------------------------------------------ lifecycle

    pub async fn ensure(&self) -> anyhow::Result<()> {
        todo!()
    }

    pub async fn ask(
        &self,
        text: &str,
        images: &[Value],
        resumes: i64,
        record: Option<&str>,
    ) -> anyhow::Result<String> {
        todo!()
    }

    /// `/stop`: the running turn, and every bash job and subagent the session left running.
    pub async fn cancel(&self) -> anyhow::Result<bool> {
        todo!()
    }

    pub async fn steer(&self, text: &str, images: &[Value]) -> (String, String) {
        todo!()
    }

    pub async fn follow_up(&self, text: &str, images: &[Value]) -> (String, String) {
        todo!()
    }

    pub async fn stop_process(&self) -> anyhow::Result<()> {
        todo!()
    }

    pub async fn shutdown(&self) -> anyhow::Result<()> {
        todo!()
    }

    pub async fn respawn(&self, yolo: bool) -> anyhow::Result<()> {
        todo!()
    }

    pub async fn new_session(&self) -> anyhow::Result<String> {
        todo!()
    }

    pub async fn load(&self, session_id: &str) -> anyhow::Result<()> {
        todo!()
    }

    pub async fn fork(&self) -> anyhow::Result<String> {
        todo!()
    }

    pub async fn compact(&self) -> anyhow::Result<Value> {
        todo!()
    }

    pub async fn handoff(&self, instructions: &str) -> anyhow::Result<Value> {
        todo!()
    }

    pub async fn rename(&self, name: &str) -> anyhow::Result<()> {
        todo!()
    }

    pub async fn session_stats(&self) -> anyhow::Result<Value> {
        todo!()
    }

    pub async fn export_html(&self) -> anyhow::Result<std::path::PathBuf> {
        todo!()
    }

    pub async fn btw(&self, question: &str) -> anyhow::Result<String> {
        todo!()
    }

    pub fn list_sessions(&self) -> Vec<crate::omp_sessions::SessionListing> {
        todo!()
    }

    pub async fn set_option(&self, config_id: &str, value: &str) -> anyhow::Result<Value> {
        todo!()
    }

    /// The agent offered answers; the surface turns them into buttons.
    pub async fn offer_options(&self, options: &[String], question: &str) -> anyhow::Result<()> {
        todo!()
    }

    /// A marker is a proposal: nothing is installed until a button is pressed.
    pub async fn offer_schedules(&self, proposals: &[Proposal]) -> anyhow::Result<()> {
        todo!()
    }

    /// Upload the files the agent marked, and say what was dropped.
    pub async fn deliver_files(&self, raw: &str) -> anyhow::Result<()> {
        todo!()
    }

    /// Consume a chat answer for the open ask question. True when it was ours to take.
    pub async fn answer_ask(
        &self,
        text: Option<&str>,
        option_index: Option<usize>,
        skip: bool,
    ) -> anyhow::Result<bool> {
        todo!()
    }

    /// Record the user's choice, then let the surface rewrite the prompt into the decision.
    pub async fn answer_permission(&self, token: &str, index: usize) -> Option<String> {
        todo!()
    }

    pub async fn schedule_run(&self, name: &str) -> anyhow::Result<()> {
        todo!()
    }

    pub async fn schedule_remove(&self, name: &str) -> anyhow::Result<()> {
        todo!()
    }

    pub async fn schedule_create(&self, name: &str) -> anyhow::Result<()> {
        todo!()
    }

    /// The person ended this turn on purpose; a restart must not bring it back.
    pub fn forget_turn(&self) {
        todo!()
    }

    // ------------------------------------------------------------------ seams

    /// One frame from the agent, in the order the reader saw it.
    pub async fn on_update(&self, update: Update) {
        todo!()
    }

    /// A dialog the agent opened (an approval, an ask form); `None` answers "cancelled".
    pub async fn on_dialog(&self, frame: Value) -> Option<Value> {
        todo!()
    }

    /// Replace the engine's clock (tests only).
    pub fn set_clock(&self, clock: ClockFn) {
        todo!()
    }

    /// Replace the engine's sleep (tests only).
    pub fn set_sleep(&self, sleep: SleepFn) {
        todo!()
    }
}

// Re-exported so a surface implements one trait from one place.
pub use crate::tg_html::{background_trace, job_action, job_details, job_duration, job_line,
                         job_row, job_status, job_usage, group_totals, severity_mark, tool_name,
                         PlanItem as TodoItem};
