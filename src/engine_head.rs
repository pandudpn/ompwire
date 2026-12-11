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
use crate::rpc::{AgentError, Update};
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

pub type Connector =
    Arc<dyn Fn(ConnectRequest) -> Pin<Box<dyn Future<Output = anyhow::Result<Arc<dyn AgentConn>>> + Send>> + Send + Sync>;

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

/// A clock the engine reads time from; a test replaces it so a minute of throttling costs one line.
pub type ClockFn = Arc<dyn Fn() -> f64 + Send + Sync>;
/// A sleep the engine waits on; a test replaces it so a recheck loop does not wait.
pub type SleepFn = Arc<dyn Fn(f64) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

mod helpers;
pub use helpers::*;
