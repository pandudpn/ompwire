//! The WhatsApp link: one linked device per gateway, through `whatsapp-rust`.
//!
//! There is no token. Linking scans a QR (or types a pairing code) on the phone that owns the
//! number, and the library keeps the device keys in a SQLite file. That file is the credential:
//! whoever holds it acts as this linked device, so it lives in the gateway's own state directory,
//! mode 0600, and nothing logs its contents.
//!
//! Everything platform-shaped about WhatsApp that is not a chat lives here: where the session is,
//! linking it, the client the transport drives, recognising who sent a message, and turning agent
//! markdown into WhatsApp markup.
//!
//! Port note: neonize/whatsmeow kept one module-global event loop that was set once, so a second
//! connection in the same process (link, then list groups) delivered its events to the first,
//! closed loop. `whatsapp-rust` hands each bot its own task, so that whole class of bug is gone.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use async_trait::async_trait;
use fancy_regex::{Captures, Regex};
use futures::future::BoxFuture;
use serde_json::Value;

use crate::mdrender::{self, SegmentKind};
use crate::paths;

/// whatsapp-rust keeps its own sqlite store; the name says which one so nobody mistakes the old
/// whatsmeow file for a link that still works.
pub const SESSION_FILE: &str = "whatsapp-rs.db";
/// whatsmeow's store, from a Python install. A different schema: `gateway list`/`doctor` report
/// such a gateway as "needs relink" instead of pretending it is linked.
pub const LEGACY_SESSION_FILE: &str = "whatsapp.db";
pub const PHONE_SERVER: &str = "s.whatsapp.net";
pub const GROUP_SERVER: &str = "g.us";
pub const LID_SERVER: &str = "lid";
/// How long a new link may take before `gateway start` gives up (a QR rotates every ~20s).
pub const LINK_TIMEOUT: Duration = Duration::from_secs(180);
/// One WhatsApp answer, as `gateway start` waited for it.
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
/// One short connection to read the group list.
pub const GROUPS_TIMEOUT: Duration = Duration::from_secs(30);

/// The Rust store for one gateway.
pub fn session_path(gateway: &str) -> PathBuf {
    paths::gateway_dir(gateway).join(SESSION_FILE)
}

/// The old whatsmeow store for one gateway, when an install was migrated from Python.
pub fn legacy_session_path(gateway: &str) -> PathBuf {
    paths::gateway_dir(gateway).join(LEGACY_SESSION_FILE)
}

/// The person inside a JID string: "62812:39@s.whatsapp.net" -> "62812".
pub fn user_part(jid: &str) -> String {
    jid.split('@')
        .next()
        .unwrap_or_default()
        .split(':')
        .next()
        .unwrap_or_default()
        .to_string()
}

/// The phone number this session is linked as, `None` when it holds no device.
///
/// Read straight from the store so `gateway list` and `doctor` need no connection. The store is
/// `whatsapp-rust`'s own sqlite schema: one `device` row per account, `pn` the phone-number JID the
/// device logged in with (empty until pairing finishes).
pub fn linked_number(path: &Path) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
    let connection = rusqlite::Connection::open_with_flags(path, flags).ok()?;
    let pn: String = connection
        .query_row("SELECT pn FROM device LIMIT 1", [], |row| row.get(0))
        .ok()?;
    let user = user_part(&pn);
    if user.is_empty() { None } else { Some(user) }
}

/// Create the session file 0600 before the store opens it, so the credential is never readable by
/// anyone else, not even for the moment between creation and the first write.
pub fn prepare_session(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if !path.exists() {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
        drop(file);
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

/// Forget the linked device on this machine. The phone still lists it until removed there.
pub fn unlink(path: &Path) -> bool {
    let mut removed = false;
    let wal = path.with_file_name(format!(
        "{}-wal",
        path.file_name().unwrap_or_default().to_string_lossy()
    ));
    let shm = path.with_file_name(format!(
        "{}-shm",
        path.file_name().unwrap_or_default().to_string_lossy()
    ));
    for candidate in [path.to_path_buf(), wal, shm] {
        if candidate.is_file() {
            removed |= std::fs::remove_file(&candidate).is_ok();
        }
    }
    removed
}

// ------------------------------------------------------------------------------- messages

/// A photo or a file on its way in: what the agent is told, before the bytes are fetched.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Media {
    pub mimetype: String,
    pub caption: String,
    /// the document's own name; empty for a photo
    pub name: String,
    /// the sender's declared size in bytes, 0 when it did not declare one
    pub size: i64,
}

/// One inbound message, decoded from the wire and kept whole so a reply can quote it and media can
/// still be downloaded.
#[derive(Clone, Default)]
pub struct Event {
    /// JID string of the chat: "<phone>@s.whatsapp.net" or "<id>@g.us"
    pub chat: String,
    /// phone number of the person, digits only ("" when unknown)
    pub sender: String,
    pub from_me: bool,
    pub group: bool,
    pub id: String,
    /// the sender's display name, for a group
    pub push_name: String,
    pub text: String,
    /// user parts of everyone the message @mentions, the bot included
    pub mentions: Vec<String>,
    /// the id of the message this one replies to, when it quotes one
    pub quoted_id: String,
    /// the author of that quoted message
    pub quoted_participant: String,
    pub image: Option<Media>,
    pub document: Option<Media>,
    /// the wire field name of a kind no handler takes ("audioMessage"), "message" when unknown
    pub unsupported: String,
    /// the client's own context: quoting and downloading need it, a test does not
    pub(crate) context: Option<whatsapp_rust::bot::MessageContext>,
}

impl std::fmt::Debug for Event {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Event")
            .field("chat", &self.chat)
            .field("sender", &self.sender)
            .field("group", &self.group)
            .field("id", &self.id)
            .field("text", &self.text)
            .finish_non_exhaustive()
    }
}

impl Event {
    /// Decode one wire message. `context` is the client's own handle, absent in tests.
    pub fn decode(
        message: &whatsapp_rust::waproto::whatsapp::Message,
        info: &whatsapp_rust::types::message::MessageInfo,
        context: Option<whatsapp_rust::bot::MessageContext>,
    ) -> Event {
        use whatsapp_rust::proto_helpers::MessageExt;

        let source = &info.source;
        let mut event = Event {
            chat: chat_of(source),
            sender: sender_of(source),
            from_me: source.is_from_me,
            group: source.is_group,
            id: info.id.as_str().to_string(),
            push_name: info.push_name.to_string(),
            text: message.text_content().unwrap_or_default().to_string(),
            ..Event::default()
        };
        if let Some(context_info) = context_info(message) {
            event.mentions = context_info.mentioned_jid.clone();
            event.quoted_id = context_info.stanza_id.clone().unwrap_or_default();
            event.quoted_participant = context_info.participant.clone().unwrap_or_default();
        }
        if let Some(image) = message.image_message.as_option() {
            event.text = image.caption.clone().unwrap_or_default();
            event.image = Some(Media {
                mimetype: image
                    .mimetype
                    .clone()
                    .unwrap_or_else(|| "image/jpeg".into()),
                caption: event.text.clone(),
                name: String::new(),
                size: image.file_length.unwrap_or(0) as i64,
            });
        } else if let Some(document) = message.document_message.as_option() {
            event.document = Some(Media {
                mimetype: document.mimetype.clone().unwrap_or_default(),
                caption: document.caption.clone().unwrap_or_default(),
                name: document.file_name.clone().unwrap_or_default(),
                size: document.file_length.unwrap_or(0) as i64,
            });
        } else if event.text.is_empty() {
            event.unsupported = unsupported_kind(message).to_string();
        }
        event.context = context;
        event
    }

    /// Decode a delivered message and keep the handle quoting needs.
    pub fn from_context(context: &whatsapp_rust::bot::MessageContext) -> Event {
        Event::decode(&context.message, &context.info, Some(context.clone()))
    }
}

/// The `ContextInfo` of the first message variant that carries one.
fn context_info(
    message: &whatsapp_rust::waproto::whatsapp::Message,
) -> Option<&whatsapp_rust::waproto::whatsapp::ContextInfo> {
    let variants = [
        message
            .extended_text_message
            .as_option()
            .map(|part| &part.context_info),
        message
            .image_message
            .as_option()
            .map(|part| &part.context_info),
        message
            .document_message
            .as_option()
            .map(|part| &part.context_info),
        message
            .video_message
            .as_option()
            .map(|part| &part.context_info),
    ];
    variants
        .into_iter()
        .flatten()
        .find_map(|field| field.as_option())
}

/// The protobuf field name of a message kind no handler reads, as neonize's `ListFields` named it.
fn unsupported_kind(message: &whatsapp_rust::waproto::whatsapp::Message) -> &'static str {
    let known: [(&str, bool); 10] = [
        ("audioMessage", message.audio_message.is_set()),
        ("videoMessage", message.video_message.is_set()),
        ("stickerMessage", message.sticker_message.is_set()),
        ("locationMessage", message.location_message.is_set()),
        ("contactMessage", message.contact_message.is_set()),
        ("reactionMessage", message.reaction_message.is_set()),
        (
            "pollCreationMessage",
            message.poll_creation_message.is_set(),
        ),
        ("protocolMessage", message.protocol_message.is_set()),
        ("buttonsMessage", message.buttons_message.is_set()),
        ("templateMessage", message.template_message.is_set()),
    ];
    known
        .into_iter()
        .find_map(|(name, present)| present.then_some(name))
        .unwrap_or("message")
}

/// The person's phone number. A LID sender carries the number in `sender_alt`.
fn sender_of(source: &whatsapp_rust::types::message::MessageSource) -> String {
    use whatsapp_rust::wacore_binary::Server;

    for jid in [Some(&source.sender), source.sender_alt.as_ref()]
        .into_iter()
        .flatten()
    {
        if jid.server == Server::Pn && !jid.user.is_empty() {
            return digits(&jid.user);
        }
    }
    String::new()
}

/// Where to answer. A direct chat answers the person's phone JID, not their LID: the session key
/// has to be the same whichever form WhatsApp used for this message.
fn chat_of(source: &whatsapp_rust::types::message::MessageSource) -> String {
    use whatsapp_rust::wacore_binary::Server;

    if source.is_group {
        return format!("{}@{GROUP_SERVER}", source.chat.user);
    }
    let phone = sender_of(source);
    if !phone.is_empty() {
        return format!("{phone}@{PHONE_SERVER}");
    }
    let server = match source.chat.server {
        Server::Pn => PHONE_SERVER,
        Server::Group => GROUP_SERVER,
        Server::Lid | Server::HostedLid => LID_SERVER,
        _ => LID_SERVER,
    };
    format!("{}@{server}", source.chat.user)
}

fn digits(text: &str) -> String {
    text.chars().filter(char::is_ascii_digit).collect()
}

// --------------------------------------------------------------------------------- client

/// The bot's own identity: the phone number and LID it is linked as, user parts only.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Identity {
    pub phone: String,
    pub lid: String,
}

/// What the transport drives. One implementation talks to WhatsApp, a test's own records instead.
#[async_trait]
pub trait Client: Send + Sync {
    /// Whether the connection is up right now.
    fn alive(&self) -> bool;

    /// Send one message; returns its id, or None when WhatsApp refused it.
    async fn send_text(&self, chat: &str, text: &str, quote: Option<&Event>) -> Option<String>;

    /// Rewrite an already sent message in place.
    async fn edit_message(&self, chat: &str, message_id: &str, text: &str);

    async fn send_image(&self, chat: &str, path: &Path);

    async fn send_document(&self, chat: &str, path: &Path);

    /// The "typing…" state, which WhatsApp drops after ~25s.
    async fn presence(&self, chat: &str, typing: bool);

    /// Blue ticks: the person can see the bot has the message while the turn runs.
    async fn mark_read(&self, event: &Event);

    /// The bytes of the photo or document this message carries.
    async fn download(&self, event: &Event) -> anyhow::Result<Vec<u8>>;

    /// The groups this linked number is in, as (jid, name).
    async fn joined_groups(&self) -> anyhow::Result<Vec<(String, String)>>;

    async fn me(&self) -> Identity;

    async fn shutdown(&self);
}

/// What the gateway hands the client to notify it: a message arrived, the link is up, or the phone
/// unlinked this device.
pub type EventFn = Arc<dyn Fn(Event) -> BoxFuture<'static, ()> + Send + Sync>;
pub type UnitFn = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

#[derive(Clone)]
pub struct Sink {
    pub message: EventFn,
    pub connected: UnitFn,
    pub logged_out: UnitFn,
    /// WhatsApp asked for a new QR: the stored link is gone.
    pub qr: UnitFn,
}

impl Sink {
    /// A sink whose link-up, unlink and QR hooks do nothing.
    pub fn new(message: EventFn) -> Sink {
        let noop: UnitFn = Arc::new(|| Box::pin(async {}));
        Sink {
            message,
            connected: noop.clone(),
            logged_out: noop.clone(),
            qr: noop,
        }
    }
}

/// One running bot: the client the transport sends through, and the handle that stops it.
pub struct Live {
    client: Arc<whatsapp_rust::Client>,
    connected: Arc<std::sync::atomic::AtomicBool>,
    handle: tokio::sync::Mutex<Option<whatsapp_rust::bot::BotHandle>>,
}

impl Live {
    /// Stop the bot: disconnect, flush the device snapshot, wait for the run loop to exit.
    pub async fn stop(&self) {
        let handle = self.handle.lock().await.take();
        if let Some(handle) = handle {
            let _ = handle.shutdown().await;
        }
    }
}

/// Open the session and start the bot in the background.
pub async fn connect(path: &Path, sink: Sink) -> anyhow::Result<Arc<Live>> {
    use std::sync::atomic::Ordering;

    prepare_session(path)?;
    let url = path.to_string_lossy().to_string();
    let store = whatsapp_rust::store::SqliteStore::open(&url).await?;
    let connected = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = connected.clone();
    let flag_lost = connected.clone();
    let message = sink.message.clone();
    let on_connected = sink.connected.clone();
    let on_logged_out = sink.logged_out.clone();
    let on_qr = sink.qr.clone();
    let bot = whatsapp_rust::bot::Bot::builder()
        .with_backend(store)
        .on_qr_code(move |_payload, _validity| {
            let on_qr = on_qr.clone();
            async move { on_qr().await }
        })
        .on_message(move |ctx| {
            let message = message.clone();
            // awaited, not spawned: two messages in one chat must reach the queue in order
            async move {
                let event = Event::from_context(&ctx);
                message(event).await;
            }
        })
        .on_connected(move |_client| {
            let flag = flag.clone();
            let on_connected = on_connected.clone();
            async move {
                flag.store(true, Ordering::Release);
                on_connected().await;
            }
        })
        .on_logged_out(move |_info| {
            let flag = flag_lost.clone();
            let on_logged_out = on_logged_out.clone();
            async move {
                flag.store(false, Ordering::Release);
                on_logged_out().await;
            }
        })
        .build()
        .await?;
    let handle = bot.spawn();
    let client = handle.client();
    Ok(Arc::new(Live {
        client,
        connected,
        handle: tokio::sync::Mutex::new(Some(handle)),
    }))
}

fn jid_of(chat: &str) -> whatsapp_rust::Jid {
    use whatsapp_rust::wacore_binary::{Jid, Server};

    let (user, server) = chat.split_once('@').unwrap_or((chat, PHONE_SERVER));
    let server = match server {
        PHONE_SERVER => Server::Pn,
        GROUP_SERVER => Server::Group,
        LID_SERVER => Server::Lid,
        _ => Server::Pn,
    };
    Jid::new(user, server)
}

fn quoted_context(event: &Event) -> Option<whatsapp_rust::waproto::whatsapp::ContextInfo> {
    let context = event.context.as_ref()?;
    let mut info = context.build_quote_context();
    // neonize read every "@<digits>" in the text as a mention; agent text is full of them (ids,
    // ports, emails) and a group would get strangers tagged, so a reply carries none.
    info.mentioned_jid.clear();
    Some(info)
}

#[async_trait]
impl Client for Live {
    fn alive(&self) -> bool {
        self.connected.load(std::sync::atomic::Ordering::Acquire) && self.client.is_logged_in()
    }

    async fn send_text(&self, chat: &str, text: &str, quote: Option<&Event>) -> Option<String> {
        use whatsapp_rust::proto_helpers::MessageBuilderExt;

        if text.trim().is_empty() {
            return None;
        }
        let message = match quote.and_then(quoted_context) {
            Some(info) => whatsapp_rust::waproto::whatsapp::Message::text_with_context(text, info),
            None => whatsapp_rust::waproto::whatsapp::Message::text(text),
        };
        let request = whatsapp_rust::send::SendRequest::new(&jid_of(chat), message);
        match self.client.send(request).await {
            Ok(sent) => Some(sent.message_id.as_str().to_string()),
            Err(exc) => {
                tracing::warn!("send failed chat={chat}: {exc}");
                None
            }
        }
    }

    async fn edit_message(&self, chat: &str, message_id: &str, text: &str) {
        use whatsapp_rust::proto_helpers::MessageBuilderExt;

        let message = whatsapp_rust::waproto::whatsapp::Message::text(text);
        let options = whatsapp_rust::send::EditOptions::default();
        if let Err(exc) = self
            .client
            .edit_message_raw(jid_of(chat), message_id, message, options)
            .await
        {
            tracing::debug!("edit failed chat={chat}: {exc}");
        }
    }

    async fn send_image(&self, chat: &str, path: &Path) {
        let raw = match tokio::fs::read(path).await {
            Ok(raw) => raw,
            Err(exc) => {
                tracing::warn!("could not read {}: {exc}", path.display());
                return;
            }
        };
        let upload = match self
            .client
            .upload(
                raw,
                whatsapp_rust::wacore::download::MediaType::Image,
                Default::default(),
            )
            .await
        {
            Ok(upload) => upload,
            Err(exc) => {
                tracing::warn!("image upload failed chat={chat}: {exc}");
                return;
            }
        };
        let mimetype = mime_guess::from_path(path)
            .first_or_octet_stream()
            .to_string();
        let mut options = whatsapp_rust::media::ImageOptions::default();
        options.mimetype = Some(mimetype);
        let message = whatsapp_rust::media::image_message(upload, options);
        if let Err(exc) = self
            .client
            .send(whatsapp_rust::send::SendRequest::new(
                &jid_of(chat),
                message,
            ))
            .await
        {
            tracing::warn!("image send failed chat={chat}: {exc}");
        }
    }

    async fn send_document(&self, chat: &str, path: &Path) {
        let raw = match tokio::fs::read(path).await {
            Ok(raw) => raw,
            Err(exc) => {
                tracing::warn!("could not read {}: {exc}", path.display());
                return;
            }
        };
        let upload = match self
            .client
            .upload(
                raw,
                whatsapp_rust::wacore::download::MediaType::Document,
                Default::default(),
            )
            .await
        {
            Ok(upload) => upload,
            Err(exc) => {
                tracing::warn!("document upload failed chat={chat}: {exc}");
                return;
            }
        };
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mimetype = mime_guess::from_path(path)
            .first_or_octet_stream()
            .to_string();
        let mut options = whatsapp_rust::media::DocumentOptions::default();
        options.mimetype = Some(mimetype);
        options.file_name = Some(name.clone());
        options.title = Some(name);
        let message = whatsapp_rust::media::document_message(upload, options);
        if let Err(exc) = self
            .client
            .send(whatsapp_rust::send::SendRequest::new(
                &jid_of(chat),
                message,
            ))
            .await
        {
            tracing::warn!("document send failed chat={chat}: {exc}");
        }
    }

    async fn presence(&self, chat: &str, typing: bool) {
        let jid = jid_of(chat);
        let result = if typing {
            self.client.chatstate().send_composing(&jid).await
        } else {
            self.client.chatstate().send_paused(&jid).await
        };
        if let Err(exc) = result {
            tracing::debug!("presence failed chat={chat}: {exc}");
        }
    }

    async fn mark_read(&self, event: &Event) {
        let Some(context) = event.context.as_ref() else {
            return;
        };
        let Ok(reference) = context.message_ref() else {
            return;
        };
        if let Err(exc) = self.client.mark_message_read(&reference).await {
            tracing::debug!("mark read failed: {exc}");
        }
    }

    async fn download(&self, event: &Event) -> anyhow::Result<Vec<u8>> {
        let context = event
            .context
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("this message carries no handle to fetch from"))?;
        let message = &context.message;
        let limits = whatsapp_rust::download::DownloadLimits::default();
        if let Some(image) = message.image_message.as_option() {
            return Ok(self.client.download(image, limits).await?);
        }
        if let Some(document) = message.document_message.as_option() {
            return Ok(self.client.download(document, limits).await?);
        }
        anyhow::bail!("this message carries no file")
    }

    async fn joined_groups(&self) -> anyhow::Result<Vec<(String, String)>> {
        let groups = self.client.groups().list_participating().await?;
        let mut rows: Vec<(String, String)> = groups
            .into_iter()
            .map(|group| {
                let name = group.subject.unwrap_or_else(|| group.id.user.to_string());
                (format!("{}@{GROUP_SERVER}", group.id.user), name)
            })
            .collect();
        rows.sort_by_key(|(_, name)| name.to_lowercase());
        Ok(rows)
    }

    async fn me(&self) -> Identity {
        Identity {
            phone: self
                .client
                .pn()
                .map(|jid| jid.user.to_string())
                .unwrap_or_default(),
            lid: self
                .client
                .lid()
                .map(|jid| jid.user.to_string())
                .unwrap_or_default(),
        }
    }

    async fn shutdown(&self) {
        self.stop().await;
    }
}

// ------------------------------------------------------------------------------- linking

/// One WhatsApp answer while a link is pending, and the bot that owns it.
struct LinkRun {
    number: Arc<tokio::sync::Mutex<Option<String>>>,
    notify: Arc<tokio::sync::Notify>,
}

impl LinkRun {
    fn new() -> LinkRun {
        LinkRun {
            number: Arc::new(tokio::sync::Mutex::new(None)),
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    async fn resolve(&self, number: String) {
        if number.is_empty() {
            return;
        }
        let mut slot = self.number.lock().await;
        if slot.is_none() {
            *slot = Some(number);
            drop(slot);
            self.notify.notify_waiters();
        }
    }

    async fn wait(&self, timeout: Duration) -> Option<String> {
        let waited = tokio::time::timeout(timeout, self.notify.notified()).await;
        let slot = self.number.lock().await.clone();
        waited.ok().and(slot)
    }
}

/// One thing a pending link reports back to the caller waiting on it.
enum Signal {
    Qr(String),
    Code(String),
    Number(String),
}

/// Link a new device and return the phone number it was linked as.
///
/// With `phone`, WhatsApp shows a "link with phone number" prompt on that phone and the returned
/// code is typed there instead of scanning. Otherwise every QR rotation reaches `on_qr` as the text
/// to encode.
///
/// The callbacks are invoked from this function, not from the client's task, so they may borrow
/// what the caller already has open (a terminal, a file).
pub async fn link<Q, C>(path: &Path, on_qr: Q, phone: &str, on_code: C) -> anyhow::Result<String>
where
    Q: Fn(&str),
    C: Fn(&str),
{
    link_with_timeout(path, on_qr, phone, on_code, LINK_TIMEOUT).await
}

pub async fn link_with_timeout<Q, C>(
    path: &Path,
    on_qr: Q,
    phone: &str,
    on_code: C,
    timeout: Duration,
) -> anyhow::Result<String>
where
    Q: Fn(&str),
    C: Fn(&str),
{
    use whatsapp_rust::types::events::EventKind;

    prepare_session(path)?;
    let url = path.to_string_lossy().to_string();
    let store = whatsapp_rust::store::SqliteStore::open(&url).await?;
    let (signals, mut pending) = tokio::sync::mpsc::unbounded_channel::<Signal>();
    let path_owner = path.to_path_buf();
    let want_qr = phone.is_empty();
    let qr_signals = signals.clone();
    let code_signals = signals.clone();
    let pair_signals = signals.clone();
    let already_signals = signals.clone();
    let mut builder = whatsapp_rust::bot::Bot::builder()
        .with_backend(store)
        .on_qr_code(move |payload, _validity| {
            let signals = qr_signals.clone();
            async move {
                if want_qr {
                    let _ = signals.send(Signal::Qr(payload));
                }
            }
        })
        .on_pair_code(move |payload, _validity| {
            let signals = code_signals.clone();
            async move {
                let _ = signals.send(Signal::Code(payload));
            }
        })
        .on_event_for(&[EventKind::PairSuccess], move |event, _client| {
            let signals = pair_signals.clone();
            async move {
                if let whatsapp_rust::types::events::Event::PairSuccess(pair) = &*event {
                    let _ = signals.send(Signal::Number(pair.id.user.to_string()));
                }
            }
        })
        .on_connected(move |_client| {
            let signals = already_signals.clone();
            let path = path_owner.clone();
            async move {
                if let Some(number) = linked_number(&path) {
                    let _ = signals.send(Signal::Number(number));
                }
            }
        });
    if !phone.is_empty() {
        builder = builder.with_pair_code(whatsapp_rust::pair_code::PairCodeOptions {
            phone_number: phone.to_string(),
            show_push_notification: true,
            ..Default::default()
        });
    }
    let handle = builder.build().await?.spawn();
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let number = loop {
        tokio::select! {
            () = &mut deadline => break None,
            signal = pending.recv() => match signal {
                None => break None,
                Some(Signal::Qr(code)) => on_qr(&code),
                Some(Signal::Code(code)) => on_code(&code),
                Some(Signal::Number(number)) => break Some(number),
            },
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(10), handle.shutdown()).await;
    match number {
        Some(number) => Ok(number),
        None => anyhow::bail!("no device was linked in {}s", timeout.as_secs()),
    }
}

/// The number this session is still linked as, asked of WhatsApp itself; None when it is not.
///
/// The session file outlives the link: removing the device on the phone (Linked devices) does not
/// touch it, so reading the file alone says "linked" for a link that is gone.
pub async fn check_link(path: &Path) -> Option<String> {
    check_link_with_timeout(path, CHECK_TIMEOUT).await
}

pub async fn check_link_with_timeout(path: &Path, timeout: Duration) -> Option<String> {
    use whatsapp_rust::types::events::EventKind;

    prepare_session(path).ok()?;
    let url = path.to_string_lossy().to_string();
    let store = whatsapp_rust::store::SqliteStore::open(&url).await.ok()?;
    let run = Arc::new(LinkRun::new());
    let path_owner = path.to_path_buf();
    let alive = run.clone();
    let gone = run.clone();
    let qr = run.clone();
    let handle = whatsapp_rust::bot::Bot::builder()
        .with_backend(store)
        .on_connected(move |_client| {
            let alive = alive.clone();
            let path = path_owner.clone();
            async move {
                if let Some(number) = linked_number(&path) {
                    alive.resolve(number).await;
                }
            }
        })
        .on_logged_out(move |_info| {
            let gone = gone.clone();
            async move {
                // "" never resolves: the wait ends with None, which is what a dead link means
                gone.resolve(String::new()).await;
            }
        })
        .on_event_for(&[EventKind::PairingQrCode], move |_event, _client| {
            let qr = qr.clone();
            async move {
                qr.resolve(String::new()).await;
            }
        })
        .build()
        .await
        .ok()?
        .spawn();
    let number = run.wait(timeout).await;
    let _ = tokio::time::timeout(Duration::from_secs(10), handle.shutdown()).await;
    number
}

/// The groups this linked number is in, as (jid, name), read over a short connection.
///
/// Run only while the gateway is stopped: one session holds one connection.
pub async fn joined_groups(path: &Path) -> anyhow::Result<Vec<(String, String)>> {
    joined_groups_with_timeout(path, GROUPS_TIMEOUT).await
}

pub async fn joined_groups_with_timeout(
    path: &Path,
    timeout: Duration,
) -> anyhow::Result<Vec<(String, String)>> {
    use whatsapp_rust::types::events::EventKind;

    prepare_session(path)?;
    let url = path.to_string_lossy().to_string();
    let store = whatsapp_rust::store::SqliteStore::open(&url).await?;
    let ready = Arc::new(tokio::sync::Notify::new());
    let up = ready.clone();
    let linked = ready.clone();
    let handle = whatsapp_rust::bot::Bot::builder()
        .with_backend(store)
        .on_connected(move |_client| {
            let up = up.clone();
            async move { up.notify_waiters() }
        })
        .on_event_for(&[EventKind::PairingQrCode], move |_event, _client| {
            let linked = linked.clone();
            async move { linked.notify_waiters() }
        })
        .build()
        .await?
        .spawn();
    let client = handle.client();
    let groups = async {
        let _ = tokio::time::timeout(timeout, ready.notified()).await;
        client.groups().list_participating().await
    }
    .await;
    let _ = tokio::time::timeout(Duration::from_secs(10), handle.shutdown()).await;
    let mut rows: Vec<(String, String)> = groups?
        .into_iter()
        .map(|group| {
            let name = group.subject.unwrap_or_else(|| group.id.user.to_string());
            (format!("{}@{GROUP_SERVER}", group.id.user), name)
        })
        .collect();
    rows.sort_by_key(|(_, name)| name.to_lowercase());
    Ok(rows)
}

// --------------------------------------------------------------------------------- markup

static CODE_SPAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(`[^`\n]+`)").expect("constant regex"));
static HEADING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^#{1,6}\s+(.+)$").expect("constant regex"));
static BOLD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)\*\*(?=\S)(.+?)(?<=\S)\*\*").expect("constant regex"));
static BOLD_UNDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)__(?=\S)(.+?)(?<=\S)__").expect("constant regex"));
static ITALIC_STAR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)(?<![\w*])\*(?!\*)(?=\S)(.+?)(?<=\S)\*(?!\*)").expect("constant regex")
});
static STRIKE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)~~(?=\S)(.+?)(?<=\S)~~").expect("constant regex"));
static LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[([^\]\n]+)\]\((https?://[^)\s]+)\)").expect("constant regex"));
static BULLET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^([ \t]*)[-+*][ \t]+").expect("constant regex"));

/// Agent markdown as WhatsApp markup: *bold*, _italic_, ~strike~, `code`, ```blocks```.
///
/// Code spans and fences are left exactly as written; WhatsApp renders both. Everything else is
/// rewritten outside them only, so a `**` inside a command is never touched.
pub fn to_whatsapp(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n");
    let mut out = String::new();
    for segment in mdrender::segments(&normalized) {
        if segment.kind == SegmentKind::Code {
            // WhatsApp shows a language tag after the fence as text, so it is dropped; the block
            // keeps its own lines, the markdown indent and fence width taken off
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str("```");
            out.push_str(segment.body.trim_end_matches('\n'));
            out.push_str("\n```");
            continue;
        }
        let mut part = segment.body;
        if !out.is_empty() {
            part.insert(0, '\n');
        }
        let mut rewritten = String::with_capacity(part.len());
        let mut last = 0;
        for captured in CODE_SPAN.captures_iter(&part).flatten() {
            let Some(whole) = captured.get(0) else {
                continue;
            };
            rewritten.push_str(&prose(&part[last..whole.start()]));
            rewritten.push_str(whole.as_str());
            last = whole.end();
        }
        rewritten.push_str(&prose(&part[last..]));
        out.push_str(&rewritten);
    }
    out.trim().to_string()
}

fn prose(piece: &str) -> String {
    // a heading becomes markdown bold first: the italic pass below rewrites single stars, and the
    // bold pass then turns ** into WhatsApp's one-star bold
    let piece = sub(&HEADING, piece, |captured| {
        let title = text_of(captured, 1).replace("**", "");
        format!("**{}**", title.trim())
    });
    let piece = sub(&ITALIC_STAR, &piece, |captured| {
        format!("_{}_", text_of(captured, 1))
    });
    let piece = sub(&BOLD, &piece, |captured| {
        format!("*{}*", text_of(captured, 1))
    });
    let piece = sub(&BOLD_UNDER, &piece, |captured| {
        format!("*{}*", text_of(captured, 1))
    });
    let piece = sub(&STRIKE, &piece, |captured| {
        format!("~{}~", text_of(captured, 1))
    });
    let piece = sub(&LINK, &piece, |captured| {
        format!("{} ({})", text_of(captured, 1), text_of(captured, 2))
    });
    sub(&BULLET, &piece, |captured| {
        format!("{}• ", text_of(captured, 1))
    })
}

fn text_of(captured: &Captures<'_>, group: usize) -> String {
    captured
        .get(group)
        .map(|matched| matched.as_str().to_string())
        .unwrap_or_default()
}

fn sub(re: &Regex, text: &str, replace: impl Fn(&Captures<'_>) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for captured in re.captures_iter(text).flatten() {
        let Some(whole) = captured.get(0) else {
            continue;
        };
        out.push_str(&text[last..whole.start()]);
        out.push_str(&replace(&captured));
        last = whole.end();
    }
    out.push_str(&text[last..]);
    out
}

/// Cut already-converted WhatsApp text at line breaks (a card, a report header). Agent markdown
/// goes through [`markdown_messages`] instead, which knows where its code blocks are.
pub fn chunks(text: &str, limit: usize) -> Vec<String> {
    if text.chars().count() <= limit {
        return vec![text.to_string()];
    }
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    for line in text.split('\n') {
        let mut line = line.to_string();
        while line.chars().count() > limit {
            if !current.is_empty() {
                parts.push(std::mem::take(&mut current));
            }
            let cut: String = line.chars().take(limit).collect();
            parts.push(cut);
            line = line.chars().skip(limit).collect();
        }
        let candidate = if current.is_empty() {
            line.clone()
        } else {
            format!("{current}\n{line}")
        };
        if candidate.chars().count() > limit {
            parts.push(std::mem::take(&mut current));
            current = line;
        } else {
            current = candidate;
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

/// Agent markdown as WhatsApp messages. The cut happens on the markdown, where a fence is known for
/// what it is, and each part is converted on its own, so a code block cut across messages is closed
/// in one and opened again in the next. Conversion can lengthen a line (a bullet, a link's url in
/// brackets), so the parts are cut a little short of the limit.
pub fn markdown_messages(markdown: &str, limit: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in mdrender::split_markdown(markdown, limit.saturating_sub(64).max(1)) {
        out.extend(chunks(&to_whatsapp(&part), limit));
    }
    out
}

/// Drop the bot's own @mention from an incoming message before the agent reads it.
pub fn strip_mention<I, S>(text: &str, ids: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut text = text.to_string();
    for id in ids {
        let id = id.as_ref();
        if id.is_empty() {
            continue;
        }
        let pattern = format!(r"@{}\b", regex::escape(id));
        if let Ok(re) = regex::Regex::new(&pattern) {
            text = re.replace_all(&text, "").into_owned();
        }
    }
    if text.contains('\n') {
        text.trim().to_string()
    } else {
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

/// One photo or file as the agent receives it: a data url is what the engine's image field takes.
pub fn image_payload(mimetype: &str, raw: &[u8]) -> Value {
    use base64::Engine;

    serde_json::json!({
        "type": "image",
        "mimeType": mimetype,
        "data": base64::engine::general_purpose::STANDARD.encode(raw),
    })
}

/// The empty allow list a set of ids is compared against, for tests and callers that hold slices.
pub fn id_set<I, S>(ids: I) -> BTreeSet<String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    ids.into_iter().map(Into::into).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;

    const ME_LID: &str = "132220769575140";
    const OWNER: &str = "6282122274139";

    #[test]
    fn a_session_that_was_never_linked_has_no_number() {
        let _sb = Sandbox::new();
        assert_eq!(linked_number(&session_path("wa")), None);
    }

    #[test]
    fn markdown_becomes_whatsapp_markup_and_code_is_left_alone() {
        let text =
            "## Hasil\n**penting** dan *miring* ~~coret~~ [docs](https://x.io)\n- satu\n`**x**`";
        assert_eq!(
            to_whatsapp(text),
            "*Hasil*\n*penting* dan _miring_ ~coret~ docs (https://x.io)\n• satu\n`**x**`"
        );
    }

    #[test]
    fn a_heading_that_is_already_bold_stays_one_bold() {
        assert_eq!(to_whatsapp("### **sudah bold**"), "*sudah bold*");
    }

    #[test]
    fn a_fence_keeps_its_body_and_loses_the_language_tag() {
        assert_eq!(to_whatsapp("```bash\nls **x**\n```"), "```ls **x**\n```");
    }

    #[test]
    fn a_fence_under_a_bullet_or_with_tildes_is_still_one_code_block() {
        assert_eq!(
            to_whatsapp("- step\n  ```bash\n  ls\n  ```\n- two"),
            "• step\n```ls\n```\n• two"
        );
        assert_eq!(to_whatsapp("~~~\nhello\n~~~"), "```hello\n```");
        let nested = to_whatsapp("````md\n```bash\nls **x**\n```\n````");
        assert!(nested.contains("ls **x**"), "{nested}");
    }

    #[test]
    fn a_long_message_is_cut_on_lines() {
        let text = (0..400)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let parts = chunks(&text, 500);
        assert!(parts.iter().all(|part| part.chars().count() <= 500));
        assert_eq!(
            parts.join("\n").split('\n').collect::<Vec<_>>(),
            (0..400)
                .map(|index| format!("line {index}"))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_long_code_block_is_closed_and_reopened_across_messages() {
        let code = (0..400)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let parts = markdown_messages(&format!("Intro.\n\n```bash\n{code}\n```\n\nOutro."), 500);
        assert!(parts.len() > 2);
        assert!(parts.iter().all(|part| part.chars().count() <= 500));
        for part in &parts {
            // every message closes what it opens
            assert_eq!(
                part.matches("```").count() % 2,
                0,
                "{}",
                &part[part.len().saturating_sub(40)..]
            );
        }
        let joined = parts.join("\n").replace("```", "");
        assert_eq!(
            joined
                .split('\n')
                .filter(|line| line.starts_with("line"))
                .collect::<Vec<_>>(),
            (0..400)
                .map(|index| format!("line {index}"))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_long_nested_fence_stays_one_code_block_per_message() {
        let inner = (0..200)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let parts = markdown_messages(
            &format!("````md\n```bash\n{inner}\n```\n{inner}\n````"),
            500,
        );
        assert!(parts.len() > 2);
        for part in &parts {
            assert!(
                part.starts_with("```") && part.ends_with("```"),
                "{}",
                &part[..part.len().min(30)]
            );
        }
    }

    #[test]
    fn the_bots_own_mention_is_removed_and_others_are_kept() {
        assert_eq!(
            strip_mention(&format!("@{ME_LID} tanya @6281234 dong"), [ME_LID]),
            "tanya @6281234 dong"
        );
    }

    #[test]
    fn a_jid_keeps_only_the_person() {
        assert_eq!(user_part("62812:39@s.whatsapp.net"), "62812");
        assert_eq!(user_part("62812@s.whatsapp.net"), "62812");
        assert_eq!(digits("+62 812-2227"), "628122227");
    }

    #[test]
    fn the_two_store_names_are_different_files() {
        let _sb = Sandbox::new();
        assert_ne!(session_path("wa"), legacy_session_path("wa"));
        assert!(session_path("wa").ends_with("wa/whatsapp-rs.db"));
        assert!(legacy_session_path("wa").ends_with("wa/whatsapp.db"));
    }

    #[test]
    fn the_session_file_is_created_0600_before_the_store_sees_it() {
        use std::os::unix::fs::PermissionsExt;

        let _sb = Sandbox::new();
        let path = session_path("wa");
        prepare_session(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn unlinking_removes_the_store_and_its_write_ahead_files() {
        let _sb = Sandbox::new();
        let path = session_path("wa");
        prepare_session(&path).unwrap();
        for suffix in ["-wal", "-shm"] {
            std::fs::write(path.with_file_name(format!("{SESSION_FILE}{suffix}")), b"x").unwrap();
        }
        assert!(unlink(&path));
        assert!(!path.exists());
        assert!(!path.with_file_name(format!("{SESSION_FILE}-wal")).exists());
        assert!(!unlink(&path));
    }

    #[tokio::test]
    async fn the_linked_number_is_read_from_the_store_whatsapp_rust_creates() {
        let _sb = Sandbox::new();
        let path = session_path("wa");
        prepare_session(&path).unwrap();
        let store = whatsapp_rust::store::SqliteStore::open(path.to_str().unwrap())
            .await
            .unwrap();
        // an empty store is a device that was never paired
        assert_eq!(linked_number(&path), None);

        let connection = rusqlite::Connection::open(&path).unwrap();
        let columns: Vec<String> = connection
            .prepare("SELECT name FROM pragma_table_info('device')")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .flatten()
            .collect();
        assert!(columns.contains(&"pn".to_string()), "{columns:?}");
        connection
            .execute(
                "INSERT INTO device (id, lid, pn, registration_id, noise_key, identity_key, \
                 signed_pre_key, signed_pre_key_id, signed_pre_key_signature, adv_secret_key) \
                 VALUES (1, '', '6281234567890@s.whatsapp.net', 1, x'00', x'00', x'00', 0, \
                 zeroblob(64), zeroblob(32))",
                [],
            )
            .unwrap();
        drop(connection);
        assert_eq!(linked_number(&path).as_deref(), Some("6281234567890"));
        drop(store);
    }

    // --- decoding ---------------------------------------------------------

    use whatsapp_rust::types::message::{MessageInfo, MessageSource};
    use whatsapp_rust::wacore_binary::{Jid, Server};
    use whatsapp_rust::waproto::whatsapp as wa;

    fn group_source(phone: &str) -> MessageSource {
        MessageSource {
            chat: Jid::new("120363412948575786", Server::Group),
            sender: Jid::new("948330", Server::Lid),
            is_group: true,
            sender_alt: Some(Jid::pn(phone)),
            ..MessageSource::default()
        }
    }

    fn text_info(source: MessageSource) -> MessageInfo {
        MessageInfo {
            source,
            id: whatsapp_rust::MessageId::new("M1").unwrap().as_str().into(),
            push_name: "Pandu".into(),
            ..MessageInfo::default()
        }
    }

    fn text_message(text: &str) -> wa::Message {
        use whatsapp_rust::proto_helpers::MessageBuilderExt;
        wa::Message::text(text)
    }

    #[test]
    fn a_group_message_answers_the_senders_phone_jid_and_is_named() {
        let info = text_info(group_source(OWNER));
        let event = Event::decode(&text_message("halo"), &info, None);
        assert_eq!(event.chat, "120363412948575786@g.us");
        assert_eq!(event.sender, OWNER);
        assert!(event.group);
        assert_eq!(event.push_name, "Pandu");
        assert_eq!(event.text, "halo");
    }

    #[test]
    fn a_direct_lid_message_answers_the_phone_jid_not_the_lid() {
        let mut source = MessageSource {
            chat: Jid::new("948330", Server::Lid),
            sender: Jid::new("948330", Server::Lid),
            sender_alt: Some(Jid::pn(OWNER)),
            ..MessageSource::default()
        };
        source.is_group = false;
        let event = Event::decode(&text_message("halo"), &text_info(source), None);
        assert_eq!(event.chat, format!("{OWNER}@{PHONE_SERVER}"));
        assert_eq!(event.sender, OWNER);
        assert!(!event.group);
    }

    #[test]
    fn a_reply_carries_the_quoted_id_and_author() {
        // a reply is an extendedTextMessage: the bare conversation carries no context at all
        let mut message = wa::Message::default();
        let mut part = wa::message::ExtendedTextMessage::default();
        part.text = Some("salah".into());
        let mut info = wa::ContextInfo::default();
        info.stanza_id = Some("X".into());
        info.participant = Some(format!("{ME_LID}@lid"));
        info.mentioned_jid = vec![format!("{ME_LID}@lid")];
        part.context_info = whatsapp_rust::protobuf::MessageField::some(info);
        message.extended_text_message = whatsapp_rust::protobuf::MessageField::some(part);
        let event = Event::decode(&message, &text_info(group_source(OWNER)), None);
        assert_eq!(event.quoted_id, "X");
        assert_eq!(event.quoted_participant, format!("{ME_LID}@lid"));
        assert_eq!(event.mentions, vec![format!("{ME_LID}@lid")]);
    }

    #[test]
    fn a_photo_carries_its_caption_and_mimetype() {
        let mut message = wa::Message::default();
        let mut image = wa::message::ImageMessage::default();
        image.caption = Some("lihat ini".into());
        image.mimetype = Some("image/png".into());
        image.file_length = Some(1234);
        message.image_message = whatsapp_rust::protobuf::MessageField::some(image);
        let event = Event::decode(&message, &text_info(group_source(OWNER)), None);
        assert_eq!(event.text, "lihat ini");
        let image = event.image.expect("a photo");
        assert_eq!(image.mimetype, "image/png");
        assert_eq!(image.size, 1234);
    }

    #[test]
    fn a_document_carries_its_name_and_caption() {
        let mut message = wa::Message::default();
        let mut document = wa::message::DocumentMessage::default();
        document.file_name = Some("report.pdf".into());
        document.mimetype = Some("application/pdf".into());
        document.file_length = Some(99);
        message.document_message = whatsapp_rust::protobuf::MessageField::some(document);
        let event = Event::decode(&message, &text_info(group_source(OWNER)), None);
        let document = event.document.expect("a document");
        assert_eq!(document.name, "report.pdf");
        assert_eq!(document.mimetype, "application/pdf");
        assert_eq!(document.size, 99);
    }

    #[test]
    fn an_audio_message_is_named_as_the_kind_it_was() {
        let mut message = wa::Message::default();
        message.audio_message = whatsapp_rust::protobuf::MessageField::some(Default::default());
        let event = Event::decode(&message, &text_info(group_source(OWNER)), None);
        assert_eq!(event.unsupported, "audioMessage");
    }

    #[test]
    fn a_photo_payload_is_base64_for_the_engine() {
        let payload = image_payload("image/jpeg", b"hi");
        assert_eq!(payload["type"], "image");
        assert_eq!(payload["mimeType"], "image/jpeg");
        assert_eq!(payload["data"], "aGk=");
    }
}
