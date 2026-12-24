//! Telegram transport: long polling, the command menu, per-chat queues and media.
//!
//! Design rule: this module owns transport concerns only (polling, posting each step of a turn,
//! approvals, steering and queueing, session routing). Anything the agent can do itself is
//! forwarded as a prompt.
//!
//! Concurrency: the Bot API is long-polled from one task, and each update is handled in order, the
//! way python-telegram-bot's default concurrency of one does. The handlers that wait on the agent
//! for a long time (`/btw`, an export, a resume) are spawned instead, so a two-minute answer in one
//! chat does not hold back another chat's button tap. Per chat, prompts go through one queue and one
//! worker, in the order they arrived.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use frankenstein::types::{Chat, ChatMember, ChatType, Message, MessageEntity, MessageEntityType};
use frankenstein::updates::{Update, UpdateContent};
use serde_json::Value;

use crate::audience::{Audience, CHANNEL, GROUP, PRIVATE};
use crate::config::{self, Config};
use crate::engine::{self, ChatAgent, Display, NewSession};
use crate::format::{now_wib, tokens, uptime, wib_time};
use crate::gateways;
use crate::logs;
use crate::mdrender::to_html;
use crate::omp_config;
use crate::omp_sessions;
use crate::paths;
use crate::schedules;
use crate::tg_html::{HelpSection, card, change, esc, help_sections, stats_rows};
use crate::tg_surface::{
    self, Button, Keyboard, SendOptions, TelegramSurface, TgApi, TgError, bot_api,
};

/// How long a chat's worker waits before checking whether its agent went idle.
pub const IDLE_CHECK_INTERVAL: f64 = 60.0;
/// This transport owns the store keys under this prefix: sessions, prefs and inflight rows.
pub const KEY_PREFIX: &str = "tg:";

pub const COMMANDS: &[(&str, &str)] = &[
    ("new", "start a fresh session"),
    ("stop", "cancel the turn and its background jobs"),
    ("status", "session, model, mode and process state"),
    ("usage", "token usage for this session"),
    ("stats", "messages, tool calls, tokens and cost from omp"),
    ("context", "context window breakdown from the agent"),
    ("skills", "browse skills and read their SKILL.md"),
    ("commands", "search the agent's own slash commands"),
    ("login", "sign in to a model provider"),
    ("sessions", "list recorded sessions and resume one"),
    ("name", "name this session"),
    ("export", "export this session as HTML"),
    ("handoff", "hand the session off to a fresh context"),
    ("fork", "branch this conversation into a new session"),
    ("cwd", "change working directory (new session)"),
    (
        "model",
        "show or set the model; /model <words> searches, /model refresh reloads",
    ),
    ("mode", "show or set default|plan"),
    ("thinking", "show or set the thinking level"),
    ("approve", "show or set the approval policy"),
    (
        "busy",
        "what a message does mid-turn: steer, followup, queue",
    ),
    (
        "verbose",
        "toggle activity in this chat: trace, todo, notices",
    ),
    ("btw", "ask a side question without touching the session"),
    ("compact", "run omp's context compaction now"),
    ("compaction", "show or set omp's auto-compaction threshold"),
    ("schedule", "scheduled turns: list run now, remove"),
    ("reasoning", "show or hide the agent's thinking"),
    ("advisor", "show or hide the advisor's notes on each turn"),
    (
        "yolo",
        "respawn the agent with approvals off, for this chat only",
    ),
    ("kill", "stop the agent process for this chat"),
    ("whoami", "ids and transport info"),
    ("help", "this list"),
];

/// How often a held message waits for the open ask to close.
pub const ASK_POLL_INTERVAL: f64 = 0.05;
/// `/sessions` keeps to one screen of buttons; the rest are older sessions.
pub const SESSIONS_SHOWN: usize = 10;
pub const BUSY_MODES: [&str; 3] = ["steer", "followup", "queue"];
pub const FOLLOWED_UP: &str = "📥 follow-up queued · runs right after the current turn";

/// Telegram hands a bot at most 20 MB through getFile, whatever files.max_mb allows; a clip above
/// that cannot be fetched at all, so the limit is named in the reply rather than failed silently.
pub const TELEGRAM_GETFILE_MB: f64 = 20.0;

/// Everything a message can carry that is not prose, and the name to use when talking about it.
/// One table serves the log line and the reply to what ompwire cannot read, so they cannot drift.
pub const ATTACHMENT_FIELDS: &[(&str, &str)] = &[
    ("photo", "a photo"),
    ("video", "a video"),
    ("video_note", "a video note"),
    ("animation", "an animation"),
    ("voice", "a voice note"),
    ("audio", "an audio file"),
    ("sticker", "a sticker"),
    ("document", "a file"),
    ("location", "a location pin"),
    ("venue", "a place"),
    ("contact", "a contact"),
    ("poll", "a poll"),
    ("dice", "a dice"),
    ("story", "a story"),
    ("paid_media", "paid media"),
];
/// What no handler takes: the message still arrives, and a message with no reply reads as dropped.
pub const UNREADABLE: &[(&str, &str)] = &[
    ("location", "a location pin"),
    ("venue", "a place"),
    ("contact", "a contact"),
    ("poll", "a poll"),
    ("dice", "a dice"),
    ("story", "a story"),
    ("paid_media", "paid media"),
];

pub const FORWARD_HINT: &str = "Everything else is sent to the agent as a prompt. Its own \
commands work here, including /skill:<name> and /compact.";

/// What a message sent mid-turn does, in the words a person reads on the card.
pub fn busy_note(mode: &str) -> &'static str {
    match mode {
        "steer" => "a message sent mid-turn joins the running turn",
        "followup" => "a message sent mid-turn runs right after the turn, in the same session",
        "queue" => "a message sent mid-turn waits in ompwire's queue",
        _ => "",
    }
}

/// Telegram rejects a duplicate command name, so the menu is deduped before it is sent.
pub fn unique_commands() -> Vec<(String, String)> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out: Vec<(String, String)> = Vec::new();
    for (name, description) in COMMANDS {
        if !seen.insert(name) {
            continue;
        }
        out.push(((*name).to_string(), (*description).to_string()));
    }
    out
}

/// Where a reply to one message goes: its chat, its id, and whether other people read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChatMessage {
    pub chat_id: i64,
    pub message_id: i32,
    pub group: bool,
}

/// One incoming prompt: text, optional image blocks, and where a status line belongs.
#[derive(Clone, Debug, Default)]
pub struct Payload {
    pub text: String,
    pub images: Vec<Value>,
    pub target: Option<ChatMessage>,
    /// who sent it, so a group prompt reads as `[Pandu] ...`
    pub sender_name: Option<String>,
    /// set on a resumed turn: the person's own words, and how many restarts it has survived
    pub original: Option<String>,
    pub resumes: i64,
}

impl Payload {
    pub fn new(text: impl Into<String>, target: Option<ChatMessage>) -> Payload {
        Payload {
            text: text.into(),
            target,
            ..Default::default()
        }
    }

    /// A prompt that came in on a message: where a reply goes, and who to name in a group.
    pub fn from_message(message: &Message, text: impl Into<String>) -> Payload {
        Payload {
            target: target_of(message),
            sender_name: Some(sender_name(message)),
            ..Payload::new(text, None)
        }
    }
}

/// The work one chat's worker takes off its queue.
#[derive(Clone, Debug)]
enum Job {
    Prompt(Payload),
    Resume(Payload, String),
}

#[derive(Clone, Debug)]
struct ChatQueue {
    sender: tokio::sync::mpsc::UnboundedSender<Job>,
    depth: Arc<AtomicUsize>,
}

/// One update's answer to "may this chat talk to the bot".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gate {
    pub chat_id: i64,
    pub kind: &'static str,
    pub sender: Option<u64>,
    pub callback: bool,
    pub addressed: bool,
}

/// What one update is, before any handler runs. Registered commands never reach the forwarder, and
/// an edit never runs a turn a second time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    Command {
        name: String,
        /// true: run off the update loop, so the answer waits on the agent and nothing else does
        spawned: bool,
    },
    /// a slash command this transport does not own: it goes to the agent as a prompt
    ForwardCommand,
    Text,
    Photo,
    Document,
    Media,
    Unsupported,
    Callback,
    Membership,
    Ignore,
}

/// The handlers that wait on the agent for a long time run in the background, or one slow answer
/// would hold back every other chat. These are the ones PTB registered with `block=False`; every
/// other command ran in update order, and still does.
const BACKGROUND_COMMANDS: [&str; 5] = ["stats", "sessions", "export", "handoff", "btw"];

impl Route {
    fn command(name: &str, spawned: bool) -> Route {
        Route::Command {
            name: name.to_string(),
            spawned,
        }
    }
}

/// What a login changed in omp's credential store: provider -> (value, name).
pub type CredentialSnapshot = std::collections::BTreeMap<String, (String, String)>;

/// Transport state: one bot, one poller, one worker per chat that has work.
pub struct Transport {
    config: RwLock<Config>,
    pub(crate) api: Arc<dyn TgApi>,

    started_at: f64,

    pub(crate) credential_db: PathBuf,

    pub(crate) audience: Audience,

    pub(crate) allowed: BTreeSet<i64>,

    /// the bot's own @name, set at startup; a group mention is checked against it
    username: Mutex<String>,
    bot_id: Mutex<i64>,
    agents: Mutex<HashMap<i64, Arc<ChatAgent>>>,
    queues: Mutex<HashMap<i64, ChatQueue>>,
    /// messages typed while a question is open, released once it is answered or skipped
    held: Mutex<HashMap<i64, Vec<Payload>>>,
    /// chats with an ask still open: the task that frees `held` once it closes
    ask_watchers: Mutex<HashSet<i64>>,
    /// chats where "Other answer" was tapped: the next typed message is the answer
    answer_armed: Mutex<HashSet<i64>>,
    /// (chat, title, kind) already written to seen_chats.json by this process
    noted: Mutex<HashSet<(String, String, String)>>,
    /// per-chat skills, and the live `omp login` sessions
    pub(crate) skill_cache: Mutex<HashMap<i64, Vec<crate::catalog::Skill>>>,

    pub(crate) logins: Mutex<HashMap<i64, Arc<crate::login::LoginSession>>>,

    pub(crate) login_seen: Mutex<HashMap<i64, Vec<String>>>,

    pub(crate) login_before: Mutex<HashMap<i64, CredentialSnapshot>>,
    pub(crate) login_cache: Mutex<Vec<crate::catalog::Provider>>,

    pub(crate) login_cache_at: Mutex<f64>,

    /// set on SIGTERM: the worker stops taking turns, so the interrupted one stays on record
    stopping: AtomicBool,
}

impl Transport {
    pub fn new(config: Config, api: Arc<dyn TgApi>) -> Transport {
        let audience = Audience::from_config(&config);
        let allowed: BTreeSet<i64> = audience
            .allowed
            .iter()
            .filter_map(|user| user.parse().ok())
            .collect();
        let credential_db =
            paths::expand(config.str("agent", "credential_db", "~/.omp/agent/agent.db"));
        Transport {
            config: RwLock::new(config),
            api,
            started_at: now(),
            credential_db,
            audience,
            allowed,
            username: Mutex::new(String::new()),
            bot_id: Mutex::new(0),
            agents: Mutex::new(HashMap::new()),
            queues: Mutex::new(HashMap::new()),
            held: Mutex::new(HashMap::new()),
            ask_watchers: Mutex::new(HashSet::new()),
            answer_armed: Mutex::new(HashSet::new()),
            noted: Mutex::new(HashSet::new()),
            skill_cache: Mutex::new(HashMap::new()),
            logins: Mutex::new(HashMap::new()),
            login_seen: Mutex::new(HashMap::new()),
            login_before: Mutex::new(HashMap::new()),
            login_cache: Mutex::new(Vec::new()),
            login_cache_at: Mutex::new(0.0),
            stopping: AtomicBool::new(false),
        }
    }

    /// The transport as a real Bot API client. Used by `serve`.
    pub fn with_token(config: Config) -> Transport {
        let token = config.str("gateway", "credential", "");
        Transport::new(config, bot_api(token))
    }

    pub(crate) fn api(&self) -> &Arc<dyn TgApi> {
        &self.api
    }

    pub(crate) fn config(&self) -> std::sync::RwLockReadGuard<'_, Config> {
        self.config
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn config_mut(&self) -> std::sync::RwLockWriteGuard<'_, Config> {
        self.config
            .write()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    pub(crate) fn s(&self, section: &str, key: &str, default: &str) -> String {
        self.config().str(section, key, default)
    }

    pub(crate) fn f(&self, section: &str, key: &str, default: f64) -> f64 {
        self.config().f64(section, key, default)
    }

    pub(crate) fn b(&self, section: &str, key: &str, default: bool) -> bool {
        self.config().bool(section, key, default)
    }

    fn username(&self) -> String {
        self.username
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    fn bot_id(&self) -> i64 {
        *self
            .bot_id
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    // ------------------------------------------------------------------ agents and queue

    /// One chat's agent; a negative id is a group or a channel, where other people read it.
    pub(crate) fn agent_for(&self, chat_id: i64) -> Arc<ChatAgent> {
        if let Some(agent) = self
            .agents
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&chat_id)
        {
            return Arc::clone(agent);
        }
        let surface: Arc<dyn engine::Surface> =
            Arc::new(TelegramSurface::new(Arc::clone(&self.api), chat_id));
        let config = self.config().clone();
        let key = format!("{KEY_PREFIX}{chat_id}");
        let built = if chat_id < 0 {
            ChatAgent::shared(config, key, surface)
        } else {
            ChatAgent::new(config, key, surface)
        };
        let agent = built.expect("a chat agent");
        self.agents
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(chat_id, Arc::clone(&agent));
        agent
    }

    /// Queue a session to be resumed: it waits for the running turn like every other job.
    pub fn enqueue_resume(
        self: &Arc<Self>,
        chat_id: i64,
        payload: Payload,
        session_id: String,
    ) -> usize {
        self.enqueue_job(chat_id, Job::Resume(payload, session_id))
    }

    fn enqueue_job(self: &Arc<Self>, chat_id: i64, job: Job) -> usize {
        self.push_job(chat_id, job).unwrap_or(0)
    }

    fn push_job(self: &Arc<Self>, chat_id: i64, job: Job) -> Option<usize> {
        {
            let queues = self
                .queues
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if let Some(queue) = queues.get(&chat_id) {
                // counted before it is sent: the worker may take it the instant it lands
                let depth = queue.depth.fetch_add(1, Ordering::SeqCst) + 1;
                if queue.sender.send(job.clone()).is_ok() {
                    return Some(depth);
                }
                queue.depth.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let depth = Arc::new(AtomicUsize::new(1));
        let queue = ChatQueue {
            sender: sender.clone(),
            depth: Arc::clone(&depth),
        };
        self.queues
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(chat_id, queue);
        let transport = Arc::clone(self);
        tokio::spawn(async move {
            transport.worker(chat_id, receiver, depth).await;
        });
        sender.send(job).ok()?;
        Some(1)
    }

    /// The chat's queue length, for `/status`.
    pub fn queue_depth(&self, chat_id: i64) -> usize {
        self.queues
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&chat_id)
            .map(|queue| queue.depth.load(Ordering::SeqCst))
            .unwrap_or(0)
    }

    /// A message sent now is not run while a restart is pending: it would overwrite the record of
    /// the turn that was really interrupted.
    fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    async fn worker(
        self: Arc<Self>,
        chat_id: i64,
        mut receiver: tokio::sync::mpsc::UnboundedReceiver<Job>,
        depth: Arc<AtomicUsize>,
    ) {
        let agent = self.agent_for(chat_id);
        loop {
            let next = tokio::time::timeout(
                Duration::from_secs_f64(IDLE_CHECK_INTERVAL),
                receiver.recv(),
            )
            .await;
            let job = match next {
                Ok(Some(job)) => job,
                Ok(None) => return,
                Err(_) => {
                    // one decision, asked of the agent: `working`, not `busy`, so a run omp started
                    // on its own is not evicted mid-flight (both transports ask the same question)
                    if agent.idle_expired(self.f("session", "idle_timeout", 1800.0)) {
                        tracing::info!("idle eviction for chat {chat_id}");
                        let _ = agent.stop_process().await;
                    }
                    if receiver.is_empty() {
                        return;
                    }
                    continue;
                }
            };
            depth.fetch_sub(1, Ordering::SeqCst);
            if self.is_stopping() {
                continue;
            }
            match job {
                Job::Prompt(payload) => self.run_prompt(chat_id, &agent, payload).await,
                Job::Resume(payload, session_id) => {
                    self.run_resume(chat_id, &agent, &payload, &session_id)
                        .await
                }
            }
        }
    }

    async fn run_prompt(self: &Arc<Self>, chat_id: i64, agent: &Arc<ChatAgent>, payload: Payload) {
        match agent
            .ask(
                &payload.text,
                &payload.images,
                payload.resumes,
                payload.original.as_deref(),
            )
            .await
        {
            Ok(_) => {}
            Err(error) if self.is_stopping() => {
                // the shutdown killed it; the next start resumes
                tracing::info!("turn cut by the shutdown chat={chat_id}: {error}");
            }
            Err(error) => {
                if let Some(agent_error) = error.downcast_ref::<crate::rpc::AgentError>() {
                    self.reply(
                        payload.target,
                        &format!("agent error: {}", logs::redact_error(agent_error)),
                        false,
                    )
                    .await;
                    return;
                }
                if let Some(tg) = error.downcast_ref::<TgError>()
                    && matches!(tg, TgError::Network(_) | TgError::Rejected(_))
                {
                    // the answer is written; only the network to Telegram refused it. Saying "turn
                    // failed" here is what made one timed-out send look like lost work.
                    tracing::warn!("reply not delivered chat={chat_id}: {tg}");
                    self.reply(
                        payload.target,
                        &format!(
                            "reply not delivered: {}. The turn finished, nothing was lost. \
                             Ask again if you need the answer repeated.",
                            logs::redact_error(tg)
                        ),
                        false,
                    )
                    .await;
                    return;
                }
                tracing::error!("turn failed: {error}");
                self.reply(
                    payload.target,
                    &format!("turn failed: {}", logs::redact_error(&error)),
                    false,
                )
                .await;
            }
        }
    }

    async fn run_resume(
        self: &Arc<Self>,
        chat_id: i64,
        agent: &Arc<ChatAgent>,
        payload: &Payload,
        session_id: &str,
    ) {
        match agent.load(session_id).await {
            Ok(()) => {
                tracing::info!(
                    "resume chat={chat_id} session={}",
                    short_session(session_id)
                );
                let body =
                    self.session_card(agent, "⏪ resumed", "history lives in the agent session");
                self.reply(payload.target, &body, true).await;
            }
            Err(error) => {
                self.reply(
                    payload.target,
                    &format!("resume failed: {}", logs::redact_error(&error)),
                    false,
                )
                .await;
            }
        }
    }

    // ------------------------------------------------------------------ gate

    /// Why this update is not taken (`""` when it is): the gateway's audience decides.
    pub(crate) fn refusal(&self, gate: &Gate) -> String {
        if gate.callback {
            // a button press: the person who pressed it, wherever the buttons were posted
            let allowed = gate
                .sender
                .map(|user| self.audience.allowed.contains(&user.to_string()))
                .unwrap_or(false);
            return if allowed {
                String::new()
            } else {
                "sender not allowed".to_string()
            };
        }
        self.audience.admit(
            &gate.chat_id.to_string(),
            gate.kind,
            &gate.sender.map(|user| user.to_string()).unwrap_or_default(),
            gate.addressed,
        )
    }

    pub(crate) fn authorized(&self, gate: &Gate) -> bool {
        self.refusal(gate).is_empty()
    }

    /// The gate facts one update carries.
    pub(crate) fn gate(&self, update: &Update) -> Gate {
        let chat = effective_chat(update);
        let kind = chat
            .map(|chat| match chat.type_field {
                ChatType::Private => PRIVATE,
                ChatType::Channel => CHANNEL,
                _ => GROUP,
            })
            .unwrap_or(PRIVATE);
        let callback = matches!(update.content, UpdateContent::CallbackQuery(_));
        let addressed = kind == GROUP
            && message_of(update)
                .map(|message| self.addressed(message))
                .unwrap_or(false);
        Gate {
            chat_id: chat.map(|chat| chat.id).unwrap_or(0),
            kind,
            sender: effective_user(update).map(|user| user.id),
            callback,
            addressed,
        }
    }

    /// A group message meant for the bot: an @mention of it, a reply to one of its messages, or a
    /// command written for it (`/status@this_bot`).
    pub fn addressed(&self, message: &Message) -> bool {
        if let Some(reply) = &message.reply_to_message
            && reply.from.as_ref().map(|user| user.id as i64) == Some(self.bot_id())
            && self.bot_id() != 0
        {
            return true;
        }
        let text = message
            .text
            .as_deref()
            .or(message.caption.as_deref())
            .unwrap_or("");
        let entities: &[MessageEntity] = message
            .entities
            .as_deref()
            .or(message.caption_entities.as_deref())
            .unwrap_or(&[]);
        let name = self.username().to_lowercase();
        for entity in entities {
            let piece =
                utf16_slice(text, entity.offset as usize, entity.length as usize).to_lowercase();
            if entity.type_field == MessageEntityType::Mention
                && !name.is_empty()
                && piece == format!("@{name}")
            {
                return true;
            }
            if entity.type_field == MessageEntityType::TextMention
                && entity.user.as_ref().map(|user| user.id as i64) == Some(self.bot_id())
                && self.bot_id() != 0
            {
                return true;
            }
            if entity.type_field == MessageEntityType::BotCommand && entity.offset == 0 {
                // a bare /command in a group reaches every bot; only /command@this_bot is ours
                return !name.is_empty() && piece.ends_with(&format!("@{name}"));
            }
        }
        false
    }

    /// Say nothing. A refusal tells a stranger, or a whole group, that a bot answers here; the log
    /// line is where an owner finds out why a message was not taken.
    pub(crate) fn deny(&self, update: &Update) {
        let gate = self.gate(update);
        let reason = self.refusal(&gate);
        let user = gate
            .sender
            .map(|user| user.to_string())
            .unwrap_or_else(|| "-".to_string());
        tracing::info!(
            "update dropped chat={} user={user}: {}",
            gate.chat_id,
            if reason.is_empty() {
                "not allowed"
            } else {
                &reason
            }
        );
    }

    /// A chat this bot was added to is remembered by id and title, for `gateway update` to offer
    /// later: Telegram has no call that lists a bot's chats.
    fn note_chat(&self, chat: &Chat) {
        if chat.type_field == ChatType::Private {
            return;
        }
        let kind = if chat.type_field == ChatType::Channel {
            "channel"
        } else {
            "group"
        };
        let entry = (
            chat.id.to_string(),
            chat.title.clone().unwrap_or_default(),
            kind.to_string(),
        );
        {
            let mut noted = self
                .noted
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if !noted.insert(entry.clone()) {
                return;
            }
        }
        let name = self.s("gateway", "name", "telegram");
        if !gateways::remember_chat(&name, &entry.0, &entry.1, &entry.2) {
            tracing::warn!("could not record chat {}", chat.id);
        }
    }

    // ------------------------------------------------------------------ sending

    /// A plain reply to one message: quoted in a group, a new message in private.
    pub(crate) async fn reply(&self, target: Option<ChatMessage>, text: &str, html: bool) {
        let Some(target) = target else {
            return;
        };
        let options = SendOptions {
            html,
            reply_to: (html || target.group).then_some(target.message_id),
            ..Default::default()
        };
        if let Err(error) = self.api.send_message(target.chat_id, text, &options).await {
            tracing::warn!("reply failed chat={}: {error}", target.chat_id);
        }
    }

    /// A reply quoting the message itself, so it is clear which message went where.
    pub(crate) async fn ack(&self, target: Option<ChatMessage>, text: &str) {
        let Some(target) = target else {
            return;
        };
        let options = SendOptions {
            reply_to: Some(target.message_id),
            ..Default::default()
        };
        if let Err(error) = self.api.send_message(target.chat_id, text, &options).await {
            tracing::warn!("ack failed: {error}");
        }
    }

    /// Post a one-line status/config notice and mirror it into the log.
    pub(crate) async fn announce(&self, chat_id: i64, line: &str) {
        tracing::info!("notice chat={chat_id} {}", line.replace('\n', " | "));
        let options = SendOptions::html();
        if let Err(error) = self.api.send_message(chat_id, line, &options).await {
            tracing::warn!("notice send failed chat={chat_id}: {error}");
        }
    }

    pub(crate) async fn send_html(&self, chat_id: i64, body: &str) {
        if let Err(error) = tg_surface::send_html(&*self.api, chat_id, body).await {
            tracing::warn!("html send failed chat={chat_id}: {error}");
        }
    }

    pub(crate) async fn send_md(&self, chat_id: i64, text: &str) {
        if let Err(error) = tg_surface::send_md(&*self.api, chat_id, text).await {
            tracing::warn!("md send failed chat={chat_id}: {error}");
        }
    }

    // ------------------------------------------------------------------ handlers

    pub async fn on_text(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let chat_id = gate.chat_id;
        let message = match message_of(update) {
            Some(message) => message,
            None => return,
        };
        // the code for a login in progress is relayed to the omp process waiting on it
        let session = self
            .logins
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&chat_id)
            .cloned();
        if let Some(session) = session
            && session.alive()
            && session.awaiting_code()
            && let Some(text) = message.text.as_deref()
        {
            session.send(text);
            tracing::info!(
                "login code relayed chat={chat_id} chars={}",
                text.trim().chars().count()
            );
            self.reply(
                target_of(message),
                "🔑 code sent to omp, waiting for the result…",
                false,
            )
            .await;
            return;
        }
        let Some(text) = message.text.as_deref() else {
            return;
        };
        let payload = Payload::from_message(message, text);
        self.submit(chat_id, payload).await;
    }

    /// A slash command this transport does not own goes to the agent as a prompt.
    ///
    /// `FORWARD_HINT` promises `/skill:<name>` and `/compact` work; without this they die in a
    /// Telegram "unknown command" void.
    pub async fn on_command(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let Some(message) = message_of(update) else {
            return;
        };
        let Some(text) = message.text.as_deref() else {
            return;
        };
        let name = command_name(text);
        if COMMANDS.iter().any(|(command, _)| *command == name) || name == "start" {
            return;
        }
        tracing::info!("forwarding /{name} to the agent chat={}", gate.chat_id);
        self.submit(gate.chat_id, Payload::from_message(message, text))
            .await;
    }

    /// Route one incoming message: into the running turn, the open question, or the queue.
    ///
    /// While the agent works a message means what `agent.busy_mode` says: by default it steers that
    /// turn, the way a person interrupts a colleague. `followup` runs it right after the turn,
    /// `queue` waits in ompwire's FIFO. Anything omp declines to inject lands in the queue. An ask
    /// question owns the message before any of that: it is the answer.
    pub async fn submit(self: &Arc<Self>, chat_id: i64, payload: Payload) {
        let payload = if chat_id < 0 {
            self.framed(payload)
        } else {
            payload
        };
        let agent = self.agent_for(chat_id);
        let armed = self
            .answer_armed
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&chat_id);
        if armed {
            // "Other answer" was tapped: this message is the answer, whatever else is waiting
            if agent.pending_ask().is_some()
                && agent
                    .answer_ask(Some(&payload.text), None, false)
                    .await
                    .unwrap_or(false)
            {
                tracing::info!(
                    "ask answered by typing chat={chat_id} chars={}",
                    payload.text.chars().count()
                );
                self.after_ask(chat_id, &agent).await;
                return;
            }
            self.route(chat_id, &agent, &payload).await;
            self.release_held(chat_id).await;
            return;
        }
        // omp's ask tool holds the turn open: what is typed now is its answer, not a new topic
        if agent.pending_ask().is_some()
            && agent
                .answer_ask(Some(&payload.text), None, false)
                .await
                .unwrap_or(false)
        {
            tracing::info!(
                "ask answered by typing chat={chat_id} chars={}",
                payload.text.chars().count()
            );
            self.after_ask(chat_id, &agent).await;
            return;
        }
        if !agent.pending_options().is_empty() && agent.plan_review() == "pending" {
            // a plan waits for review: whatever is typed now is feedback on it, not a new topic
            agent.set_pending_options(Vec::new());
            let _ = agent
                .surface()
                .retire_options("feedback sent; revising the plan")
                .await;
            self.route(chat_id, &agent, &payload).await;
            return;
        }
        if !agent.pending_options().is_empty() {
            // the agent is waiting on its question; a message about something else must not jump
            // ahead of the answer, so it waits until the question is answered or skipped
            let target = payload.target;
            let position = {
                let mut held = self
                    .held
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                let held = held.entry(chat_id).or_default();
                held.push(payload);
                held.len()
            };
            tracing::info!("held while a question is open chat={chat_id} position={position}");
            self.event(&agent, target, &tg_surface::held_text(position))
                .await;
            return;
        }
        self.route(chat_id, &agent, &payload).await;
    }

    /// A group or channel prompt as the agent should read it: the bot's own @mention taken out, and
    /// the sender named, since one session serves everyone in that chat.
    pub fn framed(&self, payload: Payload) -> Payload {
        let mut text = payload.text.clone();
        let name = self.username();
        if !name.is_empty() {
            text = strip_mention(&text, &name);
        }
        let framed = match payload.sender_name.as_deref() {
            Some(who) if !who.is_empty() => format!("[{who}] {text}"),
            _ => text,
        };
        Payload {
            text: framed,
            ..payload
        }
    }

    /// The question is settled: what was typed meanwhile runs next, in order.
    pub(crate) async fn release_held(self: &Arc<Self>, chat_id: i64) {
        let held = self
            .held
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&chat_id)
            .unwrap_or_default();
        for payload in &held {
            self.enqueue_job(chat_id, Job::Prompt(payload.clone()));
        }
        if !held.is_empty() {
            tracing::info!("released {} held message(s) chat={chat_id}", held.len());
        }
    }

    pub(crate) fn settle_question(&self, chat_id: i64) {
        if let Some(agent) = self
            .agents
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&chat_id)
        {
            agent.set_pending_options(Vec::new());
        }
        self.answer_armed
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&chat_id);
    }

    /// Free what waited on the question, once the ask is really closed.
    ///
    /// A multi-question ask keeps `pending_ask` set after each answer, and the last answer only
    /// clears it when the agent's reader hands the reply to omp. A prompt enqueued before that would
    /// run while omp still waits on the ask, so the release waits for it.
    pub(crate) async fn after_ask(self: &Arc<Self>, chat_id: i64, agent: &Arc<ChatAgent>) {
        self.answer_armed
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&chat_id);
        if agent.pending_ask().is_none() {
            self.release_held(chat_id).await;
            return;
        }
        let watching = {
            let mut watchers = self
                .ask_watchers
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            !watchers.insert(chat_id)
        };
        if watching {
            return;
        }
        let transport = Arc::clone(self);
        let agent = Arc::clone(agent);
        tokio::spawn(async move {
            while agent.pending_ask().is_some() {
                tokio::time::sleep(Duration::from_secs_f64(ASK_POLL_INTERVAL)).await;
            }
            transport
                .ask_watchers
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .remove(&chat_id);
            transport.release_held(chat_id).await;
        });
    }

    pub(crate) async fn route(
        self: &Arc<Self>,
        chat_id: i64,
        agent: &Arc<ChatAgent>,
        payload: &Payload,
    ) {
        if !agent.busy() {
            self.enqueue_job(chat_id, Job::Prompt(payload.clone()));
            return;
        }
        let images = &payload.images;
        let mode = agent.busy_mode();
        let accepted = hands_to_turn(&mode);
        let (outcome, reason, action) = match accepted {
            // the chat asked for the old FIFO: nothing is handed to the running turn
            None => (String::new(), String::new(), Handover::Queue),
            Some(_) => {
                let (outcome, reason) = if mode == "followup" {
                    agent.follow_up(&payload.text, images).await
                } else {
                    agent.steer(&payload.text, images).await
                };
                let action = handover(&outcome);
                (outcome, reason, action)
            }
        };
        match action {
            Handover::Injected => {
                if let Some(accepted) = accepted {
                    self.event(agent, payload.target, accepted).await;
                }
            }
            Handover::Prompt => {
                // the turn ended between the busy check and the hand-over: a fresh prompt
                self.enqueue_job(chat_id, Job::Prompt(payload.clone()));
            }
            Handover::Queue => {
                if accepted.is_some() {
                    tracing::warn!(
                        "{mode} not accepted chat={chat_id} outcome={outcome} reason={}; queueing",
                        if reason.is_empty() { "-" } else { &reason }
                    );
                }
                let depth = self.enqueue_job(chat_id, Job::Prompt(payload.clone()));
                self.event(agent, payload.target, &tg_surface::queued_text(depth))
                    .await;
            }
        }
    }

    /// Where an ordinary message went (steered, queued, held). A quiet chat only ever sees the
    /// answer, so there it is not said.
    async fn event(&self, agent: &Arc<ChatAgent>, target: Option<ChatMessage>, text: &str) {
        if agent.verbose() {
            self.ack(target, text).await;
        }
    }

    // ------------------------------------------------------------------ cards

    /// What the start banner, /new and /status all show, in that order, for this chat.
    pub(crate) fn info_rows(&self, agent: &ChatAgent) -> Vec<(String, String)> {
        let mut rows = engine::agent_rows(agent);
        rows.push((
            "users".to_string(),
            if self.allowed.is_empty() {
                "none".to_string()
            } else {
                self.allowed
                    .iter()
                    .map(|user| user.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            },
        ));
        rows.push(("store".to_string(), self.s("session", "store", "")));
        rows.push(("clock".to_string(), now_wib()));
        rows
    }

    pub(crate) fn session_card(&self, agent: &ChatAgent, title: &str, note: &str) -> String {
        card(title, "", self.info_rows(agent), note)
    }

    /// These commands replace the agent process; doing that mid-turn cut the turn off with an
    /// "agent error". They wait for the turn instead of killing it behind the person's back.
    pub(crate) async fn busy_guard(
        &self,
        agent: &Arc<ChatAgent>,
        target: Option<ChatMessage>,
        command: &str,
    ) -> bool {
        if !agent.busy() {
            return false;
        }
        self.reply(
            target,
            &format!("a turn is still running; {command} waits until it ends, or /stop it first"),
            false,
        )
        .await;
        true
    }

    pub(crate) fn approval_card(&self, policy: &str, footer: &str) -> String {
        let timeout = self.f("approval", "timeout", 120.0);
        let rows = [
            (
                "ask".to_string(),
                "buttons in chat, then allow or reject".to_string(),
            ),
            (
                "allow".to_string(),
                "every tool call auto-approved".to_string(),
            ),
            (
                "deny".to_string(),
                "every tool call auto-rejected".to_string(),
            ),
            ("timeout".to_string(), format!("{timeout:.0}s, then deny")),
        ];
        card(
            "🛡️ approval",
            &format!("{policy} · {}", now_wib()),
            rows,
            if footer.is_empty() {
                "pick a policy below"
            } else {
                footer
            },
        )
    }

    pub(crate) fn approval_keyboard(&self, policy: &str) -> Keyboard {
        Keyboard::new(
            ["ask", "allow", "deny"]
                .into_iter()
                .map(|value| {
                    let mark = if value == policy { "• " } else { "" };
                    vec![Button::callback(
                        format!("{mark}{value}"),
                        format!("ap:{value}"),
                    )]
                })
                .collect(),
        )
    }

    pub(crate) async fn set_policy(
        &self,
        chat_id: i64,
        value: &str,
        anchor: Option<ChatMessage>,
    ) -> String {
        let agent = self
            .agents
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&chat_id)
            .cloned();
        let previous = match &agent {
            Some(agent) => agent.approval_policy(),
            None => config::approval_policy(&self.config()),
        };
        if value == previous {
            tracing::info!("approval.policy unchanged ({value}) chat={chat_id}");
            return "unchanged".to_string();
        }
        let path = self.config().overrides_path();
        {
            let mut config = self.config_mut();
            config.set("approval", "policy", Value::String(value.to_string()));
        }
        // the running agent was started with the old policy; its own live value decides whether a
        // tool asks, so it has to hear about the change too
        if let Some(agent) = &agent {
            agent.set_approval_policy(value);
        }
        let saved = config::save_override(
            "approval",
            "policy",
            Value::String(value.to_string()),
            Some(&path),
        );
        match saved {
            Ok(path) => tracing::info!(
                "config change approval.policy {previous} -> {value} (persisted to {})",
                path.display()
            ),
            Err(error) => {
                tracing::warn!("could not persist approval.policy: {error}");
            }
        }
        let body = self.approval_card(value, &format!("saved · {previous} → {value} · persisted"));
        match anchor {
            // the card that carried the buttons becomes the record of the choice
            Some(anchor) => {
                if let Err(error) = self
                    .api
                    .edit_message(chat_id, anchor.message_id, &body, &SendOptions::html())
                    .await
                {
                    tracing::debug!("approval anchor edit failed: {error}");
                    self.announce(chat_id, &body).await;
                }
            }
            None => self.announce(chat_id, &body).await,
        }
        "changed".to_string()
    }

    pub(crate) fn busy_card(&self, agent: &ChatAgent, footer: &str) -> String {
        self.busy_card_for(&agent.busy_mode(), footer)
    }

    /// The same card from the mode alone, so a test can draw it without an agent process.
    pub fn busy_card_for(&self, mode: &str, footer: &str) -> String {
        let rows = BUSY_MODES
            .iter()
            .map(|mode| (mode.to_string(), busy_note(mode).to_string()))
            .collect::<Vec<_>>();
        card(
            "📨 busy",
            &format!("{mode} · this chat"),
            rows,
            if footer.is_empty() {
                "what a message sent while the agent works does"
            } else {
                footer
            },
        )
    }

    pub(crate) fn busy_keyboard(&self, current: &str) -> Keyboard {
        Keyboard::new(
            BUSY_MODES
                .iter()
                .map(|mode| {
                    let mark = if *mode == current { "• " } else { "" };
                    vec![Button::callback(
                        format!("{mark}{mode}"),
                        format!("busy:{mode}"),
                    )]
                })
                .collect(),
        )
    }

    pub(crate) async fn set_busy(
        &self,
        chat_id: i64,
        agent: &Arc<ChatAgent>,
        value: &str,
        anchor: Option<ChatMessage>,
    ) -> String {
        let previous = agent.busy_mode();
        if value == previous {
            return "unchanged".to_string();
        }
        if let Err(error) = agent.set_busy_mode(value) {
            tracing::warn!("busy mode refused: {error}");
            return "unchanged".to_string();
        }
        tracing::info!("busy mode chat={chat_id} {previous} -> {value}");
        let body = change("busy", &previous, value, busy_note(value));
        if let Some(anchor) = anchor {
            match self
                .api
                .edit_message(chat_id, anchor.message_id, &body, &SendOptions::html())
                .await
            {
                Ok(()) => return "changed".to_string(),
                Err(error) => tracing::debug!("busy anchor edit failed: {error}"),
            }
        }
        self.announce(chat_id, &body).await;
        "changed".to_string()
    }

    // ------------------------------------------------------------------ status rows

    fn session_usage(agent: &ChatAgent) -> Option<omp_sessions::SessionUsage> {
        let session_id = agent.session_id();
        if session_id.is_empty() {
            return None;
        }
        omp_sessions::usage(&session_id)
    }

    /// Where the context is, where omp will compact it, and when it last did.
    fn context_rows(
        agent: &ChatAgent,
        seen: Option<&omp_sessions::SessionUsage>,
    ) -> Vec<(String, String)> {
        let context = agent.context();
        let mut used = context.used;
        if used == 0
            && let Some(seen) = seen
        {
            used = seen.context;
        }
        let size = context.size;
        let compaction = omp_config::read_compaction();
        let threshold = compaction.get("thresholdPercent").and_then(Value::as_i64);
        let mut rows = Vec::new();
        if size > 0 {
            rows.push(("context".to_string(), engine::context_line(used, size)));
        } else {
            rows.push((
                "context".to_string(),
                if used != 0 {
                    format!("{} / limit not reported yet", tokens(Some(used)))
                } else {
                    "unknown".to_string()
                },
            ));
        }
        if compaction.get("enabled") == Some(&Value::Bool(false)) {
            rows.push(("compacts".to_string(), "off".to_string()));
        } else if let Some(threshold) = threshold {
            let at = if size > 0 {
                format!(" ({})", tokens(Some(size * threshold / 100)))
            } else {
                String::new()
            };
            rows.push(("compacts".to_string(), format!("at {threshold}%{at}")));
        }
        if let Some(seen) = seen
            && let Some(last) = seen.compactions.last()
        {
            let times = if seen.compactions.len() > 1 {
                format!(" · {}× this session", seen.compactions.len())
            } else {
                String::new()
            };
            rows.push((
                "last".to_string(),
                format!(
                    "{} · {} → {}{times}",
                    wib_time(&last.at),
                    tokens(Some(last.before)),
                    tokens(Some(last.after))
                ),
            ));
        }
        rows
    }
}

// ---------------------------------------------------------------------------------- callbacks

/// What one `callback_data` string asks for. The prefixes are the wire contract with every
/// keyboard this transport has already posted, so they are read in the order Python read them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Callback {
    Schedule {
        what: String,
        name: String,
    },
    Question {
        choice: String,
    },
    Session(String),
    Busy(String),
    Skill {
        index: Option<i64>,
    },
    SkillPage {
        page: Option<i64>,
    },
    LoginProvider {
        index: Option<i64>,
    },
    LoginPage {
        page: Option<i64>,
    },
    Approval(String),
    Option {
        config_id: String,
        screen: String,
        a: i64,
        b: i64,
    },
    Permission {
        token: String,
        index: Option<i64>,
    },
    Noop,
    Bad,
}

pub fn parse_callback(data: &str) -> Callback {
    if let Some(rest) = data.strip_prefix("sched:") {
        let mut parts = rest.splitn(2, ':');
        let what = parts.next().unwrap_or("").to_string();
        let name = parts.next().unwrap_or("").to_string();
        return Callback::Schedule { what, name };
    }
    if let Some(choice) = data.strip_prefix("qo:") {
        return Callback::Question {
            choice: choice.to_string(),
        };
    }
    if let Some(session_id) = data.strip_prefix("ses:") {
        return Callback::Session(session_id.to_string());
    }
    if let Some(value) = data.strip_prefix("busy:") {
        return Callback::Busy(value.to_string());
    }
    if let Some(index) = data.strip_prefix("skv:") {
        return Callback::Skill {
            index: index.parse().ok(),
        };
    }
    if let Some(page) = data.strip_prefix("skl:") {
        return Callback::SkillPage {
            page: page.parse().ok(),
        };
    }
    if let Some(index) = data.strip_prefix("lgv:") {
        return Callback::LoginProvider {
            index: index.parse().ok(),
        };
    }
    if let Some(page) = data.strip_prefix("lgl:") {
        return Callback::LoginPage {
            page: page.parse().ok(),
        };
    }
    if let Some(value) = data.strip_prefix("ap:") {
        return Callback::Approval(value.to_string());
    }
    if let Some(rest) = data.strip_prefix("o:") {
        let parts: Vec<&str> = rest.split(':').collect();
        if parts.len() < 2 || parts[0] == "noop" {
            return Callback::Noop;
        }
        let number = |value: Option<&&str>| {
            value
                .filter(|value| {
                    !value.is_empty() && value.chars().all(|next| next.is_ascii_digit())
                })
                .and_then(|value| value.parse::<i64>().ok())
                .unwrap_or(0)
        };
        return Callback::Option {
            config_id: parts[0].to_string(),
            screen: parts[1].to_string(),
            a: number(parts.get(2)),
            b: number(parts.get(3)),
        };
    }
    if data == "sk:noop" || data == "lg:noop" {
        // the page counter between the arrows
        return Callback::Noop;
    }
    match data.rsplit_once(':') {
        Some((token, index)) => Callback::Permission {
            token: token.to_string(),
            index: index.parse().ok(),
        },
        None => Callback::Bad,
    }
}

/// The message a card lives on: `None` when the press came from a card too old to edit.
fn callback_message(
    query: &frankenstein::types::CallbackQuery,
    group: bool,
) -> Option<ChatMessage> {
    match query.message.as_ref()? {
        frankenstein::types::MaybeInaccessibleMessage::Message(message) => Some(ChatMessage {
            chat_id: message.chat.id,
            message_id: message.message_id,
            group,
        }),
        frankenstein::types::MaybeInaccessibleMessage::InaccessibleMessage(message) => {
            Some(ChatMessage {
                chat_id: message.chat.id,
                message_id: message.message_id,
                group,
            })
        }
    }
}

// ------------------------------------------------------------------------------------ helpers

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

/// A session id's first eight characters, the way every card names it.
fn short_session(session_id: &str) -> String {
    session_id.chars().take(8).collect()
}

/// Python's `repr()` of a string, which is how the update log names the text.
pub fn py_repr(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    out.push(quote);
    for character in text.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            next if next == quote => {
                out.push('\\');
                out.push(next);
            }
            next if (next as u32) < 0x20 || next as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", next as u32));
            }
            next => out.push(next),
        }
    }
    out.push(quote);
    out
}

/// Python's `text[:limit]`, counted the way a phone counts characters.
pub(crate) fn clip_text(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// Python's `text[:8]` on a session id, `-` when there is none.
fn session_short(agent: &ChatAgent) -> String {
    let session = agent.session_id();
    if session.is_empty() {
        "-".to_string()
    } else {
        short_session(&session)
    }
}

pub(crate) fn message_of(update: &Update) -> Option<&Message> {
    match &update.content {
        UpdateContent::Message(message) | UpdateContent::ChannelPost(message) => Some(message),
        _ => None,
    }
}

fn effective_chat(update: &Update) -> Option<&Chat> {
    match &update.content {
        UpdateContent::Message(message) | UpdateContent::ChannelPost(message) => {
            Some(&message.chat)
        }
        UpdateContent::CallbackQuery(query) => {
            query.message.as_ref().map(|message| match message {
                frankenstein::types::MaybeInaccessibleMessage::Message(message) => &message.chat,
                frankenstein::types::MaybeInaccessibleMessage::InaccessibleMessage(message) => {
                    &message.chat
                }
            })
        }
        UpdateContent::MyChatMember(change) => Some(&change.chat),
        _ => None,
    }
}

fn effective_user(update: &Update) -> Option<&frankenstein::types::User> {
    match &update.content {
        UpdateContent::Message(message) | UpdateContent::ChannelPost(message) => {
            message.from.as_deref()
        }
        UpdateContent::CallbackQuery(query) => Some(&query.from),
        UpdateContent::MyChatMember(change) => Some(&change.from),
        _ => None,
    }
}

pub(crate) fn target_of(message: &Message) -> Option<ChatMessage> {
    Some(ChatMessage {
        chat_id: message.chat.id,
        message_id: message.message_id,
        group: message.chat.type_field != ChatType::Private,
    })
}

/// The command a message opens with, without its leading slash or its `@bot` suffix.
pub fn command_name(text: &str) -> String {
    text.split_whitespace()
        .next()
        .unwrap_or("")
        .split('@')
        .next()
        .unwrap_or("")
        .trim_start_matches('/')
        .to_lowercase()
}

/// The words after the command, the way python-telegram-bot fills `ctx.args`.
pub fn command_args(text: &str) -> Vec<String> {
    text.split_whitespace()
        .skip(1)
        .map(str::to_string)
        .collect()
}

/// Telegram counts entity offsets in UTF-16 code units.
fn utf16_slice(text: &str, offset: usize, length: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().skip(offset).take(length).collect();
    String::from_utf16_lossy(&units)
}

/// A Telegram @mention, taken out of a group prompt; the rest of the words are kept.
fn strip_mention(text: &str, username: &str) -> String {
    let pattern = format!(r"(?i)@{}\b", regex::escape(username));
    let Ok(mention) = regex::Regex::new(&pattern) else {
        return text.to_string();
    };
    let stripped = mention.replace_all(text, "").into_owned();
    if stripped.contains('\n') {
        stripped.trim().to_string()
    } else {
        stripped.split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

/// The name a message carries a clip under: the format's own extension, so the shell can open it.
pub fn media_name(
    kind: &str,
    file_name: Option<&str>,
    mime: &str,
    animated: bool,
    video: bool,
) -> String {
    if kind == "sticker" {
        let suffix = if animated {
            ".tgs"
        } else if video {
            ".webm"
        } else {
            ".webp"
        };
        return crate::attachments::safe_name_or(
            &format!("telegram-{}{suffix}", kind.replace(' ', "-")),
            "file",
        );
    }
    if let Some(name) = file_name
        && !name.is_empty()
    {
        return crate::attachments::safe_name(name);
    }
    let suffix = mime_guess::get_mime_extensions_str(mime)
        .and_then(|extensions| extensions.first())
        .map(|extension| format!(".{extension}"))
        .unwrap_or_default();
    crate::attachments::safe_name_or(
        &format!("telegram-{}{suffix}", kind.replace(' ', "-")),
        "file",
    )
}

/// What the transport already knows about a clip: length and dimensions, when it has them.
pub fn media_facts(
    duration: Option<f64>,
    width: Option<u32>,
    height: Option<u32>,
    emoji: &str,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(seconds) = duration
        && seconds > 0.0
    {
        parts.push(format!("{}s", seconds.round() as i64));
    }
    if let (Some(width), Some(height)) = (width, height)
        && width > 0
        && height > 0
    {
        parts.push(format!("{width}x{height}"));
    }
    if !emoji.is_empty() {
        parts.push(emoji.to_string());
    }
    parts.join(", ")
}

/// The download ceiling for a clip: getFile's own 20 MB cap wins over a larger files.max_mb.
pub fn media_limit(max_mb: f64) -> f64 {
    let mut limits: Vec<f64> = [max_mb, TELEGRAM_GETFILE_MB]
        .into_iter()
        .filter(|value| *value > 0.0)
        .collect();
    limits.sort_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal));
    limits.first().copied().unwrap_or(0.0)
}

/// A session button's label: id, when it last changed, how big, and a mark for this chat's own.
pub fn session_label(row: &omp_sessions::SessionListing, current: &str) -> String {
    let mark = if !row.session_id.is_empty() && row.session_id == current {
        "• "
    } else {
        ""
    };
    let updated = row.updated_at.chars().take(16).collect::<String>();
    format!(
        "{mark}{} · {updated} · {}B",
        short_session(&row.session_id),
        row.size
    )
}

/// `/sessions`: one button per transcript, the full id as its callback data.
pub fn sessions_keyboard(rows: &[omp_sessions::SessionListing], current: &str) -> Keyboard {
    Keyboard::new(
        rows.iter()
            .map(|row| {
                vec![Button::callback(
                    session_label(row, current),
                    format!("ses:{}", row.session_id),
                )]
            })
            .collect(),
    )
}

/// The `/help` body: the menu grouped, then the forwarding hint in italics.
pub fn help_body() -> String {
    let names: HashMap<&str, &str> = COMMANDS.iter().copied().collect();
    let groups: [(&str, &[&str]); 5] = [
        (
            "session",
            &[
                "new", "sessions", "name", "handoff", "export", "fork", "cwd", "schedule", "kill",
            ],
        ),
        (
            "agent",
            &[
                "model",
                "mode",
                "thinking",
                "approve",
                "trace",
                "verbose",
                "reasoning",
                "advisor",
                "yolo",
            ],
        ),
        ("catalog", &["skills", "login", "commands"]),
        (
            "running",
            &[
                "stop",
                "busy",
                "btw",
                "status",
                "usage",
                "stats",
                "context",
                "compact",
                "compaction",
            ],
        ),
        ("info", &["whoami", "help"]),
    ];
    let sections: Vec<HelpSection> = groups
        .iter()
        .map(|(heading, wanted)| HelpSection {
            heading: (*heading).to_string(),
            items: wanted
                .iter()
                .filter_map(|name| {
                    names
                        .get(name)
                        .map(|description| ((*name).to_string(), (*description).to_string()))
                })
                .collect(),
        })
        .collect();
    format!(
        "{}\n\n<i>{}</i>",
        help_sections(&sections),
        esc(FORWARD_HINT)
    )
}

/// Whether a chat may pick up a turn the previous process was cut off in the middle of.
pub fn resumes_a_turn(known: bool, enabled: bool, exhausted: bool) -> bool {
    enabled && known && !exhausted
}

/// Where a message sent while a turn runs goes, as omp's answer says.
///
/// A turn that is still open takes the text (`injected`); one that ended between the busy check
/// and the hand-over leaves a fresh prompt; anything else omp declined, and the message waits in
/// the queue where the old FIFO put it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handover {
    Injected,
    Prompt,
    Queue,
}

pub fn handover(outcome: &str) -> Handover {
    match outcome {
        "injected" => Handover::Injected,
        "promptRequired" => Handover::Prompt,
        _ => Handover::Queue,
    }
}

/// What the chat says when a busy turn takes the message, or `None` for the `queue` mode, where
/// nothing is handed over and the message simply waits its turn.
pub fn hands_to_turn(mode: &str) -> Option<&'static str> {
    match mode {
        "queue" => None,
        "followup" => Some(FOLLOWED_UP),
        _ => Some(tg_surface::STEERED),
    }
}

/// What one update routes to, before any of it is run.
pub fn route(update: &Update) -> Route {
    match &update.content {
        UpdateContent::EditedMessage(_) | UpdateContent::EditedChannelPost(_) => Route::Ignore,
        UpdateContent::CallbackQuery(_) => Route::Callback,
        UpdateContent::MyChatMember(_) => Route::Membership,
        UpdateContent::Message(message) | UpdateContent::ChannelPost(message) => {
            route_message(message)
        }
        _ => Route::Ignore,
    }
}

fn route_message(message: &Message) -> Route {
    let text = message.text.as_deref();
    if let Some(text) = text
        && text.starts_with('/')
    {
        let name = command_name(text);
        if name == "start" {
            return Route::command("help", false);
        }
        if COMMANDS.iter().any(|(command, _)| *command == name) {
            return Route::command(&name, BACKGROUND_COMMANDS.contains(&name.as_str()));
        }
        return Route::ForwardCommand;
    }
    if text.is_some() {
        return Route::Text;
    }
    let image_document = message
        .document
        .as_ref()
        .map(|document| {
            document
                .mime_type
                .as_deref()
                .unwrap_or("")
                .starts_with("image/")
        })
        .unwrap_or(false);
    if message.photo.is_some() || image_document {
        return Route::Photo;
    }
    if message.document.is_some() {
        return Route::Document;
    }
    if message.video.is_some()
        || message.video_note.is_some()
        || message.animation.is_some()
        || message.voice.is_some()
        || message.audio.is_some()
        || message.sticker.is_some()
    {
        return Route::Media;
    }
    Route::Unsupported
}

/// A media object as the handlers need it: what to call it, its id, and what it already knows.
struct Media {
    kind: &'static str,
    file_id: String,
    mime: String,
    size: Option<u64>,
    file_name: Option<String>,
    duration: Option<f64>,
    width: Option<u32>,
    height: Option<u32>,
    emoji: String,
    animated: bool,
    video: bool,
}

fn media_of(message: &Message) -> Option<Media> {
    if let Some(media) = &message.video {
        return Some(Media {
            kind: "video",
            file_id: media.file_id.clone(),
            mime: media.mime_type.clone().unwrap_or_default(),
            size: media.file_size,
            file_name: media.file_name.clone(),
            duration: Some(f64::from(media.duration)),
            width: Some(media.width),
            height: Some(media.height),
            emoji: String::new(),
            animated: false,
            video: false,
        });
    }
    if let Some(media) = &message.video_note {
        return Some(Media {
            kind: "video note",
            file_id: media.file_id.clone(),
            mime: String::new(),
            size: media.file_size,
            file_name: None,
            duration: Some(f64::from(media.duration)),
            width: Some(media.length),
            height: Some(media.length),
            emoji: String::new(),
            animated: false,
            video: false,
        });
    }
    if let Some(media) = &message.animation {
        return Some(Media {
            kind: "animation",
            file_id: media.file_id.clone(),
            mime: media.mime_type.clone().unwrap_or_default(),
            size: media.file_size,
            file_name: media.file_name.clone(),
            duration: Some(f64::from(media.duration)),
            width: Some(media.width),
            height: Some(media.height),
            emoji: String::new(),
            animated: false,
            video: false,
        });
    }
    if let Some(media) = &message.voice {
        return Some(Media {
            kind: "voice note",
            file_id: media.file_id.clone(),
            mime: media.mime_type.clone().unwrap_or_default(),
            size: media.file_size,
            file_name: None,
            duration: Some(f64::from(media.duration)),
            width: None,
            height: None,
            emoji: String::new(),
            animated: false,
            video: false,
        });
    }
    if let Some(media) = &message.audio {
        return Some(Media {
            kind: "audio",
            file_id: media.file_id.clone(),
            mime: media.mime_type.clone().unwrap_or_default(),
            size: media.file_size,
            file_name: media.file_name.clone(),
            duration: Some(f64::from(media.duration)),
            width: None,
            height: None,
            emoji: String::new(),
            animated: false,
            video: false,
        });
    }
    message.sticker.as_ref().map(|media| Media {
        kind: "sticker",
        file_id: media.file_id.clone(),
        mime: "image/webp".to_string(),
        size: media.file_size,
        file_name: None,
        duration: None,
        width: Some(media.width),
        height: Some(media.height),
        emoji: media.emoji.clone().unwrap_or_default(),
        animated: media.is_animated,
        video: media.is_video,
    })
}

/// A person's name as a group prompt shows it: full name first, then the @name.
pub(crate) fn sender_name(message: &Message) -> String {
    if let Some(user) = &message.from {
        let mut name = user.first_name.clone();
        if let Some(last) = &user.last_name {
            name.push(' ');
            name.push_str(last);
        }
        let name = name.trim().to_string();
        if !name.is_empty() {
            return name;
        }
        return user.username.clone().unwrap_or_default();
    }
    message
        .sender_chat
        .as_deref()
        .or(Some(&*message.chat))
        .and_then(|chat| chat.title.clone())
        .unwrap_or_else(|| "channel".to_string())
}

/// What a message carries that is not text, a photo, a file or a clip.
fn unreadable_kind(message: &Message) -> Option<&'static str> {
    let present: [(&str, bool); 7] = [
        ("location", message.location.is_some()),
        ("venue", message.venue.is_some()),
        ("contact", message.contact.is_some()),
        ("poll", message.poll.is_some()),
        ("dice", message.dice.is_some()),
        ("story", message.story.is_some()),
        ("paid_media", message.paid_media.is_some()),
    ];
    UNREADABLE
        .iter()
        .find(|(field, _)| present.iter().any(|(name, there)| name == field && *there))
        .map(|(_, what)| *what)
}

/// What kind of attachment a message carries, for the log line that names it.
pub fn attachment_kind(message: &Message) -> &'static str {
    let present: [(&str, bool); 15] = [
        ("photo", message.photo.is_some()),
        ("video", message.video.is_some()),
        ("video_note", message.video_note.is_some()),
        ("animation", message.animation.is_some()),
        ("voice", message.voice.is_some()),
        ("audio", message.audio.is_some()),
        ("sticker", message.sticker.is_some()),
        ("document", message.document.is_some()),
        ("location", message.location.is_some()),
        ("venue", message.venue.is_some()),
        ("contact", message.contact.is_some()),
        ("poll", message.poll.is_some()),
        ("dice", message.dice.is_some()),
        ("story", message.story.is_some()),
        ("paid_media", message.paid_media.is_some()),
    ];
    ATTACHMENT_FIELDS
        .iter()
        .find(|(field, _)| present.iter().any(|(name, there)| name == field && *there))
        .map(|(field, _)| *field)
        .unwrap_or("")
}

/// The login console's own chatter: the chat only needs the actionable lines.
pub const LOGIN_NOISE: [&str; 7] = [
    "Local shortcut",
    "Preferred port",
    "Waiting for browser authentication",
    "Complete login in your browser",
    "Select a provider",
    "Enter number (",
    "Open this URL in your browser",
];

/// Whether one line of `omp login` output is worth a message.
pub fn login_line_wanted(line: &str, seen: &[String]) -> bool {
    let text = line.trim();
    if text.is_empty() {
        return false;
    }
    if is_menu_line(text) {
        return false;
    }
    if LOGIN_NOISE.iter().any(|noise| text.contains(noise)) {
        return false;
    }
    if seen.iter().any(|already| already == text) {
        return false;
    }
    // a long console trace is not a step to follow
    text.chars().count() <= 200
}

/// omp's numbered provider menu (`  3. Anthropic`): the chat already knows which entry it picked,
/// so streaming the whole list buries the actionable lines under ~85 rows.
pub fn is_menu_line(text: &str) -> bool {
    let trimmed = text.trim_start();
    let mut chars = trimmed.chars();
    let mut digits = 0;
    while let Some(next) = chars.next() {
        if next.is_ascii_digit() {
            digits += 1;
            continue;
        }
        if next == '.' && digits > 0 {
            let rest = chars.as_str();
            return rest.starts_with(char::is_whitespace) && !rest.trim_start().is_empty();
        }
        return false;
    }
    false
}

// ------------------------------------------------------------------------------------ serve

/// `configure_logging`: the level and the rotating file, with the token redacted.
pub fn configure_logging(config: &Config) {
    let level = config.str("logging", "level", "INFO");
    let target = config.str("logging", "file", "");
    let path = if target.is_empty() {
        None
    } else {
        Some(paths::expand(&target))
    };
    if let Err(error) = crate::logs::install(&level, path.as_deref()) {
        eprintln!("could not set up logging: {error}");
    }
}

/// The entry point `gateway _run` calls: a sync wrapper owning its own runtime, like Python's
/// `asyncio.run`, so a caller from a plain `main` needs nothing.
pub fn serve(config: Config) -> i32 {
    configure_logging(&config);
    let name = config.str("gateway", "name", "?");
    if config.str("gateway", "credential", "").is_empty() {
        println!("error: gateway '{name}' has no credential; run `ompwire gateway start {name}`");
        return 2;
    }
    if config.list("gateway", "allowed_users").is_empty() {
        println!("error: gateway '{name}' has no allowed users, nobody could talk to the bot");
        return 2;
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            println!("error: could not start the runtime: {error}");
            return 2;
        }
    };
    match runtime.block_on(serve_async(config)) {
        Ok(code) => code,
        Err(error) => {
            println!("error: {error}");
            1
        }
    }
}

/// The same entry point for a caller that already owns a runtime.
pub async fn serve_async(config: Config) -> Result<i32> {
    let transport = Arc::new(Transport::with_token(config));
    match transport.run().await {
        Ok(()) => Ok(0),
        Err(error) => {
            if let Some(TgError::Unauthorized) = error.downcast_ref::<TgError>() {
                println!(
                    "\nFAIL Telegram rejected the token for this gateway. It was probably revoked\n\
                     \x20    in @BotFather. Replace it:\n\
                     \x20      ompwire gateway start   (choose this gateway, then a new token)\n\
                     \x20    `ompwire doctor` shows the same check without starting anything."
                );
                return Ok(2);
            }
            if let Some(TgError::Conflict) = error.downcast_ref::<TgError>() {
                println!(
                    "\nFAIL another process is polling this bot (409 Conflict). Telegram delivers\n\
                     \x20    each update to one poller, so updates are being dropped. Stop the other\n\
                     \x20    one: `ompwire gateway list` shows what is running."
                );
                return Ok(2);
            }
            Err(error)
        }
    }
}

impl Transport {
    /// Bring the bot up: menu, identity, banner, poller, and the turns a restart cut off.
    pub async fn run(self: &Arc<Self>) -> Result<()> {
        let commands = unique_commands();
        startup_call("set my commands", || {
            let commands = commands.clone();
            let api = Arc::clone(&self.api);
            async move { api.set_my_commands(&commands).await }
        })
        .await?;
        let me = startup_call("get me", || {
            let api = Arc::clone(&self.api);
            async move { api.get_me().await }
        })
        .await?;
        *self
            .username
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = me.username.clone();
        *self
            .bot_id
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = me.id as i64;
        tracing::info!(
            "ompwire online as @{} (allowed users: {:?}, chats: {:?})",
            me.username,
            self.allowed.iter().collect::<Vec<_>>(),
            if self.audience.chats.is_empty() {
                "none".to_string()
            } else {
                format!("{:?}", self.audience.chats.iter().collect::<Vec<_>>())
            }
        );
        self.startup_banner(&me.username).await;
        self.resume_interrupted().await;
        let poll = self.poll_loop();
        tokio::pin!(poll);
        let stopping = self.wait_for_signal();
        tokio::pin!(stopping);
        tokio::select! {
            result = &mut poll => { result?; }
            _ = &mut stopping => {
                self.stopping.store(true, Ordering::SeqCst);
            }
        }
        self.shutdown_notice().await;
        self.close_logins();
        let agents: Vec<Arc<ChatAgent>> = self
            .agents
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .values()
            .cloned()
            .collect();
        for agent in agents {
            let _ = agent.shutdown().await;
        }
        Ok(())
    }

    /// The poll/event loop: never exits on a transient error, one update at a time.
    async fn poll_loop(self: &Arc<Self>) -> Result<()> {
        let mut offset: Option<i64> = None;
        let mut backoff = 1.0;
        while !self.is_stopping() {
            match self.api.get_updates(offset, 25).await {
                Ok(updates) => {
                    backoff = 1.0;
                    for update in updates {
                        offset = Some(i64::from(update.update_id) + 1);
                        self.dispatch(update).await;
                    }
                }
                // the caller turns a dead credential into the FAIL block
                Err(error @ (TgError::Unauthorized | TgError::Conflict)) => {
                    return Err(anyhow::Error::new(error));
                }
                Err(error) => {
                    let pause = error.retry_after().max(backoff);
                    tracing::warn!("poll failed ({error}); retrying in {pause:.0}s");
                    tokio::time::sleep(Duration::from_secs_f64(pause)).await;
                    backoff = (backoff * 2.0).min(60.0);
                }
            }
        }
        Ok(())
    }

    async fn wait_for_signal(&self) {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut terminate = match signal(SignalKind::terminate()) {
                Ok(signal) => signal,
                Err(_) => return std::future::pending().await,
            };
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    }

    /// Handle one update the way the registered handlers would.
    async fn dispatch(self: &Arc<Self>, update: Update) {
        // group -1: the log line sees every update, edits included
        self.log_update(&update).await;
        match route(&update) {
            Route::Ignore => {}
            Route::Callback => self.on_callback(&update).await,
            Route::Membership => self.on_added(&update).await,
            Route::Command { name, spawned } => {
                if spawned {
                    let transport = Arc::clone(self);
                    tokio::spawn(async move {
                        transport.run_command(&name, &update).await;
                    });
                } else {
                    self.run_command(&name, &update).await;
                }
            }
            Route::ForwardCommand => self.on_command(&update).await,
            Route::Text => self.on_text(&update).await,
            Route::Photo => self.on_photo(&update).await,
            Route::Document => self.on_document(&update).await,
            Route::Media => self.on_media(&update).await,
            Route::Unsupported => self.on_unsupported(&update).await,
        }
    }

    /// Every command in the menu lands here; `/start` is `/help`.
    async fn run_command(self: &Arc<Self>, name: &str, update: &Update) {
        match name {
            "new" => self.cmd_new(update).await,
            "stop" => self.cmd_stop(update).await,
            "status" => self.cmd_status(update).await,
            "usage" => self.cmd_usage(update).await,
            "stats" => self.cmd_stats(update).await,
            "context" => self.cmd_context(update).await,
            "compact" => self.cmd_compact(update).await,
            "compaction" => self.cmd_compaction(update).await,
            "skills" => self.cmd_skills(update).await,
            "login" => self.cmd_login(update).await,
            "commands" => self.cmd_commands(update).await,
            "sessions" => self.cmd_sessions(update).await,
            "name" => self.cmd_name(update).await,
            "export" => self.cmd_export(update).await,
            "handoff" => self.cmd_handoff(update).await,
            "fork" => self.cmd_fork(update).await,
            "cwd" => self.cmd_cwd(update).await,
            "model" => self.cmd_model(update).await,
            "mode" => self.cmd_mode(update).await,
            "thinking" => self.cmd_thinking(update).await,
            "approve" => self.cmd_approve(update).await,
            "busy" => self.cmd_busy(update).await,
            "verbose" => self.cmd_verbose(update).await,
            "reasoning" => self.cmd_reasoning(update).await,
            "advisor" => self.cmd_advisor(update).await,
            "schedule" => self.cmd_schedule(update).await,
            "btw" => self.cmd_btw(update).await,
            "yolo" => self.cmd_yolo(update).await,
            "kill" => self.cmd_kill(update).await,
            "whoami" => self.cmd_whoami(update).await,
            "help" => self.cmd_help(update).await,
            other => tracing::warn!("no handler for /{other}"),
        }
    }

    // ------------------------------------------------------------------ commands

    pub(crate) async fn cmd_new(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let chat_id = gate.chat_id;
        let agent = self.agent_for(chat_id);
        match agent.new_session().await {
            Ok(NewSession::Started(_)) => {}
            Ok(NewSession::Pending) => {
                self.reply(
                    message_of(update).and_then(target_of),
                    "🕒 a turn is still running; the new session starts when it ends, or /stop it first",
                    false,
                )
                .await;
                return;
            }
            Err(error) => {
                // python-telegram-bot's error handler answered this one; keep its words
                self.reply(
                    message_of(update).and_then(target_of),
                    &format!("error: {}", logs::redact_error(&error)),
                    false,
                )
                .await;
                return;
            }
        }
        tracing::info!(
            "new session chat={chat_id} session={}",
            session_short(&agent)
        );
        if !agent.pending_options().is_empty()
            || self
                .answer_armed
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .contains(&chat_id)
        {
            // the question belonged to the old session; what waited on it goes to the new one
            self.settle_question(chat_id);
            let _ = agent.surface().retire_options("closed by /new").await;
        }
        self.release_held(chat_id).await;
        let body = self.session_card(
            &agent,
            "🆕 new session",
            "old sessions stay resumable with /sessions",
        );
        self.reply(message_of(update).and_then(target_of), &body, true)
            .await;
    }

    pub(crate) async fn cmd_stop(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let chat_id = gate.chat_id;
        let agent = self.agent_for(chat_id);
        let cancelled = agent.cancel().await.unwrap_or(false);
        // /stop is the way out of a question that will never be answered. Cancelling the turn left
        // the card in place, so the next message was held behind it and /stop appeared to do
        // nothing (chat 749994884, 2026-11-11).
        let mut note = if cancelled {
            "cancel sent".to_string()
        } else {
            "nothing running".to_string()
        };
        if !agent.pending_options().is_empty() {
            self.settle_question(chat_id);
            let _ = agent.surface().retire_options("closed by /stop").await;
            note.push_str(" · the open question was closed");
        }
        self.reply(message_of(update).and_then(target_of), &note, false)
            .await;
        self.release_held(chat_id).await;
    }

    pub(crate) async fn cmd_status(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let chat_id = gate.chat_id;
        let agent = self.agent_for(chat_id);
        let alive = agent.client().map(|client| client.alive()).unwrap_or(false);
        let mut rows = self.info_rows(&agent);
        rows.push((
            "process".to_string(),
            format!(
                "{} · {}",
                if alive { "alive" } else { "stopped" },
                uptime(now() - agent.started_at())
            ),
        ));
        rows.push((
            "state".to_string(),
            if agent.busy() { "busy" } else { "idle" }.to_string(),
        ));
        rows.push(("queue".to_string(), self.queue_depth(chat_id).to_string()));
        rows.push((
            "work".to_string(),
            format!("{} turns · {} tools", agent.turns(), agent.tools_used()),
        ));
        let seen = Self::session_usage(&agent);
        rows.extend(Self::context_rows(&agent, seen.as_ref()));
        self.reply(
            message_of(update).and_then(target_of),
            &card("📊 status", "", rows, ""),
            true,
        )
        .await;
    }

    pub(crate) async fn cmd_usage(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let agent = self.agent_for(gate.chat_id);
        let seen = Self::session_usage(&agent);
        let mut rows = match &seen {
            None => vec![(
                "tokens".to_string(),
                "unknown (no transcript for this session yet)".to_string(),
            )],
            Some(seen) => vec![
                ("input".to_string(), tokens(Some(seen.input))),
                ("output".to_string(), tokens(Some(seen.output))),
                (
                    "cache".to_string(),
                    format!(
                        "{} read · {} written",
                        tokens(Some(seen.cache_read)),
                        tokens(Some(seen.cache_write))
                    ),
                ),
                ("calls".to_string(), thousands(seen.calls)),
            ],
        };
        rows.extend(Self::context_rows(&agent, seen.as_ref()));
        let body = card(
            "🧮 usage",
            &format!("session {}", session_short(&agent)),
            rows,
            "",
        );
        self.reply(message_of(update).and_then(target_of), &body, true)
            .await;
    }

    pub(crate) async fn cmd_compact(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let chat_id = gate.chat_id;
        let agent = self.agent_for(chat_id);
        let target = message_of(update).and_then(target_of);
        let payload = Payload::new("/compact", target);
        if agent.busy() {
            let depth = self.enqueue_job(chat_id, Job::Prompt(payload));
            self.ack(target, &tg_surface::queued_text(depth)).await;
            return;
        }
        tracing::info!("compact requested chat={chat_id}");
        self.submit(chat_id, payload).await;
    }

    pub(crate) async fn cmd_compaction(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let chat_id = gate.chat_id;
        let agent = self.agent_for(chat_id);
        let target = message_of(update).and_then(target_of);
        let text = message_of(update).and_then(|message| message.text.clone());
        let args = command_args(text.as_deref().unwrap_or(""));
        let arg = args
            .first()
            .map(|value| {
                value
                    .trim()
                    .to_lowercase()
                    .trim_end_matches('%')
                    .to_string()
            })
            .unwrap_or_default();
        if arg.is_empty() {
            let current = omp_config::read_compaction();
            let threshold = current
                .get("thresholdPercent")
                .map(|value| value.to_string())
                .unwrap_or_else(|| "?".to_string());
            let context = agent.context();
            let line = engine::context_line(context.used, context.size);
            let state = if current.get("enabled") == Some(&Value::Bool(false)) {
                "off"
            } else {
                "on"
            };
            let body = card(
                "🗜️ compaction",
                &format!("{state} at {threshold}%"),
                [(
                    "context".to_string(),
                    if context.size > 0 {
                        line
                    } else {
                        "unknown".to_string()
                    },
                )],
                "/compaction 10-95 · /compaction off · /compaction on · applies to every omp \
                 client, new agent processes; /kill restarts this chat's agent",
            );
            self.reply(target, &body, true).await;
            return;
        }
        let changes = if arg == "off" {
            omp_config::CompactionChanges::enabled(false)
        } else if arg == "on" {
            omp_config::CompactionChanges::enabled(true)
        } else {
            let Ok(percent) = arg.parse::<i64>() else {
                self.reply(target, "usage: /compaction [10-95|off|on]", false)
                    .await;
                return;
            };
            omp_config::CompactionChanges::threshold(percent)
        };
        let new = match omp_config::set_compaction(changes) {
            Ok(new) => new,
            Err(error) => {
                self.reply(target, &error.to_string(), false).await;
                return;
            }
        };
        if self.busy_guard(&agent, target, "/compaction").await {
            return;
        }
        let target_state = if new.get("enabled") == Some(&Value::Bool(false)) {
            "off"
        } else {
            "on"
        };
        let threshold = new
            .get("thresholdPercent")
            .map(|value| value.to_string())
            .unwrap_or_else(|| "?".to_string());
        self.announce(
            chat_id,
            &change(
                "compaction",
                target_state,
                &format!("{threshold}%"),
                "applies to every omp client, new agent processes",
            ),
        )
        .await;
    }

    pub(crate) async fn cmd_context(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        // the agent renders a better context report than we could, so ask it
        let chat_id = gate.chat_id;
        let agent = self.agent_for(chat_id);
        let target = message_of(update).and_then(target_of);
        let depth = self.enqueue_job(chat_id, Job::Prompt(Payload::new("/context", target)));
        tracing::info!(
            "context report requested chat={chat_id} busy={} queue={depth}",
            agent.busy()
        );
        if agent.busy() {
            self.ack(target, &tg_surface::queued_text(depth)).await;
        }
    }

    pub(crate) async fn cmd_sessions(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let chat_id = gate.chat_id;
        let agent = self.agent_for(chat_id);
        let target = message_of(update).and_then(target_of);
        if self.busy_guard(&agent, target, "/sessions").await {
            return;
        }
        if let Err(error) = agent.ensure().await {
            tracing::warn!("sessions: agent did not start: {error}");
        }
        let found = agent.list_sessions();
        if found.is_empty() {
            self.reply(target, "no sessions recorded", false).await;
            return;
        }
        let rows: Vec<omp_sessions::SessionListing> =
            found.iter().take(SESSIONS_SHOWN).cloned().collect();
        let keyboard = sessions_keyboard(&rows, &agent.session_id());
        let cwd = agent.cwd();
        let body = card(
            "🗂 sessions",
            &format!("{} of {} · {cwd}", rows.len(), found.len()),
            [],
            "tap one to resume it · • is this chat's session",
        );
        let options = SendOptions {
            html: true,
            keyboard: Some(keyboard),
            ..Default::default()
        };
        if let Err(error) = self.api.send_message(chat_id, &body, &options).await {
            tracing::warn!("sessions card failed chat={chat_id}: {error}");
        }
    }

    pub(crate) async fn cmd_fork(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let agent = self.agent_for(gate.chat_id);
        let target = message_of(update).and_then(target_of);
        if self.busy_guard(&agent, target, "/fork").await {
            return;
        }
        match agent.fork().await {
            Ok(_) => {
                tracing::info!(
                    "fork chat={} session={}",
                    gate.chat_id,
                    session_short(&agent)
                );
                let body =
                    self.session_card(&agent, "🌿 forked", "context copied into a new session id");
                self.reply(target, &body, true).await;
            }
            Err(error) => {
                self.reply(
                    target,
                    &format!("fork failed: {}", logs::redact_error(&error)),
                    false,
                )
                .await;
            }
        }
    }

    pub(crate) async fn cmd_cwd(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let target = message_of(update).and_then(target_of);
        let text = message_of(update).and_then(|message| message.text.clone());
        let args = command_args(text.as_deref().unwrap_or(""));
        let agent = self.agent_for(gate.chat_id);
        let Some(first) = args.first() else {
            self.reply(target, &format!("cwd {}", agent.cwd()), false)
                .await;
            return;
        };
        let directory = paths::expand(first);
        if directory.exists() && !directory.is_dir() {
            self.reply(
                target,
                &format!("exists and is not a directory: {}", directory.display()),
                false,
            )
            .await;
            return;
        }
        if let Err(error) = std::fs::create_dir_all(&directory) {
            self.reply(
                target,
                &format!("error: {}", logs::redact_error(&error)),
                false,
            )
            .await;
            return;
        }
        if self.busy_guard(&agent, target, "/cwd").await {
            return;
        }
        agent.set_cwd(directory.to_string_lossy().to_string());
        if let Err(error) = agent.restart_fresh().await {
            self.reply(
                target,
                &format!("new session failed: {}", logs::redact_error(&error)),
                false,
            )
            .await;
            return;
        }
        tracing::info!(
            "cwd change chat={} cwd={} session={}",
            gate.chat_id,
            directory.display(),
            session_short(&agent)
        );
        let body = self.session_card(
            &agent,
            "📁 cwd changed",
            "a new session starts in that directory",
        );
        self.reply(target, &body, true).await;
    }

    pub(crate) async fn cmd_approve(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let target = message_of(update).and_then(target_of);
        let policy = self.agent_for(gate.chat_id).approval_policy();
        let text = message_of(update).and_then(|message| message.text.clone());
        let args = command_args(text.as_deref().unwrap_or(""));
        if args.is_empty() {
            let options = SendOptions {
                html: true,
                keyboard: Some(self.approval_keyboard(&policy)),
                ..Default::default()
            };
            if let Err(error) = self
                .api
                .send_message(gate.chat_id, &self.approval_card(&policy, ""), &options)
                .await
            {
                tracing::warn!("approval card failed: {error}");
            }
            return;
        }
        let value = args[0].to_lowercase();
        if !["ask", "allow", "deny"].contains(&value.as_str()) {
            self.reply(target, "usage: /approve [ask|allow|deny]", false)
                .await;
            return;
        }
        self.set_policy(gate.chat_id, &value, None).await;
    }

    pub(crate) async fn cmd_verbose(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let agent = self.agent_for(gate.chat_id);
        let on = !agent.verbose();
        agent.set_display(Display::Verbose, on);
        self.announce(
            gate.chat_id,
            &format!(
                "activity (trace, todo list, notices): {} · this chat",
                if on { "on" } else { "off" }
            ),
        )
        .await;
    }

    pub(crate) async fn cmd_reasoning(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let agent = self.agent_for(gate.chat_id);
        let text = message_of(update).and_then(|message| message.text.clone());
        let args = command_args(text.as_deref().unwrap_or(""));
        let wanted = args
            .first()
            .map(|value| value.to_lowercase())
            .unwrap_or_default();
        if ["on", "off", "1", "0", "true", "false", "yes", "no"].contains(&wanted.as_str()) {
            let value = ["on", "1", "true", "yes"].contains(&wanted.as_str());
            agent.set_display(Display::Reasoning, value);
            self.announce(
                gate.chat_id,
                &format!(
                    "reasoning: {} · this chat",
                    if value { "on" } else { "off" }
                ),
            )
            .await;
            return;
        }
        self.announce(
            gate.chat_id,
            &format!(
                "reasoning: {} · `/reasoning on` or `off`",
                if agent.reasoning() { "on" } else { "off" }
            ),
        )
        .await;
    }

    pub(crate) async fn cmd_advisor(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let agent = self.agent_for(gate.chat_id);
        let text = message_of(update).and_then(|message| message.text.clone());
        let args = command_args(text.as_deref().unwrap_or(""));
        let wanted = args
            .first()
            .map(|value| value.to_lowercase())
            .unwrap_or_default();
        if ["on", "off", "1", "0", "true", "false", "yes", "no"].contains(&wanted.as_str()) {
            let value = ["on", "1", "true", "yes"].contains(&wanted.as_str());
            agent.set_display(Display::Advisor, value);
            self.announce(
                gate.chat_id,
                &format!("advisor: {} · this chat", if value { "on" } else { "off" }),
            )
            .await;
            return;
        }
        self.announce(
            gate.chat_id,
            &format!(
                "advisor: {} · `/advisor on` or `off`",
                if agent.advisor() { "on" } else { "off" }
            ),
        )
        .await;
    }

    pub(crate) async fn cmd_commands(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let agent = self.agent_for(gate.chat_id);
        let target = message_of(update).and_then(target_of);
        if let Err(error) = agent.ensure().await {
            tracing::warn!("commands: agent did not start: {error}");
        }
        let text = message_of(update).and_then(|message| message.text.clone());
        let query = command_args(text.as_deref().unwrap_or(""))
            .join(" ")
            .to_lowercase();
        let commands = agent.advertised_commands();
        if commands.is_empty() {
            self.reply(
                target,
                "the agent has not advertised its commands yet; send a prompt first",
                false,
            )
            .await;
            return;
        }
        let hits: Vec<String> = commands
            .iter()
            .filter(|command| query.is_empty() || command.to_lowercase().contains(&query))
            .cloned()
            .collect();
        if hits.is_empty() {
            self.reply(target, &format!("no match for {query}"), false)
                .await;
            return;
        }
        let sample = hits.iter().take(60).cloned().collect::<Vec<_>>().join(", ");
        self.reply(
            target,
            &format!("{} match(es):\n{sample}", hits.len()),
            false,
        )
        .await;
    }

    pub(crate) async fn cmd_busy(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let chat_id = gate.chat_id;
        let agent = self.agent_for(chat_id);
        let target = message_of(update).and_then(target_of);
        let text = message_of(update).and_then(|message| message.text.clone());
        let args = command_args(text.as_deref().unwrap_or(""));
        if args.is_empty() {
            let options = SendOptions {
                html: true,
                keyboard: Some(self.busy_keyboard(&agent.busy_mode())),
                ..Default::default()
            };
            if let Err(error) = self
                .api
                .send_message(chat_id, &self.busy_card(&agent, ""), &options)
                .await
            {
                tracing::warn!("busy card failed: {error}");
            }
            return;
        }
        let value = args[0].to_lowercase();
        if !BUSY_MODES.contains(&value.as_str()) {
            self.reply(
                target,
                &format!("usage: /busy [{}]", BUSY_MODES.join("|")),
                false,
            )
            .await;
            return;
        }
        if value == agent.busy_mode() {
            // a second /busy with the mode already set still deserves an answer, not silence
            self.reply(
                target,
                &format!("busy is already {value} · {}", busy_note(&value)),
                false,
            )
            .await;
            return;
        }
        self.set_busy(chat_id, &agent, &value, None).await;
    }

    pub(crate) async fn cmd_stats(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let agent = self.agent_for(gate.chat_id);
        let target = message_of(update).and_then(target_of);
        match agent.session_stats().await {
            Ok(stats) => {
                let body = card(
                    "📈 stats",
                    &format!("session {}", session_short(&agent)),
                    stats_rows(&stats),
                    "",
                );
                self.reply(target, &body, true).await;
            }
            Err(error) => {
                self.reply(
                    target,
                    &format!("stats failed: {}", logs::redact_error(&error)),
                    false,
                )
                .await;
            }
        }
    }

    pub(crate) async fn cmd_name(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let target = message_of(update).and_then(target_of);
        let text = message_of(update).and_then(|message| message.text.clone());
        let name = command_args(text.as_deref().unwrap_or(""))
            .join(" ")
            .trim()
            .to_string();
        if name.is_empty() {
            self.reply(target, "usage: /name <session name>", false)
                .await;
            return;
        }
        let agent = self.agent_for(gate.chat_id);
        if let Err(error) = agent.rename(&name).await {
            self.reply(
                target,
                &format!("rename failed: {}", logs::redact_error(&error)),
                false,
            )
            .await;
            return;
        }
        tracing::info!(
            "session named chat={} session={}",
            gate.chat_id,
            session_short(&agent)
        );
        let body = card(
            "🏷️ session named",
            &name,
            [("session".to_string(), session_short(&agent))],
            "",
        );
        self.reply(target, &body, true).await;
    }

    pub(crate) async fn cmd_export(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let agent = self.agent_for(gate.chat_id);
        let target = message_of(update).and_then(target_of);
        let path = match agent.export_html().await {
            Ok(path) => path,
            Err(error) => {
                self.reply(
                    target,
                    &format!("export failed: {}", logs::redact_error(&error)),
                    false,
                )
                .await;
                return;
            }
        };
        tracing::info!(
            "session exported chat={} path={}",
            gate.chat_id,
            path.display()
        );
        if let Err(error) = agent.surface().send_file(&path, false).await {
            // the export itself worked: say where the file is instead of losing it behind "error"
            self.reply(
                target,
                &format!(
                    "export written to {}, sending it failed: {error}",
                    path.display()
                ),
                false,
            )
            .await;
        }
    }

    pub(crate) async fn cmd_handoff(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let agent = self.agent_for(gate.chat_id);
        let target = message_of(update).and_then(target_of);
        if self.busy_guard(&agent, target, "/handoff").await {
            return;
        }
        let text = message_of(update).and_then(|message| message.text.clone());
        let instructions = command_args(text.as_deref().unwrap_or("")).join(" ");
        match agent.handoff(&instructions).await {
            Ok(result) => {
                tracing::info!(
                    "handoff chat={} session={}",
                    gate.chat_id,
                    session_short(&agent)
                );
                let saved = result
                    .get("savedPath")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let body = self.session_card(
                    &agent,
                    "🤝 handed off",
                    &if saved.is_empty() {
                        "the session goes on from a summary".to_string()
                    } else {
                        format!("summary saved to {saved}")
                    },
                );
                self.reply(target, &body, true).await;
            }
            Err(error) => {
                self.reply(
                    target,
                    &format!("handoff failed: {}", logs::redact_error(&error)),
                    false,
                )
                .await;
            }
        }
    }

    pub(crate) async fn cmd_btw(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let target = message_of(update).and_then(target_of);
        let text = message_of(update).and_then(|message| message.text.clone());
        let question = command_args(text.as_deref().unwrap_or("")).join(" ");
        let question = question.trim().to_string();
        if question.is_empty() {
            self.reply(target, "usage: /btw <question>", false).await;
            return;
        }
        // a side question: it runs next to a turn and never enters the session's context
        let agent = self.agent_for(gate.chat_id);
        match agent.btw(&question).await {
            Ok(answer) => {
                let body = format!(
                    "💬 <blockquote>{}</blockquote>\n{}",
                    esc(&question),
                    to_html(&answer)
                );
                let options = SendOptions {
                    html: true,
                    reply_to: target.map(|target| target.message_id),
                    ..Default::default()
                };
                if let Err(error) = self.api.send_message(gate.chat_id, &body, &options).await {
                    tracing::debug!("btw html rejected: {error}");
                    self.ack(target, &format!("💬 {question}\n\n{answer}"))
                        .await;
                }
            }
            Err(error) => {
                self.reply(
                    target,
                    &format!("btw failed: {}", logs::redact_error(&error)),
                    false,
                )
                .await;
            }
        }
    }

    pub(crate) async fn cmd_yolo(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let agent = self.agent_for(gate.chat_id);
        let target = message_of(update).and_then(target_of);
        if self.busy_guard(&agent, target, "/yolo").await {
            return;
        }
        let wanted = !agent.yolo();
        tracing::warn!("yolo toggle chat={} -> {wanted}", gate.chat_id);
        if let Err(error) = agent.respawn(wanted).await {
            self.reply(
                target,
                &format!("respawn failed: {}", logs::redact_error(&error)),
                false,
            )
            .await;
            return;
        }
        self.announce(
            gate.chat_id,
            &change(
                "yolo",
                if wanted { "off" } else { "on" },
                if wanted { "on" } else { "off" },
                if wanted {
                    "agent respawned with --approval-mode=yolo"
                } else {
                    "agent respawned with the configured approval mode"
                },
            ),
        )
        .await;
    }

    pub(crate) async fn cmd_kill(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let agent = self.agent_for(gate.chat_id);
        let target = message_of(update).and_then(target_of);
        if agent.has_client() {
            agent.forget_turn();
            let _ = agent.stop_process().await;
            agent.set_client(None);
            tracing::info!("agent killed by user chat={}", gate.chat_id);
            self.announce(gate.chat_id, "agent process stopped").await;
        } else {
            self.reply(target, "no process running", false).await;
        }
    }

    pub(crate) async fn cmd_whoami(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        let mut line = format!(
            "user {} · chat {} ({})",
            gate.sender
                .map(|user| user.to_string())
                .unwrap_or_else(|| "-".to_string()),
            gate.chat_id,
            chat_type_name(update)
        );
        if gate.kind != PRIVATE {
            line.push_str(&format!(
                " · mode {}",
                self.audience.mode(&gate.chat_id.to_string())
            ));
        }
        self.reply(message_of(update).and_then(target_of), &line, false)
            .await;
    }

    pub(crate) async fn cmd_help(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        self.reply(message_of(update).and_then(target_of), &help_body(), true)
            .await;
    }

    pub(crate) async fn cmd_schedule(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let chat_id = gate.chat_id;
        let agent = self.agent_for(chat_id);
        let text = message_of(update).and_then(|message| message.text.clone());
        let args = command_args(text.as_deref().unwrap_or(""));
        let action = args
            .first()
            .map(|value| value.to_lowercase())
            .unwrap_or_else(|| "list".to_string());
        let rest: Vec<String> = args.iter().skip(1).cloned().collect();
        if (action == "remove" || action == "rm") && !rest.is_empty() {
            if let Err(error) = agent.schedule_remove(&rest[0]).await {
                tracing::warn!("schedule remove failed: {error}");
            }
            return;
        }
        if action == "run" && !rest.is_empty() {
            if let Err(error) = agent.schedule_run(&rest[0]).await {
                tracing::warn!("schedule run failed: {error}");
            }
            return;
        }
        let items = schedules::load().unwrap_or_default();
        if items.is_empty() {
            self.send_md(chat_id, "no schedules yet. Just ask, for example: \"every morning at 7, summarise the repo\".")
                .await;
            return;
        }
        let keyboard = Keyboard::new(
            items
                .keys()
                .map(|name| {
                    vec![
                        Button::callback(format!("▶ {name}"), format!("sched:run:{name}")),
                        Button::callback(format!("remove {name}"), format!("sched:rm:{name}")),
                    ]
                })
                .collect(),
        );
        let rows: Vec<String> = items
            .values()
            .map(|item| {
                let when = if item.cron.is_empty() {
                    item.calendar.clone()
                } else {
                    item.cron.clone()
                };
                format!(
                    "{} · {when} · {} → {} · {}",
                    item.name,
                    item.timezone,
                    item.gateway,
                    if item.last_status.is_empty() {
                        "never ran"
                    } else {
                        &item.last_status
                    }
                )
            })
            .collect();
        let body = card(
            "schedules",
            &items.len().to_string(),
            [("scheduled".to_string(), rows.join("\n"))],
            "run one now or remove it with the buttons",
        );
        let options = SendOptions {
            html: true,
            keyboard: Some(keyboard),
            ..Default::default()
        };
        if let Err(error) = self.api.send_message(chat_id, &body, &options).await {
            tracing::warn!("schedule card failed chat={chat_id}: {error}");
        }
    }

    // ------------------------------------------------------------------ media

    /// Forward a Telegram photo to the agent as an image block on the prompt.
    pub async fn on_photo(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let Some(message) = message_of(update) else {
            return;
        };
        let target = target_of(message);
        let (file_id, mut mime) = if let Some(photos) = &message.photo {
            match photos.last() {
                Some(photo) => (photo.file_id.clone(), "image/jpeg".to_string()),
                None => return,
            }
        } else if let Some(document) = &message.document
            && document
                .mime_type
                .as_deref()
                .unwrap_or("")
                .starts_with("image/")
        {
            let mime = document.mime_type.clone().unwrap_or_default();
            (document.file_id.clone(), mime)
        } else {
            return;
        };
        if mime.is_empty() {
            mime = "image/jpeg".to_string();
        }
        let raw = match self.api.download(&file_id).await {
            Ok(raw) => raw,
            Err(error) => {
                tracing::warn!("photo download failed chat={}: {error}", gate.chat_id);
                self.reply(
                    target,
                    &format!("could not fetch the image: {}", logs::redact_error(&error)),
                    false,
                )
                .await;
                return;
            }
        };
        use base64::Engine as _;
        let block = serde_json::json!({
            "type": "image",
            "mimeType": mime,
            "data": base64::engine::general_purpose::STANDARD.encode(&raw),
        });
        let caption = message
            .caption
            .as_deref()
            .map(str::trim)
            .filter(|caption| !caption.is_empty())
            .unwrap_or("Describe this image.")
            .to_string();
        tracing::info!(
            "photo chat={} bytes={} caption={caption:?}",
            gate.chat_id,
            raw.len()
        );
        let payload = Payload {
            images: vec![block],
            ..Payload::from_message(message, caption)
        };
        self.submit(gate.chat_id, payload).await;
    }

    /// Save a document from the chat and hand the agent its path.
    ///
    /// omp's RPC has no general attachment block, and the agent has a shell: a readable path is more
    /// useful than a content type the transport would have to guess at.
    pub async fn on_document(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let Some(message) = message_of(update) else {
            return;
        };
        let target = target_of(message);
        let Some(document) = message.document.clone() else {
            return;
        };
        let max_mb = self.f("files", "max_mb", 20.0);
        if let Some(size) = document.file_size
            && max_mb > 0.0
            && size as f64 > max_mb * 1024.0 * 1024.0
        {
            self.reply(
                target,
                &format!(
                    "too large: {:.1} MB, the limit is {} MB",
                    size as f64 / (1024.0 * 1024.0),
                    fmt_g(max_mb)
                ),
                false,
            )
            .await;
            return;
        }
        let raw = match self.api.download(&document.file_id).await {
            Ok(raw) => raw,
            Err(error) => {
                tracing::warn!("document download failed chat={}: {error}", gate.chat_id);
                self.reply(
                    target,
                    &format!("could not fetch the file: {}", logs::redact_error(&error)),
                    false,
                )
                .await;
                return;
            }
        };
        let directory = self.incoming_dir(gate.chat_id);
        let name = crate::attachments::safe_name_or(
            document.file_name.as_deref().unwrap_or("file"),
            "file",
        );
        let path = match crate::attachments::save(&raw, &name, &directory, max_mb) {
            Ok(path) => path,
            Err(error) => {
                tracing::warn!("document save failed chat={}: {error}", gate.chat_id);
                self.reply(
                    target,
                    &format!("could not save the file: {}", logs::redact_error(&error)),
                    false,
                )
                .await;
                return;
            }
        };
        tracing::info!(
            "document chat={} saved={} bytes={}",
            gate.chat_id,
            path.display(),
            raw.len()
        );
        let summary = crate::attachments::incoming_summary(
            &path,
            document.mime_type.as_deref().unwrap_or(""),
            message.caption.as_deref().unwrap_or(""),
        );
        self.submit(gate.chat_id, Payload::from_message(message, summary))
            .await;
    }

    /// Save a video, voice note or sticker and hand the agent its path.
    pub async fn on_media(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let Some(message) = message_of(update) else {
            return;
        };
        let target = target_of(message);
        let Some(media) = media_of(message) else {
            return;
        };
        let max_mb = self.f("files", "max_mb", 20.0);
        let limit = media_limit(max_mb);
        if let Some(size) = media.size
            && size > 0
            && limit > 0.0
            && size as f64 > limit * 1024.0 * 1024.0
        {
            self.reply(
                target,
                &format!(
                    "too large: {:.1} MB, a Telegram bot can download at most {} MB",
                    size as f64 / (1024.0 * 1024.0),
                    fmt_g(limit)
                ),
                false,
            )
            .await;
            return;
        }
        let raw = match self.api.download(&media.file_id).await {
            Ok(raw) => raw,
            Err(error) => {
                tracing::warn!(
                    "{} download failed chat={}: {error}",
                    media.kind,
                    gate.chat_id
                );
                self.reply(
                    target,
                    &format!(
                        "could not fetch the {}: {}",
                        media.kind,
                        logs::redact_error(&error)
                    ),
                    false,
                )
                .await;
                return;
            }
        };
        let directory = self.incoming_dir(gate.chat_id);
        let name = media_name(
            media.kind,
            media.file_name.as_deref(),
            &media.mime,
            media.animated,
            media.video,
        );
        let path = match crate::attachments::save(&raw, &name, &directory, max_mb) {
            Ok(path) => path,
            Err(error) => {
                tracing::warn!("{} save failed chat={}: {error}", media.kind, gate.chat_id);
                self.reply(
                    target,
                    &format!(
                        "could not save the {}: {}",
                        media.kind,
                        logs::redact_error(&error)
                    ),
                    false,
                )
                .await;
                return;
            }
        };
        tracing::info!(
            "{} chat={} saved={} bytes={}",
            media.kind,
            gate.chat_id,
            path.display(),
            raw.len()
        );
        let facts = media_facts(media.duration, media.width, media.height, &media.emoji);
        let summary = crate::attachments::incoming_summary_kind(
            &path,
            &media.mime,
            message.caption.as_deref().unwrap_or(""),
            media.kind,
            &facts,
        );
        self.submit(gate.chat_id, Payload::from_message(message, summary))
            .await;
    }

    /// Name what arrived instead of letting the chat go silent.
    pub async fn on_unsupported(self: &Arc<Self>, update: &Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let Some(message) = message_of(update) else {
            return;
        };
        if let Some(what) = unreadable_kind(message) {
            tracing::info!("unreadable message chat={} kind={what}", gate.chat_id);
            self.reply(
                target_of(message),
                &format!(
                    "I can't read {what} yet. Send text, a photo, a file, a video or a voice note."
                ),
                false,
            )
            .await;
            return;
        }
        tracing::info!("unhandled message chat={}", gate.chat_id);
    }

    fn incoming_dir(&self, chat_id: i64) -> PathBuf {
        let default = paths::state_dir().join("files");
        let base = self.s("files", "incoming_dir", &default.to_string_lossy());
        paths::expand(base).join(chat_id.to_string())
    }

    // ------------------------------------------------------------------ membership and log

    /// The bot was added to a group or a channel, or removed from one.
    ///
    /// A chat that is not listed yet cannot ask the bot anything, `/whoami` included, so its id
    /// reaches the owner here instead: in a private message, never in the chat itself.
    pub async fn on_added(self: &Arc<Self>, update: &Update) {
        let UpdateContent::MyChatMember(change) = &update.content else {
            return;
        };
        if change.chat.type_field == ChatType::Private {
            return;
        }
        let chat = &change.chat;
        let joined = matches!(
            change.new_chat_member,
            ChatMember::Member(_) | ChatMember::Administrator(_) | ChatMember::Creator(_)
        );
        let listed = self.audience.chats.contains(&chat.id.to_string());
        if joined {
            self.note_chat(chat);
        }
        tracing::info!(
            "bot {} {:?} {} {:?} (listed: {listed})",
            if joined { "added to" } else { "removed from" },
            chat.type_field,
            chat.id,
            chat.title
        );
        let home = self.home_chat();
        let Some(home) = home else {
            return;
        };
        if home < 0 || !joined {
            return;
        }
        let mode = self.audience.mode(&chat.id.to_string());
        let note = if listed {
            format!("listed · mode {mode}")
        } else {
            format!(
                "not listed, so it is ignored · add it: ompwire gateway update {} (it is offered by name)",
                self.s("gateway", "name", "telegram")
            )
        };
        let kind = chat_type_name_of(chat);
        let body = card(
            &format!("➕ added to a {kind}"),
            chat.title.as_deref().unwrap_or(""),
            [("id".to_string(), chat.id.to_string())],
            &note,
        );
        self.announce(home, &body).await;
    }

    pub fn home_chat(&self) -> Option<i64> {
        let home = self.s("gateway", "home_channel", "");
        if !home.trim().is_empty() {
            return home.trim().parse().ok();
        }
        self.allowed.iter().next().copied()
    }

    /// The log line every update gets, edits included.
    pub async fn log_update(&self, update: &Update) {
        if let Some(chat) = effective_chat(update) {
            self.note_chat(chat);
        }
        let gate = self.gate(update);
        let Some(message) = message_of(update) else {
            tracing::info!(
                "update chat={} user={} authorized={} text={:?}",
                gate.chat_id,
                gate.sender
                    .map(|user| user.to_string())
                    .unwrap_or_else(|| "?".to_string()),
                self.authorized(&gate),
                "''"
            );
            return;
        };
        let body = message.text.clone().unwrap_or_default();
        // a video logged only `text=''`, which read the same as an empty message: name what arrived
        let kind = if body.is_empty() {
            attachment_kind(message)
        } else {
            ""
        };
        let clipped = py_repr(&body.chars().take(200).collect::<String>());
        tracing::info!(
            "update chat={} user={} authorized={} text={clipped}{}",
            gate.chat_id,
            gate.sender
                .map(|user| user.to_string())
                .unwrap_or_else(|| "?".to_string()),
            self.authorized(&gate),
            if kind.is_empty() {
                String::new()
            } else {
                format!(" attachment={kind}")
            }
        );
    }

    // ------------------------------------------------------------------ callbacks

    async fn answer_callback(&self, id: &str, text: &str) {
        if let Err(error) = self.api.answer_callback(id, text, false).await {
            tracing::debug!("answer_callback failed: {error}");
        }
    }

    /// A button press: every `callback_data` prefix this transport owns, in the order Python read
    /// them (a `qo:` card is not an `o:` picker, and `sk:noop` is answered quietly).
    pub(crate) async fn on_callback(self: &Arc<Self>, update: &Update) {
        let UpdateContent::CallbackQuery(query) = &update.content else {
            return;
        };
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return;
        }
        let callback_id = query.id.clone();
        let data = query.data.clone().unwrap_or_default();
        let chat_id = gate.chat_id;
        let anchor = callback_message(query, gate.kind != PRIVATE);
        let agent = self.agent_for(chat_id);

        match parse_callback(&data) {
            Callback::Schedule { what, name } => match what.as_str() {
                "new" => {
                    self.answer_callback(&callback_id, "creating…").await;
                    if let Err(error) = agent.schedule_create(&name).await {
                        tracing::warn!("schedule create failed: {error}");
                    }
                }
                "cancel" => {
                    agent.take_pending_schedule(&name);
                    self.answer_callback(&callback_id, "cancelled").await;
                    if let Some(anchor) = anchor
                        && let Err(error) = self
                            .api
                            .edit_message(
                                chat_id,
                                anchor.message_id,
                                "schedule proposal cancelled",
                                &SendOptions::default(),
                            )
                            .await
                    {
                        tracing::debug!("could not rewrite the schedule prompt: {error}");
                    }
                }
                "run" => {
                    self.answer_callback(&callback_id, "running…").await;
                    if let Err(error) = agent.schedule_run(&name).await {
                        tracing::warn!("schedule run failed: {error}");
                    }
                }
                "rm" => {
                    self.answer_callback(&callback_id, "removing…").await;
                    if let Err(error) = agent.schedule_remove(&name).await {
                        tracing::warn!("schedule remove failed: {error}");
                    }
                }
                _ => {}
            },
            Callback::Question { choice } => {
                self.on_question_choice(chat_id, &callback_id, &choice, &agent, anchor)
                    .await;
            }
            Callback::Session(session_id) => {
                if session_id.is_empty() {
                    self.answer_callback(&callback_id, "no session id").await;
                    return;
                }
                if agent.busy() {
                    self.answer_callback(&callback_id, "a turn is running")
                        .await;
                    return;
                }
                self.answer_callback(&callback_id, "resuming…").await;
                tracing::info!(
                    "resume queued chat={chat_id} session={}",
                    short_session(&session_id)
                );
                let payload = Payload::new("", anchor);
                self.enqueue_resume(chat_id, payload, session_id);
            }
            Callback::Busy(value) => {
                if !BUSY_MODES.contains(&value.as_str()) {
                    self.answer_callback(&callback_id, "unknown mode").await;
                    return;
                }
                let outcome = self.set_busy(chat_id, &agent, &value, anchor).await;
                let reply = if outcome == "unchanged" {
                    format!("already {value}")
                } else {
                    format!("busy: {value}")
                };
                self.answer_callback(&callback_id, &reply).await;
            }
            Callback::Skill { index } => {
                self.answer_callback(&callback_id, "").await;
                if let Some(index) = index {
                    self.show_skill(chat_id, index.max(0) as usize).await;
                }
            }
            Callback::SkillPage { page } => {
                self.answer_callback(&callback_id, "").await;
                if let Some(page) = page {
                    self.render_skills(chat_id, page, anchor).await;
                }
            }
            Callback::LoginProvider { index } => {
                self.answer_callback(&callback_id, "memulai login…").await;
                if let Some(index) = index {
                    self.start_login(chat_id, index.max(0) as u32).await;
                }
            }
            Callback::LoginPage { page } => {
                self.answer_callback(&callback_id, "").await;
                if let Some(page) = page {
                    self.render_login(chat_id, page, anchor).await;
                }
            }
            Callback::Approval(value) => {
                let outcome = self.set_policy(chat_id, &value, anchor).await;
                let reply = if outcome == "unchanged" {
                    format!("already {value}")
                } else {
                    format!("policy: {value}")
                };
                self.answer_callback(&callback_id, &reply).await;
            }
            Callback::Option {
                config_id,
                screen,
                a,
                b,
            } => {
                self.on_option_pick(
                    chat_id,
                    &callback_id,
                    &config_id,
                    &screen,
                    a,
                    b,
                    &agent,
                    anchor,
                )
                .await;
            }
            Callback::Permission { token, index } => {
                let label = match index {
                    Some(index) => agent.answer_permission(&token, index.max(0) as usize).await,
                    None => None,
                };
                let reply = match label {
                    Some(label) if !label.is_empty() => label,
                    _ => "expired".to_string(),
                };
                self.answer_callback(&callback_id, &reply).await;
            }
            Callback::Noop => self.answer_callback(&callback_id, "").await,
            Callback::Bad => self.answer_callback(&callback_id, "bad callback").await,
        }
    }

    /// A card's option button: the answer to an open ask, a fresh prompt, or a stale card.
    async fn on_question_choice(
        self: &Arc<Self>,
        chat_id: i64,
        callback_id: &str,
        choice: &str,
        agent: &Arc<ChatAgent>,
        anchor: Option<ChatMessage>,
    ) {
        if choice == "other" {
            if agent.pending_ask().is_none() && agent.pending_options().is_empty() {
                self.answer_callback(callback_id, "that question is closed")
                    .await;
                return;
            }
            self.answer_callback(callback_id, "type your answer").await;
            agent.set_pending_options(Vec::new());
            self.answer_armed
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .insert(chat_id);
            // the buttons go with the choice: a later tap would send an answer nobody chose
            let _ = agent
                .surface()
                .retire_options("type your answer; your next message is it")
                .await;
            return;
        }
        if choice == "skip" {
            self.answer_callback(callback_id, "skipped").await;
            let mut note = "skipped".to_string();
            if agent.pending_ask().is_some() {
                // omp answers with its recommended option (else the first) and carries on
                let _ = agent.answer_ask(None, None, true).await;
                tracing::info!("ask skipped chat={chat_id}");
                note = "skipped · the agent goes on with its recommended option".to_string();
            }
            self.settle_question(chat_id);
            let _ = agent.surface().retire_options(&note).await;
            self.after_ask(chat_id, agent).await;
            return;
        }
        let Ok(index) = choice.parse::<usize>() else {
            self.answer_callback(callback_id, "that option expired")
                .await;
            return;
        };
        if agent.pending_ask().is_some() {
            // omp's ask: the tap is the answer itself, never a prompt that repeats the label
            match agent.answer_ask(None, Some(index), false).await {
                Ok(true) => {}
                _ => {
                    self.answer_callback(callback_id, "that option expired")
                        .await;
                    return;
                }
            }
            self.answer_callback(callback_id, "sent").await;
            tracing::info!("ask answered chat={chat_id} index={index}");
            self.after_ask(chat_id, agent).await;
            return;
        }
        let options = agent.pending_options();
        if index >= options.len() {
            self.answer_callback(callback_id, "that option expired")
                .await;
            return;
        }
        let answer = options[index].clone();
        self.answer_callback(callback_id, "sent").await;
        agent.set_pending_options(Vec::new());
        tracing::info!("question answered chat={chat_id} answer={answer:?}");
        let body = card("❓ answer sent", &answer, [], "waiting for the agent");
        if let Some(anchor) = anchor
            && let Err(error) = self
                .api
                .edit_message(chat_id, anchor.message_id, &body, &SendOptions::html())
                .await
        {
            tracing::debug!("answer card edit failed: {error}");
        }
        self.settle_question(chat_id);
        self.route(chat_id, agent, &Payload::new(answer, anchor))
            .await;
        self.release_held(chat_id).await;
    }

    /// A picker button: `s` selects, `p` goes to the providers, `l` pages one provider's list.
    #[allow(clippy::too_many_arguments)]
    async fn on_option_pick(
        self: &Arc<Self>,
        chat_id: i64,
        callback_id: &str,
        config_id: &str,
        screen: &str,
        a: i64,
        b: i64,
        agent: &Arc<ChatAgent>,
        anchor: Option<ChatMessage>,
    ) {
        if let Err(error) = agent.ensure().await {
            tracing::warn!("picker could not start the agent: {error}");
            self.answer_callback(callback_id, "failed").await;
            let _ = self
                .api
                .send_message(
                    chat_id,
                    &format!("{config_id} failed: {error}"),
                    &SendOptions::default(),
                )
                .await;
            return;
        }
        if config_id == "model" {
            agent.models_ready().await;
        }
        if screen == "s" {
            let options = agent.options();
            let values = Self::values(&options, config_id);
            let Some(value) = values.get(a.max(0) as usize).cloned() else {
                self.answer_callback(callback_id, "failed").await;
                let _ = self
                    .api
                    .send_message(
                        chat_id,
                        &format!("{config_id} failed: no option {a}"),
                        &SendOptions::default(),
                    )
                    .await;
                return;
            };
            let (previous, current) = self.apply_pick(agent, config_id, &value).await;
            self.answer_callback(callback_id, &format!("{config_id}: {value}"))
                .await;
            let body = card(
                &format!("⚙️ {config_id}"),
                &format!("{current} · {}", now_wib()),
                [
                    ("previous".to_string(), previous.clone()),
                    ("session".to_string(), session_short(agent)),
                ],
                if current != previous {
                    "selection applied"
                } else {
                    "already selected"
                },
            );
            if let Some(anchor) = anchor
                && let Err(error) = self
                    .api
                    .edit_message(chat_id, anchor.message_id, &body, &SendOptions::html())
                    .await
            {
                tracing::debug!("picker edit failed: {error}");
            }
            return;
        }
        self.answer_callback(callback_id, "").await;
        if screen == "p" {
            self.show_config(agent, chat_id, config_id, "p", 0, 0, anchor)
                .await;
        } else if screen == "l" {
            self.show_config(agent, chat_id, config_id, "l", a, b, anchor)
                .await;
        }
    }

    // ------------------------------------------------------------------ startup / shutdown

    /// Pick up every turn the previous process was cut off in the middle of.
    ///
    /// The session already holds what the agent did before the restart (omp writes it as it goes),
    /// so the agent is told to check that and finish, not to start over. A turn that was
    /// interrupted again after [`engine::RESUME_LIMIT`] tries is dropped with a note.
    pub async fn resume_interrupted(self: &Arc<Self>) {
        let store = self.s("session", "store", "");
        if store.is_empty() {
            return;
        }
        let Ok((resumable, exhausted)) = engine::resume_plan(paths::expand(&store), KEY_PREFIX)
        else {
            return;
        };
        let enabled = self.b("telegram", "resume_interrupted", true);
        let exhausted_keys: HashSet<String> = exhausted.iter().map(|row| row.0.clone()).collect();
        for (key, prompt, resumes) in resumable.iter().chain(exhausted.iter()) {
            let Ok(chat_id) = key[KEY_PREFIX.len().min(key.len())..].parse::<i64>() else {
                continue;
            };
            let agent = self.agent_for(chat_id);
            // a person on the allow list, or a group or channel the gateway still listens in
            let known = self.allowed.contains(&chat_id)
                || self.audience.chats.contains(&chat_id.to_string());
            if !resumes_a_turn(known, enabled, exhausted_keys.contains(key)) {
                let _ = agent.store().end_turn(key);
                tracing::warn!("interrupted turn dropped chat={chat_id} resumes={resumes}");
                if known {
                    self.send_md(
                        chat_id,
                        "a turn was interrupted by a gateway restart and was not resumed; \
                         send it again if you still need it",
                    )
                    .await;
                }
                continue;
            }
            tracing::info!(
                "resuming interrupted turn chat={chat_id} attempt={}",
                resumes + 1
            );
            // the notice is where the resumed turn answers: an error in it is replied to the notice,
            // and without a target a failed resume said nothing at all
            let notice = tg_surface::send_md(
                &*self.api,
                chat_id,
                "🔁 gateway restarted mid-turn, picking it back up",
            )
            .await
            .inspect_err(|error| tracing::warn!("md send failed chat={chat_id}: {error}"))
            .ok()
            .flatten()
            .map(|sent| ChatMessage {
                chat_id,
                message_id: sent.message_id,
                group: chat_id < 0,
            });
            let mut payload =
                Payload::new(engine::RESUME_PROMPT.replace("{prompt}", prompt), notice);
            payload.original = Some(prompt.clone());
            payload.resumes = resumes + 1;
            self.enqueue_job(chat_id, Job::Prompt(payload));
        }
    }

    /// Say what actually came up, not just that the process started.
    pub async fn startup_banner(self: &Arc<Self>, username: &str) {
        let Some(chat_id) = self.home_chat() else {
            return;
        };
        let mut rows: Vec<(String, String)> = Vec::new();
        let agent = self.agent_for(chat_id);
        if let Err(error) = agent.ensure().await {
            rows.push((
                "error".to_string(),
                format!("agent failed to start: {error}"),
            ));
            tracing::warn!("startup banner agent probe failed: {error}");
        }
        rows.extend(self.info_rows(&agent));
        let body = card(
            "🟢 ompwire",
            &format!("{} · @{username}", crate::update::running_version()),
            rows.clone(),
            "send /help for commands · /status for live state",
        );
        tracing::info!(
            "startup banner: {}",
            rows.iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<_>>()
                .join(" | ")
        );
        let outcome = startup_call("startup banner", || {
            let api = Arc::clone(&self.api);
            let body = body.clone();
            async move { tg_surface::send_html(&*api, chat_id, &body).await }
        })
        .await;
        if let Err(error) = outcome {
            // the bot is up; a banner that never lands is not a reason to stop polling
            tracing::warn!("startup banner send failed: {error}");
        }
    }

    pub async fn shutdown_notice(self: &Arc<Self>) {
        let Some(chat_id) = self.home_chat() else {
            return;
        };
        let agents: Vec<Arc<ChatAgent>> = self
            .agents
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .values()
            .cloned()
            .collect();
        let active = agents
            .iter()
            .filter(|agent| agent.client().map(|client| client.alive()).unwrap_or(false))
            .count();
        let rows = [
            ("uptime".to_string(), uptime(now() - self.started_at)),
            ("agents".to_string(), format!("{active} process(es) closed")),
            (
                "turns".to_string(),
                agents
                    .iter()
                    .map(|agent| agent.turns())
                    .sum::<i64>()
                    .to_string(),
            ),
            (
                "tools".to_string(),
                agents
                    .iter()
                    .map(|agent| agent.tools_used())
                    .sum::<i64>()
                    .to_string(),
            ),
        ];
        let body = card(
            "🔴 ompwire stopping",
            &now_wib(),
            rows.clone(),
            "state is persisted, the next start resumes the same sessions",
        );
        tracing::info!(
            "shutdown notice: {}",
            rows.iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<_>>()
                .join(" | ")
        );
        if let Err(error) = tg_surface::send_html(&*self.api, chat_id, &body).await {
            tracing::warn!("shutdown notice send failed: {error}");
        }
    }
}

/// One startup call, riding out a network blip with a capped exponential backoff (1s doubling to
/// 60s). A credential error is fatal: retrying a dead token forever is a silent never-ready. Before
/// this, one `ConnectTimeout` during startup exited the process and systemd restarted it every few
/// seconds (126 restarts in an hour on 2026-12-11).
async fn startup_call<T, F, Fut>(label: &str, call: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = std::result::Result<T, TgError>>,
{
    startup_call_paced(label, 1.0, call).await
}

async fn startup_call_paced<T, F, Fut>(label: &str, first: f64, mut call: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = std::result::Result<T, TgError>>,
{
    let cap = first * 60.0;
    let mut backoff = first;
    let mut attempt = 0;
    loop {
        attempt += 1;
        match call().await {
            Ok(value) => return Ok(value),
            Err(TgError::Network(message)) => {
                tracing::warn!("{label} failed ({message}); retry {attempt} in {backoff:.0}s");
                tokio::time::sleep(Duration::from_secs_f64(backoff)).await;
                backoff = (backoff * 2.0).min(cap);
            }
            Err(TgError::Flood { retry_after }) => {
                tracing::warn!("{label} was rate limited; retry {attempt} in {retry_after:.0}s");
                tokio::time::sleep(Duration::from_secs_f64(retry_after * first)).await;
                backoff = (backoff * 2.0).min(cap);
            }
            Err(error) => return Err(anyhow::Error::new(error)),
        }
    }
}

/// Python's `f"{count:,}"`: a thousands separator, so `7 calls` and `1,204 calls` read alike.
pub fn thousands(count: i64) -> String {
    let digits = count.unsigned_abs().to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    if count < 0 { format!("-{out}") } else { out }
}

/// Python's `format(value, "g")`: six significant digits, trailing zeros gone.
pub fn fmt_g(value: f64) -> String {
    if value == 0.0 {
        return "0".to_string();
    }
    let exponent = value.abs().log10().floor() as i32;
    if !(-4..6).contains(&exponent) {
        return format!("{value:e}");
    }
    let decimals = (5 - exponent).max(0) as usize;
    let text = format!("{value:.decimals$}");
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        text
    }
}

fn chat_type_name(update: &Update) -> &'static str {
    effective_chat(update)
        .map(chat_type_name_of)
        .unwrap_or("private")
}

fn chat_type_name_of(chat: &Chat) -> &'static str {
    match chat.type_field {
        ChatType::Private => "private",
        ChatType::Group => "group",
        ChatType::Supergroup => "supergroup",
        ChatType::Channel => "channel",
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::config::Config;
    use crate::tg_surface::fake::{Call, FakeApi};

    /// A transport over the recording bot API: no network, no agent, no filesystem.
    fn transport_from(gateway: serde_json::Value) -> (Arc<Transport>, Arc<FakeApi>) {
        let mut data = crate::config::defaults();
        data.insert("gateway".to_string(), gateway);
        data.insert("session".to_string(), json!({"store": ""}));
        let config = Config {
            data,
            path: None,
            warnings: Vec::new(),
            overrides_path: None,
        };
        let api = FakeApi::new();
        let transport = Arc::new(Transport::new(config, Arc::clone(&api) as Arc<dyn TgApi>));
        (transport, api)
    }

    fn transport_with_api() -> (Arc<Transport>, Arc<FakeApi>) {
        transport_from(json!({"name": "telegram", "allowed_users": ["7"]}))
    }

    fn transport() -> Arc<Transport> {
        transport_with_api().0
    }

    fn group_with_api() -> (Arc<Transport>, Arc<FakeApi>) {
        transport_from(json!({
            "name": "telegram",
            "allowed_users": ["749994884"],
            "groups": [-1001111, -1002222],
        }))
    }

    fn with_group() -> Arc<Transport> {
        group_with_api().0
    }

    fn gate_ready(transport: &Arc<Transport>, username: &str, bot_id: i64) {
        *transport
            .username
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = username.to_string();
        *transport
            .bot_id
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = bot_id;
    }

    fn update(value: serde_json::Value) -> Update {
        serde_json::from_value(value).expect("an update")
    }

    fn private_text(text: &str) -> Update {
        update(json!({"update_id": 1, "message": {
            "message_id": 10, "date": 0,
            "chat": {"id": 7, "type": "private"},
            "from": {"id": 7, "is_bot": false, "first_name": "Pandu"},
            "text": text,
        }}))
    }

    fn group_text(text: &str, entities: serde_json::Value, reply_to_bot: bool) -> Update {
        let mut message = json!({
            "message_id": 11, "date": 0,
            "chat": {"id": -1001111, "type": "supergroup", "title": "Dev"},
            "from": {"id": 749994884, "is_bot": false, "first_name": "Pandu"},
            "text": text,
            "entities": entities,
        });
        if reply_to_bot {
            message["reply_to_message"] = json!({
                "message_id": 9, "date": 0,
                "chat": {"id": -1001111, "type": "supergroup", "title": "Dev"},
                "from": {"id": 555, "is_bot": true, "first_name": "vidura"},
                "text": "earlier",
            });
        }
        update(json!({"update_id": 2, "message": message}))
    }

    fn channel_post(text: &str) -> Update {
        update(json!({"update_id": 3, "channel_post": {
            "message_id": 12, "date": 0,
            "chat": {"id": -1002222, "type": "channel", "title": "Rilis"},
            "text": text,
        }}))
    }

    // ------------------------------------------------------------------ the menu

    #[test]
    fn the_menu_carries_the_new_commands_and_no_duplicates() {
        let names: Vec<&str> = COMMANDS.iter().map(|(name, _)| *name).collect();
        let unique: HashSet<&str> = names.iter().copied().collect();
        assert_eq!(
            names.len(),
            unique.len(),
            "Telegram rejects a duplicate command name"
        );
        for wanted in ["busy", "stats", "name", "export", "handoff", "btw"] {
            assert!(names.contains(&wanted), "{wanted}");
        }
        for gone in ["steer", "queue", "resume", "continue"] {
            assert!(!names.contains(&gone), "{gone}");
        }
        assert!(
            COMMANDS
                .iter()
                .all(|(_, description)| !description.is_empty())
        );
    }

    #[test]
    fn every_command_in_the_menu_has_its_own_route() {
        for (name, _) in COMMANDS {
            let route = route(&private_text(&format!("/{name}")));
            match route {
                Route::Command { name: routed, .. } => assert_eq!(&routed, name),
                other => panic!("/{name} routed to {other:?}"),
            }
        }
    }

    #[test]
    fn only_the_commands_that_wait_on_the_agent_are_spawned() {
        // PTB ran these with block=False: one slow answer must not hold back another chat's tap,
        // an approval included. Every other command ran in update order, and still does.
        for name in BACKGROUND_COMMANDS {
            match route(&private_text(&format!("/{name}"))) {
                Route::Command { spawned, .. } => assert!(spawned, "{name}"),
                other => panic!("{name} routed to {other:?}"),
            }
        }
        for name in ["status", "new", "help"] {
            match route(&private_text(&format!("/{name}"))) {
                Route::Command { spawned, .. } => assert!(!spawned, "{name}"),
                other => panic!("{name} routed to {other:?}"),
            }
        }
    }

    #[test]
    fn start_is_help() {
        assert_eq!(
            route(&private_text("/start")),
            Route::Command {
                name: "help".to_string(),
                spawned: false
            }
        );
    }

    #[test]
    fn an_agent_command_is_forwarded_and_plain_prose_is_a_prompt() {
        assert_eq!(route(&private_text("/skill:plan")), Route::ForwardCommand);
        assert_eq!(route(&private_text("halo")), Route::Text);
    }

    #[test]
    fn an_edited_message_never_runs_a_turn() {
        for (label, message) in [
            (
                "text",
                json!({"message_id": 1, "date": 0, "chat": {"id": 7, "type": "private"},
                       "from": {"id": 7, "is_bot": false, "first_name": "P"},
                       "text": "/new"}),
            ),
            (
                "image document",
                json!({"message_id": 2, "date": 0, "chat": {"id": 7, "type": "private"},
                       "from": {"id": 7, "is_bot": false, "first_name": "P"},
                       "document": {"file_id": "d", "file_unique_id": "u", "mime_type": "image/png"}}),
            ),
            (
                "video",
                json!({"message_id": 3, "date": 0, "chat": {"id": 7, "type": "private"},
                       "from": {"id": 7, "is_bot": false, "first_name": "P"},
                       "video": {"file_id": "v", "file_unique_id": "u", "width": 9, "height": 9,
                                 "duration": 2}}),
            ),
        ] {
            let edited = update(json!({"update_id": 9, "edited_message": message}));
            assert_eq!(route(&edited), Route::Ignore, "an edited {label} message");
        }
    }

    #[test]
    fn a_message_routes_by_what_it_carries() {
        let photo = update(json!({"update_id": 4, "message": {
            "message_id": 4, "date": 0, "chat": {"id": 7, "type": "private"},
            "from": {"id": 7, "is_bot": false, "first_name": "P"},
            "photo": [{"file_id": "p", "file_unique_id": "p", "width": 9, "height": 9}],
        }}));
        assert_eq!(route(&photo), Route::Photo);
        let document = update(json!({"update_id": 5, "message": {
            "message_id": 5, "date": 0, "chat": {"id": 7, "type": "private"},
            "from": {"id": 7, "is_bot": false, "first_name": "P"},
            "document": {"file_id": "d", "file_unique_id": "u", "mime_type": "application/pdf"},
        }}));
        assert_eq!(route(&document), Route::Document);
        let sticker = update(json!({"update_id": 6, "message": {
            "message_id": 6, "date": 0, "chat": {"id": 7, "type": "private"},
            "from": {"id": 7, "is_bot": false, "first_name": "P"},
            "sticker": {"file_id": "s", "file_unique_id": "u", "type": "regular",
                        "width": 1, "height": 1, "is_animated": false, "is_video": false},
        }}));
        assert_eq!(route(&sticker), Route::Media);
        let location = update(json!({"update_id": 7, "message": {
            "message_id": 7, "date": 0, "chat": {"id": 7, "type": "private"},
            "from": {"id": 7, "is_bot": false, "first_name": "P"},
            "location": {"latitude": 1.0, "longitude": 2.0},
        }}));
        assert_eq!(route(&location), Route::Unsupported);
    }

    // ------------------------------------------------------------------ the gate

    fn gate(chat: i64, kind: &'static str, sender: Option<u64>, addressed: bool) -> Gate {
        Gate {
            chat_id: chat,
            kind,
            sender,
            callback: false,
            addressed,
        }
    }

    #[test]
    fn a_private_chat_from_the_owner_is_taken() {
        let transport = transport();
        assert!(transport.authorized(&gate(7, PRIVATE, Some(7), false)));
    }

    #[test]
    fn a_stranger_in_a_private_chat_is_refused() {
        let transport = transport();
        assert_eq!(
            transport.refusal(&gate(99, PRIVATE, Some(99), false)),
            "sender not allowed"
        );
    }

    #[test]
    fn a_group_message_without_a_mention_is_ignored() {
        let transport = with_group();
        assert_eq!(
            transport.refusal(&gate(-1001111, GROUP, Some(749994884), false)),
            "not addressed"
        );
    }

    #[test]
    fn an_at_mention_of_this_bot_addresses_it() {
        let transport = with_group();
        gate_ready(&transport, "vidura_bot", 555);
        let mention = json!([{"type": "mention", "offset": 0, "length": 11}]);
        let message = group_text("@vidura_bot cek server", mention, false);
        assert!(transport.authorized(&transport.gate(&message)));
    }

    #[test]
    fn a_mention_of_another_bot_does_not_address_it() {
        let transport = with_group();
        gate_ready(&transport, "vidura_bot", 555);
        let other = json!([{"type": "mention", "offset": 0, "length": 10}]);
        let message = group_text("@other_bot cek", other, false);
        assert_eq!(
            transport.refusal(&transport.gate(&message)),
            "not addressed"
        );
    }

    #[test]
    fn a_reply_to_the_bot_addresses_it() {
        let transport = with_group();
        gate_ready(&transport, "vidura_bot", 555);
        let message = group_text("salah", json!([]), true);
        assert!(transport.authorized(&transport.gate(&message)));
    }

    #[test]
    fn only_a_command_written_for_this_bot_counts() {
        let transport = with_group();
        gate_ready(&transport, "vidura_bot", 555);
        let written = json!([{"type": "bot_command", "offset": 0, "length": 18}]);
        let bare = json!([{"type": "bot_command", "offset": 0, "length": 7}]);
        assert!(transport.authorized(&transport.gate(&group_text(
            "/status@vidura_bot",
            written,
            false
        ))));
        assert_eq!(
            transport.refusal(&transport.gate(&group_text("/status", bare, false))),
            "not addressed"
        );
    }

    #[test]
    fn a_group_that_is_not_listed_is_ignored_even_when_addressed() {
        let transport = with_group();
        assert_eq!(
            transport.refusal(&gate(-1009999, GROUP, Some(749994884), true)),
            "group not listed"
        );
    }

    #[test]
    fn a_member_who_is_not_allowed_cannot_use_the_bot_in_a_listed_group() {
        let transport = with_group();
        assert_eq!(
            transport.refusal(&gate(-1001111, GROUP, Some(42), true)),
            "sender not allowed"
        );
    }

    #[test]
    fn a_listed_channel_post_has_no_sender_and_is_taken() {
        let transport = with_group();
        assert!(transport.authorized(&gate(-1002222, CHANNEL, None, false)));
        assert_eq!(
            transport.refusal(&gate(-1003333, CHANNEL, None, false)),
            "channel not listed"
        );
    }

    #[test]
    fn a_refusal_says_nothing_in_the_chat() {
        // it used to reply "not authorized. your user id: ..." in front of the whole group
        let (transport, api) = group_with_api();
        let message = group_text("ngobrol biasa", json!([]), false);
        transport.deny(&message);
        let sends = api
            .calls()
            .into_iter()
            .filter(|call| matches!(call, Call::Send { .. }))
            .count();
        assert_eq!(sends, 0);
    }

    #[test]
    fn a_group_prompt_names_the_sender_and_drops_the_bots_mention() {
        let transport = with_group();
        gate_ready(&transport, "vidura_bot", 555);
        let payload = Payload {
            sender_name: Some("Pandu".to_string()),
            ..Payload::new("@vidura_bot cek server", None)
        };
        assert_eq!(transport.framed(payload).text, "[Pandu] cek server");
    }

    #[test]
    fn a_channel_post_is_framed_with_the_channel_title() {
        let transport = with_group();
        let message = channel_post("v1.2 keluar");
        let post = match &message.content {
            UpdateContent::ChannelPost(message) => message,
            other => panic!("{other:?}"),
        };
        let payload = Payload::from_message(post, "v1.2 keluar");
        assert_eq!(transport.framed(payload).text, "[Rilis] v1.2 keluar");
    }

    #[test]
    fn a_long_group_message_keeps_its_line_breaks() {
        let transport = with_group();
        let payload = Payload::new("one\ntwo", None);
        assert_eq!(transport.framed(payload).text, "one\ntwo");
    }

    // ------------------------------------------------------------------ media

    #[test]
    fn a_media_object_is_named_by_what_it_is_and_what_it_knows() {
        assert_eq!(
            media_facts(Some(7.0), Some(1920), Some(1080), ""),
            "7s, 1920x1080"
        );
        assert_eq!(media_facts(Some(12.0), None, None, ""), "12s");
        assert_eq!(media_facts(None, None, None, "🔥"), "🔥");
        assert_eq!(media_facts(None, None, None, ""), "");
    }

    #[test]
    fn a_sticker_keeps_the_extension_its_format_needs() {
        for (animated, video, expected) in [
            (true, false, ".tgs"),
            (false, true, ".webm"),
            (false, false, ".webp"),
        ] {
            let name = media_name("sticker", None, "image/webp", animated, video);
            assert!(name.ends_with(expected), "{expected} vs {name}");
        }
    }

    #[test]
    fn a_clip_is_named_from_its_own_file_name_when_it_has_one() {
        assert_eq!(
            media_name("video", Some("holiday.mp4"), "video/mp4", false, false),
            "holiday.mp4"
        );
        let voice = media_name("voice note", None, "audio/ogg", false, false);
        assert!(voice.starts_with("telegram-voice-note."), "{voice}");
    }

    #[test]
    fn the_telegram_getfile_limit_wins_over_a_larger_config() {
        assert_eq!(media_limit(20.0), 20.0);
        assert_eq!(media_limit(50.0), 20.0);
        assert_eq!(media_limit(2.0), 2.0);
        // a zero or negative max_mb means "no local limit": getFile's own cap is what is left
        assert_eq!(media_limit(0.0), 20.0);
    }

    #[test]
    fn a_pin_poll_or_contact_is_named_for_the_reply() {
        let location = update(json!({"update_id": 8, "message": {
            "message_id": 8, "date": 0, "chat": {"id": 7, "type": "private"},
            "from": {"id": 7, "is_bot": false, "first_name": "P"},
            "location": {"latitude": 1.0, "longitude": 2.0},
        }}));
        let message = match &location.content {
            UpdateContent::Message(message) => message,
            other => panic!("{other:?}"),
        };
        assert_eq!(unreadable_kind(message), Some("a location pin"));
        assert_eq!(attachment_kind(message), "location");
        let plain = private_text("halo");
        let message = match &plain.content {
            UpdateContent::Message(message) => message,
            other => panic!("{other:?}"),
        };
        assert_eq!(unreadable_kind(message), None);
        assert_eq!(attachment_kind(message), "");
    }

    #[tokio::test]
    async fn a_clip_over_the_telegram_limit_is_named_not_dropped() {
        let (transport, api) = transport_with_api();
        let big = ((TELEGRAM_GETFILE_MB + 5.0) * 1024.0 * 1024.0) as u64;
        let clip = update(json!({"update_id": 9, "message": {
            "message_id": 9, "date": 0, "chat": {"id": 7, "type": "private"},
            "from": {"id": 7, "is_bot": false, "first_name": "P"},
            "video": {"file_id": "v", "file_unique_id": "u", "width": 1, "height": 1,
                      "duration": 2, "file_size": big},
        }}));
        transport.on_media(&clip).await;
        let texts = api.texts();
        assert!(
            texts.iter().any(|text| text.contains("too large")),
            "{texts:?}"
        );
    }

    #[tokio::test]
    async fn a_failed_download_still_answers() {
        let (transport, api) = transport_with_api();
        api.fail_next_download(TgError::Rejected("file is too big".to_string()));
        let clip = update(json!({"update_id": 10, "message": {
            "message_id": 10, "date": 0, "chat": {"id": 7, "type": "private"},
            "from": {"id": 7, "is_bot": false, "first_name": "P"},
            "video": {"file_id": "v", "file_unique_id": "u", "width": 1, "height": 1,
                      "duration": 2, "file_size": 10},
        }}));
        transport.on_media(&clip).await;
        let texts = api.texts();
        assert!(
            texts
                .iter()
                .any(|text| text.contains("could not fetch the video")),
            "{texts:?}"
        );
    }

    #[tokio::test]
    async fn a_pin_poll_or_contact_gets_a_reply_instead_of_silence() {
        let (transport, api) = transport_with_api();
        for (field, word) in [
            ("location", "location pin"),
            ("poll", "poll"),
            ("contact", "contact"),
        ] {
            let mut message = json!({
                "message_id": 21, "date": 0, "chat": {"id": 7, "type": "private"},
                "from": {"id": 7, "is_bot": false, "first_name": "P"},
            });
            message[field] = match field {
                "location" => json!({"latitude": 1.0, "longitude": 2.0}),
                "poll" => json!({"id": "1", "question": "q", "options": [], "total_voter_count": 0,
                                 "is_closed": false, "is_anonymous": true, "type": "regular",
                                 "allows_multiple_answers": false}),
                _ => json!({"phone_number": "1", "first_name": "P"}),
            };
            let update = update(json!({"update_id": 11, "message": message}));
            transport.on_unsupported(&update).await;
            let texts = api.texts();
            assert!(
                texts
                    .last()
                    .map(|text| text.contains(word))
                    .unwrap_or(false),
                "{word}: {texts:?}"
            );
        }
    }

    // ------------------------------------------------------------------ cards

    #[test]
    fn a_session_button_carries_the_whole_id_and_marks_this_chat() {
        let rows = vec![
            omp_sessions::SessionListing {
                session_id: "aaa11111".to_string(),
                updated_at: "2026-10-26T04:00:00Z".to_string(),
                size: 12,
            },
            omp_sessions::SessionListing {
                session_id: "bbb22222".to_string(),
                updated_at: "2026-10-26T05:30:00Z".to_string(),
                size: 34,
            },
        ];
        let keyboard = sessions_keyboard(&rows, "bbb22222");
        let pairs: Vec<(String, String)> = keyboard
            .rows
            .iter()
            .flatten()
            .map(|button| match button {
                crate::tg_surface::Button::Callback { text, data } => (text.clone(), data.clone()),
                crate::tg_surface::Button::Url { text, url } => (text.clone(), url.clone()),
            })
            .collect();
        assert_eq!(pairs[0].1, "ses:aaa11111");
        assert_eq!(pairs[1].1, "ses:bbb22222");
        assert!(pairs[0].0.starts_with("aaa11111 · 2026-10-26T04:00"));
        assert!(pairs[0].0.contains("12B"));
        assert!(pairs[1].0.starts_with("• "));
    }

    #[test]
    fn the_busy_card_lists_the_three_modes_and_marks_the_current_one() {
        let transport = transport();
        let body = transport.busy_card_for("steer", "");
        assert!(body.contains("📨 busy"), "{body}");
        assert!(body.contains("followup"), "{body}");
        let keyboard = transport.busy_keyboard("queue");
        let labels: Vec<String> = keyboard
            .rows
            .iter()
            .flatten()
            .map(|button| button.text().to_string())
            .collect();
        assert_eq!(labels, ["steer", "followup", "• queue"]);
        let data: Vec<String> = keyboard
            .rows
            .iter()
            .flatten()
            .map(|button| match button {
                crate::tg_surface::Button::Callback { data, .. } => data.clone(),
                crate::tg_surface::Button::Url { url, .. } => url.clone(),
            })
            .collect();
        assert_eq!(data, ["busy:steer", "busy:followup", "busy:queue"]);
    }

    #[test]
    fn the_approval_card_marks_the_current_policy_and_never_nests_markup() {
        let transport = transport();
        for body in [
            transport.approval_card("ask", ""),
            transport.approval_card("allow", "saved"),
        ] {
            for block in body.split("<pre>").skip(1) {
                let block = block.split("</pre>").next().unwrap_or("");
                assert!(!block.contains("<b>"), "{block}");
                assert!(!block.contains("<i>"), "{block}");
            }
            assert!(body.contains("ask"), "{body}");
        }
        let keyboard = transport.approval_keyboard("deny");
        let labels: Vec<String> = keyboard
            .rows
            .iter()
            .flatten()
            .map(|button| button.text().to_string())
            .collect();
        assert_eq!(labels, ["ask", "allow", "• deny"]);
    }

    #[test]
    fn help_groups_every_command_and_quotes_the_forwarding_hint() {
        let body = help_body();
        for heading in ["session", "agent", "catalog", "running", "info"] {
            assert!(body.contains(heading), "{heading} missing");
        }
        assert!(body.contains("/skill:&lt;name&gt;"), "{body}");
        assert!(body.contains("<i>"), "{body}");
    }

    // ------------------------------------------------------------------ callbacks

    #[test]
    fn every_button_prefix_parses_to_its_own_action() {
        assert_eq!(
            parse_callback("sched:new:morning"),
            Callback::Schedule {
                what: "new".to_string(),
                name: "morning".to_string()
            }
        );
        assert_eq!(
            parse_callback("qo:2"),
            Callback::Question {
                choice: "2".to_string()
            }
        );
        assert_eq!(
            parse_callback("ses:aaa11111-full-id"),
            Callback::Session("aaa11111-full-id".to_string())
        );
        assert_eq!(
            parse_callback("busy:queue"),
            Callback::Busy("queue".to_string())
        );
        assert_eq!(parse_callback("skv:3"), Callback::Skill { index: Some(3) });
        assert_eq!(
            parse_callback("skl:2"),
            Callback::SkillPage { page: Some(2) }
        );
        assert_eq!(
            parse_callback("lgv:11"),
            Callback::LoginProvider { index: Some(11) }
        );
        assert_eq!(
            parse_callback("lgl:1"),
            Callback::LoginPage { page: Some(1) }
        );
        assert_eq!(
            parse_callback("ap:deny"),
            Callback::Approval("deny".to_string())
        );
        assert_eq!(
            parse_callback("o:model:s:3:0"),
            Callback::Option {
                config_id: "model".to_string(),
                screen: "s".to_string(),
                a: 3,
                b: 0
            }
        );
        assert_eq!(parse_callback("o:noop"), Callback::Noop);
        assert_eq!(parse_callback("sk:noop"), Callback::Noop);
        assert_eq!(parse_callback("lg:noop"), Callback::Noop);
        assert_eq!(
            parse_callback("abc123:1"),
            Callback::Permission {
                token: "abc123".to_string(),
                index: Some(1)
            }
        );
        assert_eq!(parse_callback("garbage"), Callback::Bad);
        // a question card is not a picker, and a picker is not a question
        assert!(matches!(
            parse_callback("qo:other"),
            Callback::Question { .. }
        ));
    }

    #[test]
    fn a_page_counter_is_answered_quietly_and_a_broken_permission_says_so() {
        assert_eq!(parse_callback("skv:x"), Callback::Skill { index: None });
        assert_eq!(
            parse_callback("deadbeef:not-a-number"),
            Callback::Permission {
                token: "deadbeef".to_string(),
                index: None
            }
        );
    }

    // ------------------------------------------------------------------ restart

    #[test]
    fn a_turn_is_resumed_only_for_a_known_chat_that_has_not_kept_dying() {
        assert!(resumes_a_turn(true, true, false));
        assert!(!resumes_a_turn(false, true, false));
        assert!(!resumes_a_turn(true, false, false));
        assert!(!resumes_a_turn(true, true, true));
    }

    // ------------------------------------------------------------------ numbers

    #[test]
    fn the_update_log_quotes_text_the_way_python_did() {
        // `text=%r` in the Python line; an operator greps it
        assert_eq!(py_repr("halo"), "'halo'");
        assert_eq!(py_repr(""), "''");
        assert_eq!(py_repr("it's"), "\"it's\"");
        assert_eq!(py_repr("a\nb"), "'a\\nb'");
        assert_eq!(py_repr("a\\b"), "'a\\\\b'");
    }

    #[test]
    fn thousands_separate_like_python() {
        assert_eq!(thousands(1), "1");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1204), "1,204");
        assert_eq!(thousands(1234567), "1,234,567");
        assert_eq!(thousands(-1204), "-1,204");
    }

    #[test]
    fn a_float_prints_the_way_python_g_prints_it() {
        assert_eq!(fmt_g(20.0), "20");
        assert_eq!(fmt_g(2.5), "2.5");
        assert_eq!(fmt_g(0.5), "0.5");
        assert_eq!(fmt_g(0.0), "0");
    }

    // The parity-slice-B tests (commands, media, groups, buttons, catalog) live in their own file
    // so this module stays readable; it is still a child of `telegram` and sees its privates.
    mod parity_b;

    #[test]
    fn approval_keyboard_marks_current_policy() {
        let transport = transport();
        let keyboard = transport.approval_keyboard("deny");
        let rows: Vec<Vec<&str>> = keyboard
            .rows
            .iter()
            .map(|row| row.iter().map(|button| button.text()).collect())
            .collect();
        assert_eq!(rows, [["ask"], ["allow"], ["• deny"]]);
    }

    // The parity-slice-C tests (busy hand-over, the schedule list, the resumed turn) live here
    // for the same reason parity B's do.
    mod parity_c;

    #[tokio::test]
    async fn a_startup_call_rides_out_a_network_blip() {
        // One ConnectTimeout at startup used to exit the gateway; systemd restarted it 126 times
        // in an hour. It is retried now, and the call that finally works is the result.
        let tries = std::sync::atomic::AtomicUsize::new(0);
        let got = super::startup_call_paced("get me", 0.001, || {
            let attempt = tries.fetch_add(1, Ordering::SeqCst);
            async move {
                if attempt < 3 {
                    Err(TgError::Network("connect timeout".into()))
                } else {
                    Ok(attempt)
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(got, 3);
        assert_eq!(tries.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn a_rejected_token_at_startup_is_fatal_at_once() {
        // Retrying a dead token forever would be a gateway that never says it is broken.
        let tries = std::sync::atomic::AtomicUsize::new(0);
        let outcome: anyhow::Result<()> = super::startup_call_paced("get me", 0.001, || {
            tries.fetch_add(1, Ordering::SeqCst);
            async { Err(TgError::Unauthorized) }
        })
        .await;
        assert!(outcome.is_err());
        assert_eq!(tries.load(Ordering::SeqCst), 1);
    }
}
