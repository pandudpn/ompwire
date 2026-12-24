//! WhatsApp transport for ompwire, over a linked device (`whatsapp-rust`).
//!
//! Same rules as the Telegram transport: this module owns the platform (receiving, sending, who
//! may talk, routing a message into the running turn or the queue) and the engine owns the turn.
//!
//! Who may talk:
//! - a direct chat: the sender's phone number must be on the allow list;
//! - a group: the group must be listed, the sender must be on the allow list, and the group's mode
//!   decides when the bot answers: `mention` (an @mention or a reply to the bot), `all`, or `read`
//!   (observed, never answered), plus the same `everyone` mode Telegram has.
//!
//! Anyone else gets no answer at all. A number that is not allowed is a stranger messaging a
//! personal-looking number; an "unauthorized" reply would only confirm a bot is there.
//!
//! There are no buttons for a linked device. A question, an approval or a picker is a numbered
//! list; the next message from that chat that is a number answers it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::signal::unix::SignalKind;

use serde_json::Value;

use crate::audience::{self, Audience};
use crate::config::{self, Config};
use crate::engine::{self, ChatAgent, RESUME_PROMPT};
use crate::format::{now_wib, tokens, uptime as fmt_uptime, wib_time};
use crate::gateways;
use crate::logs;
use crate::omp_config;
use crate::omp_sessions;
use crate::schedules as schedule_lib;
use crate::telegram::{BUSY_MODES, COMMANDS, FORWARD_HINT, busy_note, configure_logging};
use crate::update::running_version;
use crate::wa_client::{
    self, Client, Event, GROUP_SERVER, PHONE_SERVER, Sink, image_payload, user_part,
};
use crate::wa_outbox;
use crate::wa_surface::{
    Channel, FOLLOWED_UP, SKIP_WORDS, STEERED, WhatsAppSurface, card, held_text, numbered,
    queued_text,
};

pub const KEY_PREFIX: &str = "wa:";
pub const IDLE_CHECK_INTERVAL: f64 = 60.0;
/// A linked device that answers in a burst is what WhatsApp's spam heuristics look for.
pub const MIN_GAP: f64 = 1.5;
/// commands the WhatsApp transport answers itself; anything else starting with "/" is the agent's
pub const HANDLED: [&str; 28] = [
    "new",
    "stop",
    "status",
    "usage",
    "context",
    "sessions",
    "fork",
    "cwd",
    "model",
    "mode",
    "thinking",
    "approve",
    "verbose",
    "reasoning",
    "advisor",
    "busy",
    "stats",
    "name",
    "export",
    "handoff",
    "btw",
    "compact",
    "compaction",
    "yolo",
    "kill",
    "whoami",
    "help",
    "schedule",
];

/// One message as the transport routes it: who, where, what, and how to quote it.
#[derive(Clone, Debug, Default)]
pub struct Incoming {
    /// JID string of the chat: "<phone>@s.whatsapp.net" or "<id>@g.us"
    pub chat: String,
    /// phone number of the person, digits only ("" when unknown)
    pub sender: String,
    pub text: String,
    pub group: bool,
    pub event: Event,
    pub images: Vec<Value>,
    /// the sender's display name, for a group
    pub who: String,
    pub original: Option<String>,
    pub resumes: i64,
}

impl Incoming {
    /// What the agent reads. One session serves a whole group, so it is told who asks.
    pub fn prompt(&self) -> String {
        if self.group && !self.who.is_empty() && self.resumes == 0 {
            format!("[{}] {}", self.who, self.text)
        } else {
            self.text.clone()
        }
    }

    fn plain(chat: &str, sender: &str, text: &str, group: bool) -> Incoming {
        Incoming {
            chat: chat.to_string(),
            sender: sender.to_string(),
            text: text.to_string(),
            group,
            ..Incoming::default()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChoiceKind {
    Question,
    Approval,
    Schedule,
    Option,
    Policy,
    Busy,
    Session,
}

/// What a numbered list answers, beyond how many entries it has.
#[derive(Clone, Debug, Default)]
pub enum ChoiceData {
    #[default]
    None,
    Token(String),
    Name(String),
    Sessions(Vec<String>),
    Modes,
    /// the picker's config id and the values it showed
    Values(String, Vec<String>),
}

/// The numbered list a chat is currently answering: a question, an approval, a picker.
#[derive(Clone, Debug)]
pub struct Choice {
    pub kind: ChoiceKind,
    pub size: usize,
    pub data: ChoiceData,
}

impl Choice {
    fn new(kind: ChoiceKind, size: usize) -> Choice {
        Choice {
            kind,
            size,
            data: ChoiceData::None,
        }
    }

    fn with(kind: ChoiceKind, size: usize, data: ChoiceData) -> Choice {
        Choice { kind, size, data }
    }
}

/// One queued piece of work for a chat.
enum Job {
    Prompt(Box<Incoming>),
    Resume(String),
}

/// A chat's queue and how deep it is right now.
struct Queue {
    sender: tokio::sync::mpsc::UnboundedSender<Job>,
    depth: Arc<AtomicUsize>,
}

/// Our own message ids, so a reply to the bot is recognised; bounded, oldest dropped first.
#[derive(Default)]
struct SentIds {
    set: HashSet<String>,
    order: VecDeque<String>,
}

impl SentIds {
    fn insert(&mut self, id: &str) {
        if self.set.insert(id.to_string()) {
            self.order.push_back(id.to_string());
        }
        if self.set.len() > 2000 {
            while self.set.len() > 1000 {
                if let Some(old) = self.order.pop_front() {
                    self.set.remove(&old);
                }
            }
        }
    }

    fn contains(&self, id: &str) -> bool {
        self.set.contains(id)
    }
}

pub struct Transport {
    config: Config,
    started_at: f64,
    name: String,
    audience: Audience,
    allowed: BTreeSet<String>,
    home: String,
    session: PathBuf,
    /// the bot's own phone and LID user parts
    me: std::sync::RwLock<BTreeSet<String>>,
    client: tokio::sync::Mutex<Option<Arc<dyn Client>>>,
    /// (chat, title) already written to seen_chats.json by this process
    noted: Mutex<HashSet<(String, String)>>,
    agents: Mutex<HashMap<String, Arc<ChatAgent>>>,
    queues: Mutex<HashMap<String, Queue>>,
    workers: Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
    held: Mutex<HashMap<String, Vec<Incoming>>>,
    answer_armed: Mutex<HashSet<String>>,
    choices: Mutex<HashMap<String, Choice>>,
    sent: Mutex<SentIds>,
    last_send: Mutex<Option<Instant>>,
    send_lock: tokio::sync::Mutex<()>,
    stopping: AtomicBool,
    connected: tokio::sync::watch::Sender<bool>,
    stop: tokio::sync::watch::Sender<bool>,
}

impl Transport {
    pub fn new(config: Config) -> anyhow::Result<Transport> {
        let name = config.str("gateway", "name", "whatsapp");
        let audience = Audience::from_config(&config);
        let allowed = audience.allowed.clone();
        let home = {
            let configured = gateways::user_id(&config.str("gateway", "home_channel", ""));
            if configured.is_empty() {
                allowed.iter().next().cloned().unwrap_or_default()
            } else {
                configured
            }
        };
        let (connected, _) = tokio::sync::watch::channel(false);
        let (stop, _) = tokio::sync::watch::channel(false);
        Ok(Transport {
            session: wa_client::session_path(&name),
            config,
            started_at: now(),
            name,
            audience,
            allowed,
            home,
            me: std::sync::RwLock::new(BTreeSet::new()),
            client: tokio::sync::Mutex::new(None),
            noted: Mutex::new(HashSet::new()),
            agents: Mutex::new(HashMap::new()),
            queues: Mutex::new(HashMap::new()),
            workers: Mutex::new(HashMap::new()),
            held: Mutex::new(HashMap::new()),
            answer_armed: Mutex::new(HashSet::new()),
            choices: Mutex::new(HashMap::new()),
            sent: Mutex::new(SentIds::default()),
            last_send: Mutex::new(None),
            send_lock: tokio::sync::Mutex::new(()),
            stopping: AtomicBool::new(false),
            connected,
            stop,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn allowed(&self) -> &BTreeSet<String> {
        &self.allowed
    }

    fn home_chat(&self) -> String {
        if self.home.is_empty() {
            String::new()
        } else {
            format!("{}@{PHONE_SERVER}", self.home)
        }
    }

    fn me(&self) -> BTreeSet<String> {
        self.me
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    async fn client_handle(&self) -> Option<Arc<dyn Client>> {
        self.client.lock().await.clone()
    }

    async fn set_client(&self, client: Option<Arc<dyn Client>>) {
        *self.client.lock().await = client;
    }

    // ------------------------------------------------------------ sending

    /// The minimum gap between two sends, held for the whole paced call.
    async fn paced(&self) {
        let wait = {
            let last = self
                .last_send
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            last.map(|last| MIN_GAP - last.elapsed().as_secs_f64())
                .unwrap_or(0.0)
        };
        if wait > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
        }
        *self
            .last_send
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(Instant::now());
    }

    fn remember_sent(&self, id: &str) {
        self.sent
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(id);
    }

    /// Send one message; returns its id, or None when WhatsApp refused it.
    pub async fn send_text(&self, chat: &str, text: &str) -> Option<String> {
        self.send_quoting(chat, text, None).await
    }

    async fn send_quoting(&self, chat: &str, text: &str, quote: Option<&Event>) -> Option<String> {
        if text.trim().is_empty() {
            return None;
        }
        let _guard = self.send_lock.lock().await;
        self.paced().await;
        let client = self.client_handle().await?;
        let sent = client.send_text(chat, text, quote).await;
        if let Some(id) = sent.as_deref() {
            self.remember_sent(id);
        }
        sent
    }

    pub async fn edit_text(&self, chat: &str, message_id: &str, text: &str) {
        let _guard = self.send_lock.lock().await;
        self.paced().await;
        if let Some(client) = self.client_handle().await {
            client.edit_message(chat, message_id, text).await;
        }
    }

    pub async fn send_file(&self, chat: &str, path: &std::path::Path, as_photo: bool) {
        let _guard = self.send_lock.lock().await;
        self.paced().await;
        if let Some(client) = self.client_handle().await {
            if as_photo {
                client.send_image(chat, path).await;
            } else {
                client.send_document(chat, path).await;
            }
        }
    }

    pub async fn presence(&self, chat: &str, typing: bool) {
        if let Some(client) = self.client_handle().await {
            client.presence(chat, typing).await;
        }
    }

    /// Blue ticks: the person can see the bot has the message while the turn runs.
    async fn mark_read(&self, event: &Event) {
        if let Some(client) = self.client_handle().await {
            client.mark_read(event).await;
        }
    }

    /// An acknowledgement that quotes the message it is about.
    pub async fn reply(&self, incoming: &Incoming, text: &str) {
        self.send_quoting(&incoming.chat, text, Some(&incoming.event))
            .await;
    }

    // numbered-answer slots the surface opens and closes

    pub fn open_question(&self, chat: &str, size: usize) {
        self.choice(chat, Choice::new(ChoiceKind::Question, size));
    }

    pub fn open_approval(&self, chat: &str, token: &str, size: usize) {
        self.choice(
            chat,
            Choice::with(
                ChoiceKind::Approval,
                size,
                ChoiceData::Token(token.to_string()),
            ),
        );
    }

    pub fn close_approval(&self, chat: &str) {
        let mut choices = self.choices();
        if choices.get(chat).map(|choice| choice.kind) == Some(ChoiceKind::Approval) {
            choices.remove(chat);
        }
    }

    pub fn open_schedule(&self, chat: &str, name: &str) {
        self.choice(
            chat,
            Choice::with(ChoiceKind::Schedule, 2, ChoiceData::Name(name.to_string())),
        );
    }

    fn choices(&self) -> MutexGuard<'_, HashMap<String, Choice>> {
        self.choices
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn choice(&self, chat: &str, choice: Choice) {
        self.choices().insert(chat.to_string(), choice);
    }

    // ------------------------------------------------------------ agents

    fn agent_for(self: &Arc<Self>, chat: &str) -> anyhow::Result<Arc<ChatAgent>> {
        if let Some(agent) = self
            .agents
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(chat)
        {
            return Ok(agent.clone());
        }
        let strong: Arc<dyn Channel> = self.clone();
        let weak: std::sync::Weak<dyn Channel> = Arc::downgrade(&strong);
        let surface: Arc<dyn engine::Surface> = Arc::new(WhatsAppSurface::new(weak, chat));
        let key = format!("{KEY_PREFIX}{chat}");
        let shared = chat.ends_with(&format!("@{GROUP_SERVER}"));
        let agent = if shared {
            ChatAgent::shared(self.config.clone(), key, surface)?
        } else {
            ChatAgent::new(self.config.clone(), key, surface)?
        };
        self.agents
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(chat.to_string(), agent.clone());
        Ok(agent)
    }

    /// Queue one job for a chat; returns how deep the queue is now.
    fn enqueue(self: &Arc<Self>, chat: &str, job: Job) -> usize {
        // the worker exits once its queue stays empty, taking the channel with it, so both are
        // recreated here. Lock order with the worker is workers-then-queues on both sides.
        let mut workers = self
            .workers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut queues = self
            .queues
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let running = workers
            .get(chat)
            .map(|handle| !handle.is_finished())
            .unwrap_or(false);
        if !running || !queues.contains_key(chat) {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            let depth = Arc::new(AtomicUsize::new(0));
            queues.insert(
                chat.to_string(),
                Queue {
                    sender,
                    depth: depth.clone(),
                },
            );
            workers.insert(
                chat.to_string(),
                tokio::spawn(worker(self.clone(), chat.to_string(), receiver, depth)),
            );
        }
        let queue = &queues[chat];
        let _ = queue.sender.send(job);
        queue.depth.fetch_add(1, Ordering::SeqCst);
        queue.depth.load(Ordering::SeqCst)
    }

    fn queue_depth(&self, chat: &str) -> usize {
        self.queues
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(chat)
            .map(|queue| queue.depth.load(Ordering::SeqCst))
            .unwrap_or(0)
    }

    // ------------------------------------------------------------ receiving

    fn sender_of(&self, event: &Event) -> String {
        event.sender.clone()
    }

    /// In a group: an @mention of the bot, or a reply to one of its messages.
    fn addressed(&self, event: &Event) -> bool {
        let me = self.me();
        if event
            .mentions
            .iter()
            .any(|jid| me.contains(&user_part(jid)))
        {
            return true;
        }
        if !event.quoted_id.is_empty()
            && self
                .sent
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .contains(&event.quoted_id)
        {
            return true;
        }
        !event.quoted_participant.is_empty() && me.contains(&user_part(&event.quoted_participant))
    }

    pub async fn on_message(self: &Arc<Self>, event: Event) {
        if event.from_me {
            return;
        }
        let chat = event.chat.clone();
        let sender = self.sender_of(&event);
        if event.group {
            self.note_group(&chat, "");
        }
        let reason = self.audience.admit(
            &chat,
            if event.group {
                audience::GROUP
            } else {
                audience::PRIVATE
            },
            &sender,
            event.group && self.addressed(&event),
        );
        if !reason.is_empty() {
            tracing::info!(
                "message dropped chat={chat} sender={}: {reason}",
                if sender.is_empty() { "?" } else { &sender }
            );
            return;
        }
        let mut text = event.text.clone();
        let mut images: Vec<Value> = Vec::new();
        if let Some(image) = event.image.clone() {
            let Some(client) = self.client_handle().await else {
                return;
            };
            match client.download(&event).await {
                Ok(raw) => {
                    images.push(image_payload(&image.mimetype, &raw));
                    text = image.caption.clone();
                    tracing::info!("photo chat={chat} bytes={}", raw.len());
                }
                Err(exc) => {
                    tracing::warn!("image download failed chat={chat}: {exc}");
                    self.send_text(
                        &chat,
                        &format!("could not fetch the image: {}", logs::redact_error(&exc)),
                    )
                    .await;
                    return;
                }
            }
        } else if event.document.is_some() {
            match self.document(&chat, &event).await {
                Some(summary) => text = summary,
                None => return,
            }
        } else if text.is_empty() {
            let kind = if event.unsupported.is_empty() {
                "message"
            } else {
                &event.unsupported
            };
            tracing::info!("unsupported message chat={chat} kind={kind}");
            if ["audioMessage", "videoMessage", "stickerMessage"].contains(&kind) {
                self.send_text(
                    &chat,
                    "that kind of message is not supported yet; send text, a photo or a file",
                )
                .await;
            }
            return;
        }
        text = wa_client::strip_mention(&text, self.me());
        if !images.is_empty() && text.trim().is_empty() {
            text = "Describe this image.".to_string();
        }
        let incoming = Incoming {
            chat: chat.clone(),
            sender: sender.clone(),
            text: text.clone(),
            group: event.group,
            event: event.clone(),
            images: images.clone(),
            who: if event.push_name.is_empty() {
                sender.clone()
            } else {
                event.push_name.clone()
            },
            original: None,
            resumes: 0,
        };
        tracing::info!(
            "message chat={chat} sender={sender} chars={} images={}",
            text.chars().count(),
            images.len()
        );
        self.mark_read(&event).await;
        self.handle(incoming).await;
    }

    async fn document(&self, chat: &str, event: &Event) -> Option<String> {
        let document = event.document.clone()?;
        let max_mb = self.config.f64("files", "max_mb", 20.0);
        let size = document.size;
        if size > 0 && max_mb > 0.0 && size as f64 > max_mb * 1024.0 * 1024.0 {
            self.send_text(
                chat,
                &format!(
                    "too large: {:.1} MB, limit is {} MB",
                    size as f64 / (1024.0 * 1024.0),
                    number_g(max_mb)
                ),
            )
            .await;
            return None;
        }
        let client = self.client_handle().await?;
        let raw = match client.download(event).await {
            Ok(raw) => raw,
            Err(exc) => {
                tracing::warn!("document download failed chat={chat}: {exc}");
                self.send_text(
                    chat,
                    &format!("could not fetch the file: {}", logs::redact_error(&exc)),
                )
                .await;
                return None;
            }
        };
        let base = crate::paths::expand(self.config.str(
            "files",
            "incoming_dir",
            &crate::paths::state_dir().join("files").to_string_lossy(),
        ));
        let directory = base.join(chat.replace('@', "_"));
        let name = if document.name.is_empty() {
            "file"
        } else {
            &document.name
        };
        let target = match crate::attachments::save(&raw, name, &directory, max_mb) {
            Ok(target) => target,
            Err(exc) => {
                self.send_text(
                    chat,
                    &format!("could not save the file: {}", logs::redact_error(&exc)),
                )
                .await;
                return None;
            }
        };
        tracing::info!(
            "document chat={chat} saved={} bytes={}",
            target.display(),
            raw.len()
        );
        Some(crate::attachments::incoming_summary(
            &target,
            &document.mimetype,
            &document.caption,
        ))
    }

    // ------------------------------------------------------------ routing

    /// A numbered answer, a command, or a prompt for the agent.
    pub async fn handle(self: &Arc<Self>, incoming: Incoming) {
        let word = incoming.text.trim().to_string();
        let choice = self.choices().get(&incoming.chat).cloned();
        if let Some(choice) = choice
            && incoming.images.is_empty()
            && self.answer(&incoming, &choice, &word).await
        {
            return;
        }
        if word.starts_with('/') && incoming.images.is_empty() {
            let name = word[1..]
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_lowercase();
            if HANDLED.contains(&name.as_str()) {
                let args: Vec<String> = word
                    .split_whitespace()
                    .skip(1)
                    .map(str::to_string)
                    .collect();
                self.command(&incoming, &name, &args).await;
                return;
            }
        }
        self.submit(incoming).await;
    }

    /// True when this message answered the open list.
    async fn answer(self: &Arc<Self>, incoming: &Incoming, choice: &Choice, word: &str) -> bool {
        let chat = incoming.chat.clone();
        let Ok(agent) = self.agent_for(&chat) else {
            return false;
        };
        let lowered = word.to_lowercase();
        if agent.pending_ask().is_some() {
            // omp's ask tool outranks whatever card is on screen: the agent is waiting on it
            self.answer_ask(&agent, word).await;
            self.choices().remove(&chat);
            // the core clears pending_ask on its reader thread, up to a poll later, so waiting
            // for that would strand these: they queue behind this turn either way
            self.release_held(&chat).await;
            return true;
        }
        if choice.kind == ChoiceKind::Question {
            if SKIP_WORDS.contains(&lowered.as_str()) {
                self.choices().remove(&chat);
                agent.set_pending_options(Vec::new());
                agent.surface().retire_options("skipped").await.ok();
                self.release_held(&chat).await;
                return true;
            }
            let number = parse_choice(&lowered);
            if let Some(index) = number.filter(|index| *index <= choice.size) {
                let options = agent.pending_options();
                let answer = options.get(index - 1).cloned().unwrap_or_default();
                self.choices().remove(&chat);
                agent.set_pending_options(Vec::new());
                tracing::info!("question answered chat={chat} answer={answer:?}");
                agent
                    .surface()
                    .retire_options(&format!("answered: {answer}"))
                    .await
                    .ok();
                let mut routed = Incoming::plain(&chat, &incoming.sender, &answer, incoming.group);
                routed.event = incoming.event.clone();
                routed.who = incoming.who.clone();
                self.route(&chat, &agent, routed).await;
                self.release_held(&chat).await;
                return true;
            }
            // anything else is the person's own answer
            self.choices().remove(&chat);
            agent.set_pending_options(Vec::new());
            agent
                .surface()
                .retire_options("answered in your own words")
                .await
                .ok();
            self.route(&chat, &agent, incoming.clone()).await;
            self.release_held(&chat).await;
            return true;
        }
        let Some(index) = parse_choice(&lowered).filter(|index| *index <= choice.size) else {
            return false;
        };
        let zero = index - 1;
        match choice.kind {
            ChoiceKind::Approval => {
                let token = match &choice.data {
                    ChoiceData::Token(token) => token.clone(),
                    _ => String::new(),
                };
                if agent.answer_permission(&token, zero).await.is_none() {
                    self.reply(incoming, "that approval expired").await;
                }
            }
            ChoiceKind::Schedule => {
                self.choices().remove(&chat);
                let name = match &choice.data {
                    ChoiceData::Name(name) => name.clone(),
                    _ => String::new(),
                };
                if zero == 0 {
                    if let Err(exc) = agent.schedule_create(&name).await {
                        tracing::warn!("schedule create failed chat={chat}: {exc}");
                    }
                } else {
                    agent.take_pending_schedule(&name);
                    self.send_text(&chat, "schedule proposal cancelled").await;
                }
            }
            ChoiceKind::Option => {
                self.choices().remove(&chat);
                if let ChoiceData::Values(config_id, values) = &choice.data
                    && let Some(value) = values.get(zero)
                {
                    let result = self.apply_option(&agent, &chat, config_id, value).await;
                    if let Err(exc) = result {
                        self.send_text(
                            &chat,
                            &format!("{config_id} failed: {}", logs::redact_error(&exc)),
                        )
                        .await;
                    }
                }
            }
            ChoiceKind::Policy => {
                self.choices().remove(&chat);
                let value = ["ask", "allow", "deny"][zero.min(2)];
                self.set_policy(&agent, &chat, value).await;
            }
            ChoiceKind::Busy => {
                self.choices().remove(&chat);
                let mode = BUSY_MODES[zero.min(BUSY_MODES.len() - 1)];
                self.set_busy_mode(&agent, &chat, mode).await;
            }
            ChoiceKind::Session => {
                if self.busy(incoming, &agent, "resuming a session").await {
                    return true; // the list stays open: the same number works once the turn ends
                }
                self.choices().remove(&chat);
                let session_id = match &choice.data {
                    ChoiceData::Sessions(sessions) => {
                        sessions.get(zero).cloned().unwrap_or_default()
                    }
                    _ => String::new(),
                };
                tracing::info!("session resume chat={chat} session={session_id}");
                let short: String = session_id.chars().take(8).collect();
                self.enqueue(&chat, Job::Resume(session_id));
                self.reply(incoming, &format!("⏪ resuming session {short}"))
                    .await;
            }
            ChoiceKind::Question => {}
        }
        true
    }

    async fn apply_option(
        &self,
        agent: &Arc<ChatAgent>,
        chat: &str,
        config_id: &str,
        value: &str,
    ) -> anyhow::Result<()> {
        agent.ensure().await?;
        let previous = current_option(agent, config_id);
        agent.set_option(config_id, value).await?;
        let current = current_option(agent, config_id);
        if engine::PREF_KEYS.contains(&config_id) && !current.is_empty() {
            agent.store().set_pref(agent.key(), config_id, &current)?;
        }
        let note = if current != previous {
            "selection applied"
        } else {
            "already selected"
        };
        self.send_text(
            chat,
            &card(
                &format!("⚙️ {config_id}"),
                &current,
                &[("previous".to_string(), previous)],
                note,
            ),
        )
        .await;
        Ok(())
    }

    /// Which open ask option a typed number means; None when it is not one of them.
    fn ask_index(agent: &ChatAgent, word: &str) -> Option<usize> {
        let size = agent.pending_options().len();
        parse_choice(&word.trim().to_lowercase())
            .filter(|index| *index <= size)
            .map(|index| index - 1)
    }

    /// What a typed message means to the open ask: a number, the skip word, or free text.
    async fn answer_ask(&self, agent: &Arc<ChatAgent>, word: &str) -> bool {
        let text = word.trim().to_string();
        let mut taken = match Self::ask_index(agent, &text) {
            Some(index) => agent
                .answer_ask(None, Some(index), false)
                .await
                .unwrap_or(false),
            None => false,
        };
        if !taken {
            // the question can move on between the card and the reply: the number is still text
            taken = if SKIP_WORDS.contains(&text.to_lowercase().as_str()) {
                agent.answer_ask(None, None, true).await.unwrap_or(false)
            } else {
                agent
                    .answer_ask(Some(&text), None, false)
                    .await
                    .unwrap_or(false)
            };
        }
        tracing::info!(
            "ask answer {} taken={taken} chars={}",
            agent.label(),
            text.chars().count()
        );
        taken
    }

    pub async fn submit(self: &Arc<Self>, incoming: Incoming) {
        let chat = incoming.chat.clone();
        let Ok(agent) = self.agent_for(&chat) else {
            return;
        };
        if self
            .answer_armed
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&chat)
        {
            self.route(&chat, &agent, incoming).await;
            self.release_held(&chat).await;
            return;
        }
        if agent.pending_ask().is_some() && incoming.images.is_empty() {
            // the ask tool is waiting inside the turn: what is typed now is its answer
            self.answer_ask(&agent, &incoming.text).await;
            self.choices().remove(&chat);
            self.release_held(&chat).await;
            return;
        }
        if !agent.pending_options().is_empty() && agent.plan_review() == "pending" {
            // a plan waits for review: whatever is typed now is feedback on it, not a new topic
            agent.set_pending_options(Vec::new());
            agent
                .surface()
                .retire_options("feedback sent; revising the plan")
                .await
                .ok();
            self.route(&chat, &agent, incoming).await;
            return;
        }
        if !agent.pending_options().is_empty() {
            let position = {
                let mut held = self
                    .held
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                let held = held.entry(chat.clone()).or_default();
                held.push(incoming.clone());
                held.len()
            };
            tracing::info!("held while a question is open chat={chat} position={position}");
            self.event(&agent, &incoming, &held_text(position)).await;
            return;
        }
        // a question that timed out never answers itself: what waited behind it goes out first
        self.release_held(&chat).await;
        self.route(&chat, &agent, incoming).await;
    }

    async fn release_held(self: &Arc<Self>, chat: &str) {
        let held = self
            .held
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(chat)
            .unwrap_or_default();
        for incoming in &held {
            self.enqueue(chat, Job::Prompt(Box::new(incoming.clone())));
        }
        if !held.is_empty() {
            tracing::info!("released {} held message(s) chat={chat}", held.len());
        }
    }

    /// Where a prompt goes: straight into a turn, or through what /busy chose.
    async fn route(self: &Arc<Self>, chat: &str, agent: &Arc<ChatAgent>, incoming: Incoming) {
        if !agent.busy() {
            self.enqueue(chat, Job::Prompt(Box::new(incoming)));
            return;
        }
        let mode = agent.busy_mode();
        if mode == "steer" {
            let (outcome, reason) = agent.steer(&incoming.prompt(), &incoming.images).await;
            if outcome == "injected" {
                self.event(agent, &incoming, STEERED).await;
                return;
            }
            if outcome == "promptRequired" {
                self.enqueue(chat, Job::Prompt(Box::new(incoming)));
                return;
            }
            tracing::warn!(
                "steer not accepted chat={chat} outcome={outcome} reason={}",
                if reason.is_empty() { "-" } else { &reason }
            );
        } else if mode == "followup" {
            let (outcome, reason) = agent.follow_up(&incoming.prompt(), &incoming.images).await;
            if outcome == "injected" {
                self.event(agent, &incoming, FOLLOWED_UP).await;
                return;
            }
            if outcome == "promptRequired" {
                self.enqueue(chat, Job::Prompt(Box::new(incoming)));
                return;
            }
            tracing::warn!(
                "follow-up not accepted chat={chat} outcome={outcome} reason={}",
                if reason.is_empty() { "-" } else { &reason }
            );
        }
        let depth = self.enqueue(chat, Job::Prompt(Box::new(incoming.clone())));
        self.event(agent, &incoming, &queued_text(depth)).await;
    }

    /// Where an ordinary message went (steered, queued, held). A quiet chat only ever sees the
    /// answer, so there it is not said.
    async fn event(&self, agent: &ChatAgent, incoming: &Incoming, text: &str) {
        if agent.verbose() {
            self.reply(incoming, text).await;
        }
    }

    // ------------------------------------------------------------ commands

    /// What the start banner, /new and /status all show, in that order, for this chat.
    pub fn info_rows(&self, agent: &ChatAgent) -> Vec<(String, String)> {
        let mut rows = engine::agent_rows(agent);
        rows.push((
            "users".to_string(),
            if self.allowed.is_empty() {
                "none".to_string()
            } else {
                self.allowed.iter().cloned().collect::<Vec<_>>().join(", ")
            },
        ));
        rows.push((
            "groups".to_string(),
            if self.audience.chats.is_empty() {
                "none".to_string()
            } else {
                format!(
                    "{} · mode {}",
                    self.audience.chats.len(),
                    self.audience.default_mode
                )
            },
        ));
        rows.push(("store".to_string(), self.config.str("session", "store", "")));
        rows.push(("clock".to_string(), now_wib()));
        rows
    }

    pub fn session_card(&self, agent: &ChatAgent, title: &str, note: &str) -> String {
        card(title, "", &self.info_rows(agent), note)
    }

    pub async fn command(self: &Arc<Self>, incoming: &Incoming, name: &str, args: &[String]) {
        let chat = incoming.chat.clone();
        let Ok(agent) = self.agent_for(&chat) else {
            return;
        };
        tracing::info!("command /{name} chat={chat}");
        match name {
            "new" => self.cmd_new(incoming, &agent).await,
            "stop" => self.cmd_stop(incoming, &agent).await,
            "status" => self.cmd_status(incoming, &agent).await,
            "usage" => self.cmd_usage(incoming, &agent).await,
            "stats" => self.cmd_stats(incoming, &agent).await,
            "context" => self.agent_prompt(incoming, &agent, "/context").await,
            "compact" => self.agent_prompt(incoming, &agent, "/compact").await,
            "compaction" => self.cmd_compaction(incoming, &agent, args).await,
            "sessions" => self.cmd_sessions(incoming, &agent).await,
            "handoff" => self.cmd_handoff(incoming, &agent, args).await,
            "name" => self.cmd_name(incoming, &agent, args).await,
            "export" => self.cmd_export(incoming, &agent).await,
            "fork" => self.cmd_fork(incoming, &agent).await,
            "cwd" => self.cmd_cwd(incoming, &agent, args).await,
            "model" => self.picker(incoming, &agent, "model", args).await,
            "mode" => self.picker(incoming, &agent, "mode", args).await,
            "thinking" => self.picker(incoming, &agent, "thinking", args).await,
            "approve" => self.cmd_approve(incoming, &agent, args).await,
            "verbose" => self.cmd_verbose(incoming, &agent).await,
            "reasoning" => {
                self.cmd_toggle(
                    incoming,
                    &agent,
                    engine::Display::Reasoning,
                    "reasoning",
                    args,
                )
                .await
            }
            "advisor" => {
                self.cmd_toggle(incoming, &agent, engine::Display::Advisor, "advisor", args)
                    .await
            }
            "busy" => self.cmd_busy(incoming, &agent, args).await,
            "btw" => self.cmd_btw(incoming, &agent, args).await,
            "yolo" => self.cmd_yolo(incoming, &agent).await,
            "kill" => self.cmd_kill(incoming, &agent).await,
            "whoami" => self.cmd_whoami(incoming).await,
            "schedule" => self.cmd_schedule(incoming, &agent, args).await,
            "help" => self.cmd_help(incoming).await,
            _ => {}
        }
    }

    async fn busy(&self, incoming: &Incoming, agent: &ChatAgent, command: &str) -> bool {
        if !agent.busy() {
            return false;
        }
        self.reply(
            incoming,
            &format!("a turn is still running; {command} waits until it ends, or /stop it first"),
        )
        .await;
        true
    }

    async fn cmd_new(self: &Arc<Self>, incoming: &Incoming, agent: &Arc<ChatAgent>) {
        match agent.new_session().await {
            Ok(crate::engine::NewSession::Started(_)) => {}
            Ok(crate::engine::NewSession::Pending) => {
                self.reply(
                    incoming,
                    "🕒 a turn is still running; the new session starts when it ends, or /stop it first",
                )
                .await;
                return;
            }
            Err(exc) => {
                tracing::error!("new session failed: {exc}");
                return;
            }
        }
        let armed = self
            .answer_armed
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&incoming.chat);
        if !agent.pending_options().is_empty() || armed {
            agent.set_pending_options(Vec::new());
            self.choices().remove(&incoming.chat);
            agent.surface().retire_options("closed by /new").await.ok();
        }
        self.release_held(&incoming.chat).await;
        let body = self.session_card(
            agent,
            "🆕 new session",
            "old sessions stay resumable with /sessions",
        );
        self.send_text(&incoming.chat, &body).await;
    }

    async fn cmd_stop(&self, incoming: &Incoming, agent: &ChatAgent) {
        let ok = agent.cancel().await.unwrap_or(false);
        self.reply(incoming, if ok { "cancel sent" } else { "nothing running" })
            .await;
    }

    async fn cmd_status(&self, incoming: &Incoming, agent: &ChatAgent) {
        let alive =
            agent.has_client() && agent.client().map(|client| client.alive()).unwrap_or(false);
        let mut rows = self.info_rows(agent);
        rows.push((
            "process".to_string(),
            format!(
                "{} · {}",
                if alive { "alive" } else { "stopped" },
                fmt_uptime(now() - agent.started_at())
            ),
        ));
        rows.push((
            "state".to_string(),
            if agent.busy() { "busy" } else { "idle" }.to_string(),
        ));
        rows.push((
            "queue".to_string(),
            self.queue_depth(&incoming.chat).to_string(),
        ));
        rows.push((
            "work".to_string(),
            format!("{} turns · {} tools", agent.turns(), agent.tools_used()),
        ));
        rows.extend(context_rows(agent, session_usage(agent)));
        self.send_text(&incoming.chat, &card("📊 status", "", &rows, ""))
            .await;
    }

    async fn cmd_usage(&self, incoming: &Incoming, agent: &ChatAgent) {
        let seen = session_usage(agent);
        let mut rows: Vec<(String, String)> = match &seen {
            None => vec![(
                "tokens".to_string(),
                "unknown (no transcript yet)".to_string(),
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
        rows.extend(context_rows(agent, seen));
        let session: String = agent.session_id().chars().take(8).collect();
        let session = if session.is_empty() {
            "-".to_string()
        } else {
            session
        };
        self.send_text(
            &incoming.chat,
            &card("🧮 usage", &format!("session {session}"), &rows, ""),
        )
        .await;
    }

    async fn cmd_stats(&self, incoming: &Incoming, agent: &ChatAgent) {
        let data = match agent.session_stats().await {
            Ok(data) => data,
            Err(exc) => {
                self.reply(
                    incoming,
                    &format!("stats failed: {}", logs::redact_error(&exc)),
                )
                .await;
                return;
            }
        };
        let counts = data.get("tokens").cloned().unwrap_or(Value::Null);
        let number = |value: Option<&Value>| value.and_then(Value::as_i64).unwrap_or(0);
        let mut rows: Vec<(String, String)> = vec![
            (
                "messages".to_string(),
                format!(
                    "{} you · {} agent · {} tools",
                    number(data.get("userMessages")),
                    number(data.get("assistantMessages")),
                    number(data.get("toolCalls"))
                ),
            ),
            (
                "tokens".to_string(),
                format!(
                    "{} in · {} out",
                    tokens(Some(number(counts.get("input")))),
                    tokens(Some(number(counts.get("output"))))
                ),
            ),
            (
                "cache".to_string(),
                format!(
                    "{} read · {} written",
                    tokens(Some(number(counts.get("cacheRead")))),
                    tokens(Some(number(counts.get("cacheWrite"))))
                ),
            ),
            ("cost".to_string(), money(data.get("cost"))),
            (
                "premium".to_string(),
                data.get("premiumRequests").map(text_of).unwrap_or_default(),
            ),
        ];
        let usage = data.get("contextUsage").cloned().unwrap_or(Value::Null);
        if number(usage.get("contextWindow")) != 0 {
            rows.push((
                "context".to_string(),
                engine::context_line(
                    number(usage.get("tokens")),
                    number(usage.get("contextWindow")).max(1),
                ),
            ));
        } else {
            rows.extend(context_rows(agent, session_usage(agent)));
        }
        let session: String = agent.session_id().chars().take(8).collect();
        let session = if session.is_empty() {
            "-".to_string()
        } else {
            session
        };
        self.send_text(
            &incoming.chat,
            &card("🧾 stats", &format!("session {session}"), &rows, ""),
        )
        .await;
    }

    /// An agent command that must run as its own turn, never steered into another one.
    async fn agent_prompt(self: &Arc<Self>, incoming: &Incoming, agent: &ChatAgent, text: &str) {
        // an agent command is not a person speaking: no name in front of it
        let payload = Incoming::plain(&incoming.chat, &incoming.sender, text, incoming.group);
        let depth = self.enqueue(&incoming.chat, Job::Prompt(Box::new(payload)));
        if agent.busy() {
            self.reply(incoming, &queued_text(depth)).await;
        }
    }

    async fn cmd_compaction(
        self: &Arc<Self>,
        incoming: &Incoming,
        agent: &ChatAgent,
        args: &[String],
    ) {
        let arg = args
            .first()
            .map(|arg| arg.trim().to_lowercase().trim_end_matches('%').to_string())
            .unwrap_or_default();
        let current = omp_config::read_compaction();
        if arg.is_empty() {
            let state = if current.get("enabled") == Some(&Value::Bool(false)) {
                "off"
            } else {
                "on"
            };
            let threshold = current
                .get("thresholdPercent")
                .map(text_of)
                .unwrap_or_else(|| "?".to_string());
            let context = agent.context();
            let line = engine::context_line(context.used, context.size);
            let rows = vec![(
                "context".to_string(),
                if context.size > 0 {
                    line
                } else {
                    "unknown".to_string()
                },
            )];
            self.send_text(
                &incoming.chat,
                &card(
                    "🗜️ compaction",
                    &format!("{state} at {threshold}%"),
                    &rows,
                    "/compaction 10-95 · /compaction off · /compaction on",
                ),
            )
            .await;
            return;
        }
        let changes = match arg.as_str() {
            "off" | "on" => omp_config::CompactionChanges::enabled(arg == "on"),
            _ => match arg.parse::<i64>() {
                Ok(percent) => omp_config::CompactionChanges::threshold(percent),
                Err(_) => {
                    self.reply(
                        incoming,
                        &format!(
                            "usage: /compaction [10-95|off|on] (invalid literal for int() with \
                             base 10: '{arg}')"
                        ),
                    )
                    .await;
                    return;
                }
            },
        };
        match omp_config::set_compaction(changes) {
            Ok(new) => {
                let target = if new.get("enabled") == Some(&Value::Bool(false)) {
                    "off"
                } else {
                    "on"
                };
                let threshold = new
                    .get("thresholdPercent")
                    .map(text_of)
                    .unwrap_or_else(|| "?".to_string());
                self.send_text(
                    &incoming.chat,
                    &format!("⚙️ compaction {target} at {threshold}% · new agent processes"),
                )
                .await;
            }
            Err(exc) => {
                self.reply(
                    incoming,
                    &format!("usage: /compaction [10-95|off|on] ({exc})"),
                )
                .await
            }
        }
    }

    /// This directory's sessions, numbered: a reply with a number resumes one.
    async fn cmd_sessions(self: &Arc<Self>, incoming: &Incoming, agent: &Arc<ChatAgent>) {
        if let Err(exc) = agent.ensure().await {
            tracing::error!("sessions failed: {exc}");
            return;
        }
        let sessions: Vec<_> = agent.list_sessions().into_iter().take(10).collect();
        if sessions.is_empty() {
            self.reply(incoming, "no sessions recorded").await;
            return;
        }
        let current = agent.session_id();
        let ids: Vec<String> = sessions.iter().map(|row| row.session_id.clone()).collect();
        let labels: Vec<String> = sessions
            .iter()
            .map(|row| {
                let short: String = row.session_id.chars().take(8).collect();
                let updated: String = row.updated_at.chars().take(16).collect();
                format!(
                    "{short} · {updated}{}",
                    if row.session_id == current {
                        "  ← current"
                    } else {
                        ""
                    }
                )
            })
            .collect();
        let head = card(
            "🗂 sessions",
            "",
            &[
                ("cwd".to_string(), agent.cwd()),
                ("shown".to_string(), format!("{} newest first", ids.len())),
            ],
            "reply with the number to resume one",
        );
        self.send_text(&incoming.chat, &format!("{head}\n\n{}", numbered(&labels)))
            .await;
        self.choice(
            &incoming.chat,
            Choice::with(ChoiceKind::Session, ids.len(), ChoiceData::Sessions(ids)),
        );
    }

    async fn cmd_handoff(
        self: &Arc<Self>,
        incoming: &Incoming,
        agent: &Arc<ChatAgent>,
        args: &[String],
    ) {
        if self.busy(incoming, agent, "/handoff").await {
            return;
        }
        let instructions = args.join(" ").trim().to_string();
        let result = match agent.handoff(&instructions).await {
            Ok(result) => result,
            Err(exc) => {
                self.reply(
                    incoming,
                    &format!("handoff failed: {}", logs::redact_error(&exc)),
                )
                .await;
                return;
            }
        };
        let short: String = agent.session_id().chars().take(8).collect();
        let mut rows = vec![(
            "session".to_string(),
            if short.is_empty() {
                "-".to_string()
            } else {
                short
            },
        )];
        let saved = result.get("savedPath").map(text_of).unwrap_or_default();
        if !saved.is_empty() {
            rows.push(("saved".to_string(), saved.clone()));
        }
        if !instructions.is_empty() {
            rows.push(("note".to_string(), clip_chars(&instructions, 200)));
        }
        let note = if saved.is_empty() {
            "handed off"
        } else {
            "the next session starts from that summary"
        };
        self.send_text(&incoming.chat, &card("🤝 handoff", "", &rows, note))
            .await;
    }

    async fn cmd_name(self: &Arc<Self>, incoming: &Incoming, agent: &ChatAgent, args: &[String]) {
        let name = args.join(" ").trim().to_string();
        if name.is_empty() {
            self.reply(incoming, "usage: /name <text>").await;
            return;
        }
        if let Err(exc) = agent.rename(&name).await {
            self.reply(
                incoming,
                &format!("rename failed: {}", logs::redact_error(&exc)),
            )
            .await;
            return;
        }
        self.send_text(&incoming.chat, &format!("🏷️ session named *{name}*"))
            .await;
    }

    async fn cmd_export(self: &Arc<Self>, incoming: &Incoming, agent: &Arc<ChatAgent>) {
        let path = match agent.export_html().await {
            Ok(path) => path,
            Err(exc) => {
                self.reply(
                    incoming,
                    &format!("export failed: {}", logs::redact_error(&exc)),
                )
                .await;
                return;
            }
        };
        agent.surface().send_file(&path, false).await.ok();
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.reply(incoming, &format!("📄 exported · {name}")).await;
    }

    async fn cmd_fork(self: &Arc<Self>, incoming: &Incoming, agent: &Arc<ChatAgent>) {
        if self.busy(incoming, agent, "/fork").await {
            return;
        }
        if let Err(exc) = agent.fork().await {
            self.reply(
                incoming,
                &format!("fork failed: {}", logs::redact_error(&exc)),
            )
            .await;
            return;
        }
        let body = self.session_card(agent, "🌿 forked", "context copied into a new session id");
        self.send_text(&incoming.chat, &body).await;
    }

    async fn cmd_cwd(
        self: &Arc<Self>,
        incoming: &Incoming,
        agent: &Arc<ChatAgent>,
        args: &[String],
    ) {
        let Some(target) = args.first() else {
            self.reply(incoming, &format!("cwd {}", agent.cwd())).await;
            return;
        };
        let target = crate::paths::expand(target);
        if target.exists() && !target.is_dir() {
            self.reply(
                incoming,
                &format!("exists and is not a directory: {}", target.display()),
            )
            .await;
            return;
        }
        if !target.is_dir()
            && let Err(exc) = std::fs::create_dir_all(&target)
        {
            self.reply(
                incoming,
                &format!(
                    "could not create {}: {}",
                    target.display(),
                    logs::redact_error(&exc)
                ),
            )
            .await;
            return;
        }
        if self.busy(incoming, agent, "/cwd").await {
            return;
        }
        agent.set_cwd(target.to_string_lossy().into_owned());
        if let Err(exc) = agent.restart_fresh().await {
            tracing::error!("new session failed: {exc}");
            return;
        }
        let body = self.session_card(
            agent,
            "📁 cwd changed",
            "a new session starts in that directory",
        );
        self.send_text(&incoming.chat, &body).await;
    }

    async fn picker(
        self: &Arc<Self>,
        incoming: &Incoming,
        agent: &Arc<ChatAgent>,
        config_id: &str,
        args: &[String],
    ) {
        if config_id == "model" && args.len() == 1 && args[0].eq_ignore_ascii_case("refresh") {
            // a subcommand, not a search: see the Telegram picker's refresh_models
            self.reply(incoming, "refreshing the model list…").await;
            let line = match agent.reload_models().await {
                Ok(count) => {
                    format!("model list refreshed: {count} model(s). /model <text> to find one")
                }
                Err(exc) => format!("model list not refreshed: {exc}"),
            };
            self.reply(incoming, &line).await;
            return;
        }
        if let Err(exc) = agent.ensure().await {
            tracing::error!("picker failed: {exc}");
            return;
        }
        if config_id == "model" {
            agent.models_ready().await;
        }
        let option = agent
            .options()
            .get(config_id)
            .cloned()
            .unwrap_or(Value::Null);
        let mut values: Vec<String> = option
            .get("options")
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .map(|entry| entry.get("value").map(text_of).unwrap_or_default())
                    .collect()
            })
            .unwrap_or_default();
        let current = option
            .get("currentValue")
            .map(text_of)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "?".to_string());
        let query = args.join(" ").to_lowercase();
        if !query.is_empty() {
            let exact: Vec<String> = values
                .iter()
                .filter(|value| value.to_lowercase() == query)
                .cloned()
                .collect();
            let mut matches = exact;
            if matches.is_empty() {
                matches = values
                    .iter()
                    .filter(|value| value.to_lowercase().contains(&query))
                    .cloned()
                    .collect();
            }
            if matches.len() == 1 {
                let choice = Choice::with(
                    ChoiceKind::Option,
                    1,
                    ChoiceData::Values(config_id.to_string(), matches),
                );
                self.choice(&incoming.chat, choice.clone());
                self.answer(incoming, &choice, "1").await;
                return;
            }
            values = matches;
            if values.is_empty() {
                self.reply(incoming, &format!("no {config_id} matches {query:?}"))
                    .await;
                return;
            }
        }
        let shown: Vec<String> = values.iter().take(30).cloned().collect();
        let labels: Vec<String> = shown
            .iter()
            .map(|value| {
                format!(
                    "{value}{}",
                    if value == &current {
                        "  ← current"
                    } else {
                        ""
                    }
                )
            })
            .collect();
        let more = if values.len() <= 30 {
            String::new()
        } else {
            format!(
                "\n_{} more; narrow it: /{config_id} <text>_",
                values.len() - 30
            )
        };
        let head = card(
            &format!("⚙️ {config_id}"),
            &current,
            &[],
            "reply with the number",
        );
        self.send_text(
            &incoming.chat,
            &format!("{head}\n\n{}{more}", numbered(&labels)),
        )
        .await;
        self.choice(
            &incoming.chat,
            Choice::with(
                ChoiceKind::Option,
                shown.len(),
                ChoiceData::Values(config_id.to_string(), shown),
            ),
        );
    }

    async fn cmd_approve(
        self: &Arc<Self>,
        incoming: &Incoming,
        agent: &Arc<ChatAgent>,
        args: &[String],
    ) {
        let policy = agent.approval_policy();
        if let Some(first) = args.first() {
            let value = first.to_lowercase();
            if ["ask", "allow", "deny"].contains(&value.as_str()) {
                self.set_policy(agent, &incoming.chat, &value).await;
                return;
            }
        }
        let head = card("🛡️ approval", &policy, &[], "reply with the number");
        let labels = vec![
            "ask · a numbered prompt for each tool call".to_string(),
            "allow · every tool call approved".to_string(),
            "deny · every tool call rejected".to_string(),
        ];
        self.send_text(&incoming.chat, &format!("{head}\n\n{}", numbered(&labels)))
            .await;
        self.choice(&incoming.chat, Choice::new(ChoiceKind::Policy, 3));
    }

    async fn set_policy(&self, agent: &ChatAgent, chat: &str, value: &str) {
        let previous = agent.approval_policy();
        if value == previous {
            self.send_text(chat, &format!("approval already {value}"))
                .await;
            return;
        }
        config::save_override(
            "approval",
            "policy",
            Value::String(value.to_string()),
            self.config.overrides_path.as_deref(),
        )
        .ok();
        // the agent reads its own copy of the config on the next permission
        agent.set_approval_policy(value);
        tracing::info!("config change approval.policy {previous} -> {value}");
        self.send_text(chat, &format!("⚙️ approval {previous} → *{value}* · saved"))
            .await;
    }

    async fn cmd_verbose(self: &Arc<Self>, incoming: &Incoming, agent: &ChatAgent) {
        agent.set_display(engine::Display::Verbose, !agent.verbose());
        self.send_text(
            &incoming.chat,
            &format!(
                "activity (trace, todo list, notices): {} · this chat",
                if agent.verbose() { "on" } else { "off" }
            ),
        )
        .await;
    }

    async fn cmd_toggle(
        self: &Arc<Self>,
        incoming: &Incoming,
        agent: &ChatAgent,
        display: engine::Display,
        name: &str,
        args: &[String],
    ) {
        let wanted = args
            .first()
            .map(|arg| arg.to_lowercase())
            .unwrap_or_default();
        if wanted == "on" || wanted == "off" {
            agent.set_display(display, wanted == "on");
        }
        let on = match display {
            engine::Display::Reasoning => agent.reasoning(),
            engine::Display::Advisor => agent.advisor(),
            engine::Display::Verbose => agent.verbose(),
        };
        let mut line = format!("{name}: {}", if on { "on" } else { "off" });
        if wanted.is_empty() {
            line.push_str(&format!(" · /{name} on|off"));
        }
        self.send_text(&incoming.chat, &line).await;
    }

    async fn set_busy_mode(&self, agent: &ChatAgent, chat: &str, value: &str) {
        match agent.set_busy_mode(value) {
            Ok(mode) => {
                tracing::info!("busy mode chat={chat} mode={mode}");
                self.send_text(chat, &busy_card(agent)).await;
            }
            Err(exc) => {
                self.send_text(chat, &format!("busy mode: {}", logs::redact_error(&exc)))
                    .await;
            }
        }
    }

    /// What a message sent while a turn runs does, in this chat.
    async fn cmd_busy(
        self: &Arc<Self>,
        incoming: &Incoming,
        agent: &Arc<ChatAgent>,
        args: &[String],
    ) {
        let value = args
            .first()
            .map(|arg| arg.to_lowercase())
            .unwrap_or_default();
        if !value.is_empty() {
            self.set_busy_mode(agent, &incoming.chat, &value).await;
            return;
        }
        let current = agent.busy_mode();
        let labels: Vec<String> = BUSY_MODES
            .iter()
            .map(|mode| {
                format!(
                    "{mode}{} · {}",
                    if *mode == current {
                        "  ← current"
                    } else {
                        ""
                    },
                    busy_note(mode)
                )
            })
            .collect();
        let head = card("🚦 busy mode", &current, &[], "reply with the number");
        self.send_text(&incoming.chat, &format!("{head}\n\n{}", numbered(&labels)))
            .await;
        self.choice(
            &incoming.chat,
            Choice::with(ChoiceKind::Busy, BUSY_MODES.len(), ChoiceData::Modes),
        );
    }

    /// A side question: answered on its own, and it never enters the conversation.
    async fn cmd_btw(self: &Arc<Self>, incoming: &Incoming, agent: &ChatAgent, args: &[String]) {
        let question = args.join(" ").trim().to_string();
        if question.is_empty() {
            self.reply(incoming, "usage: /btw <question>").await;
            return;
        }
        match agent.btw(&question).await {
            Ok(answer) => {
                let body = format!(
                    "{}\n\n{answer}",
                    card("💬 btw", &clip_chars(&question, 200), &[], "")
                );
                agent
                    .surface()
                    .post(&body, engine::PostKind::Text)
                    .await
                    .ok();
            }
            Err(exc) => {
                self.reply(
                    incoming,
                    &format!("btw failed: {}", logs::redact_error(&exc)),
                )
                .await
            }
        }
    }

    async fn cmd_yolo(self: &Arc<Self>, incoming: &Incoming, agent: &Arc<ChatAgent>) {
        if self.busy(incoming, agent, "/yolo").await {
            return;
        }
        let target = !agent.yolo();
        if let Err(exc) = agent.respawn(target).await {
            tracing::error!("respawn failed: {exc}");
            return;
        }
        self.send_text(
            &incoming.chat,
            &format!(
                "⚙️ yolo {} · agent respawned",
                if target { "on" } else { "off" }
            ),
        )
        .await;
    }

    async fn cmd_kill(self: &Arc<Self>, incoming: &Incoming, agent: &Arc<ChatAgent>) {
        if !agent.has_client() {
            self.reply(incoming, "no process running").await;
            return;
        }
        agent.forget_turn();
        if let Err(exc) = agent.stop_process().await {
            tracing::warn!("stop process failed chat={}: {exc}", incoming.chat);
        }
        agent.set_client(None);
        self.send_text(&incoming.chat, "agent process stopped")
            .await;
    }

    async fn cmd_whoami(self: &Arc<Self>, incoming: &Incoming) {
        let mode = if incoming.group {
            self.audience.mode(&incoming.chat)
        } else {
            "-".to_string()
        };
        self.reply(
            incoming,
            &format!(
                "you {} · chat {} · mode {mode}",
                if incoming.sender.is_empty() {
                    "?"
                } else {
                    &incoming.sender
                },
                incoming.chat
            ),
        )
        .await;
    }

    async fn cmd_schedule(
        self: &Arc<Self>,
        incoming: &Incoming,
        agent: &Arc<ChatAgent>,
        args: &[String],
    ) {
        let action = args
            .first()
            .map(|arg| arg.to_lowercase())
            .unwrap_or_else(|| "list".to_string());
        if (action == "remove" || action == "rm") && args.len() > 1 {
            if let Err(exc) = agent.schedule_remove(&args[1]).await {
                tracing::error!("schedule remove failed: {exc}");
            }
            return;
        }
        if action == "run" && args.len() > 1 {
            if let Err(exc) = agent.schedule_run(&args[1]).await {
                tracing::error!("schedule run failed: {exc}");
            }
            return;
        }
        let items = match schedule_lib::load() {
            Ok(items) => items,
            Err(exc) => {
                self.reply(
                    incoming,
                    &format!("could not read the schedules: {}", logs::redact_error(&exc)),
                )
                .await;
                return;
            }
        };
        if items.is_empty() {
            self.reply(
                incoming,
                "no schedules yet. Just ask, for example: \"every morning at 7, summarise the repo\".",
            )
            .await;
            return;
        }
        let rows: Vec<(String, String)> = items
            .iter()
            .map(|(name, item)| {
                (
                    name.clone(),
                    format!(
                        "{} · {} → {} · {}",
                        if item.cron.is_empty() {
                            &item.calendar
                        } else {
                            &item.cron
                        },
                        item.timezone,
                        item.gateway,
                        if item.last_status.is_empty() {
                            "never ran"
                        } else {
                            &item.last_status
                        }
                    ),
                )
            })
            .collect();
        self.send_text(
            &incoming.chat,
            &card(
                "🗓️ schedules",
                &items.len().to_string(),
                &rows,
                "/schedule run <name> · /schedule rm <name>",
            ),
        )
        .await;
    }

    async fn cmd_help(self: &Arc<Self>, incoming: &Incoming) {
        let names: BTreeMap<&str, &str> = COMMANDS.iter().copied().collect();
        let groups: [(&str, &[&str]); 4] = [
            (
                "session",
                &[
                    "new", "sessions", "fork", "cwd", "handoff", "name", "export", "kill",
                ],
            ),
            (
                "agent",
                &[
                    "model",
                    "mode",
                    "thinking",
                    "approve",
                    "verbose",
                    "reasoning",
                    "advisor",
                    "yolo",
                ],
            ),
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
                    "schedule",
                ],
            ),
            ("info", &["whoami", "help"]),
        ];
        let mut lines: Vec<String> = Vec::new();
        for (heading, wanted) in groups {
            lines.push(format!("*{heading}*"));
            for name in wanted {
                if let Some(description) = names.get(name) {
                    lines.push(format!("/{name} · _{description}_"));
                }
            }
            lines.push(String::new());
        }
        lines.push(format!("_{FORWARD_HINT}_"));
        lines.push("_A list with numbers is answered with the number._".to_string());
        self.send_text(&incoming.chat, &lines.join("\n")).await;
    }

    // ------------------------------------------------------------ lifecycle

    async fn on_connected(self: &Arc<Self>) {
        let Some(client) = self.client_handle().await else {
            return;
        };
        let identity = client.me().await;
        let mut me = BTreeSet::new();
        if !identity.phone.is_empty() {
            me.insert(identity.phone.clone());
        }
        if !identity.lid.is_empty() {
            me.insert(identity.lid.clone());
        }
        *self.me.write().unwrap_or_else(|poison| poison.into_inner()) = me;
        tracing::info!(
            "whatsapp connected as {} (allowed: {}, groups: {}, mode: {})",
            identity.phone,
            repr_list(&self.allowed),
            repr_list(&self.audience.chats),
            self.audience.default_mode
        );
        let _ = self.connected.send(true);
        match client.joined_groups().await {
            Ok(groups) => {
                for (jid, name) in groups {
                    self.note_group(&jid, &name);
                }
            }
            Err(exc) => tracing::warn!("could not list joined groups: {exc}"),
        }
    }

    /// Remember a group by id and name, for `gateway update` to offer later. Reading the list from
    /// the CLI needs the device connection, which the running gateway holds.
    fn note_group(self: &Arc<Self>, chat: &str, title: &str) {
        let key = (chat.to_string(), title.to_string());
        {
            let mut noted = self
                .noted
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if !noted.insert(key) {
                return;
            }
        }
        gateways::remember_chat(&self.name, chat, title, "group");
    }

    async fn on_logged_out(self: &Arc<Self>) {
        tracing::error!(
            "whatsapp logged this device out; relink with `ompwire gateway start {} --relink`",
            self.name
        );
        self.stopping.store(true, Ordering::SeqCst);
        let _ = self.stop.send(true);
    }

    /// Open the connection and wait until WhatsApp says the device is up.
    async fn connect_once(self: &Arc<Self>) -> anyhow::Result<()> {
        let _ = self.connected.send(false);
        let sink = self.sink();
        let client = wa_client::connect(&self.session, sink).await?;
        self.set_client(Some(client.clone())).await;
        let mut connected = self.connected.subscribe();
        let opened =
            tokio::time::timeout(Duration::from_secs(90), connected.wait_for(|up| *up)).await;
        match opened {
            Ok(Ok(_)) => {}
            Ok(Err(_)) => anyhow::bail!("whatsapp connection closed before it came up"),
            Err(_) => anyhow::bail!("whatsapp did not connect within 90s"),
        }
        if self.stopping.load(Ordering::SeqCst) {
            // a logout during startup is a dead credential, not a network hiccup
            anyhow::bail!(
                "whatsapp logged this device out; relink with `ompwire gateway start {} --relink`",
                self.name
            );
        }
        Ok(())
    }

    fn sink(self: &Arc<Self>) -> Sink {
        let message_state = self.clone();
        let message: wa_client::EventFn = Arc::new(move |event| {
            let state = message_state.clone();
            Box::pin(async move { state.on_message(event).await })
        });
        let connected_state = self.clone();
        let on_connected: wa_client::UnitFn = Arc::new(move || {
            let state = connected_state.clone();
            Box::pin(async move { state.on_connected().await })
        });
        let lost_state = self.clone();
        let on_logged_out: wa_client::UnitFn = Arc::new(move || {
            let state = lost_state.clone();
            Box::pin(async move { state.on_logged_out().await })
        });
        let qr_state = self.clone();
        let on_qr: wa_client::UnitFn = Arc::new(move || {
            let state = qr_state.clone();
            Box::pin(async move { state.asked_for_a_new_qr().await })
        });
        Sink {
            message,
            connected: on_connected,
            logged_out: on_logged_out,
            qr: on_qr,
        }
    }

    /// A QR here means the stored link is gone; the unit must not sit showing codes.
    async fn asked_for_a_new_qr(self: &Arc<Self>) {
        tracing::error!(
            "whatsapp asked for a new QR: the link is gone, relink with `ompwire gateway start {} --relink`",
            self.name
        );
        self.stopping.store(true, Ordering::SeqCst);
        let _ = self.stop.send(true);
    }

    pub async fn run(self: &Arc<Self>) -> anyhow::Result<()> {
        if !self.session.is_file() && wa_client::legacy_session_path(&self.name).is_file() {
            return Err(NeedsRelink(self.name.clone()).into());
        }
        if wa_client::linked_number(&self.session).is_none() {
            return Err(LinkMissing(self.name.clone()).into());
        }
        self.connect_with_retry().await?;
        self.startup_banner().await;
        self.resume_interrupted().await;
        let outbox_state = self.clone();
        let outbox = tokio::spawn(async move { outbox_state.outbox_loop().await });
        self.wait_for_stop().await;
        self.stopping.store(true, Ordering::SeqCst);
        outbox.abort();
        // each step is bounded: a send stuck on a wedged connection must not hold the unit past
        // systemd's stop timeout, which ends in SIGKILL and an unclean session file
        bounded("shutdown notice", self.shutdown_notice(), 10.0).await;
        let agents: Vec<Arc<ChatAgent>> = self
            .agents
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .values()
            .cloned()
            .collect();
        for agent in agents {
            bounded(
                "agent shutdown",
                async {
                    agent.shutdown().await.ok();
                },
                15.0,
            )
            .await;
        }
        if let Some(client) = self.client_handle().await {
            bounded("disconnect", async { client.shutdown().await }, 10.0).await;
        }
        tracing::info!("whatsapp gateway stopped");
        Ok(())
    }

    /// The startup handshake retries a transient network failure with capped backoff; a dead
    /// credential is fatal, because retrying it forever is a silent never-ready.
    async fn connect_with_retry(self: &Arc<Self>) -> anyhow::Result<()> {
        let mut delay = 1.0_f64;
        loop {
            match self.connect_once().await {
                Ok(()) => return Ok(()),
                Err(exc) => {
                    // a failed attempt leaves a live client holding the session: let it go before
                    // the next one opens the same store
                    if let Some(client) = self.client_handle().await {
                        let _ =
                            tokio::time::timeout(Duration::from_secs(10), client.shutdown()).await;
                        self.set_client(None).await;
                    }
                    let fatal = self.stopping.load(Ordering::SeqCst)
                        || exc.downcast_ref::<LinkMissing>().is_some()
                        || exc.downcast_ref::<NeedsRelink>().is_some();
                    if fatal {
                        return Err(exc);
                    }
                    tracing::warn!("whatsapp connect failed: {exc}; retrying in {delay:.0}s");
                    tokio::time::sleep(Duration::from_secs_f64(delay)).await;
                    delay = (delay * 2.0).min(60.0);
                }
            }
        }
    }

    async fn wait_for_stop(&self) {
        let mut stop = self.stop.subscribe();
        let mut term = tokio::signal::unix::signal(SignalKind::terminate()).ok();
        let mut int = tokio::signal::unix::signal(SignalKind::interrupt()).ok();
        tokio::select! {
            _ = stop.wait_for(|flag| *flag) => {}
            _ = recv_optional(&mut term) => {}
            _ = recv_optional(&mut int) => {}
        }
    }

    async fn startup_banner(self: &Arc<Self>) {
        let chat = self.home_chat();
        if chat.is_empty() {
            return;
        }
        let Ok(agent) = self.agent_for(&chat) else {
            return;
        };
        let mut rows: Vec<(String, String)> = Vec::new();
        if let Err(exc) = agent.ensure().await {
            rows.push(("error".to_string(), format!("agent failed to start: {exc}")));
            tracing::warn!("startup banner agent probe failed: {exc}");
        }
        rows.extend(self.info_rows(&agent));
        self.send_text(
            &chat,
            &card(
                "🟢 ompwire",
                &format!("{} · whatsapp {}", running_version(), self.name),
                &rows,
                "send /help for commands",
            ),
        )
        .await;
    }

    async fn shutdown_notice(self: &Arc<Self>) {
        let chat = self.home_chat();
        if chat.is_empty() {
            return;
        }
        let agents: Vec<Arc<ChatAgent>> = self
            .agents
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .values()
            .cloned()
            .collect();
        let turns: i64 = agents.iter().map(|agent| agent.turns()).sum();
        let tools: i64 = agents.iter().map(|agent| agent.tools_used()).sum();
        let rows = vec![
            ("uptime".to_string(), fmt_uptime(now() - self.started_at)),
            ("turns".to_string(), turns.to_string()),
            ("tools".to_string(), tools.to_string()),
        ];
        self.send_text(
            &chat,
            &card(
                "🔴 ompwire stopping",
                &now_wib(),
                &rows,
                "the next start resumes the same sessions",
            ),
        )
        .await;
    }

    async fn resume_interrupted(self: &Arc<Self>) {
        let enabled = self.config.bool("whatsapp", "resume_interrupted", true);
        let store = self.config.str("session", "store", "");
        let (resumable, exhausted) = match engine::resume_plan(&store, KEY_PREFIX) {
            Ok(plan) => plan,
            Err(exc) => {
                tracing::warn!("could not read interrupted turns: {exc}");
                return;
            }
        };
        let exhausted_keys: HashSet<String> =
            exhausted.iter().map(|(key, _, _)| key.clone()).collect();
        for (key, prompt, resumes) in resumable.iter().chain(exhausted.iter()) {
            let chat = key.strip_prefix(KEY_PREFIX).unwrap_or(key).to_string();
            let Ok(agent) = self.agent_for(&chat) else {
                continue;
            };
            if !enabled || exhausted_keys.contains(key) {
                let _ = agent.store().end_turn(key);
                tracing::warn!("interrupted turn dropped chat={chat} resumes={resumes}");
                self.send_text(
                    &chat,
                    "a turn was interrupted by a gateway restart and was not resumed; send it \
                     again if you still need it",
                )
                .await;
                continue;
            }
            tracing::info!(
                "resuming interrupted turn chat={chat} attempt={}",
                resumes + 1
            );
            self.send_text(&chat, "🔁 gateway restarted mid-turn, picking it back up")
                .await;
            let payload = Incoming {
                chat: chat.clone(),
                sender: String::new(),
                text: RESUME_PROMPT.replace("{prompt}", prompt),
                group: chat.ends_with(GROUP_SERVER),
                original: Some(prompt.clone()),
                resumes: resumes + 1,
                ..Incoming::default()
            };
            self.enqueue(&chat, Job::Prompt(Box::new(payload)));
        }
    }

    /// Scheduled runs cannot open a second link on this session; they drop their report in the
    /// gateway's outbox, and the running gateway sends it.
    async fn outbox_loop(self: &Arc<Self>) {
        loop {
            for report in wa_outbox::pending(&self.name) {
                if let Err(exc) = wa_outbox::send(self.as_ref(), &report).await {
                    let name = report
                        .path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    tracing::warn!("outbox report {name} failed: {exc}");
                    wa_outbox::fail(&report, &exc.to_string());
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
}

#[async_trait::async_trait]
impl Channel for Transport {
    async fn send_text(&self, chat: &str, text: &str) -> Option<String> {
        Transport::send_text(self, chat, text).await
    }

    async fn edit_text(&self, chat: &str, message_id: &str, text: &str) {
        Transport::edit_text(self, chat, message_id, text).await;
    }

    async fn send_file(&self, chat: &str, path: &std::path::Path, as_photo: bool) {
        Transport::send_file(self, chat, path, as_photo).await;
    }

    async fn presence(&self, chat: &str, typing: bool) {
        Transport::presence(self, chat, typing).await;
    }

    fn open_question(&self, chat: &str, size: usize) {
        Transport::open_question(self, chat, size);
    }

    fn open_approval(&self, chat: &str, token: &str, size: usize) {
        Transport::open_approval(self, chat, token, size);
    }

    fn close_approval(&self, chat: &str) {
        Transport::close_approval(self, chat);
    }

    fn open_schedule(&self, chat: &str, name: &str) {
        Transport::open_schedule(self, chat, name);
    }
}

/// One chat's worker: drain its queue, one turn at a time, and exit when it stays empty.
async fn worker(
    state: Arc<Transport>,
    chat: String,
    mut jobs: tokio::sync::mpsc::UnboundedReceiver<Job>,
    depth: Arc<AtomicUsize>,
) {
    let agent = match state.agent_for(&chat) {
        Ok(agent) => agent,
        Err(exc) => {
            tracing::error!("could not start the agent for chat {chat}: {exc}");
            return;
        }
    };
    loop {
        let job =
            match tokio::time::timeout(Duration::from_secs_f64(IDLE_CHECK_INTERVAL), jobs.recv())
                .await
            {
                Ok(Some(job)) => job,
                Ok(None) => return,
                Err(_) => {
                    // one decision, asked of the agent: `working`, not `busy`, so a run omp started
                    // on its own is not evicted mid-flight (both transports ask the same question)
                    if agent.idle_expired(state.config.f64("session", "idle_timeout", 1800.0)) {
                        tracing::info!("idle eviction for chat {chat}");
                        if let Err(exc) = agent.stop_process().await {
                            tracing::warn!("idle eviction failed chat={chat}: {exc}");
                        }
                    }
                    // No send can slip in between this check and the exit: `enqueue` holds the
                    // queues lock to send, and the depth counts what it has not handed over yet.
                    let mut queues = state
                        .queues
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner());
                    let pending = queues
                        .get(&chat)
                        .map(|queue| queue.depth.load(Ordering::SeqCst))
                        .unwrap_or(0);
                    if pending == 0 && jobs.is_empty() {
                        queues.remove(&chat);
                        drop(queues);
                        state
                            .workers
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner())
                            .remove(&chat);
                        return;
                    }
                    continue;
                }
            };
        depth.fetch_sub(1, Ordering::SeqCst);
        if state.stopping.load(Ordering::SeqCst) {
            continue;
        }
        match job {
            Job::Prompt(incoming) => {
                let incoming = *incoming;
                let result = agent
                    .ask(
                        &incoming.prompt(),
                        &incoming.images,
                        incoming.resumes,
                        incoming.original.as_deref(),
                    )
                    .await;
                if let Err(exc) = result {
                    if state.stopping.load(Ordering::SeqCst) {
                        continue;
                    }
                    if exc.downcast_ref::<crate::rpc::AgentError>().is_some() {
                        state
                            .send_text(&chat, &format!("agent error: {}", logs::redact_error(&exc)))
                            .await;
                    } else {
                        tracing::error!("turn failed: {exc}");
                        state
                            .send_text(&chat, &format!("turn failed: {}", logs::redact_error(&exc)))
                            .await;
                    }
                }
            }
            Job::Resume(session_id) => match agent.load(&session_id).await {
                Ok(()) => {
                    let body = state.session_card(
                        &agent,
                        "⏪ resumed",
                        "history lives in the agent session",
                    );
                    state.send_text(&chat, &body).await;
                }
                Err(exc) => {
                    state
                        .send_text(
                            &chat,
                            &format!("resume failed: {}", logs::redact_error(&exc)),
                        )
                        .await;
                }
            },
        }
    }
}

/// What a mid-turn message does in this chat, and how to change it.
pub fn busy_card(agent: &ChatAgent) -> String {
    let mode = agent.busy_mode();
    card(
        "🚦 busy mode",
        &mode,
        &[("while busy".to_string(), busy_note(&mode).to_string())],
        "reply with a number, or /busy steer|followup|queue",
    )
}

fn current_option(agent: &ChatAgent, config_id: &str) -> String {
    agent
        .options()
        .get(config_id)
        .and_then(|option| option.get("currentValue"))
        .map(text_of)
        .unwrap_or_else(|| "?".to_string())
}

/// A cost as omp reported it, or "" when it reported nothing to show.
fn money(value: Option<&Value>) -> String {
    match value.and_then(|value| value.as_f64()) {
        Some(value) => format!("${value:.2}"),
        None => String::new(),
    }
}

fn session_usage(agent: &ChatAgent) -> Option<omp_sessions::SessionUsage> {
    let session_id = agent.session_id();
    if session_id.is_empty() {
        return None;
    }
    omp_sessions::usage(&session_id)
}

fn context_rows(
    agent: &ChatAgent,
    seen: Option<omp_sessions::SessionUsage>,
) -> Vec<(String, String)> {
    let context = agent.context();
    let mut used = context.used;
    if used == 0
        && let Some(seen) = &seen
    {
        used = seen.context;
    }
    let line = if context.size > 0 {
        engine::context_line(used, context.size)
    } else if used != 0 {
        format!("{} / limit not reported yet", tokens(Some(used)))
    } else {
        "unknown".to_string()
    };
    let mut rows = vec![("context".to_string(), line)];
    if let Some(seen) = &seen
        && let Some(last) = seen.compactions.last()
    {
        rows.push((
            "last".to_string(),
            format!(
                "{} · {} → {}",
                wib_time(&last.at),
                tokens(Some(last.before)),
                tokens(Some(last.after))
            ),
        ));
    }
    rows
}

/// A typed number as a 1-based choice: only 1..n selects anything.
fn parse_choice(word: &str) -> Option<usize> {
    if word.is_empty() || !word.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let value: usize = word.parse().ok()?;
    (value > 0).then_some(value)
}

/// Python's `f"{value:,}"`.
fn thousands(value: i64) -> String {
    let text = value.abs().to_string();
    let mut out = String::new();
    for (index, ch) in text.chars().enumerate() {
        if index > 0 && (text.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    if value < 0 { format!("-{out}") } else { out }
}

/// Python's `f"{value:g}"` for the magnitudes a file limit takes (20, 20.5, 2).
fn number_g(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        let text = format!("{value:.6}");
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

fn text_of(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn clip_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// Python's `repr` of a sorted string set/list: `['a', 'b']`, or `none` when empty.
fn repr_list(items: &BTreeSet<String>) -> String {
    if items.is_empty() {
        return "none".to_string();
    }
    let quoted: Vec<String> = items.iter().map(|item| format!("'{item}'")).collect();
    format!("[{}]", quoted.join(", "))
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

/// Wait on a signal stream that may not have been available; `None` never wakes.
async fn recv_optional(signal: &mut Option<tokio::signal::unix::Signal>) {
    match signal {
        Some(signal) => {
            signal.recv().await;
        }
        None => std::future::pending::<()>().await,
    }
}

/// Run one shutdown step with a ceiling; a wedged connection must not hold the unit.
async fn bounded<F>(step: &str, work: F, seconds: f64)
where
    F: Future<Output = ()>,
{
    if tokio::time::timeout(Duration::from_secs_f64(seconds), work)
        .await
        .is_err()
    {
        tracing::warn!("stopping: {step} took longer than {seconds:.0}s, moving on");
    }
}

/// `gateway <name> is not linked to a WhatsApp number`.
#[derive(Debug)]
pub struct LinkMissing(pub String);

impl std::fmt::Display for LinkMissing {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "gateway '{}' is not linked to a WhatsApp number",
            self.0
        )
    }
}

impl std::error::Error for LinkMissing {}

/// A Python install's whatsmeow session is not readable here: the device must be linked again.
#[derive(Debug)]
pub struct NeedsRelink(pub String);

impl std::fmt::Display for NeedsRelink {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "gateway '{}' still has a Python whatsmeow session ({}), which this build cannot read; \
             relink it: ompwire gateway start {} --relink",
            self.0,
            wa_client::LEGACY_SESSION_FILE,
            self.0
        )
    }
}

impl std::error::Error for NeedsRelink {}

pub async fn serve(config: Config) -> anyhow::Result<i32> {
    configure_logging(&config);
    let transport = Arc::new(Transport::new(config)?);
    if transport.allowed.is_empty() {
        println!(
            "error: gateway '{}' has no allowed numbers, nobody could talk to it",
            transport.name
        );
        return Ok(2);
    }
    match transport.run().await {
        Ok(()) => Ok(0),
        Err(exc) => {
            if let Some(missing) = exc.downcast_ref::<LinkMissing>() {
                println!(
                    "FAIL {missing}. Link it: ompwire gateway start {}",
                    missing.0
                );
                return Ok(2);
            }
            if let Some(relink) = exc.downcast_ref::<NeedsRelink>() {
                println!("FAIL {relink}");
                return Ok(2);
            }
            Err(exc)
        }
    }
}

/// The scheduled-run delivery, installed by `schedule_run` before it resolves a gateway.
pub fn register_delivery() {
    wa_outbox::register_delivery();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;
    use serde_json::json;

    const ME_PHONE: &str = "6283875181609";
    const ME_LID: &str = "132220769575140";
    const OWNER: &str = "6282122274139";
    const GROUP: &str = "120363412948575786@g.us";

    fn config(allowed: &[&str], groups: &[&str], mode: &str) -> Config {
        let mut config = crate::config::load(crate::config::LoadOptions {
            env: Some(std::collections::BTreeMap::new()),
            ..Default::default()
        })
        .unwrap();
        config.data["gateway"] = json!({
            "name": "wa",
            "allowed_users": allowed,
            "groups": groups,
            "group_mode": mode,
        });
        config
    }

    fn transport(allowed: &[&str], groups: &[&str], mode: &str) -> Arc<Transport> {
        let transport = Arc::new(Transport::new(config(allowed, groups, mode)).unwrap());
        *transport.me.write().unwrap() = [ME_PHONE.to_string(), ME_LID.to_string()].into();
        transport
    }

    fn group_event(
        text: &str,
        sender: &str,
        mentions: Vec<String>,
        quoted: &str,
        participant: &str,
    ) -> Event {
        Event {
            chat: GROUP.to_string(),
            sender: sender.to_string(),
            group: true,
            id: "M1".into(),
            push_name: "Pandu".into(),
            text: text.to_string(),
            mentions,
            quoted_id: quoted.to_string(),
            quoted_participant: participant.to_string(),
            ..Event::default()
        }
    }

    fn direct_event(text: &str, sender: &str) -> Event {
        Event {
            chat: format!("{sender}@{PHONE_SERVER}"),
            sender: sender.to_string(),
            text: text.to_string(),
            id: "M1".into(),
            push_name: "Pandu".into(),
            ..Event::default()
        }
    }

    /// What reaches routing, without a turn: the same admission gates `on_message` applies.
    fn admitted(transport: &Arc<Transport>, event: &Event) -> Option<String> {
        let reason = transport.audience.admit(
            &event.chat,
            if event.group {
                audience::GROUP
            } else {
                audience::PRIVATE
            },
            &event.sender,
            event.group && transport.addressed(event),
        );
        (reason.is_empty()).then(|| event.chat.clone())
    }

    #[test]
    fn a_direct_message_from_an_allowed_number_is_taken() {
        let _sb = Sandbox::new();
        let transport = transport(&[OWNER], &[], "mention");
        assert_eq!(
            admitted(&transport, &direct_event("halo", OWNER)),
            Some(format!("{OWNER}@{PHONE_SERVER}"))
        );
    }

    #[test]
    fn a_stranger_gets_nothing() {
        // no "not authorized" reply either: that would confirm a bot answers this number
        let _sb = Sandbox::new();
        let transport = transport(&[OWNER], &[], "mention");
        assert_eq!(
            admitted(&transport, &direct_event("halo", "6280000000")),
            None
        );
    }

    #[test]
    fn a_group_message_without_a_mention_is_ignored_in_mention_mode() {
        let _sb = Sandbox::new();
        let transport = transport(&[OWNER], &[GROUP], "mention");
        assert_eq!(
            admitted(
                &transport,
                &group_event("ngobrol biasa", OWNER, vec![], "", "")
            ),
            None
        );
    }

    #[test]
    fn a_mention_of_the_bot_is_answered_and_the_mention_removed() {
        let _sb = Sandbox::new();
        let transport = transport(&[OWNER], &[GROUP], "mention");
        let event = group_event(
            "@132220769575140 cek server",
            OWNER,
            vec![format!("{ME_LID}@lid")],
            "",
            "",
        );
        assert!(transport.addressed(&event));
        assert_eq!(
            wa_client::strip_mention(&event.text, transport.me()),
            "cek server"
        );
    }

    #[test]
    fn a_reply_to_the_bot_counts_as_addressing_it() {
        let _sb = Sandbox::new();
        let transport = transport(&[OWNER], &[GROUP], "mention");
        transport.remember_sent("X");
        let event = group_event("salah", OWNER, vec![], "X", "");
        assert!(transport.addressed(&event));
        // a quoted message that is not ours and a participant that is not the bot do not count
        let other = group_event("salah", OWNER, vec![], "Y", "");
        assert!(!transport.addressed(&other));
        let from_bot = group_event("salah", OWNER, vec![], "", &format!("{ME_LID}@lid"));
        assert!(transport.addressed(&from_bot));
    }

    #[test]
    fn a_group_that_is_not_listed_is_ignored_even_when_mentioned() {
        let _sb = Sandbox::new();
        let transport = transport(&[OWNER], &[GROUP], "mention");
        let mut event = group_event(
            "@132220769575140 x",
            OWNER,
            vec![format!("{ME_LID}@lid")],
            "",
            "",
        );
        event.chat = "999@g.us".into();
        assert_eq!(admitted(&transport, &event), None);
    }

    #[test]
    fn an_unlisted_member_cannot_use_the_bot_in_a_listed_group() {
        let _sb = Sandbox::new();
        let transport = transport(&[OWNER], &[GROUP], "mention");
        let event = group_event(
            "@132220769575140 x",
            "6281111111",
            vec![format!("{ME_LID}@lid")],
            "",
            "",
        );
        assert_eq!(admitted(&transport, &event), None);
    }

    #[test]
    fn group_mode_all_answers_everything_and_read_answers_nothing() {
        let _sb = Sandbox::new();
        let plain = group_event("tanpa mention", OWNER, vec![], "", "");
        let mentioned = group_event(
            "pakai mention",
            OWNER,
            vec![format!("{ME_LID}@lid")],
            "",
            "",
        );
        let all = transport(&[OWNER], &[GROUP], "all");
        assert!(admitted(&all, &plain).is_some());
        assert!(admitted(&all, &mentioned).is_some());
        let read = transport(&[OWNER], &[GROUP], "read");
        assert_eq!(admitted(&read, &plain), None);
        assert_eq!(admitted(&read, &mentioned), None);
    }

    #[test]
    fn a_group_prompt_names_who_is_asking_except_on_a_resume() {
        let mut incoming = Incoming::plain(GROUP, OWNER, "cek server", true);
        incoming.who = "Pandu".into();
        assert_eq!(incoming.prompt(), "[Pandu] cek server");
        incoming.resumes = 1;
        assert_eq!(incoming.prompt(), "cek server");
        let mut direct = Incoming::plain("628@s.whatsapp.net", OWNER, "halo", false);
        direct.who = "Pandu".into();
        assert_eq!(direct.prompt(), "halo");
    }

    #[test]
    fn the_help_groups_only_name_commands_that_exist() {
        let names: BTreeMap<&str, &str> = COMMANDS.iter().copied().collect();
        for name in HANDLED {
            assert!(names.contains_key(name), "/{name} is not in COMMANDS");
        }
        assert!(names.contains_key("schedule"));
        assert!(HANDLED.contains(&"schedule"));
    }

    #[test]
    fn a_busy_mode_number_maps_to_its_mode() {
        let _sb = Sandbox::new();
        let transport = transport(&[OWNER], &[], "mention");
        transport.choice(
            &format!("{OWNER}@{PHONE_SERVER}"),
            Choice::with(ChoiceKind::Busy, 3, ChoiceData::Modes),
        );
        assert_eq!(BUSY_MODES[1], "followup");
        assert!(
            transport
                .choices()
                .contains_key(&format!("{OWNER}@{PHONE_SERVER}"))
        );
    }

    /// A client that records what the transport asked of it, without a network.
    #[derive(Default)]
    struct RecorderClient {
        sent: Mutex<Vec<(String, String, bool)>>,
        edits: Mutex<Vec<(String, String, String)>>,
        files: Mutex<Vec<(String, String, bool)>>,
        typing: Mutex<Vec<(String, bool)>>,
        reads: Mutex<Vec<String>>,
        refuse: bool,
    }

    #[async_trait::async_trait]
    impl Client for RecorderClient {
        fn alive(&self) -> bool {
            true
        }

        async fn send_text(&self, chat: &str, text: &str, quote: Option<&Event>) -> Option<String> {
            if self.refuse {
                return None;
            }
            let mut sent = self.sent.lock().unwrap();
            sent.push((chat.to_string(), text.to_string(), quote.is_some()));
            Some(format!("s{}", sent.len()))
        }

        async fn edit_message(&self, chat: &str, message_id: &str, text: &str) {
            self.edits.lock().unwrap().push((
                chat.to_string(),
                message_id.to_string(),
                text.to_string(),
            ));
        }

        async fn send_image(&self, chat: &str, path: &std::path::Path) {
            self.files.lock().unwrap().push((
                chat.to_string(),
                path.to_string_lossy().into_owned(),
                true,
            ));
        }

        async fn send_document(&self, chat: &str, path: &std::path::Path) {
            self.files.lock().unwrap().push((
                chat.to_string(),
                path.to_string_lossy().into_owned(),
                false,
            ));
        }

        async fn presence(&self, chat: &str, typing: bool) {
            self.typing.lock().unwrap().push((chat.to_string(), typing));
        }

        async fn mark_read(&self, event: &Event) {
            self.reads.lock().unwrap().push(event.id.clone());
        }

        async fn download(&self, _event: &Event) -> anyhow::Result<Vec<u8>> {
            anyhow::bail!("no network in a test")
        }

        async fn joined_groups(&self) -> anyhow::Result<Vec<(String, String)>> {
            Ok(Vec::new())
        }

        async fn me(&self) -> crate::wa_client::Identity {
            crate::wa_client::Identity {
                phone: ME_PHONE.into(),
                lid: ME_LID.into(),
            }
        }

        async fn shutdown(&self) {}
    }

    #[tokio::test]
    async fn sending_paces_remembers_the_id_and_quotes_only_when_asked() {
        let _sb = Sandbox::new();
        let transport = transport(&[OWNER], &[], "mention");
        let recorder = Arc::new(RecorderClient::default());
        transport.set_client(Some(recorder.clone())).await;
        let chat = format!("{OWNER}@{PHONE_SERVER}");

        assert_eq!(
            transport.send_text(&chat, "halo").await.as_deref(),
            Some("s1")
        );
        // an empty message is not sent at all, and does not spend the send gap
        assert_eq!(transport.send_text(&chat, "   ").await, None);
        let incoming = Incoming::plain(&chat, OWNER, "balas", false);
        transport.reply(&incoming, "oke").await;

        let sent = recorder.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0], (chat.clone(), "halo".to_string(), false));
        assert_eq!(sent[1], (chat.clone(), "oke".to_string(), true));
        // the ids we sent are how a reply to the bot is recognised in a group
        assert!(transport.sent.lock().unwrap().contains("s1"));
        assert!(transport.sent.lock().unwrap().contains("s2"));
    }

    #[tokio::test]
    async fn a_refused_send_is_none_and_remembers_nothing() {
        let _sb = Sandbox::new();
        let transport = transport(&[OWNER], &[], "mention");
        transport
            .set_client(Some(Arc::new(RecorderClient {
                refuse: true,
                ..RecorderClient::default()
            })))
            .await;
        assert_eq!(
            transport
                .send_text(&format!("{OWNER}@{PHONE_SERVER}"), "halo")
                .await,
            None
        );
        assert!(!transport.sent.lock().unwrap().contains("s1"));
    }

    #[tokio::test]
    async fn edits_presence_and_blue_ticks_go_through_the_client() {
        let _sb = Sandbox::new();
        let transport = transport(&[OWNER], &[], "mention");
        let recorder = Arc::new(RecorderClient::default());
        transport.set_client(Some(recorder.clone())).await;
        let chat = format!("{OWNER}@{PHONE_SERVER}");

        transport.edit_text(&chat, "m1", "baru").await;
        transport.presence(&chat, true).await;
        let mut event = direct_event("halo", OWNER);
        event.id = "M9".into();
        transport.mark_read(&event).await;

        assert_eq!(
            recorder.edits.lock().unwrap().clone(),
            vec![(chat.clone(), "m1".to_string(), "baru".to_string())]
        );
        assert_eq!(
            recorder.typing.lock().unwrap().clone(),
            vec![(chat.clone(), true)]
        );
        assert_eq!(
            recorder.reads.lock().unwrap().clone(),
            vec!["M9".to_string()]
        );
    }

    #[tokio::test]
    async fn a_photo_is_sent_as_an_image_and_a_file_as_a_document() {
        let _sb = Sandbox::new();
        let transport = transport(&[OWNER], &[], "mention");
        let recorder = Arc::new(RecorderClient::default());
        transport.set_client(Some(recorder.clone())).await;
        let chat = format!("{OWNER}@{PHONE_SERVER}");
        transport
            .send_file(&chat, std::path::Path::new("/tmp/a.png"), true)
            .await;
        transport
            .send_file(&chat, std::path::Path::new("/tmp/b.csv"), false)
            .await;
        assert_eq!(
            recorder.files.lock().unwrap().clone(),
            vec![
                (chat.clone(), "/tmp/a.png".to_string(), true),
                (chat.clone(), "/tmp/b.csv".to_string(), false),
            ]
        );
    }

    #[tokio::test]
    async fn an_own_message_is_ignored_before_anything_else() {
        let _sb = Sandbox::new();
        let transport = transport(&[OWNER], &[GROUP], "mention");
        let mut event = group_event("halo", OWNER, vec![format!("{ME_LID}@lid")], "", "");
        event.from_me = true;
        transport.on_message(event).await;
        assert!(transport.queues.lock().unwrap().is_empty());
        assert!(transport.choices().is_empty());
    }

    #[tokio::test]
    async fn a_stranger_never_reaches_the_queue() {
        let _sb = Sandbox::new();
        let transport = transport(&[OWNER], &[], "mention");
        transport
            .on_message(direct_event("halo", "6280000000"))
            .await;
        assert!(transport.queues.lock().unwrap().is_empty());
    }

    #[test]
    fn only_an_approval_slot_is_closed_by_close_approval() {
        let _sb = Sandbox::new();
        let transport = transport(&[OWNER], &[], "mention");
        let chat = format!("{OWNER}@{PHONE_SERVER}");
        transport.open_approval(&chat, "perm-1", 2);
        transport.close_approval(&chat);
        assert!(transport.choices().get(&chat).is_none());
        transport.open_question(&chat, 2);
        transport.close_approval(&chat);
        assert!(transport.choices().contains_key(&chat));
    }

    #[test]
    fn held_and_queued_texts_name_the_position() {
        assert_eq!(
            held_text(2),
            "⏸️ held #2 · answer the question above first (a number, your own words, or 0 to skip)"
        );
        assert_eq!(queued_text(1), "📥 queued #1 · runs after the current turn");
    }

    #[test]
    fn only_one_to_n_answers_a_list() {
        assert_eq!(parse_choice("0"), None);
        assert_eq!(parse_choice("7"), Some(7));
        assert_eq!(parse_choice("skip"), None);
        assert_eq!(parse_choice("-1"), None);
    }

    #[test]
    fn a_busy_card_says_what_a_midturn_message_does() {
        let _sb = Sandbox::new();
        let config = config(&[OWNER], &[], "mention");
        let agent = ChatAgent::new(config, "wa:test", Arc::new(NoSurface)).unwrap();
        agent.set_busy_mode("followup").unwrap();
        let body = busy_card(&agent);
        assert!(body.contains("*🚦 busy mode* · _followup_"), "{body}");
        assert!(body.contains("runs right after the turn, in the same session"));
    }

    #[test]
    fn money_and_thousands_follow_the_python_format() {
        assert_eq!(money(Some(&json!(0.42))), "$0.42");
        assert_eq!(money(None), "");
        assert_eq!(thousands(1_500), "1,500");
        assert_eq!(thousands(999), "999");
        assert_eq!(number_g(20.0), "20");
        assert_eq!(number_g(2.5), "2.5");
    }

    #[test]
    fn a_gateway_with_no_allowed_numbers_is_refused() {
        let _sb = Sandbox::new();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let code = runtime
            .block_on(serve(config(&[], &[], "mention")))
            .unwrap();
        assert_eq!(code, 2);
    }

    #[test]
    fn a_gateway_that_was_never_linked_names_the_way_to_link_it() {
        let _sb = Sandbox::new();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let code = runtime
            .block_on(serve(config(&[OWNER], &[], "mention")))
            .unwrap();
        assert_eq!(code, 2);
    }

    #[test]
    fn a_python_session_without_the_rust_store_is_refused_with_the_relink_command() {
        let _sb = Sandbox::new();
        let transport = transport(&[OWNER], &[], "mention");
        std::fs::create_dir_all(transport.session.parent().unwrap()).unwrap();
        std::fs::write(wa_client::legacy_session_path("wa"), b"whatsmeow").unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let error = runtime.block_on(transport.run()).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("ompwire gateway start wa --relink"),
            "{message}"
        );
        assert!(message.contains("whatsapp.db"), "{message}");
    }

    #[test]
    fn an_unlinked_gateway_refuses_to_serve_with_its_own_error() {
        let _sb = Sandbox::new();
        let transport = transport(&[OWNER], &[], "mention");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let error = runtime.block_on(transport.run()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "gateway 'wa' is not linked to a WhatsApp number"
        );
    }

    /// A surface that says nothing: the agent is only used for its policy here.
    struct NoSurface;

    #[async_trait::async_trait]
    impl engine::Surface for NoSurface {
        fn label(&self) -> &str {
            "test"
        }
        fn limit(&self) -> usize {
            4000
        }
        async fn post(
            &self,
            _body: &str,
            _kind: engine::PostKind,
        ) -> Result<Option<engine::SentId>, engine::FloodWait> {
            Ok(None)
        }
        fn trace(&self, _trace: &crate::tg_html::ToolTrace) -> String {
            String::new()
        }
        fn reasoning(&self, _text: &str) -> String {
            String::new()
        }
        fn advisor(&self, _notes: &[crate::tg_html::AdvisorNote]) -> String {
            String::new()
        }
        fn plan(&self, _items: &[crate::tg_html::PlanItem]) -> String {
            String::new()
        }
        fn dropped(&self, _count: i64) -> String {
            String::new()
        }
        fn join(&self, blocks: &[String]) -> String {
            blocks.join("\n\n")
        }
        async fn typing(&self) -> engine::TypingGuard {
            engine::TypingGuard::none()
        }
        async fn offer_options(&self, _options: &[String], _question: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn ask_permission(
            &self,
            _token: &str,
            _kind: &str,
            _detail: &str,
            _labels: &[String],
        ) -> anyhow::Result<Option<engine::SentId>> {
            Ok(None)
        }
        async fn settle_permission(
            &self,
            _handle: Option<&engine::SentId>,
            _kind: &str,
            _detail: &str,
            _outcome: &str,
            _expired: bool,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send_file(&self, _path: &std::path::Path, _as_photo: bool) -> anyhow::Result<()> {
            Ok(())
        }
        async fn offer_schedule(
            &self,
            _name: &str,
            _expression: &str,
            _gateway: &str,
            _prompt: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn notice(&self, _text: &str) -> anyhow::Result<Option<engine::SentId>> {
            Ok(None)
        }
        fn job(&self, _card: &crate::tg_html::JobCard) -> String {
            String::new()
        }
        fn jobs(&self, _group: &[crate::tg_html::JobCard], _spawned: i64) -> String {
            String::new()
        }
    }

    // ------------------------------------------------------------ a fake omp

    /// A stand-in for the omp process: records what the transport asked of it and answers the way
    /// omp would, so the transport's own routing is what a test reads.
    #[derive(Default)]
    struct FakeConn {
        alive: AtomicBool,
        prompts: Mutex<Vec<String>>,
        followed: Mutex<Vec<String>>,
        names: Mutex<Vec<String>>,
        handoffs: Mutex<Vec<String>>,
        exports: Mutex<Vec<String>>,
        stats: Mutex<Option<Value>>,
        stats_error: Mutex<Option<String>>,
        follow_outcome: Mutex<String>,
        handoff_result: Mutex<Option<Value>>,
        btw_record: Mutex<Option<Value>>,
        btw_error: Mutex<Option<String>>,
        /// the session the resumed process reports back
        session: Mutex<String>,
    }

    impl FakeConn {
        fn new() -> Arc<FakeConn> {
            let conn = Arc::new(FakeConn::default());
            conn.alive.store(true, Ordering::SeqCst);
            conn
        }
    }

    #[async_trait::async_trait]
    impl engine::AgentConn for FakeConn {
        fn alive(&self) -> bool {
            self.alive.load(Ordering::SeqCst)
        }

        async fn state(&self) -> Result<Value, crate::rpc::AgentError> {
            Ok(json!({"sessionId": self.session.lock().unwrap().clone()}))
        }

        async fn set_model(
            &self,
            _provider: &str,
            _model_id: &str,
        ) -> Result<Value, crate::rpc::AgentError> {
            Ok(json!({}))
        }

        async fn set_thinking(&self, _level: &str) -> Result<(), crate::rpc::AgentError> {
            Ok(())
        }

        async fn fork(&self) -> Result<String, crate::rpc::AgentError> {
            Ok("forked".to_string())
        }

        async fn compact(&self, _instructions: &str) -> Result<Value, crate::rpc::AgentError> {
            Ok(json!({}))
        }

        async fn abort(&self) {}

        async fn steer(
            &self,
            _text: &str,
            _images: Vec<Value>,
            _timeout: Duration,
        ) -> (String, String) {
            ("promptRequired".to_string(), String::new())
        }

        async fn follow_up(
            &self,
            text: &str,
            _images: Vec<Value>,
            _timeout: Duration,
        ) -> (String, String) {
            self.followed.lock().unwrap().push(text.to_string());
            (self.follow_outcome.lock().unwrap().clone(), String::new())
        }

        async fn session_stats(&self) -> Result<Value, crate::rpc::AgentError> {
            if let Some(error) = self.stats_error.lock().unwrap().clone() {
                return Err(crate::rpc::AgentError::Failed(error));
            }
            Ok(self
                .stats
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| json!({})))
        }

        async fn set_session_name(&self, name: &str) -> Result<(), crate::rpc::AgentError> {
            self.names.lock().unwrap().push(name.to_string());
            Ok(())
        }

        async fn export_html(&self, path: &str) -> Result<String, crate::rpc::AgentError> {
            self.exports.lock().unwrap().push(path.to_string());
            Ok(path.to_string())
        }

        async fn btw(&self, _question: &str) -> Result<Value, crate::rpc::AgentError> {
            if let Some(error) = self.btw_error.lock().unwrap().clone() {
                return Err(crate::rpc::AgentError::Failed(error));
            }
            Ok(self.btw_record.lock().unwrap().clone().unwrap_or_else(
                || json!({"record": {"id": "r1", "status": "running", "answer": ""}}),
            ))
        }

        async fn handoff(&self, instructions: &str) -> Result<Value, crate::rpc::AgentError> {
            self.handoffs.lock().unwrap().push(instructions.to_string());
            Ok(self
                .handoff_result
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| json!({})))
        }

        async fn prompt(
            &self,
            text: &str,
            _images: Vec<Value>,
            _timeout: Duration,
        ) -> Result<crate::rpc::PromptResult, crate::rpc::AgentError> {
            self.prompts.lock().unwrap().push(text.to_string());
            Ok(crate::rpc::PromptResult {
                stop_reason: "end_turn".to_string(),
                usage: json!({}),
                text: String::new(),
                updates: Vec::new(),
            })
        }

        async fn close(&self) {}
    }

    /// One transport with a chat, a recorder on the wire and a fake omp behind the agent.
    struct Wired {
        transport: Arc<Transport>,
        client: Arc<RecorderClient>,
        omp: Arc<FakeConn>,
        agent: Arc<ChatAgent>,
        chat: String,
    }

    async fn wired() -> Wired {
        let chat = format!("{OWNER}@{PHONE_SERVER}");
        let transport = transport(&[OWNER], &[], "mention");
        let client = Arc::new(RecorderClient::default());
        transport.set_client(Some(client.clone())).await;
        let agent = transport.agent_for(&chat).expect("agent");
        let omp = FakeConn::new();
        agent.set_client(Some(omp.clone() as Arc<dyn engine::AgentConn>));
        agent.set_session_id("s");
        Wired {
            transport,
            client,
            omp,
            agent,
            chat,
        }
    }

    fn sent_texts(client: &RecorderClient) -> Vec<String> {
        client
            .sent
            .lock()
            .unwrap()
            .iter()
            .map(|(_, text, _)| text.clone())
            .collect()
    }

    fn last_text(client: &RecorderClient) -> String {
        sent_texts(client).last().cloned().unwrap_or_default()
    }

    /// Let the tasks the transport started (its worker, an ask) catch up with the test.
    async fn until(what: &str, mut ready: impl FnMut() -> bool) {
        for _ in 0..600 {
            if ready() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for {what}");
    }

    /// Put omp's ask to the chat and wait until its question card is on screen.
    async fn asking(
        w: &Wired,
        question: &str,
        labels: &[&str],
    ) -> tokio::task::JoinHandle<Option<Value>> {
        let options: Vec<Value> = labels.iter().map(|label| json!({"label": label})).collect();
        let frame = json!({
            "method": "ask",
            "questions": [{"id": "q1", "question": question, "options": options}],
        });
        let agent = w.agent.clone();
        let handle = tokio::spawn(async move { agent.on_dialog(frame).await });
        let size = labels.len();
        until("the ask card", || w.agent.pending_options().len() == size).await;
        handle
    }

    /// The transcripts `list_sessions` reads, written oldest first.
    fn transcripts(ids: &[&str]) {
        let cwd = crate::paths::home();
        std::fs::create_dir_all(&cwd).unwrap();
        let folder = crate::paths::omp_sessions_dir().join("-");
        std::fs::create_dir_all(&folder).unwrap();
        for (index, id) in ids.iter().enumerate() {
            let path = folder.join(format!("2026-10-24T15-09-{index:02}-000Z_{id}.jsonl"));
            let header = json!({"type": "session", "id": id, "cwd": cwd});
            std::fs::write(&path, format!("{}\n{}\n", json!({"type": "meta"}), header)).unwrap();
            // the picker shows the newest first, so the mtime is what orders them
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[tokio::test]
    async fn a_number_answers_the_open_question_and_routes_the_choice() {
        let _sb = Sandbox::new();
        let w = wired().await;
        w.agent
            .surface()
            .offer_options(&["staging".to_string(), "production".to_string()], "")
            .await
            .expect("the question card");
        w.agent
            .set_pending_options(vec!["staging".to_string(), "production".to_string()]);

        w.transport
            .handle(Incoming::plain(&w.chat, OWNER, "2", false))
            .await;

        until("the choice reaches omp", || {
            !w.omp.prompts.lock().unwrap().is_empty()
        })
        .await;
        assert_eq!(
            w.omp.prompts.lock().unwrap().clone(),
            vec!["production".to_string()]
        );
        assert!(w.agent.pending_options().is_empty());
        assert!(w.transport.choices().get(&w.chat).is_none());
        let edits = w.client.edits.lock().unwrap().clone();
        let retired = edits.last().expect("the card was rewritten").2.clone();
        assert!(retired.contains("answered: production"), "{retired}");
    }

    #[tokio::test]
    async fn a_number_out_of_range_is_not_an_approval() {
        // only 1..n answers an approval; anything else is an ordinary message
        let _sb = Sandbox::new();
        let w = wired().await;
        let frame = json!({
            "method": "select",
            "title": "Allow tool: bash\nCommand: rm -rf /tmp/x",
            "options": [crate::rpc::APPROVE, crate::rpc::DENY],
        });
        let agent = w.agent.clone();
        let dialog = tokio::spawn(async move { agent.on_dialog(frame).await });
        until("the approval card", || {
            w.transport
                .choices()
                .get(&w.chat)
                .map(|choice| choice.kind == ChoiceKind::Approval)
                .unwrap_or(false)
        })
        .await;
        let choice = w.transport.choices().get(&w.chat).cloned().expect("a slot");

        let out_of_range = Incoming::plain(&w.chat, OWNER, "7", false);
        assert!(!w.transport.answer(&out_of_range, &choice, "7").await);
        let second = Incoming::plain(&w.chat, OWNER, "2", false);
        assert!(w.transport.answer(&second, &choice, "2").await);

        let answered = dialog.await.unwrap().expect("the approval was answered");
        assert_eq!(answered, json!({"value": crate::rpc::DENY}));
    }

    #[tokio::test]
    async fn a_native_ask_shows_its_question_above_the_options() {
        let _sb = Sandbox::new();
        let w = wired().await;
        let surface = w.agent.surface().clone();
        surface
            .offer_options(&["teh".to_string(), "kopi".to_string()], "Minum apa?")
            .await
            .expect("the question card");
        let asked = last_text(&w.client);
        // a marker question has no heading
        surface
            .offer_options(&["satu".to_string(), "dua".to_string()], "")
            .await
            .expect("the marker card");
        let marker = last_text(&w.client);
        let choice = w.transport.choices().get(&w.chat).cloned().expect("a list");

        assert!(asked.contains("Minum apa?"), "{asked}");
        assert!(asked.contains("teh") && asked.contains("kopi"), "{asked}");
        assert!(marker.contains("pick an answer"), "{marker}");
        assert_eq!((choice.kind, choice.size), (ChoiceKind::Question, 2));
    }

    #[tokio::test]
    async fn an_ask_question_takes_the_number_the_skip_word_or_the_text() {
        let cases: [(&str, Value); 4] = [
            (
                "2",
                json!({"answers": [{"id": "q1", "selectedOptions": ["production"]}]}),
            ),
            ("skip", json!({"cancelled": true, "timedOut": true})),
            ("0", json!({"cancelled": true, "timedOut": true})),
            (
                "pakai postgres",
                json!({"answers": [{"id": "q1", "selectedOptions": [],
                                    "customInput": "pakai postgres"}]}),
            ),
        ];
        for (reply, expected) in cases {
            let _sb = Sandbox::new();
            let w = wired().await;
            let ask = asking(&w, "Minum apa?", &["staging", "production"]).await;
            w.transport.open_question(&w.chat, 2);

            w.transport
                .handle(Incoming::plain(&w.chat, OWNER, reply, false))
                .await;

            let answered = ask.await.unwrap().expect("the ask was answered");
            assert_eq!(answered, expected, "reply {reply:?}");
            assert!(
                w.omp.prompts.lock().unwrap().is_empty(),
                "reply {reply:?} became a prompt instead of an answer"
            );
        }
    }

    #[tokio::test]
    async fn a_held_prompt_goes_out_when_the_ask_is_answered() {
        let _sb = Sandbox::new();
        let w = wired().await;
        let ask = asking(&w, "Minum apa?", &["staging", "production"]).await;
        let mut photo = Incoming::plain(&w.chat, OWNER, "Describe this image.", false);
        photo.images = vec![json!({"type": "image", "mimeType": "image/jpeg", "data": "aGk="})];
        w.transport.submit(photo).await;
        assert_eq!(
            w.transport.held.lock().unwrap().get(&w.chat).map(Vec::len),
            Some(1)
        );

        w.transport
            .handle(Incoming::plain(&w.chat, OWNER, "1", false))
            .await;

        let answered = ask.await.unwrap().expect("the ask was answered");
        assert_eq!(
            answered["answers"][0]["selectedOptions"],
            json!(["staging"])
        );
        assert!(w.transport.held.lock().unwrap().get(&w.chat).is_none());
        until("the held prompt reaches omp", || {
            w.omp.prompts.lock().unwrap().len() == 1
        })
        .await;
        assert_eq!(
            w.omp.prompts.lock().unwrap().clone(),
            vec!["Describe this image.".to_string()]
        );
    }

    #[tokio::test]
    async fn held_messages_go_out_once_the_question_is_gone() {
        // a question that times out never answers itself, so what waited behind it must go out
        let _sb = Sandbox::new();
        let w = wired().await;
        w.agent
            .set_pending_options(vec!["teh".to_string(), "kopi".to_string()]);
        w.transport
            .submit(Incoming::plain(
                &w.chat,
                OWNER,
                "pesan yang menunggu",
                false,
            ))
            .await;
        assert_eq!(w.transport.queue_depth(&w.chat), 0);
        assert_eq!(
            w.transport.held.lock().unwrap().get(&w.chat).map(Vec::len),
            Some(1)
        );

        // the ask timed out: the core cleared its own state
        w.agent.set_pending_options(Vec::new());
        w.transport
            .submit(Incoming::plain(&w.chat, OWNER, "pesan baru", false))
            .await;

        assert!(w.transport.held.lock().unwrap().get(&w.chat).is_none());
        until("both messages reach omp", || {
            w.omp.prompts.lock().unwrap().len() == 2
        })
        .await;
        assert_eq!(
            w.omp.prompts.lock().unwrap().clone(),
            vec!["pesan yang menunggu".to_string(), "pesan baru".to_string()]
        );
    }

    #[tokio::test]
    async fn an_ask_answer_before_its_card_is_shown_still_reaches_the_core() {
        // the card is posted from a task; a fast reply must not become a prompt instead
        let _sb = Sandbox::new();
        let w = wired().await;
        let ask = asking(&w, "Minum apa?", &["staging", "production"]).await;
        // the numbered slot is what the card opens; the ask itself is what takes the answer
        w.transport.choices().remove(&w.chat);

        w.transport
            .handle(Incoming::plain(&w.chat, OWNER, "1", false))
            .await;

        let answered = ask.await.unwrap().expect("the ask was answered");
        assert_eq!(
            answered["answers"][0]["selectedOptions"],
            json!(["staging"])
        );
        assert!(w.omp.prompts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_number_the_core_refuses_still_reaches_it_as_text() {
        // the card can be a question behind: a number that no longer fits is still an answer
        let _sb = Sandbox::new();
        let w = wired().await;
        let ask = asking(&w, "Minum apa?", &["staging"]).await;
        w.transport.open_question(&w.chat, 2);

        w.transport
            .handle(Incoming::plain(&w.chat, OWNER, "2", false))
            .await;

        let answered = ask.await.unwrap().expect("the ask was answered");
        assert_eq!(answered["answers"][0]["customInput"], json!("2"));
        assert_eq!(answered["answers"][0]["selectedOptions"], json!([]));
        assert!(w.omp.prompts.lock().unwrap().is_empty());
        assert!(w.transport.choices().get(&w.chat).is_none());
    }

    #[tokio::test]
    async fn a_photo_while_an_ask_waits_is_held_not_taken_as_the_answer() {
        // an ask answers with text; a picture is the next prompt and waits its turn
        let _sb = Sandbox::new();
        let w = wired().await;
        let ask = asking(&w, "Minum apa?", &["staging", "production"]).await;
        let mut photo = Incoming::plain(&w.chat, OWNER, "Describe this image.", false);
        photo.images = vec![json!({"type": "image", "mimeType": "image/jpeg", "data": "aGk="})];

        w.transport.submit(photo).await;

        assert_eq!(
            w.transport.held.lock().unwrap().get(&w.chat).map(Vec::len),
            Some(1)
        );
        assert!(w.agent.pending_ask().is_some());
        assert!(w.omp.prompts.lock().unwrap().is_empty());
        ask.abort();
    }

    #[tokio::test]
    async fn a_retired_command_is_sent_to_the_agent_as_a_prompt() {
        let _sb = Sandbox::new();
        let w = wired().await;
        let replies = [
            "/steer lanjut",
            "/queue nanti",
            "/resume aaaa1111",
            "/continue",
        ];
        for reply in replies {
            w.transport
                .handle(Incoming::plain(&w.chat, OWNER, reply, false))
                .await;
        }
        until("every retired command became a prompt", || {
            w.omp.prompts.lock().unwrap().len() == replies.len()
        })
        .await;
        assert_eq!(
            w.omp.prompts.lock().unwrap().clone(),
            replies.map(str::to_string).to_vec()
        );
    }

    #[tokio::test]
    async fn btw_is_answered_while_a_turn_runs() {
        let _sb = Sandbox::new();
        let w = wired().await;
        w.agent.set_busy(true);
        // omp announces the record as `running` and then answers it
        w.agent
            .on_update(crate::rpc::Update {
                kind: "btw".into(),
                session_id: "s".into(),
                raw: json!({"type": "btw_record", "record": {"id": "r1", "status": "complete",
                                                             "answer": "pakai python 3.13"}}),
            })
            .await;

        w.transport
            .handle(Incoming::plain(
                &w.chat,
                OWNER,
                "/btw pakai python apa",
                false,
            ))
            .await;

        let body = last_text(&w.client);
        assert!(body.contains("pakai python apa"), "{body}");
        assert!(body.contains("pakai python 3.13"), "{body}");
    }

    #[tokio::test]
    async fn btw_reports_a_broken_side_channel_in_one_line() {
        let _sb = Sandbox::new();
        let w = wired().await;
        *w.omp.btw_error.lock().unwrap() = Some("the session is closed".to_string());

        w.transport
            .handle(Incoming::plain(&w.chat, OWNER, "/btw halo", false))
            .await;

        assert_eq!(last_text(&w.client), "btw failed: the session is closed");
    }

    #[tokio::test]
    async fn busy_with_a_value_sets_the_mode_directly() {
        let _sb = Sandbox::new();
        let w = wired().await;
        w.transport
            .handle(Incoming::plain(&w.chat, OWNER, "/busy queue", false))
            .await;
        assert_eq!(w.agent.busy_mode(), "queue");
    }

    #[tokio::test]
    async fn the_busy_picker_sets_the_mode_by_number() {
        let _sb = Sandbox::new();
        let w = wired().await;
        w.transport
            .handle(Incoming::plain(&w.chat, OWNER, "/busy", false))
            .await;
        let picker = last_text(&w.client);
        w.transport
            .handle(Incoming::plain(&w.chat, OWNER, "2", false))
            .await;

        assert_eq!(w.agent.busy_mode(), "followup");
        assert_eq!(picker.matches("← current").count(), 1, "{picker}");
        assert!(
            picker.contains("steer") && picker.contains("queue"),
            "{picker}"
        );
    }

    #[tokio::test]
    async fn a_followup_chat_gives_the_midturn_message_to_omp() {
        let _sb = Sandbox::new();
        let w = wired().await;
        w.agent.set_busy(true);
        w.agent.set_busy_mode("followup").unwrap();
        w.agent.set_display(engine::Display::Verbose, true);
        *w.omp.follow_outcome.lock().unwrap() = "injected".to_string();

        let incoming = Incoming::plain(&w.chat, OWNER, "cek juga disk", false);
        w.transport.route(&w.chat, &w.agent, incoming).await;

        assert_eq!(
            w.omp.followed.lock().unwrap().clone(),
            vec!["cek juga disk".to_string()]
        );
        assert_eq!(w.transport.queue_depth(&w.chat), 0);
        let body = last_text(&w.client);
        assert!(body.contains(FOLLOWED_UP), "{body}");
    }

    #[tokio::test]
    async fn a_followup_omp_refuses_falls_back_to_the_queue() {
        let _sb = Sandbox::new();
        let w = wired().await;
        w.agent.set_busy(true);
        w.agent.set_busy_mode("followup").unwrap();
        w.agent.set_display(engine::Display::Verbose, true);
        *w.omp.follow_outcome.lock().unwrap() = "failed".to_string();

        let incoming = Incoming::plain(&w.chat, OWNER, "cek juga disk", false);
        w.transport.route(&w.chat, &w.agent, incoming).await;

        let texts = sent_texts(&w.client);
        assert!(
            texts.iter().any(|text| text.contains("queued #1")),
            "{texts:?}"
        );
        until("the queued prompt runs", || {
            w.omp.prompts.lock().unwrap().len() == 1
        })
        .await;
        assert_eq!(
            w.omp.prompts.lock().unwrap().clone(),
            vec!["cek juga disk".to_string()]
        );
    }

    #[tokio::test]
    async fn stats_reports_what_omp_counts() {
        let _sb = Sandbox::new();
        let w = wired().await;
        *w.omp.stats.lock().unwrap() = Some(json!({
            "userMessages": 7, "assistantMessages": 5, "toolCalls": 11,
            "tokens": {"input": 1500, "output": 900, "cacheRead": 80000, "cacheWrite": 200},
            "cost": 0.42, "premiumRequests": 3,
            "contextUsage": {"tokens": 42000, "contextWindow": 200000},
        }));

        w.transport
            .handle(Incoming::plain(&w.chat, OWNER, "/stats", false))
            .await;

        let body = last_text(&w.client);
        assert!(
            body.contains("7 you") && body.contains("5 agent") && body.contains("11 tools"),
            "{body}"
        );
        assert!(
            body.contains("1.5k in") && body.contains("900 out"),
            "{body}"
        );
        assert!(body.contains("$0.42"), "{body}");
        assert!(body.contains("42k / 200k"), "{body}");
    }

    #[tokio::test]
    async fn a_failed_read_reports_in_one_line() {
        let _sb = Sandbox::new();
        let w = wired().await;
        *w.omp.stats_error.lock().unwrap() = Some("the agent process is gone".to_string());

        w.transport
            .handle(Incoming::plain(&w.chat, OWNER, "/stats", false))
            .await;

        assert_eq!(
            last_text(&w.client),
            "stats failed: the agent process is gone"
        );
    }

    #[tokio::test]
    async fn name_renames_the_session_and_says_how_without_a_name() {
        let _sb = Sandbox::new();
        let w = wired().await;
        w.transport
            .handle(Incoming::plain(&w.chat, OWNER, "/name", false))
            .await;
        w.transport
            .handle(Incoming::plain(&w.chat, OWNER, "/name deploy rabu", false))
            .await;

        assert_eq!(
            w.omp.names.lock().unwrap().clone(),
            vec!["deploy rabu".to_string()]
        );
        let first = sent_texts(&w.client).first().cloned().unwrap_or_default();
        assert!(first.contains("usage"), "{first}");
    }

    #[tokio::test]
    async fn export_sends_the_html_as_a_document() {
        let _sb = Sandbox::new();
        let w = wired().await;
        w.agent.set_session_id("aaaa1111");

        w.transport
            .handle(Incoming::plain(&w.chat, OWNER, "/export", false))
            .await;

        let files = w.client.files.lock().unwrap().clone();
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(files[0].0, w.chat);
        assert!(files[0].1.ends_with("aaaa1111.html"), "{}", files[0].1);
        assert!(!files[0].2, "the html goes as a document, not a photo");
        assert_eq!(last_text(&w.client), "📄 exported · aaaa1111.html");
    }

    #[tokio::test]
    async fn handoff_waits_for_the_running_turn() {
        let _sb = Sandbox::new();
        let w = wired().await;
        w.agent.set_busy(true);

        w.transport
            .handle(Incoming::plain(&w.chat, OWNER, "/handoff ringkas", false))
            .await;

        assert!(w.omp.handoffs.lock().unwrap().is_empty());
        let body = last_text(&w.client);
        assert!(body.contains("still running"), "{body}");
    }

    #[tokio::test]
    async fn handoff_reports_where_the_summary_was_saved() {
        let _sb = Sandbox::new();
        let w = wired().await;
        *w.omp.handoff_result.lock().unwrap() = Some(json!({"savedPath": "/tmp/handoff-notes.md"}));

        w.transport
            .handle(Incoming::plain(&w.chat, OWNER, "/handoff ringkas", false))
            .await;

        assert_eq!(
            w.omp.handoffs.lock().unwrap().clone(),
            vec!["ringkas".to_string()]
        );
        let body = last_text(&w.client);
        assert!(body.contains("/tmp/handoff-notes.md"), "{body}");
    }

    #[tokio::test]
    async fn the_sessions_picker_resumes_the_numbered_session() {
        let _sb = Sandbox::new();
        let w = wired().await;
        transcripts(&["bbbb2222", "aaaa1111"]);
        w.agent.set_session_id("bbbb2222");
        w.agent.set_connector(Arc::new(|request| {
            Box::pin(async move {
                let conn = FakeConn::new();
                *conn.session.lock().unwrap() = request.resume.clone();
                Ok(conn as Arc<dyn engine::AgentConn>)
            })
        }));

        w.transport
            .handle(Incoming::plain(&w.chat, OWNER, "/sessions", false))
            .await;
        let listed = last_text(&w.client);
        w.transport
            .handle(Incoming::plain(&w.chat, OWNER, "1", false))
            .await;

        assert!(listed.contains("bbbb2222 · "), "{listed}");
        assert!(listed.contains("← current"), "{listed}");
        assert_eq!(last_text(&w.client), "⏪ resuming session aaaa1111");
        until("the session is resumed", || {
            w.agent
                .store()
                .get(w.agent.key())
                .ok()
                .flatten()
                .map(|row| row.session_id)
                .as_deref()
                == Some("aaaa1111")
        })
        .await;
    }

    #[tokio::test]
    async fn resuming_a_session_waits_for_the_running_turn() {
        let _sb = Sandbox::new();
        let w = wired().await;
        transcripts(&["aaaa1111"]);

        w.transport
            .handle(Incoming::plain(&w.chat, OWNER, "/sessions", false))
            .await;
        w.agent.set_busy(true);
        w.transport
            .handle(Incoming::plain(&w.chat, OWNER, "1", false))
            .await;

        // the same number works once the turn ends
        assert!(w.transport.choices().contains_key(&w.chat));
        let body = last_text(&w.client);
        assert!(body.contains("still running"), "{body}");
    }

    #[tokio::test]
    async fn sessions_lists_no_more_than_ten() {
        let _sb = Sandbox::new();
        let w = wired().await;
        let ids: Vec<String> = (0..14).map(|index| format!("id{index:04}")).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        transcripts(&ids);

        w.transport
            .handle(Incoming::plain(&w.chat, OWNER, "/sessions", false))
            .await;

        let choice = w.transport.choices().get(&w.chat).cloned().expect("a list");
        let shown = match &choice.data {
            ChoiceData::Sessions(ids) => ids.len(),
            other => panic!("not a session list: {other:?}"),
        };
        assert_eq!(
            (choice.kind, choice.size, shown),
            (ChoiceKind::Session, 10, 10)
        );
    }

    #[tokio::test]
    async fn each_client_delivers_its_events_to_its_own_loop() {
        // neonize kept one module-global loop and set it once, so a second client in the same
        // process got "Event loop is closed". Each transport owns its own sink and its own client.
        let _sb = Sandbox::new();
        let other = "6281111111";
        let first = transport(&[OWNER, other], &[], "mention");
        let second = transport(&[OWNER, other], &[], "mention");
        let mut conns = Vec::new();
        for (transport, chat) in [
            (&first, format!("{OWNER}@{PHONE_SERVER}")),
            (&second, format!("{other}@{PHONE_SERVER}")),
        ] {
            transport
                .set_client(Some(Arc::new(RecorderClient::default())))
                .await;
            let agent = transport.agent_for(&chat).expect("agent");
            let conn = FakeConn::new();
            agent.set_client(Some(conn.clone() as Arc<dyn engine::AgentConn>));
            conns.push(conn);
        }

        (first.sink().message)(direct_event("halo a", OWNER)).await;
        (second.sink().message)(direct_event("halo b", other)).await;
        until("each prompt lands on its own agent", || {
            !conns[0].prompts.lock().unwrap().is_empty()
                && !conns[1].prompts.lock().unwrap().is_empty()
        })
        .await;
        assert_eq!(
            conns[0].prompts.lock().unwrap().clone(),
            vec!["halo a".to_string()]
        );
        assert_eq!(
            conns[1].prompts.lock().unwrap().clone(),
            vec!["halo b".to_string()]
        );
    }
}
