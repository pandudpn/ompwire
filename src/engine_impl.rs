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
    fn new(tx: tokio::sync::mpsc::UnboundedSender<Out>, done: tokio::sync::watch::Sender<bool>) -> Run {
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
/// sender never waits on an outbox nobody will close.
struct RunCloser {
    run: Arc<Run>,
}

impl Drop for RunCloser {
    fn drop(&mut self) {
        self.run.close();
    }
}

/// What arrives on the agent's one ordered stream: a frame, or a barrier that says "everything
/// before this has been handled".
enum Incoming {
    Frame(Update),
    Barrier(tokio::sync::oneshot::Sender<()>),
}

#[derive(Default)]
struct State {
    client: Option<Arc<dyn AgentConn>>,
    ingress: Option<tokio::sync::mpsc::UnboundedSender<Incoming>>,
    session_id: String,
    cwd: String,
    agent_version: String,
    info: Value,
    options: Value,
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
    /// fire-and-forget work (a delayed job summary, a poller) a test can wait on
    tasks: Vec<tokio::task::JoinHandle<()>>,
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
            state: std::sync::Mutex::new(state),
            connector: std::sync::Mutex::new(default_connector()),
            clock: std::sync::Mutex::new(clock),
            sleep: std::sync::Mutex::new(sleep),
            me: me.clone(),
        }))
    }

    // ------------------------------------------------------------------- reading

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poison| poison.into_inner())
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
        let _ = self;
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
        if let Some(value) = stored.get("busy") {
            if matches!(value.as_str(), "steer" | "followup" | "queue") {
                return value.clone();
            }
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
        let _ = self
            .store
            .set_pref(&self.key, display.pref_name(), if on { "on" } else { "off" });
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
        *self.clock.lock().unwrap_or_else(|poison| poison.into_inner()) = clock;
    }

    /// Replace the engine's sleep (tests only).
    pub fn set_sleep(&self, sleep: SleepFn) {
        *self.sleep.lock().unwrap_or_else(|poison| poison.into_inner()) = sleep;
    }

    /// Change how long a `task` call's summary waits for the rest of its start frames (tests only).
    pub fn set_job_open_delay(&self, seconds: f64) {
        self.state().job_open_delay = seconds;
    }

    // ------------------------------------------------------------------ lifecycle

    pub async fn ensure(&self) -> anyhow::Result<()> {
        if let Some(client) = self.client() {
            if client.alive() {
                return Ok(());
            }
        }
        let record = self.store.get(&self.key).unwrap_or(None);
        let resume = record.map(|row| row.session_id).unwrap_or_default();
        let state = match self.connect(&resume).await {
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
                self.connect("").await?
            }
        };
        self.seed_context();
        self.apply_preferences().await;
        let _ = state;
        Ok(())
    }

    /// Start one process and adopt it: session id, options, the frame pump.
    async fn connect(&self, resume: &str) -> anyhow::Result<Value> {
        let request = self.connect_request(resume);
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
        let session_id = state
            .get("sessionId")
            .map(value_text)
            .unwrap_or_default();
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
            if resume == session_id { ", resumed" } else { "" }
        );
        self.refresh_options(Some(state.clone())).await;
        Ok(state)
    }

    fn connect_request(&self, resume: &str) -> ConnectRequest {
        let mut args = agent_args(&self.config);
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
            startup_timeout: Duration::from_secs_f64(
                self.config.f64("acp", "startup_timeout", 60.0),
            ),
            resume: resume.to_string(),
            agent: self.weak(),
        }
    }

    /// Pump the agent's frames into the engine's one ordered stream, and answer barriers in order.
    fn start_pump(&self, mut rx: tokio::sync::mpsc::UnboundedReceiver<Update>) {
        let (tx, mut ingress) = tokio::sync::mpsc::unbounded_channel::<Incoming>();
        self.state().ingress = Some(tx.clone());
        let Some(agent) = self.me() else {
            return;
        };
        tokio::spawn(async move {
            while let Some(update) = rx.recv().await {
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
        let client = {
            let mut state = self.state();
            state.ingress = None;
            state.client.take()
        };
        if let Some(client) = client {
            client.close().await;
        }
    }

    pub async fn shutdown(&self) -> anyhow::Result<()> {
        self.stop_process().await?;
        let _ = self.store.close_ref();
        Ok(())
    }

    pub async fn respawn(&self, yolo: bool) -> anyhow::Result<()> {
        {
            let mut state = self.state();
            state.yolo = yolo;
            state.models.clear();
        }
        let _ = self
            .store
            .set_pref(&self.key, "yolo", if yolo { "on" } else { "off" });
        self.forget_turn();
        self.close_client().await;
        self.ensure().await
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
        let known = known.unwrap_or(0);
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
            if !known.is_empty() {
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
        let current_model = if model.get("id").map(|id| !value_text(id).is_empty()).unwrap_or(false)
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
        let window = usage.get("contextWindow").map(value_int).unwrap_or(0);
        if window > 0 {
            self.on_usage(
                usage.get("tokens").map(|value| value_int(Some(value))).unwrap_or(0),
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
        let window = usage.get("contextWindow").map(value_int).unwrap_or(0);
        if window > 0 {
            self.on_usage(
                usage.get("tokens").map(|value| value_int(Some(value))).unwrap_or(0),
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
                    options["mode"] = serde_json::json!({"id": "mode", "currentValue": value, "options": []});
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
            "thinking" => self
                .client()
                .expect("checked above")
                .set_thinking(value)
                .await,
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
            match self.set_option(config_id, &value).await {
                Ok(options) => info!(
                    "preference applied {config_id}={value} (session={}, source={}, effective={})",
                    short_id(&self.session_id()),
                    if stored.get(config_id).is_some() { "store" } else { "config" },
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

    fn on_usage(&self, used: i64, size: i64) {
        let mut state = self.state();
        let good = state.context_good;
        if let Some(good) = good {
            if !state.compact_turn && !crate::omp_sessions::plausible_context(used, good) {
                // omp anchors the number on the last assistant message; a turn resumed after a
                // restart can anchor on ~400 tokens against a 700k context. Keep the last good value.
                info!(
                    "context report {used} ignored (last good {good}) chat={}",
                    self.label
                );
                return;
            }
        }
        state.context_good = Some(used);
        let resized = size > 0 && size != state.context.size;
        state.context = ContextUsage { used, size };
        if resized {
            let _ = self.store.set_pref(&self.key, "context_size", &size.to_string());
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
            info!("option changed by omp {} {config_id}: {old} -> {new}", self.label);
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
                if !updated.get("thinking").map(Value::is_object).unwrap_or(false) {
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
        self.ask_person(questions).await
    }

    /// One field of the ask tool's HTML form.
    ///
    /// Since omp 18.19 the ask tool takes an HTML form, and a host without a form dialog (RPC) gets
    /// it one field at a time: `select` for a radio or checkbox group, `input` for a text field,
    /// `editor` for a textarea or a prefilled field. Cancelling any of them makes omp fail the whole
    /// ask as "cancelled by the user" and end the turn.
    async fn on_form_field(&self, frame: &Value) -> Value {
        let method = frame.get("method").map(value_text).unwrap_or_default();
        let title = frame.get("title").map(value_text).unwrap_or_default();
        let carried = self.state().form_other.take();
        if method == "input" {
            if let Some((other_title, text)) = carried {
                if other_title == title {
                    // the answer was typed on the select card; omp now asks for the Other text itself
                    return serde_json::json!({"value": text});
                }
            }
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
            .ask_person(vec![serde_json::json!({
                "id": "field",
                "question": title,
                "options": labels,
            })])
            .await;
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
    async fn ask_person(&self, questions: Vec<Value>) -> Value {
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
        let outcome = tokio::time::timeout(Duration::from_secs_f64(timeout), receiver).await;
        let (answer, note) = match outcome {
            Ok(Ok(value)) => (value, "answered"),
            _ => {
                warn!("ask timed out chat={} ({timeout:.0}s)", self.label);
                (serde_json::json!({"cancelled": true, "timedOut": true}), "timed out")
            }
        };
        self.state().ask_slots.retain(|ask| ask.token != token);
        self.set_pending_options(Vec::new());
        let _ = self.surface.retire_options(note).await;
        answer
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
                    .unwrap_or_else(|| {
                        question.get("header").map(value_text).unwrap_or_default()
                    }),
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
                ask.answers.push(answer);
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
        // The strictest rule wins: a "deny" policy refuses everything; plan mode promises the chat
        // only reads, so an "allow" policy must not turn that into writes. Plan mode runs with
        // always-ask, so its reads come here too.
        let policy = approval_policy(&self.config);
        if policy == "deny" {
            info!("permission auto-deny chat={} tool={tool}", self.label);
            return Some(DENY.to_string());
        }
        if self.mode() == "plan" {
            let reads = PLAN_READ_TOOLS.contains(&tool.as_str())
                || (tool == "bash" && crate::allowlist::is_read_only(&command));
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
        if tool == "bash" && !command.is_empty() && crate::allowlist::is_read_only(&command) {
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
        self.state().pending_perm.insert(token.clone(), slot.clone());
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
            agent.run_sender(task_run, rx, wait_on_idle).await;
        });
        *run.sender.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(handle);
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
                    if let Some(sent) = sent {
                        if kind == PostKind::Text {
                            run.stats().text_msg = Some(sent);
                        }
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
                                if taken > 0 && agent.surface.join(&candidate).chars().count() > agent.surface.limit() {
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
                    if agent.post_paced(&body, PostKind::Trace, false).await.is_none() {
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
            body = format!("…\n{}", body.chars().rev().take(REASONING_CHARS).collect::<String>().chars().rev().collect::<String>());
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
        if !final_pass {
            if let Some(cut) = visible.rfind("<<") {
                if !visible[cut..].contains(">>") {
                    visible = visible[..cut].to_string();
                }
            }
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
            (entry, buf.inputs.get(call_id).cloned().unwrap_or(Value::Null))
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
            if entry.status.is_empty() { "-" } else { &entry.status },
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
        run.post(PostKind::Trace, body, false);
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
            let mut command = raw_input
                .get("command")
                .map(value_text)
                .unwrap_or_default();
            if SKILL_TOOLS.contains(&named.as_str()) {
                if let Some(name) = raw_input.get("name").map(value_text).filter(|v| !v.is_empty()) {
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
                kind: if kind.is_empty() { "tool".to_string() } else { kind },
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
                            task.get("name").map(value_text).unwrap_or_else(|| "?".into()),
                            task.get("agent").map(value_text).unwrap_or_else(|| "task".into())
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
                    .chars()
                    .take(80)
                    .collect();
                let first = tasks.first().cloned().unwrap_or(Value::Null);
                let mut brief = task_brief(&first.get("task").map(value_text).unwrap_or_default());
                if let Some(tools) = first.get("tools").and_then(Value::as_array) {
                    if !tools.is_empty() {
                        brief = format!(
                            "{brief} · tools: {}",
                            tools.iter().map(value_text).collect::<Vec<_>>().join(", ")
                        )
                        .chars()
                        .take(160)
                        .collect();
                    }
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
                buf.stats_tools();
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
        if let Some(handle) = run
            .sender
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
        {
            let _ = handle.await;
        }
        drop(run.typing.lock().unwrap_or_else(|poison| poison.into_inner()).take());
        let raw = run.buf().answer.clone();
        let (_, mut options) = crate::questions::extract(&raw);
        let mut question = crate::questions::question_of(&raw);
        if self.mode() == "plan" && !raw.trim().is_empty() && !self.state().user_cancel {
            // the plan's own question buttons would bypass the review; the review replaces them
            options = PLAN_OPTIONS.iter().map(|option| option.to_string()).collect();
            question = String::new();
            self.state().plan_review = "pending".to_string();
        }
        if !options.is_empty() {
            if self.offer_options(&options, &question).await.is_err() {
                warn!("could not offer options chat={}", self.label);
            }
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
        let _closer = RunCloser { run: run.clone() };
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
            let _ = self.store.end_turn(&self.key);
        }
        let usage = result.usage.clone();
        let tools = run.stats().tools;
        info!(
            "turn end chat={} stop={} tools={} in={} out={} cached={} duration={:.1}s",
            self.label,
            result.stop_reason,
            tools,
            value_text(usage.get("inputTokens").unwrap_or(&Value::Null)),
            value_text(usage.get("outputTokens").unwrap_or(&Value::Null)),
            value_text(usage.get("cachedReadTokens").unwrap_or(&Value::Null)),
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
            Ok(state) => truthy(state.get("hasPendingAsyncWork").unwrap_or(&Value::Bool(false))),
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
        let existing = {
            let mut state = self.state();
            match state.pending_wait.as_ref() {
                Some(handle) if !handle.is_finished() => return,
                _ => state.pending_wait.take(),
            }
        };
        drop(existing);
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
                    break;
                }
            }
            info!("background work done chat={}", agent.label);
        });
        let mut state = self.state();
        // a previous wait finished while this one was being set up: keep the new one
        if let Some(old) = state.pending_wait.replace(handle) {
            if !old.is_finished() {
                old.abort();
            }
        }
    }

    fn end_pending_wait(&self) {
        let handle = self.state().pending_wait.take();
        if let Some(handle) = handle {
            handle.abort();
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
                if let Some(job) = job_from_frame(&frame) {
                    if !job.name.is_empty() {
                        listed.insert((job.parent.clone(), job.name.clone()));
                        let update = Update {
                            kind: "subagent".to_string(),
                            session_id: self.session_id(),
                            raw: frame,
                        };
                        self.on_subagent(&update, true).await;
                    }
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
        if self.client().map(|client| client.subagent_frames()).unwrap_or(false) {
            return true;
        }
        let state = self.state();
        state.job_groups.keys().any(|parent| {
            parent.split('|').next().unwrap_or("") == call_id
        })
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
                job.cost = if fresh.cost > job.cost { fresh.cost } else { job.cost };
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
            let polling = state
                .tasks
                .iter()
                .any(|task| !task.is_finished() && state.job_groups.len() > 0);
            let _ = polling;
            if !final_state {
                start_poll = true;
            }
            if state.job_opening.contains(&fresh.parent) {
                // the summary goes first; this card follows when it opens
                return;
            }
            if reported || final_state {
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
        if start_poll {
            self.start_job_poll();
        }
    }

    fn start_job_poll(&self) {
        let already = {
            let mut state = self.state();
            match state.tasks.last() {
                Some(_) => false,
                None => true,
            }
        };
        let _ = already;
        let Some(agent) = self.me() else { return };
        let handle = tokio::spawn(async move { agent.poll_jobs().await });
        self.state().tasks.push(handle);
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
            if job.model.is_empty() && job.last_intent.is_empty() && !JOB_FINAL.contains(&job.status.as_str()) {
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
            (group, spawned.max(group.len() as i64))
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
            if let Some(last) = last {
                if !force && now - last < JOB_EDIT_GAP {
                    return;
                }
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
        let call_id = raw
            .get("toolCallId")
            .map(value_text)
            .unwrap_or_default();
        if call_id.is_empty() {
            return;
        }
        let mut close = false;
        let mut write = false;
        let mut force = false;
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
                info!(
                    "background job {} job={} started",
                    self.label, job.job_id
                );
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
            write = self.verbose();
            if !self.verbose() && !running {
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
                info!(
                    "background job {} job={job_id} {job_state}",
                    self.label
                );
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
    async fn tick_background(&self) {
        loop {
            if self.state().background.is_empty() {
                return;
            }
            self.sleep(JOB_EDIT_GAP).await;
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

    fn start_background_tick(&self) {
        let Some(agent) = self.me() else { return };
        let handle = tokio::spawn(async move { agent.tick_background().await });
        self.state().tasks.push(handle);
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
        let inner = record.get("record").cloned().unwrap_or_else(|| record.clone());
        let record_id = inner.get("id").map(value_text).unwrap_or_default();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let landed = {
            let mut state = self.state();
            let landed = state.btw_records.get(&record_id).cloned();
            let final_status = landed
                .as_ref()
                .map(|record| value_text(record.get("status").unwrap_or(&Value::Null)))
                .unwrap_or_default();
            if landed.is_none() || !Self::BTW_FINAL.contains(&final_status.as_str()) {
                state.btw_waiters.insert(record_id.clone(), sender);
                None
            } else {
                Some(landed.expect("checked above"))
            }
        };
        let done = match landed {
            Some(record) => record, // a fast answer can land before the waiter exists
            None => match tokio::time::timeout(Duration::from_secs(120.0), receiver).await {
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
        if let Some(run) = self.state().idle_run.clone() {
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
        let _ = self.wait_on_pending_work_started();
    }

    /// The work the chat was waiting on woke the agent; the run shows typing itself.
    fn wait_on_pending_work_started(&self) {}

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
        if self.state().idle_run.is_none() && !self.busy() {
            self.wait_on_pending_work().await;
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
        self.surface.offer_options(options, question).await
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
        let existing: std::collections::BTreeSet<String> =
            crate::schedules::load().unwrap_or_default().keys().cloned().collect();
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
            if problem.is_empty() {
                if let Err(exc) = crate::schedules::validate_calendar(&format!(
                    "{expression} {}",
                    crate::schedules::DEFAULT_TIMEZONE
                )) {
                    problem = exc.to_string();
                }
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
                    .notice(&format!(
                        "schedule {} removed, timer included",
                        item.name
                    ))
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
                std::mem::take(&mut state.tasks)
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
        client
            .session_stats()
            .await
            .map_err(anyhow::Error::new)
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
        let configured = self
            .config
            .str("files", "incoming_dir", &crate::paths::state_dir().join("files").to_string_lossy());
        let base = crate::paths::expand(&configured);
        let parent = base
            .parent()
            .map(|path| path.to_path_buf())
            .unwrap_or_else(|| crate::paths::state_dir());
        let session = self.session_id();
        let name = if session.is_empty() { "session" } else { &session };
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

    pub async fn new_session(&self) -> anyhow::Result<String> {
        self.forget_turn();
        self.end_pending_wait(); // the old session's jobs no longer report to this chat
        {
            // the old context numbers belong to the old session; the next get_state re-reads them
            let mut state = self.state();
            state.compactions_seen = None;
            state.last_plan.clear();
            state.context_good = None;
            state.context_warned = false;
        }
        let alive = self.client().map(|client| client.alive()).unwrap_or(false);
        if alive && !self.busy() {
            // the same process starts the new session; a closed one would resume the old one
            let client = self.client().expect("checked above");
            let session_id = client.new_session().await.map_err(anyhow::Error::new)?;
            let cwd = self.cwd();
            self.state().session_id = session_id.clone();
            let _ = self.store.put(&self.key, &session_id, &cwd);
            self.refresh_options(None).await;
            return Ok(session_id);
        }
        self.close_client().await;
        let _ = self.store.clear(&self.key);
        self.ensure().await?;
        Ok(self.session_id())
    }

    pub async fn load(&self, session_id: &str) -> anyhow::Result<()> {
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

static EPOCH: std::sync::LazyLock<std::time::Instant> = std::sync::LazyLock::new(std::time::Instant::now);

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

    async fn new_session(&self) -> Result<String, AgentError> {
        crate::rpc::AgentClient::new_session(self).await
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
