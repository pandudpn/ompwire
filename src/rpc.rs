//! omp's RPC-UI mode (`omp --mode rpc-ui`) over stdio, shaped for the engine.
//!
//! omp's RPC protocol is newline-delimited JSON, not JSON-RPC: commands carry an `id`, replies
//! come back as `{"type": "response", "id", "command", "success", "data"|"error"}`, and
//! everything else is an event frame. Facts this module relies on, measured against omp 18.12.6:
//!
//! ```text
//! ready                       first frame; advertises protocol v2 (chunked frames)
//! prompt                      acknowledged on admission; `prompt_result` with the same id ends it
//! steer                       queued into the running turn; `queue_update` shows it, then empties
//! abort                       ends the run; its prompt_result says status "aborted"
//! extension_ui_request        approvals arrive as `select`; the ask tool's HTML form as `form`
//!                             (omp 19), answered with `data`; `cancel` withdraws an open one
//! --resume <sessionId>        reopens a transcript written by an earlier process
//! get_state                   sessionId, sessionFile, contextUsage, todoPhases, model, thinking
//! ```
//!
//! The engine renders `Update` kinds (agent_message_chunk, tool_call, plan, config_option_update)
//! that predate this transport, so the client translates RPC events into them. The context window
//! is not an event here: the engine reads it from get_state. Everything protocol-specific stays in
//! this file.
//!
//! A plain `--mode rpc-ui` reads the agent's own `mcp.json`, so MCP servers are omp's business
//! here: the lazy hub starts what a turn calls instead of every server per chat.

use std::collections::HashMap;
use std::io;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use futures::FutureExt;
use futures::future::BoxFuture;
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc;
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tracing::warn;

pub const PROTOCOL_VERSION: i64 = 2;

/// omp's ask/approval dialogs. An approval is a `select` whose options carry exactly these.
pub const APPROVE: &str = "Approve";
pub const DENY: &str = "Deny";

#[derive(Debug, Clone, thiserror::Error)]
pub enum AgentError {
    #[error("agent command not found: {0}")]
    NotFound(String),
    #[error("{0}")]
    Timeout(String),
    #[error("{0}")]
    Failed(String),
    #[error("{0}")]
    Exited(String),
}

impl AgentError {
    /// The agent stayed silent past the deadline; ompwire gave up on it, the agent did not die.
    pub fn is_timeout(&self) -> bool {
        matches!(self, AgentError::Timeout(_))
    }
}

/// One event from the agent, in the shape the engine renders.
#[derive(Clone, Debug, Default)]
pub struct Update {
    pub kind: String,
    pub session_id: String,
    pub raw: Value,
}

impl Update {
    pub fn text(&self) -> String {
        if matches!(
            self.kind.as_str(),
            "agent_message_chunk" | "agent_thought_chunk"
        ) {
            let content = get(&self.raw, "content");
            if opt_text(get(content, "type")) == "text" {
                return opt_text(get(content, "text"));
            }
        }
        String::new()
    }
}

#[derive(Clone, Debug, Default)]
pub struct PromptResult {
    pub stop_reason: String,
    pub usage: Value,
    pub text: String,
    pub updates: Vec<Update>,
}

/// A dialog the agent opens (an approval, an ask); returns the `extension_ui_response` body.
pub type DialogFn = Arc<dyn Fn(Value) -> BoxFuture<'static, Option<Value>> + Send + Sync>;

#[derive(Clone, Debug)]
pub struct ClientOptions {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// `Some` replaces the child's environment entirely, as Python's `env=` did.
    pub env: Option<HashMap<String, String>>,
    pub startup_timeout: Duration,
}

impl Default for ClientOptions {
    fn default() -> Self {
        ClientOptions {
            command: "omp".into(),
            args: vec!["--mode".into(), "rpc-ui".into()],
            cwd: None,
            env: None,
            startup_timeout: Duration::from_secs(60),
        }
    }
}

impl ClientOptions {
    pub fn new() -> Self {
        Self::default()
    }
}

/// The prompt currently running and what it collected.
struct Turn {
    id: String,
    updates: Vec<Update>,
    text: String,
    usage: Value,
    output: bool,
    local: bool,
    done: bool,
    status: String,
    error: String,
    signal: Option<oneshot::Sender<()>>,
}

impl Turn {
    fn new(id: String, signal: oneshot::Sender<()>) -> Turn {
        Turn {
            id,
            updates: Vec::new(),
            text: String::new(),
            usage: Value::Object(Map::new()),
            output: false,
            local: false,
            done: false,
            status: String::new(),
            error: String::new(),
            signal: Some(signal),
        }
    }

    fn mark_done(&mut self) {
        self.done = true;
        if let Some(signal) = self.signal.take() {
            let _ = signal.send(());
        }
    }

    fn finish(&mut self, status: &str, error: String) {
        self.status = status.to_string();
        self.error = error;
        self.mark_done();
    }

    fn push(&mut self, update: &Update) {
        self.updates.push(update.clone());
        if update.kind == "agent_message_chunk" {
            self.text.push_str(&update.text());
        }
    }
}

struct Inner {
    options: ClientOptions,
    child: Mutex<Option<Child>>,
    stdin: AsyncMutex<Option<ChildStdin>>,
    pending: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    chunks: Mutex<HashMap<String, Vec<String>>>,
    next_id: AtomicU64,
    stderr_tail: Mutex<Vec<String>>,
    last_activity: Mutex<Instant>,
    ready: tokio::sync::Notify,
    ready_seen: AtomicBool,
    turn: Mutex<Option<Turn>>,
    session_id: Mutex<String>,
    session_file: Mutex<String>,
    dialog: Mutex<Option<DialogFn>>,
    updates_tx: Mutex<Option<mpsc::UnboundedSender<Update>>>,
    updates_rx: Mutex<Option<mpsc::UnboundedReceiver<Update>>>,
    /// set by start(): omp accepted the subagent subscription, so job frames will come
    subagent_frames: AtomicBool,
    /// the arguments of `async` tool calls by call id, from their start frame until their end
    async_args: Mutex<HashMap<String, Value>>,
    /// true once a spawn finished its startup handshake; reset by close() so a later request
    /// starts a fresh process, the way Python's `_proc = None` did
    started: AtomicBool,
    /// serialises the spawn+ready handshake without holding anything close() needs
    start_lock: AsyncMutex<()>,
    /// bumped per spawn: a reader from a closed process must not touch the next one's state
    generation: AtomicU64,
}

impl Drop for Inner {
    fn drop(&mut self) {
        // A client dropped without close() must not leave an agent process behind.
        if let Ok(mut guard) = self.child.lock()
            && let Some(child) = guard.as_mut()
        {
            let _ = child.start_kill();
        }
    }
}

/// One `omp --mode rpc-ui` process: one session, its pipes, pending commands and callbacks.
#[derive(Clone)]
pub struct AgentClient {
    inner: Arc<Inner>,
}

impl AgentClient {
    pub fn new(options: ClientOptions) -> AgentClient {
        let (tx, rx) = mpsc::unbounded_channel();
        AgentClient {
            inner: Arc::new(Inner {
                options,
                child: Mutex::new(None),
                stdin: AsyncMutex::new(None),
                pending: Mutex::new(HashMap::new()),
                chunks: Mutex::new(HashMap::new()),
                next_id: AtomicU64::new(0),
                stderr_tail: Mutex::new(Vec::new()),
                last_activity: Mutex::new(Instant::now()),
                ready: tokio::sync::Notify::new(),
                ready_seen: AtomicBool::new(false),
                turn: Mutex::new(None),
                session_id: Mutex::new(String::new()),
                session_file: Mutex::new(String::new()),
                dialog: Mutex::new(None),
                updates_tx: Mutex::new(Some(tx)),
                updates_rx: Mutex::new(Some(rx)),
                subagent_frames: AtomicBool::new(false),
                async_args: Mutex::new(HashMap::new()),
                started: AtomicBool::new(false),
                start_lock: AsyncMutex::new(()),
                generation: AtomicU64::new(0),
            }),
        }
    }

    /// The stream of events, in the order the agent produced them. Taken once: a second call
    /// returns a closed receiver.
    pub fn updates(&self) -> mpsc::UnboundedReceiver<Update> {
        if let Some(receiver) = self.inner.updates_rx.lock().unwrap().take() {
            return receiver;
        }
        let (_tx, rx) = mpsc::unbounded_channel();
        rx
    }

    pub fn set_dialog_handler(&self, handler: DialogFn) {
        *self.inner.dialog.lock().unwrap() = Some(handler);
    }

    pub fn subagent_frames(&self) -> bool {
        self.inner.subagent_frames.load(Ordering::SeqCst)
    }

    pub fn session_id(&self) -> String {
        self.inner.session_id.lock().unwrap().clone()
    }

    pub fn session_file(&self) -> String {
        self.inner.session_file.lock().unwrap().clone()
    }

    pub fn alive(&self) -> bool {
        let mut guard = self.inner.child.lock().unwrap();
        match guard.as_mut() {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        }
    }

    // ---------------------------------------------------------------- process

    pub async fn start(&self) -> Result<(), AgentError> {
        if self.inner.started.load(Ordering::SeqCst) {
            return Ok(());
        }
        let guard = self.inner.start_lock.lock().await;
        if self.inner.started.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.spawn().await?;
        let inner = self.inner.clone();
        let wait = async {
            loop {
                if inner.ready_seen.load(Ordering::SeqCst) {
                    return;
                }
                inner.ready.notified().await;
            }
        };
        if tokio::time::timeout(self.inner.options.startup_timeout, wait)
            .await
            .is_err()
        {
            let hint = self.stderr_hint();
            drop(guard);
            self.close().await;
            return Err(AgentError::Failed(format!(
                "agent did not start within {:.0}s ({hint})",
                self.inner.options.startup_timeout.as_secs_f64()
            )));
        }
        if !self.alive() {
            return Err(AgentError::Exited(format!(
                "agent exited at startup ({})",
                self.stderr_hint()
            )));
        }
        self.inner.started.store(true, Ordering::SeqCst);
        drop(guard);
        // v2 splits an oversized frame into chunks instead of truncating it
        let _ = self
            .request_ready(
                "negotiate_protocol",
                json!({"protocolVersion": PROTOCOL_VERSION}),
                Duration::from_secs(10),
            )
            .await;
        // the ask tool speaks through `ask` dialogs; without this the model is told it is missing
        let _ = self
            .request_ready(
                "set_ask_dialog",
                json!({"enabled": true}),
                Duration::from_secs(10),
            )
            .await;
        // lifecycle and progress of subagents the `task` tool spawns, for the chat's job cards;
        // an omp that refuses it keeps the `task` trace as the only account of its subagents
        let accepted = self
            .request_ready(
                "set_subagent_subscription",
                json!({"level": "progress"}),
                Duration::from_secs(10),
            )
            .await
            .is_ok();
        self.inner.subagent_frames.store(accepted, Ordering::SeqCst);
        Ok(())
    }

    async fn spawn(&self) -> Result<(), AgentError> {
        let options = &self.inner.options;
        let mut command = Command::new(&options.command);
        command
            .args(&options.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = &options.cwd {
            command.current_dir(cwd);
        }
        if let Some(env) = &options.env {
            command.env_clear();
            command.envs(env);
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(AgentError::NotFound(options.command.clone()));
            }
            Err(err) => return Err(AgentError::Failed(err.to_string())),
        };
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let generation = self.inner.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.inner.ready_seen.store(false, Ordering::SeqCst);
        self.inner.stderr_tail.lock().unwrap().clear();
        *self.inner.child.lock().unwrap() = Some(child);
        *self.inner.stdin.lock().await = stdin;
        if let Some(stdout) = stdout {
            tokio::spawn(read_loop(self.inner.clone(), stdout, generation));
        }
        if let Some(stderr) = stderr {
            tokio::spawn(stderr_loop(self.inner.clone(), stderr));
        }
        Ok(())
    }

    fn stderr_hint(&self) -> String {
        let tail = self.inner.stderr_tail.lock().unwrap();
        if tail.is_empty() {
            return "no stderr".into();
        }
        tail[tail.len().saturating_sub(3)..].join(" | ")
    }

    fn next_id(&self) -> String {
        format!(
            "ow{}",
            self.inner.next_id.fetch_add(1, Ordering::SeqCst) + 1
        )
    }

    // ------------------------------------------------------------------- wire

    async fn write(&self, msg: Map<String, Value>) -> Result<(), AgentError> {
        write_frame(&self.inner, msg).await
    }

    pub async fn request(
        &self,
        command: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, AgentError> {
        self.start().await?;
        self.request_ready(command, params, timeout).await
    }

    /// One command on a client that is already started; `start` negotiates through here.
    async fn request_ready(
        &self,
        command: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, AgentError> {
        let id = self.next_id();
        let (tx, rx) = oneshot::channel();
        self.inner.pending.lock().unwrap().insert(id.clone(), tx);
        let mut msg = Map::new();
        msg.insert("id".into(), json!(id));
        msg.insert("type".into(), json!(command));
        if let Some(entries) = params.as_object() {
            for (key, value) in entries {
                msg.insert(key.clone(), value.clone());
            }
        }
        let reply = match self.write(msg).await {
            Ok(()) => match tokio::time::timeout(timeout, rx).await {
                Ok(Ok(reply)) => Ok(reply),
                Ok(Err(_)) => Err(AgentError::Exited(format!(
                    "agent process exited ({})",
                    self.stderr_hint()
                ))),
                Err(_) => Err(AgentError::Timeout(format!(
                    "{command} timed out after {:.0}s ({})",
                    timeout.as_secs_f64(),
                    self.stderr_hint()
                ))),
            },
            Err(err) => Err(err),
        };
        self.inner.pending.lock().unwrap().remove(&id);
        let reply = reply?;
        if !crate::config::truthy(get(&reply, "success")) {
            return Err(AgentError::Failed(format!(
                "{command} failed: {}",
                text_or(get(&reply, "error"), "unknown error")
            )));
        }
        Ok(get(&reply, "data").clone())
    }

    // ---------------------------------------------------------------- surface

    pub async fn state(&self) -> Result<Value, AgentError> {
        let data = self
            .request("get_state", Value::Null, Duration::from_secs(120))
            .await?;
        {
            let mut current = self.inner.session_id.lock().unwrap();
            let next = opt_text(get(&data, "sessionId"));
            if !next.is_empty() {
                *current = next;
            }
        }
        {
            let mut current = self.inner.session_file.lock().unwrap();
            let next = opt_text(get(&data, "sessionFile"));
            if !next.is_empty() {
                *current = next;
            }
        }
        Ok(data)
    }

    pub async fn models(&self) -> Result<Vec<Value>, AgentError> {
        let data = self
            .request("get_available_models", Value::Null, Duration::from_secs(60))
            .await?;
        let rows = if data.is_object() {
            get(&data, "models")
        } else {
            &data
        };
        Ok(rows.as_array().cloned().unwrap_or_default())
    }

    pub async fn thinking_levels(&self) -> Result<Vec<String>, AgentError> {
        let data = self
            .request(
                "get_available_thinking_levels",
                Value::Null,
                Duration::from_secs(120),
            )
            .await?;
        Ok(get(&data, "levels")
            .as_array()
            .map(|items| items.iter().map(text_of).collect())
            .unwrap_or_default())
    }

    pub async fn set_model(&self, provider: &str, model_id: &str) -> Result<Value, AgentError> {
        self.request(
            "set_model",
            json!({"provider": provider, "modelId": model_id}),
            Duration::from_secs(60),
        )
        .await
    }

    pub async fn set_thinking(&self, level: &str) -> Result<(), AgentError> {
        self.request(
            "set_thinking_level",
            json!({"level": level}),
            Duration::from_secs(120),
        )
        .await
        .map(|_| ())
    }

    pub async fn new_session(&self) -> Result<String, AgentError> {
        let data = self
            .request("new_session", Value::Null, Duration::from_secs(120))
            .await?;
        if crate::config::truthy(get(&data, "cancelled")) {
            return Err(AgentError::Failed("new_session was cancelled".into()));
        }
        Ok(opt_text(get(&self.state().await?, "sessionId")))
    }

    pub async fn fork(&self) -> Result<String, AgentError> {
        let data = self
            .request("fork", Value::Null, Duration::from_secs(60))
            .await?;
        if crate::config::truthy(get(&data, "cancelled")) {
            return Err(AgentError::Failed(
                "fork was cancelled (is the session persisted?)".into(),
            ));
        }
        Ok(opt_text(get(&self.state().await?, "sessionId")))
    }

    pub async fn compact(&self, instructions: &str) -> Result<Value, AgentError> {
        let params = if instructions.is_empty() {
            json!({})
        } else {
            json!({"customInstructions": instructions})
        };
        self.request("compact", params, Duration::from_secs(600))
            .await
    }

    pub async fn abort(&self) {
        let mut msg = Map::new();
        msg.insert("id".into(), json!("abort"));
        msg.insert("type".into(), json!("abort"));
        let _ = self.write(msg).await;
    }

    fn turn_running(&self) -> bool {
        self.inner
            .turn
            .lock()
            .unwrap()
            .as_ref()
            .map(|turn| !turn.done)
            .unwrap_or(false)
    }

    /// Inject a message into the running turn: ("injected" | "promptRequired" | "failed", reason).
    pub async fn steer(
        &self,
        text: &str,
        images: Vec<Value>,
        timeout: Duration,
    ) -> (String, String) {
        self.queue_into_turn("steer", text, images, timeout).await
    }

    /// Queue a message to run after the current turn: same contract as steer.
    pub async fn follow_up(
        &self,
        text: &str,
        images: Vec<Value>,
        timeout: Duration,
    ) -> (String, String) {
        self.queue_into_turn("follow_up", text, images, timeout)
            .await
    }

    async fn queue_into_turn(
        &self,
        command: &str,
        text: &str,
        images: Vec<Value>,
        timeout: Duration,
    ) -> (String, String) {
        if !self.turn_running() {
            return ("promptRequired".into(), String::new());
        }
        let mut params = Map::new();
        params.insert("message".into(), json!(text));
        if !images.is_empty() {
            params.insert("images".into(), Value::Array(images));
        }
        match self.request(command, Value::Object(params), timeout).await {
            Ok(_) => ("injected".into(), String::new()),
            Err(err) => ("failed".into(), err.to_string()),
        }
    }

    pub async fn session_stats(&self) -> Result<Value, AgentError> {
        self.request("get_session_stats", Value::Null, Duration::from_secs(120))
            .await
    }

    pub async fn set_session_name(&self, name: &str) -> Result<(), AgentError> {
        self.request(
            "set_session_name",
            json!({"name": name}),
            Duration::from_secs(120),
        )
        .await
        .map(|_| ())
    }

    /// Export the session as HTML to an absolute `path`; returns the file written.
    pub async fn export_html(&self, path: &str) -> Result<String, AgentError> {
        let data = self
            .request(
                "export_html",
                json!({"outputPath": path}),
                Duration::from_secs(120),
            )
            .await?;
        Ok(text_or(get(&data, "path"), path))
    }

    /// Ask a side question that does not enter the main context; returns its record.
    pub async fn btw(&self, question: &str) -> Result<Value, AgentError> {
        self.request(
            "btw",
            json!({"question": question}),
            Duration::from_secs(120),
        )
        .await
    }

    /// omp's registry of running subagents: one snapshot each, with its last progress.
    pub async fn subagents(&self) -> Result<Vec<Value>, AgentError> {
        let data = self
            .request("get_subagents", Value::Null, Duration::from_secs(15))
            .await?;
        let rows = if data.is_object() {
            get(&data, "subagents")
        } else {
            &data
        };
        Ok(rows
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter(|row| row.is_object())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default())
    }

    pub async fn handoff(&self, instructions: &str) -> Result<Value, AgentError> {
        let params = if instructions.is_empty() {
            json!({})
        } else {
            json!({"customInstructions": instructions})
        };
        self.request("handoff", params, Duration::from_secs(120))
            .await
    }

    /// Run one turn, streaming updates to [`AgentClient::updates`]; `timeout` counts silence.
    pub async fn prompt(
        &self,
        text: &str,
        images: Vec<Value>,
        timeout: Duration,
    ) -> Result<PromptResult, AgentError> {
        self.start().await?;
        let id = self.next_id();
        let (done_tx, mut done_rx) = oneshot::channel();
        *self.inner.turn.lock().unwrap() = Some(Turn::new(id.clone(), done_tx));
        let (ack_tx, mut ack_rx) = oneshot::channel();
        self.inner
            .pending
            .lock()
            .unwrap()
            .insert(id.clone(), ack_tx);
        *self.inner.last_activity.lock().unwrap() = Instant::now();
        // A turn can end while the session is not settled: a background job (an async `task`,
        // an auto-backgrounded bash) wakes the agent again on its own. A plain prompt is then
        // refused with "Agent is already processing"; followUp queues it behind that run instead,
        // and on an idle agent it starts a turn like any prompt.
        let mut params = Map::new();
        params.insert("message".into(), json!(text));
        params.insert("streamingBehavior".into(), json!("followUp"));
        if !images.is_empty() {
            params.insert("images".into(), Value::Array(images));
        }
        let outcome = self
            .run_prompt(&id, params, text, timeout, &mut ack_rx, &mut done_rx)
            .await;
        self.inner.pending.lock().unwrap().remove(&id);
        // Python's `if self._turn is turn`: only clear the turn this call installed.
        let turn = {
            let mut slot = self.inner.turn.lock().unwrap();
            if slot.as_ref().map(|turn| turn.id == id).unwrap_or(false) {
                slot.take()
            } else {
                None
            }
        };
        outcome?;
        let Some(turn) = turn else {
            return Err(AgentError::Failed("the turn vanished".into()));
        };
        let status = if turn.status.is_empty() {
            "completed".to_string()
        } else {
            turn.status
        };
        if status == "error" {
            let error = if turn.error.is_empty() {
                "the turn failed".to_string()
            } else {
                turn.error
            };
            return Err(AgentError::Failed(error));
        }
        let stop_reason = match status.as_str() {
            "completed" => "end_turn".to_string(),
            "aborted" => "cancelled".to_string(),
            other => other.to_string(),
        };
        Ok(PromptResult {
            stop_reason,
            usage: turn.usage,
            text: turn.text,
            updates: turn.updates,
        })
    }

    async fn run_prompt(
        &self,
        id: &str,
        params: Map<String, Value>,
        text: &str,
        timeout: Duration,
        ack_rx: &mut oneshot::Receiver<Value>,
        done_rx: &mut oneshot::Receiver<()>,
    ) -> Result<(), AgentError> {
        let mut msg = Map::new();
        msg.insert("id".into(), json!(id));
        msg.insert("type".into(), json!("prompt"));
        for (key, value) in params {
            msg.insert(key, value);
        }
        self.write(msg).await?;
        // the acknowledgement: refused prompts end here, admitted ones run to prompt_result
        let ack = match tokio::time::timeout(
            timeout.max(self.inner.options.startup_timeout),
            &mut *ack_rx,
        )
        .await
        {
            Err(_) => {
                return Err(AgentError::Timeout(format!(
                    "prompt was not admitted ({})",
                    self.stderr_hint()
                )));
            }
            Ok(Err(_)) => {
                return Err(AgentError::Exited(format!(
                    "agent process exited ({})",
                    self.stderr_hint()
                )));
            }
            Ok(Ok(reply)) => reply,
        };
        if !crate::config::truthy(get(&ack, "success")) {
            return Err(AgentError::Failed(format!(
                "prompt failed: {}",
                text_or(get(&ack, "error"), "refused")
            )));
        }
        if get(get(&ack, "data"), "agentInvoked") == &Value::Bool(false) {
            // a local command (/compact, /context) is acknowledged first and answers after,
            // in a command_output frame; ending here would leak that into the next turn
            let (local, output) = {
                let mut guard = self.inner.turn.lock().unwrap();
                match guard.as_mut() {
                    Some(turn) => {
                        turn.local = true;
                        turn.status = "completed".into();
                        if turn.output {
                            turn.mark_done();
                        }
                        (true, turn.output)
                    }
                    None => (false, true),
                }
            };
            if local && !output && tokio::time::timeout(timeout, &mut *done_rx).await.is_err() {
                let first = text.split_whitespace().next().unwrap_or("");
                return Err(AgentError::Timeout(format!(
                    "{first} gave no output in {:.0}s",
                    timeout.as_secs_f64()
                )));
            }
        }
        loop {
            if self.turn_finished() {
                return Ok(());
            }
            let _ = tokio::time::timeout(Duration::from_millis(250), &mut *done_rx).await;
            if self.turn_finished() {
                return Ok(());
            }
            if self.inner.last_activity.lock().unwrap().elapsed() > timeout {
                return Err(AgentError::Timeout(format!(
                    "prompt silent for {:.0}s ({})",
                    timeout.as_secs_f64(),
                    self.stderr_hint()
                )));
            }
        }
    }

    fn turn_finished(&self) -> bool {
        self.inner
            .turn
            .lock()
            .unwrap()
            .as_ref()
            .map(|turn| turn.done)
            .unwrap_or(true)
    }

    // ---------------------------------------------------------------- teardown

    pub async fn close(&self) {
        self.close_with_grace(Duration::from_secs(3)).await;
    }

    pub async fn close_with_grace(&self, grace: Duration) {
        self.inner.started.store(false, Ordering::SeqCst);
        self.inner.ready_seen.store(false, Ordering::SeqCst);
        let Some(mut child) = self.inner.child.lock().unwrap().take() else {
            return;
        };
        // closing stdin is omp's clean shutdown: queued work is drained, the session flushed.
        // A write stuck on a full pipe must not wedge the close: give the pipe a moment, then
        // fall through to the signals.
        if let Ok(mut pipe) = tokio::time::timeout(grace, self.inner.stdin.lock()).await {
            pipe.take();
        }
        if tokio::time::timeout(grace, child.wait()).await.is_ok() {
            return;
        }
        if let Some(pid) = child.id() {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGTERM,
            );
        }
        if tokio::time::timeout(grace, child.wait()).await.is_ok() {
            return;
        }
        let _ = child.start_kill();
        let _ = tokio::time::timeout(grace, child.wait()).await;
    }

    // ---------------------------------------------------------------- framing

    /// Test-only entry into the frame machine: no process needed to prove a translation.
    #[cfg(test)]
    fn dispatch(&self, frame: Value) {
        dispatch_frame(&self.inner, frame);
    }
}

fn dispatch_frame(inner: &Arc<Inner>, mut frame: Value) {
    let session = inner.clone();
    let inner = &*session;
    let mut kind = opt_text(get(&frame, "type"));
    if kind == "rpc_chunk" {
        match reassemble(inner, &frame) {
            Some(next) => frame = next,
            None => return,
        }
        kind = opt_text(get(&frame, "type"));
    }
    match kind.as_str() {
        "ready" => {
            inner.ready_seen.store(true, Ordering::SeqCst);
            inner.ready.notify_waiters();
        }
        "response" => {
            let id = opt_text(get(&frame, "id"));
            let slot = inner.pending.lock().unwrap().remove(&id);
            if let Some(slot) = slot {
                let _ = slot.send(frame);
            }
        }
        "extension_ui_request" => {
            let method = opt_text(get(&frame, "method"));
            if matches!(
                method.as_str(),
                "select" | "confirm" | "input" | "editor" | "ask" | "form"
            ) {
                // a person may take minutes to answer; never block the reader on it
                let task = session.clone();
                tokio::spawn(async move { answer_dialog(task, frame).await });
            } else if method == "cancel" {
                // omp withdrew a dialog it opened (an abort, its own timeout): the host only
                // closes the card, there is no answer to send back
                let handler = session.dialog.lock().unwrap().clone();
                if let Some(handler) = handler {
                    tokio::spawn(async move {
                        let _ = handler(frame).await;
                    });
                }
            }
            // presentation frames (setWidget, setStatus, notify, open_url) need no answer and
            // are ignored, not cancelled
        }
        "prompt_result" => {
            let current = inner
                .turn
                .lock()
                .unwrap()
                .as_ref()
                .map(|turn| turn.id.clone());
            if let Some(current) = current
                && opt_text(get(&frame, "id")) == current
            {
                let error = get(&frame, "error");
                let message = if error.is_object() {
                    opt_text(get(error, "message"))
                } else {
                    String::new()
                };
                let status = text_or(get(&frame, "status"), "completed");
                finish_turn(inner, &status, message);
            }
        }
        _ => event(inner, &frame),
    }
}

// -------------------------------------------------------------------- framing

async fn read_loop(inner: Arc<Inner>, stdout: tokio::process::ChildStdout, generation: u64) {
    let mut lines = BufReader::new(stdout).lines();
    let current = |inner: &Inner| inner.generation.load(Ordering::SeqCst) == generation;
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                if !current(&inner) {
                    break;
                }
                *inner.last_activity.lock().unwrap() = Instant::now();
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let Ok(frame) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                if frame.is_object() {
                    dispatch_frame(&inner, frame);
                }
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }
    if !current(&inner) {
        return; // this process was replaced: its exit says nothing about the new one
    }
    // stdout closed: the process is gone; wake every waiter instead of letting it time out
    inner.ready_seen.store(true, Ordering::SeqCst);
    inner.ready.notify_waiters();
    let exit = json!({"type": "response", "success": false, "error": "agent process exited"});
    let waiters: Vec<oneshot::Sender<Value>> = inner
        .pending
        .lock()
        .unwrap()
        .drain()
        .map(|(_, slot)| slot)
        .collect();
    for slot in waiters {
        let _ = slot.send(exit.clone());
    }
    let hint = stderr_hint(&inner);
    finish_turn(&inner, "error", format!("agent process exited ({hint})"));
}

async fn stderr_loop(inner: Arc<Inner>, stderr: tokio::process::ChildStderr) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let mut tail = inner.stderr_tail.lock().unwrap();
        tail.push(line.trim_end().to_string());
        let excess = tail.len().saturating_sub(40);
        if excess > 0 {
            tail.drain(..excess);
        }
    }
}

fn stderr_hint(inner: &Inner) -> String {
    let tail = inner.stderr_tail.lock().unwrap();
    if tail.is_empty() {
        return "no stderr".into();
    }
    tail[tail.len().saturating_sub(3)..].join(" | ")
}

async fn write_frame(inner: &Inner, msg: Map<String, Value>) -> Result<(), AgentError> {
    let mut line = encode_json(&Value::Object(msg));
    line.push('\n');
    let mut pipe = inner.stdin.lock().await;
    let Some(pipe) = pipe.as_mut() else {
        return Err(AgentError::Exited("agent process is not running".into()));
    };
    if pipe.write_all(line.as_bytes()).await.is_err() || pipe.flush().await.is_err() {
        return Err(AgentError::Exited(format!(
            "agent process died: {}",
            stderr_hint(inner)
        )));
    }
    Ok(())
}

async fn answer_dialog(inner: Arc<Inner>, frame: Value) {
    let handler = inner.dialog.lock().unwrap().clone();
    let answer = match handler {
        Some(handler) => match AssertUnwindSafe(handler(frame.clone()))
            .catch_unwind()
            .await
        {
            Ok(answer) => answer,
            Err(_) => {
                warn!("dialog callback failed; the dialog is answered as cancelled");
                None
            }
        },
        None => None,
    };
    let body = match answer {
        Some(value) if value.is_object() => value,
        _ => json!({"cancelled": true}),
    };
    let mut msg = Map::new();
    msg.insert("type".into(), json!("extension_ui_response"));
    msg.insert("id".into(), get(&frame, "id").clone());
    if let Some(entries) = body.as_object() {
        for (key, value) in entries {
            msg.insert(key.clone(), value.clone());
        }
    }
    let _ = write_frame(&inner, msg).await;
}

fn reassemble(inner: &Inner, frame: &Value) -> Option<Value> {
    let chunk_id = opt_text(get(frame, "chunkId"));
    let mut chunks = inner.chunks.lock().unwrap();
    let parts = chunks.entry(chunk_id.clone()).or_default();
    if int_of(get(frame, "index")) != parts.len() as i64 {
        chunks.remove(&chunk_id); // interleaved or interrupted: drop the whole frame
        return None;
    }
    parts.push(opt_text(get(frame, "data")));
    if (parts.len() as i64) < int_of(get(frame, "count")) {
        return None;
    }
    let parts = chunks.remove(&chunk_id)?;
    drop(chunks);
    let mut joined = Vec::new();
    for part in parts {
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(part) else {
            return None;
        };
        joined.extend_from_slice(&bytes);
    }
    serde_json::from_slice(&joined).ok()
}

fn emit(inner: &Inner, kind: &str, raw: Value) {
    let session_id = inner.session_id.lock().unwrap().clone();
    let update = Update {
        kind: kind.to_string(),
        session_id,
        raw,
    };
    {
        let mut guard = inner.turn.lock().unwrap();
        if let Some(turn) = guard.as_mut() {
            turn.push(&update);
        }
    }
    let sender = inner.updates_tx.lock().unwrap().clone();
    if let Some(sender) = sender
        && sender.send(update).is_err()
    {
        warn!(kind, "update receiver is gone; dropping the update");
    }
}

fn finish_turn(inner: &Inner, status: &str, error: String) {
    let mut guard = inner.turn.lock().unwrap();
    if let Some(turn) = guard.as_mut() {
        turn.finish(status, error);
    }
}

// --------------------------------------------------------------------- events

fn event(inner: &Inner, frame: &Value) {
    let kind = opt_text(get(frame, "type"));
    match kind.as_str() {
        "message_update" => {
            let message_event = get(frame, "assistantMessageEvent");
            let sub = opt_text(get(message_event, "type"));
            let delta = opt_text(get(message_event, "delta"));
            let message_id = opt_text(get(frame, "messageId"));
            if sub == "text_delta" && !delta.is_empty() {
                emit(
                    inner,
                    "agent_message_chunk",
                    json!({"content": {"type": "text", "text": delta}, "messageId": message_id}),
                );
            } else if sub == "thinking_delta" && !delta.is_empty() {
                emit(
                    inner,
                    "agent_thought_chunk",
                    json!({"content": {"type": "text", "text": delta}, "messageId": message_id}),
                );
            }
        }
        "message_end" => {
            let message = get(frame, "message");
            let role = opt_text(get(message, "role"));
            if role == "assistant" {
                let usage = get(message, "usage");
                if crate::config::truthy(usage) {
                    let mut guard = inner.turn.lock().unwrap();
                    if let Some(turn) = guard.as_mut() {
                        turn.usage = usage_names(usage);
                    }
                }
            } else if role == "custom" && opt_text(get(message, "customType")) == "advisor" {
                // the advisor model's review of the turn, injected mid-stream as its own record
                let notes = get(get(message, "details"), "notes");
                if let Some(items) = notes.as_array() {
                    let kept: Vec<Value> = items
                        .iter()
                        .filter(|note| note.is_object() && crate::config::truthy(get(note, "note")))
                        .cloned()
                        .collect();
                    if !kept.is_empty() {
                        emit(
                            inner,
                            "advisor",
                            json!({"notes": kept, "messageId": get(frame, "messageId").clone()}),
                        );
                    }
                }
            }
        }
        "tool_execution_start" => {
            let raw_args = get(frame, "args");
            let args = if raw_args.is_object() {
                raw_args.clone()
            } else {
                json!({})
            };
            let name = opt_text(get(frame, "toolName"));
            if crate::config::truthy(get(&args, "async")) {
                // the end frame that backgrounds the call carries no arguments; its card needs them
                let call_id = opt_text(get(frame, "toolCallId"));
                inner
                    .async_args
                    .lock()
                    .unwrap()
                    .insert(call_id, args.clone());
            }
            emit(
                inner,
                "tool_call",
                json!({
                    "toolCallId": get(frame, "toolCallId").clone(),
                    "toolName": name,
                    "kind": name,
                    "title": text_or(get(frame, "intent"), &name),
                    "rawInput": args,
                    "status": "in_progress",
                }),
            );
        }
        "tool_execution_update" => {
            let result = get(frame, "partialResult");
            let partial = blocks_text(get(result, "content"));
            let raw_output = if partial.is_empty() {
                json!({})
            } else {
                json!({"content": [{"type": "text", "text": partial}]})
            };
            let mut raw = Map::new();
            raw.insert("toolCallId".into(), get(frame, "toolCallId").clone());
            raw.insert("toolName".into(), get(frame, "toolName").clone());
            raw.insert("status".into(), json!("in_progress"));
            raw.insert("rawOutput".into(), raw_output);
            for (key, value) in async_job(result, get(frame, "args")) {
                raw.insert(key, value);
            }
            emit(inner, "tool_call_update", Value::Object(raw));
        }
        "tool_execution_end" => {
            let result = get(frame, "result");
            let name = opt_text(get(frame, "toolName"));
            let call_id = opt_text(get(frame, "toolCallId"));
            let args = inner
                .async_args
                .lock()
                .unwrap()
                .remove(&call_id)
                .unwrap_or(Value::Null);
            let status = if crate::config::truthy(get(frame, "isError")) {
                "failed"
            } else {
                "completed"
            };
            let mut raw = Map::new();
            raw.insert("toolCallId".into(), get(frame, "toolCallId").clone());
            raw.insert("toolName".into(), json!(name));
            raw.insert("status".into(), json!(status));
            raw.insert(
                "rawOutput".into(),
                json!({"content": [{"type": "text", "text": blocks_text(get(result, "content"))}]}),
            );
            for (key, value) in async_job(result, &args) {
                raw.insert(key, value);
            }
            emit(inner, "tool_call_update", Value::Object(raw));
            if name == "todo" {
                let phases = get(get(result, "details"), "phases");
                if let Some(phases) = phases.as_array() {
                    // the todo tool carries the whole list in its result; ACP sent it as `plan`
                    let mut entries = Vec::new();
                    for phase in phases {
                        if !phase.is_object() {
                            continue;
                        }
                        for task in get(phase, "tasks")
                            .as_array()
                            .map(Vec::as_slice)
                            .unwrap_or_default()
                        {
                            if task.is_object() {
                                entries.push(json!({
                                    "content": get(task, "content").clone(),
                                    "status": get(task, "status").clone(),
                                }));
                            }
                        }
                    }
                    emit(inner, "plan", json!({"entries": entries}));
                }
            }
        }
        "model_changed" | "thinking_level_changed" => {
            let mut raw = Map::new();
            raw.insert("event".into(), json!(kind));
            if let Some(entries) = frame.as_object() {
                for (key, value) in entries {
                    raw.insert(key.clone(), value.clone());
                }
            }
            emit(inner, "config_option_update", Value::Object(raw));
        }
        "command_output" if crate::config::truthy(get(frame, "text")) => {
            // a local slash command (/compact, /usage) answers here and starts no turn
            emit(
                inner,
                "agent_message_chunk",
                json!({"content": {"type": "text", "text": text_of(get(frame, "text"))}}),
            );
            let mut guard = inner.turn.lock().unwrap();
            if let Some(turn) = guard.as_mut() {
                turn.output = true;
                if turn.local {
                    turn.mark_done();
                }
            }
        }
        "notice" => {
            // info notices ("xd://: mounted …") are noise; the chat only hears problems
            if matches!(
                text_or(get(frame, "level"), "info").as_str(),
                "warning" | "error"
            ) {
                emit(inner, "notice", frame.clone());
            }
        }
        "extension_error" => emit(inner, "notice", frame.clone()),
        "auto_retry_start"
        | "auto_retry_end"
        | "retry_fallback_applied"
        | "retry_fallback_succeeded" => {
            emit(inner, "retry", frame.clone());
        }
        "auto_compaction_start" | "auto_compaction_end" => emit(inner, "compaction", frame.clone()),
        "btw_delta" | "btw_record" => emit(inner, "btw", frame.clone()),
        "subagent_lifecycle" | "subagent_progress" => emit(inner, "subagent", frame.clone()),
        // agent_start/agent_end bound every run, the ones omp starts on its own included
        "queue_update"
        | "available_commands_update"
        | "agent_start"
        | "agent_end"
        | "session_settled" => {
            emit(inner, &kind, frame.clone());
        }
        _ => {}
    }
}

/// omp's per-message usage in the names the engine reports (ACP's).
fn usage_names(raw: &Value) -> Value {
    json!({
        "inputTokens": int_of(get(raw, "input")),
        "outputTokens": int_of(get(raw, "output")),
        "cachedReadTokens": int_of(get(raw, "cacheRead")),
        "cachedWriteTokens": int_of(get(raw, "cacheWrite")),
    })
}

/// A background job's identity and state, when the tool ran with `async`: `details.async`
/// carries jobId and state (running, completed, failed) on the call's end and on every progress
/// frame after it, and the last frame adds wallTimeMs. Empty for an ordinary call.
fn async_job(result: &Value, args: &Value) -> Map<String, Value> {
    let details = get(result, "details");
    let job = get(details, "async");
    let job_id = get(job, "jobId");
    let mut out = Map::new();
    if !crate::config::truthy(job_id) {
        return out;
    }
    let command = if args.is_object() {
        opt_text(get(args, "command"))
    } else {
        String::new()
    };
    out.insert(
        "asyncJob".into(),
        json!({
            "id": text_of(job_id),
            "state": opt_text(get(job, "state")),
            "command": command,
            "wallMs": int_of(get(details, "wallTimeMs")),
        }),
    );
    out
}

fn blocks_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .filter(|item| item.is_object() && opt_text(get(item, "type")) == "text")
            .map(|item| opt_text(get(item, "text")))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

// --------------------------------------------------------------------- values

static NULL: Value = Value::Null;

fn get<'a>(value: &'a Value, key: &str) -> &'a Value {
    value.get(key).unwrap_or(&NULL)
}

/// Python `str(value)` for scalars; null reads as the empty string.
fn text_of(value: &Value) -> String {
    crate::config::value_text(value)
}

/// Python `str(value or "")`.
fn opt_text(value: &Value) -> String {
    if crate::config::truthy(value) {
        crate::config::value_text(value)
    } else {
        String::new()
    }
}

/// Python `str(value or default)`.
fn text_or(value: &Value, default: &str) -> String {
    if crate::config::truthy(value) {
        crate::config::value_text(value)
    } else {
        default.to_string()
    }
}

/// Python `int(value or 0)` for the numbers and numeric strings a frame carries.
fn int_of(value: &Value) -> i64 {
    match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value.trunc() as i64))
            .unwrap_or(0),
        Value::String(text) => text
            .trim()
            .parse::<i64>()
            .ok()
            .or_else(|| {
                text.trim()
                    .parse::<f64>()
                    .ok()
                    .map(|value| value.trunc() as i64)
            })
            .unwrap_or(0),
        Value::Bool(flag) => i64::from(*flag),
        _ => 0,
    }
}

/// `json.dumps`'s default separators (`", "` and `": "`), so the wire matches the Python client.
struct PythonFormatter;

impl serde_json::ser::Formatter for PythonFormatter {
    fn begin_array_value<W>(&mut self, writer: &mut W, first: bool) -> io::Result<()>
    where
        W: ?Sized + io::Write,
    {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_key<W>(&mut self, writer: &mut W, first: bool) -> io::Result<()>
    where
        W: ?Sized + io::Write,
    {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_value<W>(&mut self, writer: &mut W) -> io::Result<()>
    where
        W: ?Sized + io::Write,
    {
        writer.write_all(b": ")
    }
}

fn encode_json(value: &Value) -> String {
    let mut buffer = Vec::new();
    let mut serializer = serde_json::Serializer::with_formatter(&mut buffer, PythonFormatter);
    value
        .serialize(&mut serializer)
        .expect("a JSON value always encodes");
    String::from_utf8_lossy(&buffer).into_owned()
}

// ---------------------------------------------------------------- approvals

/// omp's tool approval: a `select` titled "Allow tool: …" with Approve/Deny.
pub fn is_approval(frame: &Value) -> bool {
    let options: Vec<String> = get(frame, "options")
        .as_array()
        .map(|items| items.iter().map(text_of).collect())
        .unwrap_or_default();
    opt_text(get(frame, "method")) == "select"
        && options.iter().any(|option| option == APPROVE)
        && options.iter().any(|option| option == DENY)
}

/// (tool, what it will do) from the approval's title. omp writes it as lines:
/// `Allow tool: bash\nReason: …\nCommand: rm -rf …` or
/// `Allow tool: write\nPath: /x\nContent:\n<the whole file>`.
pub fn approval_detail(frame: &Value) -> (String, String) {
    approval_detail_limit(frame, 600)
}

pub fn approval_detail_limit(frame: &Value, limit: usize) -> (String, String) {
    let mut tool = "tool".to_string();
    let mut command = String::new();
    let mut path = String::new();
    let mut rest: Vec<String> = Vec::new();
    // Once `Command:` starts, everything left belongs to the command. Ending the block at a later
    // label would drop a continuation line that happens to look like one, and the shell still runs
    // the dropped text: a card that hides part of a command is worse than one that shows too much.
    let mut in_command = false;
    for line in text_of(get(frame, "title")).split('\n') {
        if in_command {
            command.push('\n');
            command.push_str(line);
        } else if let Some(value) = line.strip_prefix("Allow tool:") {
            let value = value.trim();
            if !value.is_empty() {
                tool = value.to_string();
            }
        } else if let Some(value) = line.strip_prefix("Command:") {
            command = value.trim().to_string();
            in_command = true;
        } else if let Some(value) = line.strip_prefix("Path:") {
            path = value.trim().to_string();
        } else {
            rest.push(line.to_string());
        }
    }
    let command = command.trim().to_string();
    if !command.is_empty() {
        return (tool, command);
    }
    let body = rest.join("\n").trim().to_string();
    let body = if body.chars().count() > limit {
        let kept: String = body.chars().take(limit).collect();
        format!(
            "{}\n… ({} more characters)",
            kept.trim_end(),
            body.chars().count() - limit
        )
    } else {
        body
    };
    let detail = [path, body]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    (tool, detail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;
    use std::path::{Path, PathBuf};

    fn script(root: &Path, name: &str, body: &str) -> PathBuf {
        let path = root.join(name);
        std::fs::write(&path, body).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    fn client_for(script: &Path, timeout: Duration) -> AgentClient {
        AgentClient::new(ClientOptions {
            command: "/bin/sh".into(),
            args: vec![script.to_string_lossy().into_owned()],
            startup_timeout: timeout,
            ..Default::default()
        })
    }

    // A local command (/compact) is acknowledged with agentInvoked:false, and its answer arrives
    // afterwards as command_output. The pause is what made the answer land in the next turn.
    const FAKE_OMP: &str = r#"#!/bin/sh
printf '%s\n' '{"type": "ready"}'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^{"id": "\([^"]*\)".*/\1/p')
  case "$line" in
    *'"type": "prompt"'*)
      if printf '%s' "$line" | grep -q '"/compact"'; then
        printf '{"type": "response", "id": "%s", "command": "prompt", "success": true, "data": {"agentInvoked": false}}\n' "$id"
        sleep 0.5
        printf '%s\n' '{"type": "command_output", "text": "Compaction complete."}'
      else
        printf '{"type": "response", "id": "%s", "command": "prompt", "success": true, "data": {}}\n' "$id"
        printf '%s\n' '{"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": "hello"}}'
        printf '{"type": "prompt_result", "id": "%s", "status": "completed"}\n' "$id"
      fi
      ;;
    *)
      printf '{"type": "response", "id": "%s", "command": "other", "success": true, "data": {}}\n' "$id"
      ;;
  esac
done
"#;

    #[tokio::test]
    async fn a_local_command_answers_in_its_own_turn() {
        let sandbox = Sandbox::new();
        let script = script(sandbox.path(), "omp.sh", FAKE_OMP);
        let client = client_for(&script, Duration::from_secs(10));
        let compact = client
            .prompt("/compact", Vec::new(), Duration::from_secs(10))
            .await
            .unwrap();
        let after = client
            .prompt("hi", Vec::new(), Duration::from_secs(10))
            .await
            .unwrap();
        client.close().await;
        assert_eq!(compact.text, "Compaction complete.");
        assert!(
            !after.text.contains("Compaction"),
            "the local answer leaked into the next turn: {}",
            after.text
        );
        assert_eq!(compact.stop_reason, "end_turn");
        assert_eq!(after.text, "hello");
    }

    // omp 19's ask tool sends its whole HTML form as one `form` request and waits for `data`;
    // the reader used to drop it as a presentation frame, so the turn stalled forever. `cancel`
    // withdraws an open dialog and expects no response. The fake echoes every
    // extension_ui_response it receives as answer text, so the test sees the wire.
    const FORM_OMP: &str = r#"#!/bin/sh
printf '%s\n' '{"type": "ready"}'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^{"id": "\([^"]*\)".*/\1/p')
  case "$line" in
    *'"type": "prompt"'*)
      printf '{"type": "response", "id": "%s", "command": "prompt", "success": true}\n' "$id"
      printf '%s\n' '{"type": "extension_ui_request", "id": "f9", "method": "form", "html": "<form><input name=\"x\"></form>"}'
      printf '%s\n' '{"type": "extension_ui_request", "id": "c1", "method": "cancel", "targetId": "f0"}'
      ;;
    *'"type": "extension_ui_response"'*)
      body=$(printf '%s' "$line" | sed 's/"/\\"/g')
      printf '{"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": "%s|"}}\n' "$body"
      # a cancel that had been answered would arrive here too, before the turn ends
      sleep 0.5
      printf '%s\n' '{"type": "prompt_result", "id": "ow4", "status": "completed"}'
      ;;
    *)
      printf '{"type": "response", "id": "%s", "success": true, "data": {}}\n' "$id"
      ;;
  esac
done
"#;

    #[tokio::test]
    async fn a_form_request_reaches_the_dialog_handler_and_a_cancel_gets_no_reply() {
        let sandbox = Sandbox::new();
        let script = script(sandbox.path(), "omp.sh", FORM_OMP);
        let client = client_for(&script, Duration::from_secs(10));
        let seen = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let handler: DialogFn = {
            let seen = seen.clone();
            Arc::new(move |frame: Value| {
                let seen = seen.clone();
                Box::pin(async move {
                    let method = frame
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    seen.lock().unwrap().push(frame);
                    // the engine answers a cancel with nothing; a form with its data
                    (method == "form").then(|| serde_json::json!({"data": {"x": "hi"}}))
                })
            })
        };
        client.set_dialog_handler(handler);
        let result = client
            .prompt("go", Vec::new(), Duration::from_secs(10))
            .await
            .unwrap();
        client.close().await;
        let seen = seen.lock().unwrap().clone();
        let methods: Vec<&str> = seen
            .iter()
            .filter_map(|f| f.get("method")?.as_str())
            .collect();
        assert_eq!(
            methods,
            ["form", "cancel"],
            "both requests reach the handler"
        );
        assert_eq!(seen[0]["id"], "f9");
        let replies: Vec<&str> = result.text.split('|').filter(|r| !r.is_empty()).collect();
        assert_eq!(
            replies.len(),
            1,
            "only the form is answered: {}",
            result.text
        );
        assert!(replies[0].contains(r#""id": "f9""#), "{}", replies[0]);
        assert!(
            replies[0].contains(r#""data": {"x": "hi"}"#),
            "{}",
            replies[0]
        );
    }

    // Measured on omp 18.12.6: after a prompt_result whose session has not settled, background work
    // can wake the agent again. A plain prompt then fails with "Agent is already processing"; one
    // sent with streamingBehavior "followUp" is queued behind the run and still gets its result.
    const BUSY_OMP: &str = r#"#!/bin/sh
printf '%s\n' '{"type": "ready"}'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^{"id": "\([^"]*\)".*/\1/p')
  case "$line" in
    *'"type": "prompt"'*)
      if printf '%s' "$line" | grep -q '"streamingBehavior": "followUp"'; then
        printf '{"type": "response", "id": "%s", "command": "prompt", "success": true}\n' "$id"
        printf '%s\n' '{"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": "queued and answered"}}'
        printf '{"type": "prompt_result", "id": "%s", "status": "completed"}\n' "$id"
      else
        printf '{"type": "response", "id": "%s", "command": "prompt", "success": false, "error": "Agent is already processing. Use steer() or followUp() to queue messages, or wait for completion."}\n' "$id"
      fi
      ;;
    *)
      printf '{"type": "response", "id": "%s", "command": "other", "success": true, "data": {}}\n' "$id"
      ;;
  esac
done
"#;

    #[tokio::test]
    async fn a_prompt_while_omp_is_still_busy_waits_its_turn() {
        // Seen live: "Agent error: prompt failed: Agent is already processing" on a plain message,
        // because a background job had woken the agent after the last turn ended.
        let sandbox = Sandbox::new();
        let script = script(sandbox.path(), "omp.sh", BUSY_OMP);
        let client = client_for(&script, Duration::from_secs(10));
        let result = client
            .prompt("continue", Vec::new(), Duration::from_secs(10))
            .await
            .unwrap();
        let sent = client.inner.next_id.load(Ordering::SeqCst);
        client.close().await;
        assert_eq!(result.text, "queued and answered");
        assert!(sent >= 2, "the client never reached the prompt id space");
    }

    #[tokio::test]
    async fn the_client_refuses_a_turn_that_never_arrives() {
        let sandbox = Sandbox::new();
        let script = script(
            sandbox.path(),
            "silent.sh",
            "#!/bin/sh\n\
             printf '%s\\n' '{\"type\": \"ready\"}'\n\
             while IFS= read -r line; do\n\
               id=$(printf '%s' \"$line\" | sed -n 's/^{\"id\": \"\\([^\"]*\\)\".*/\\1/p')\n\
               case \"$line\" in\n\
                 *'\"type\": \"prompt\"'*) : ;;\n\
                 *) printf '{\"type\": \"response\", \"id\": \"%s\", \"success\": true, \"data\": {}}\\n' \"$id\" ;;\n\
               esac\n\
             done\n",
        );
        let client = client_for(&script, Duration::from_secs(2));
        let started = std::time::Instant::now();
        let error = client
            .prompt("hi", Vec::new(), Duration::from_millis(400))
            .await
            .unwrap_err();
        client.close().await;
        assert!(error.is_timeout(), "{error}");
        assert!(
            error.to_string().starts_with("prompt was not admitted"),
            "{error}"
        );
        assert!(started.elapsed() < Duration::from_secs(6), "{started:?}");
    }

    #[tokio::test]
    async fn a_closed_client_starts_a_fresh_process_on_the_next_request() {
        // Python's close() set `_proc = None`, so the next request spawned again; a chat that
        // keeps its client after a login must not have to build a new one.
        let sandbox = Sandbox::new();
        let script = script(sandbox.path(), "omp.sh", FAKE_OMP);
        let client = client_for(&script, Duration::from_secs(5));
        let first = client.state().await.expect("first process");
        assert_eq!(first, json!({}));
        client.close().await;
        assert!(!client.alive());
        let second = client.state().await.expect("second process");
        assert_eq!(second, json!({}));
        assert!(client.alive());
        client.close().await;
    }

    #[tokio::test]
    async fn an_advisor_card_becomes_an_advisor_update() {
        // omp 18.12.6 injects the advisor's review as its own record: role custom, customType
        // advisor, the notes in details (read from the bundled source and a session transcript).
        let client = AgentClient::new(ClientOptions::default());
        let mut updates = client.updates();
        client.dispatch(
            json!({"type": "message_end", "messageId": "m7", "message": {
            "role": "custom", "customType": "advisor", "display": true, "content": "<advisory>…",
            "details": {"notes": [{"note": "check the exit code", "severity": "concern"},
                                  {"severity": "nit"}]}}}),
        );
        client.dispatch(json!({"type": "message_end", "message": {"role": "custom", "customType": "irc:incoming", "details": {}}}));
        let update = updates.try_recv().expect("one advisor update");
        assert_eq!(update.kind, "advisor");
        assert_eq!(
            update.raw["notes"],
            json!([{"note": "check the exit code", "severity": "concern"}])
        );
        assert_eq!(update.raw["messageId"], json!("m7"));
        assert!(
            updates.try_recv().is_err(),
            "the irc record must not reach the chat"
        );
    }

    #[tokio::test]
    async fn a_reader_survives_a_consumer_that_went_away() {
        // The Python client logged a broken on_update callback and carried on. Here the consumer is
        // a channel, so the equivalent failure is a dropped receiver: dispatch must still record
        // the turn and keep going, never panic the reader.
        let client = AgentClient::new(ClientOptions::default());
        drop(client.updates());
        client.dispatch(json!({"type": "message_update", "messageId": "m1", "assistantMessageEvent": {"type": "text_delta", "delta": "hi"}}));
        client.dispatch(json!({"type": "message_update", "messageId": "m1", "assistantMessageEvent": {"type": "thinking_delta", "delta": "hm"}}));
        let mut second = client.updates();
        assert!(
            second.try_recv().is_err(),
            "a taken receiver is not reissued"
        );
    }

    #[tokio::test]
    async fn approval_dialogs_are_recognised_and_summarised() {
        let frame = json!({"method": "select", "title": "Allow tool: bash\nReason: it writes\nCommand: rm -rf /tmp/x",
                           "options": ["Approve", "Approve bash for this session", "Deny"]});
        assert!(is_approval(&frame));
        assert_eq!(
            approval_detail(&frame),
            ("bash".into(), "rm -rf /tmp/x".into())
        );
        let write = json!({"method": "select", "title": "Allow tool: write\nPath: /x\nContent:\nthe file", "options": ["Approve", "Deny"]});
        assert_eq!(
            approval_detail(&write),
            ("write".into(), "/x\nContent:\nthe file".into())
        );
        assert!(!is_approval(
            &json!({"method": "select", "options": ["one", "two"]})
        ));
        assert!(!is_approval(
            &json!({"method": "input", "options": ["Approve", "Deny"]})
        ));
    }

    #[tokio::test]
    async fn a_multi_line_command_reaches_the_card_whole() {
        // The card is all a person sees before approving, and the auto-approve gate classifies the
        // same string, so a command that spans lines must not be cut at the first one.
        let frame = json!({"method": "select",
                           "title": "Allow tool: bash\nReason: two steps\nCommand: ls\nrm -rf /tmp/x",
                           "options": ["Approve", "Deny"]});
        assert_eq!(
            approval_detail(&frame),
            ("bash".into(), "ls\nrm -rf /tmp/x".into())
        );
    }

    #[tokio::test]
    async fn a_long_approval_body_is_clipped_with_its_remainder() {
        let body = "x".repeat(700);
        let frame = json!({"method": "select", "title": format!("Allow tool: write\nPath: /x\nContent:\n{body}"),
                           "options": ["Approve", "Deny"]});
        let (tool, detail) = approval_detail(&frame);
        assert_eq!(tool, "write");
        assert!(detail.ends_with("… (109 more characters)"), "{detail}");
        assert!(detail.starts_with("/x\nContent:\n"), "{detail}");
    }

    #[tokio::test]
    async fn chunked_frames_are_reassembled_and_dropped_when_out_of_order() {
        let client = AgentClient::new(ClientOptions::default());
        let mut updates = client.updates();
        let payload = base64::engine::general_purpose::STANDARD
            .encode(r#"{"type": "notice", "level": "warning", "text": "boom"}"#);
        let (head, tail) = payload.split_at(payload.len() / 2);
        client.dispatch(
            json!({"type": "rpc_chunk", "chunkId": "c1", "index": 0, "count": 2, "data": head}),
        );
        assert!(
            updates.try_recv().is_err(),
            "a partial frame is not an event"
        );
        client.dispatch(
            json!({"type": "rpc_chunk", "chunkId": "c1", "index": 1, "count": 2, "data": tail}),
        );
        let update = updates.try_recv().expect("the reassembled frame");
        assert_eq!(update.kind, "notice");
        // a missing chunk drops the frame instead of splicing a broken one
        client.dispatch(
            json!({"type": "rpc_chunk", "chunkId": "c2", "index": 1, "count": 2, "data": tail}),
        );
        assert!(updates.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_tool_call_carries_its_async_job_and_plan() {
        let client = AgentClient::new(ClientOptions::default());
        let mut updates = client.updates();
        client.dispatch(json!({"type": "tool_execution_start", "toolCallId": "t1", "toolName": "bash",
                               "intent": "run the tests", "args": {"command": "cargo test", "async": true}}));
        let start = updates.try_recv().unwrap();
        assert_eq!(start.kind, "tool_call");
        assert_eq!(start.raw["title"], json!("run the tests"));
        assert_eq!(start.raw["status"], json!("in_progress"));
        client.dispatch(json!({"type": "tool_execution_end", "toolCallId": "t1", "toolName": "bash",
                               "result": {"content": [{"type": "text", "text": "job started"}],
                                          "details": {"async": {"jobId": "j9", "state": "running"}, "wallTimeMs": 1200}}}));
        let end = updates.try_recv().unwrap();
        assert_eq!(end.raw["status"], json!("completed"));
        assert_eq!(end.raw["asyncJob"]["id"], json!("j9"));
        assert_eq!(end.raw["asyncJob"]["command"], json!("cargo test"));
        assert_eq!(end.raw["asyncJob"]["wallMs"], json!(1200));
        client.dispatch(json!({"type": "tool_execution_end", "toolCallId": "t2", "toolName": "todo",
                               "result": {"content": [], "details": {"phases": [{"tasks": [{"content": "one", "status": "pending"}]}]}}}));
        let _ = updates.try_recv().expect("the todo update");
        let plan = updates.try_recv().expect("the plan");
        assert_eq!(plan.kind, "plan");
        assert_eq!(
            plan.raw["entries"],
            json!([{"content": "one", "status": "pending"}])
        );
    }

    #[tokio::test]
    async fn usage_and_model_changes_are_translated() {
        let client = AgentClient::new(ClientOptions::default());
        let mut updates = client.updates();
        client
            .dispatch(json!({"type": "model_changed", "model": {"id": "glm", "provider": "zai"}}));
        let update = updates.try_recv().unwrap();
        assert_eq!(update.kind, "config_option_update");
        assert_eq!(update.raw["event"], json!("model_changed"));
        assert_eq!(update.raw["type"], json!("model_changed"));
        assert_eq!(update.raw["model"]["id"], json!("glm"));
        client.dispatch(json!({"type": "notice", "level": "info", "text": "mounted"}));
        client.dispatch(json!({"type": "notice", "level": "error", "text": "broke"}));
        let notice = updates.try_recv().expect("the error notice");
        assert_eq!(notice.kind, "notice");
        assert_eq!(notice.raw["text"], json!("broke"));
        assert!(updates.try_recv().is_err(), "an info notice is noise");
    }

    /// Contract tests against the live `omp --mode rpc-ui` agent: run with
    /// `cargo test --lib rpc::tests::contract -- --ignored`. They use the real HOME.
    mod contract {
        use super::*;

        fn client(workdir: &Path, extra: &[&str], dialog: Option<DialogFn>) -> AgentClient {
            let mut args = vec!["--mode".to_string(), "rpc-ui".to_string()];
            args.extend(extra.iter().map(|value| value.to_string()));
            let client = AgentClient::new(ClientOptions {
                args,
                cwd: Some(workdir.to_path_buf()),
                ..Default::default()
            });
            if let Some(dialog) = dialog {
                client.set_dialog_handler(dialog);
            }
            client
        }

        fn workdir(name: &str) -> tempfile::TempDir {
            tempfile::Builder::new()
                .prefix(name)
                .tempdir()
                .expect("temp workdir")
        }

        #[tokio::test]
        #[ignore = "runs the real omp"]
        async fn ready_and_protocol_v2_are_negotiated() {
            if which::which("omp").is_err() {
                return;
            }
            let dir = workdir("ompwire-ready");
            let client = client(dir.path(), &["--no-session"], None);
            client.start().await.expect("start");
            let negotiated = client
                .request(
                    "negotiate_protocol",
                    json!({"protocolVersion": 2}),
                    Duration::from_secs(30),
                )
                .await;
            assert_eq!(negotiated.unwrap(), json!({"protocolVersion": 2}));
            assert!(
                client.subagent_frames(),
                "set_subagent_subscription was refused"
            );
            client
                .request(
                    "set_ask_dialog",
                    json!({"enabled": true}),
                    Duration::from_secs(30),
                )
                .await
                .expect("ask dialog");
            client.close().await;
        }

        #[test]
        #[ignore = "runs the real omp"]
        fn resuming_an_unknown_session_exits_nonzero() {
            if which::which("omp").is_err() {
                return;
            }
            let dir = workdir("ompwire-resume");
            let done = std::process::Command::new("omp")
                .args([
                    "--mode",
                    "rpc-ui",
                    "--resume",
                    "00000000-dead-beef-0000-000000000000",
                ])
                .current_dir(dir.path())
                .stdin(Stdio::null())
                .output()
                .expect("omp runs");
            assert!(!done.status.success());
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&done.stdout),
                String::from_utf8_lossy(&done.stderr)
            )
            .to_lowercase();
            assert!(text.contains("not found"), "{text}");
        }

        #[tokio::test]
        #[ignore = "runs the real omp and needs a model"]
        async fn a_changing_command_asks_with_the_options_ompwire_maps() {
            if which::which("omp").is_err() {
                return;
            }
            let dir = workdir("ompwire-approval");
            let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
            let recorder = seen.clone();
            let dialog: DialogFn = Arc::new(move |frame: Value| {
                let recorder = recorder.clone();
                async move {
                    if opt_text(get(&frame, "method")) == "select" {
                        recorder.lock().unwrap().push(frame);
                        return Some(json!({"value": "Deny"}));
                    }
                    None
                }
                .boxed()
            });
            let client = client(
                dir.path(),
                &["--no-session", "--approval-mode=write"],
                Some(dialog),
            );
            let result = client
                .prompt(
                    "Run exactly this with the bash tool once: touch probe.txt . Do nothing else.",
                    Vec::new(),
                    Duration::from_secs(300),
                )
                .await;
            client.close().await;
            result.expect("the turn ends after the deny");
            let seen = seen.lock().unwrap();
            assert!(
                !seen.is_empty(),
                "a command that changes files must ask under --approval-mode=write"
            );
            assert_eq!(
                seen[0]["options"],
                json!(["Approve", "Approve bash for this session", "Deny"])
            );
            assert!(text_of(get(&seen[0], "title")).contains("Allow tool: bash"));
            assert!(
                !dir.path().join("probe.txt").exists(),
                "a denied command must not run"
            );
        }

        #[tokio::test]
        #[ignore = "runs the real omp and needs a model"]
        async fn steer_is_accepted_mid_turn_and_abort_ends_it_as_aborted() {
            if which::which("omp").is_err() {
                return;
            }
            let dir = workdir("ompwire-steer");
            let client = client(dir.path(), &["--no-session", "--approval-mode=yolo"], None);
            client.start().await.expect("start");
            let turn = {
                let client = client.clone();
                tokio::spawn(async move {
                    client
                        .prompt(
                            "Run `sleep 60` with the bash tool, then reply with the word done.",
                            Vec::new(),
                            Duration::from_secs(300),
                        )
                        .await
                })
            };
            let deadline = Instant::now() + Duration::from_secs(120);
            while !client.turn_running() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
            let (outcome, reason) = client
                .steer(
                    "Also say the word steered at the end.",
                    Vec::new(),
                    Duration::from_secs(30),
                )
                .await;
            assert_eq!(outcome, "injected", "{reason}");
            client.abort().await;
            let result = tokio::time::timeout(Duration::from_secs(300), turn)
                .await
                .expect("the turn ends")
                .expect("no panic");
            client.close().await;
            assert_eq!(result.expect("prompt result").stop_reason, "cancelled");
        }
    }
}
