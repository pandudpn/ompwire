//! Gateway definitions: one bot, one service, one process each.
//!
//! A gateway is a chat platform connection with its own credential and its own allow list.
//! Each gateway owns one directory and nothing outside it:
//!
//! ```text
//! ~/.config/ompwire/gateways/<name>/gateway.toml   platform, allow list, its own settings
//! ~/.config/ompwire/gateways/<name>/.env           its credential (0600)
//! ~/.config/ompwire/gateways/<name>/               sessions.db, overrides.json, log, lock
//! ```
//!
//! `config.toml` stays the shared default and the agent itself (omp, ~/.omp) is shared by all.
//! [`migrate`] moves an install from the old layout: one gateways.toml, one .env, and the first
//! gateway's state at the root of the state directory.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::config::{self, Config, LoadOptions};
use crate::paths;

pub const KINDS: [&str; 2] = ["telegram", "whatsapp"];
pub const IMPLEMENTED: [&str; 2] = ["telegram", "whatsapp"];
pub const OWN_SECTIONS: [&str; 5] = ["agent", "stream", "approval", "files", "session"];
pub const GROUP_MODES: [&str; 3] = ["mention", "all", "read"];
pub const LOG_NAME: &str = "ompwire.log";
pub const SEEN_NAME: &str = "seen_chats.json";

static NAME_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9-]{1,30}$").unwrap());

/// A gateway definition that cannot be used, with the reason in the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayError(pub String);

impl std::fmt::Display for GatewayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GatewayError {}

impl From<std::io::Error> for GatewayError {
    fn from(exc: std::io::Error) -> Self {
        GatewayError(exc.to_string())
    }
}

impl From<config::ConfigError> for GatewayError {
    fn from(exc: config::ConfigError) -> Self {
        GatewayError(exc.to_string())
    }
}

pub type Result<T, E = GatewayError> = std::result::Result<T, E>;

/// What `gateway start` needs to know to connect one platform.
///
/// `verify` turns a credential into the identity the platform reports for it (a bot username),
/// or "" when the platform refuses it. Nothing is written before it answers.
#[derive(Debug, Clone)]
pub struct Platform {
    pub kind: &'static str,
    /// what the person is asked for
    pub credential: &'static str,
    /// how the allow list is described
    pub user_ids: &'static str,
    /// shown right before each question, so nobody has to leave the terminal to find out how
    pub credential_steps: &'static [&'static str],
    pub user_id_steps: &'static [&'static str],
}

pub fn platform(kind: &str) -> Result<Platform> {
    if kind == "telegram" {
        return Ok(Platform {
            kind: "telegram",
            credential: "bot token from @BotFather",
            user_ids: "telegram user ids",
            credential_steps: &[
                "Open Telegram and start a chat with @BotFather (https://t.me/BotFather).",
                "Send /newbot, then a display name, then a username that ends in \"bot\".",
                "BotFather replies with the token: digits, a colon, then a long string, like \
                 123456789:AAH... Copy all of it.",
                "Already have a bot? Send /mybots, pick it, then API Token. /revoke there gives \
                 a new token and stops the old one.",
            ],
            user_id_steps: &[
                "A user id is a number, not an @username.",
                "In Telegram, start a chat with @userinfobot (https://t.me/userinfobot) and send \
                 it any message.",
                "It replies with your Id, a number like 123456789. Copy that.",
                "For other people: ask each of them to do the same and send you their number.",
                "Separate several ids with commas. Leave it blank and nobody can talk to the bot \
                 until you run gateway start again.",
            ],
        });
    }
    if kind == "whatsapp" {
        return Ok(Platform {
            kind: "whatsapp",
            credential: "linked WhatsApp number",
            user_ids: "phone numbers",
            credential_steps: &[
                "Use a number of its own for the bot, not your daily one: anyone who messages \
                 that number reaches the bot's gate, and WhatsApp may restrict an unofficial \
                 client.",
                "On the phone with that number: WhatsApp > Settings > Linked devices > Link a \
                 device, then scan the QR shown here.",
                "No camera at hand? Pass --pair-phone <number> and type the 8-character code \
                 WhatsApp shows instead of scanning.",
            ],
            user_id_steps: &[
                "Phone numbers with the country code, digits only: 6281234567890, not \
                 081234567890 or +62 812-3456-7890.",
                "Separate several with commas. Only these numbers get an answer, in a direct \
                 chat and in a group.",
            ],
        });
    }
    Err(GatewayError(format!(
        "the {kind} transport is not implemented yet"
    )))
}

/// The identity the platform reports for this credential, "" when it refuses it.
pub fn verify(kind: &str, credential: &str) -> String {
    if kind == "telegram" {
        return crate::setup::bot_identity(credential, 10.0);
    }
    String::new()
}

fn whatsapp_number(name: &str) -> Option<String> {
    crate::wa_client::linked_number(&crate::wa_client::session_path(name))
}

/// Whether the gateway has what it needs to connect: a token, or a linked WhatsApp device.
pub fn ready(gateway: &Gateway) -> bool {
    if gateway.kind == "whatsapp" {
        return whatsapp_number(&gateway.name).is_some();
    }
    !token(gateway).is_empty()
}

/// Who this gateway is on its platform, for `list`, `status` and `doctor`; "" when unknown.
pub fn identity(gateway: &Gateway) -> String {
    if gateway.kind == "whatsapp" {
        return whatsapp_number(&gateway.name)
            .map(|number| format!("+{number}"))
            .unwrap_or_default();
    }
    let credential = token(gateway);
    if credential.is_empty() {
        return String::new();
    }
    let username = verify(&gateway.kind, &credential);
    if username.is_empty() {
        String::new()
    } else {
        format!("@{username}")
    }
}

/// Enough of a credential to recognise it, not enough to use it.
pub fn mask(credential: &str) -> String {
    let value = credential.trim();
    if value.is_empty() {
        return "none".to_string();
    }
    if value.chars().count() <= 8 {
        return "•".repeat(value.chars().count());
    }
    let chars: Vec<char> = value.chars().collect();
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gateway {
    pub name: String,
    pub kind: String,
    pub enabled: bool,
    /// who may talk to it, as the platform names a person: Telegram user ids, WhatsApp phone
    /// numbers (digits, country code first). Kept as text so neither platform's id is mangled.
    pub allowed: Vec<String>,
    pub home: Option<String>,
    /// the groups (and Telegram channels) it listens in, and how it answers there
    pub groups: Vec<String>,
    pub group_mode: String,
    /// a mode for one group or channel, over group_mode: {"-1001234": "all"}
    pub group_modes: BTreeMap<String, String>,
    /// this gateway's own settings, layered over config.toml: {"agent": {"model": ...}, ...}
    pub settings: BTreeMap<String, Map<String, Value>>,
}

impl Default for Gateway {
    fn default() -> Self {
        Gateway {
            name: String::new(),
            kind: "telegram".to_string(),
            enabled: true,
            allowed: Vec::new(),
            home: None,
            groups: Vec::new(),
            group_mode: "mention".to_string(),
            group_modes: BTreeMap::new(),
            settings: BTreeMap::new(),
        }
    }
}

impl Gateway {
    pub fn new(name: impl Into<String>) -> Gateway {
        Gateway {
            name: name.into(),
            ..Default::default()
        }
    }

    /// Every constructor (a parsed file, `gateway start`, a test) ends up with the same shape.
    /// Python did this in `__post_init__`; a plain struct literal needs [`Gateway::normalize`]
    /// and every writer in this module already applies it.
    pub fn normalize(mut self) -> Gateway {
        self.allowed = self
            .allowed
            .iter()
            .map(|user| user_id(user))
            .filter(|user| !user.is_empty())
            .collect();
        self.home = self
            .home
            .as_deref()
            .map(chat_id)
            .filter(|home| !home.is_empty());
        self.groups = self
            .groups
            .iter()
            .map(|group| chat_id(group))
            .filter(|group| !group.is_empty())
            .collect();
        self.group_modes = self
            .group_modes
            .iter()
            .map(|(chat, mode)| (chat_id(chat), mode.to_lowercase()))
            .filter(|(chat, mode)| !chat.is_empty() && GROUP_MODES.contains(&mode.as_str()))
            .collect();
        self
    }

    pub fn implemented(&self) -> bool {
        IMPLEMENTED.contains(&self.kind.as_str())
    }

    /// The .env key for this gateway's credential.
    pub fn token_var(&self) -> String {
        if self.name == "telegram" {
            return "TELEGRAM_BOT_TOKEN".to_string();
        }
        format!(
            "OMPWIRE_GATEWAY_{}_TOKEN",
            self.name.to_uppercase().replace('-', "_")
        )
    }

    pub fn unit(&self) -> String {
        crate::service::unit_name(&self.name)
    }
}

/// The old single definitions file, read only to migrate from it.
pub fn gateways_file() -> PathBuf {
    paths::legacy_gateways_file()
}

pub fn gateways_dir() -> PathBuf {
    paths::gateways_dir()
}

pub fn gateway_file(name: &str) -> PathBuf {
    gateways_dir().join(name).join("gateway.toml")
}

pub fn env_file(name: &str) -> PathBuf {
    gateways_dir().join(name).join(".env")
}

/// One allow-list entry as text: digits only, so "+62 812-2227" and 628122227 match.
pub fn user_id(value: &str) -> String {
    value.chars().filter(char::is_ascii_digit).collect()
}

/// `str(value or "")` from a config file, then [`user_id`].
pub fn user_id_value(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::Bool(false)) => String::new(),
        Some(Value::String(text)) => user_id(text),
        Some(other) => user_id(&config::value_text(other)),
    }
}

/// A chat a gateway sends to or listens in: a person, a Telegram group or channel (a
/// negative id, -100...), or a WhatsApp group (...@g.us). The sign and the server are kept.
pub fn chat_id(value: &str) -> String {
    let text = value.trim();
    if text.contains('@') {
        return text.to_string();
    }
    let digits = user_id(text);
    if !digits.is_empty() && text.starts_with('-') {
        format!("-{digits}")
    } else {
        digits
    }
}

fn chat_id_value(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::Bool(false)) => String::new(),
        Some(Value::String(text)) => chat_id(text),
        Some(other) => chat_id(&config::value_text(other)),
    }
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items.iter().map(config::value_text).collect(),
        Some(Value::Null) | None | Some(Value::Bool(false)) => Vec::new(),
        Some(other) => vec![config::value_text(other)],
    }
}

fn parse(data: &Map<String, Value>) -> Vec<Gateway> {
    let mut found: Vec<Gateway> = Vec::new();
    let Some(Value::Object(table)) = data.get("gateway") else {
        return found;
    };
    for (name, raw) in table {
        let Some(raw) = raw.as_object() else { continue };
        let mode = raw
            .get("group_mode")
            .map(config::value_text)
            .unwrap_or_else(|| "mention".into())
            .to_lowercase();
        let settings = OWN_SECTIONS
            .iter()
            .filter_map(|section| match raw.get(*section) {
                Some(Value::Object(values)) if !values.is_empty() => {
                    Some((section.to_string(), values.clone()))
                }
                _ => None,
            })
            .collect();
        let modes = match raw.get("group_modes") {
            Some(Value::Object(modes)) => modes
                .iter()
                .map(|(chat, mode)| (chat.clone(), config::value_text(mode)))
                .collect(),
            _ => BTreeMap::new(),
        };
        let kind = raw
            .get("type")
            .filter(|value| config::truthy(value))
            .or_else(|| raw.get("kind").filter(|value| config::truthy(value)))
            .map(config::value_text)
            .unwrap_or_else(|| "telegram".into())
            .to_lowercase();
        found.push(
            Gateway {
                name: name.clone(),
                kind,
                enabled: raw.get("enabled").map(config::truthy).unwrap_or(true),
                allowed: string_list(raw.get("allowed_users")),
                home: Some(chat_id_value(raw.get("home_channel"))),
                groups: string_list(raw.get("groups")),
                group_mode: if GROUP_MODES.contains(&mode.as_str()) {
                    mode
                } else {
                    "mention".into()
                },
                group_modes: modes,
                settings,
            }
            .normalize(),
        );
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

fn read_file(path: &Path) -> Result<Vec<Gateway>> {
    let text = std::fs::read_to_string(path)
        .map_err(|exc| GatewayError(format!("{} is not readable TOML: {exc}", path.display())))?;
    let data = config::parse_toml(&text)
        .map_err(|exc| GatewayError(format!("{} is not readable TOML: {exc}", path.display())))?;
    Ok(parse(&data))
}

fn sorted_dirs(root: &Path) -> Vec<PathBuf> {
    let mut items: Vec<PathBuf> = std::fs::read_dir(root)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_dir())
                .collect()
        })
        .unwrap_or_default();
    items.sort();
    items
}

/// Every configured gateway: one directory each, or the gateways.toml of a v0.14 install that
/// has not been migrated yet.
pub fn load() -> Result<Vec<Gateway>> {
    let root = gateways_dir();
    let mut found: Vec<Gateway> = Vec::new();
    if root.is_dir() {
        for directory in sorted_dirs(&root) {
            let Some(name) = directory
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
            else {
                continue;
            };
            if !directory.join("gateway.toml").is_file() {
                continue;
            }
            found.extend(
                read_file(&directory.join("gateway.toml"))?
                    .into_iter()
                    .filter(|item| item.name == name),
            );
        }
    }
    if !found.is_empty() {
        found.sort_by(|a, b| a.name.cmp(&b.name));
        return Ok(found);
    }
    let legacy = gateways_file();
    if legacy.is_file() {
        return read_file(&legacy);
    }
    Ok(Vec::new())
}

/// The TOML one definitions file holds, exactly as `render` writes it.
pub fn render(items: &[Gateway]) -> String {
    let mut lines: Vec<String> = vec![
        "# Written by `ompwire gateway`.".to_string(),
        "# The credential stays in the .env next to this file.".to_string(),
        String::new(),
    ];
    for item in items {
        let item = item.clone().normalize();
        lines.push(format!("[gateway.{}]", item.name));
        lines.push(format!("type = \"{}\"", item.kind));
        lines.push(format!(
            "enabled = {}",
            if item.enabled { "true" } else { "false" }
        ));
        // numbers stay numbers in the file, so a hand-edited v0.14 file keeps its shape
        lines.push(format!("allowed_users = [{}]", item.allowed.join(", ")));
        if let Some(home) = &item.home {
            lines.push(format!(
                "home_channel = {}",
                if home.contains('@') {
                    toml_value(&Value::String(home.clone()))
                } else {
                    home.clone()
                }
            ));
        }
        lines.push(format!(
            "groups = [{}]",
            item.groups
                .iter()
                .map(|group| toml_value(&Value::String(group.clone())))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        lines.push(format!("group_mode = \"{}\"", item.group_mode));
        if !item.group_modes.is_empty() {
            let body = item
                .group_modes
                .iter()
                .map(|(chat, mode)| {
                    format!(
                        "{} = {}",
                        toml_value(&Value::String(chat.clone())),
                        toml_value(&Value::String(mode.clone()))
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!("group_modes = {{ {body} }}"));
        }
        lines.push(String::new());
        for section in OWN_SECTIONS {
            let Some(values) = item.settings.get(section) else {
                continue;
            };
            if values.is_empty() {
                continue;
            }
            lines.push(format!("[gateway.{}.{section}]", item.name));
            lines.extend(
                values
                    .iter()
                    .map(|(key, value)| format!("{key} = {}", toml_value(value))),
            );
            lines.push(String::new());
        }
    }
    lines.join("\n")
}

fn toml_value(value: &Value) -> String {
    match value {
        Value::Bool(true) => "true".into(),
        Value::Bool(false) => "false".into(),
        Value::Number(number) => match number.as_i64() {
            Some(integer) => integer.to_string(),
            None => config::python_float(number.as_f64().unwrap_or_default()),
        },
        Value::Array(items) => {
            format!(
                "[{}]",
                items.iter().map(toml_value).collect::<Vec<_>>().join(", ")
            )
        }
        other => {
            let text = config::value_text(other)
                .replace('\\', "\\\\")
                .replace('"', "\\\"");
            format!("\"{text}\"")
        }
    }
}

/// Where one gateway keeps its runtime state: sessions, chat overrides, log, lock, beside its
/// gateway.toml. Two bots never share a session, a /reasoning toggle or a log line.
pub fn state_dir(name: &str) -> PathBuf {
    gateways_dir().join(name)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeenChat {
    pub title: String,
    pub kind: String,
}

/// Note a group or channel this gateway was added to or heard from, so `gateway update` can
/// offer it by name instead of asking for an id nobody has at hand. True when it is new or its
/// title changed. Written by the running transport, read by the CLI.
pub fn remember_chat(name: &str, chat: &str, title: &str, kind: &str) -> bool {
    let chat = chat_id(chat);
    if chat.is_empty() {
        return false;
    }
    let path = state_dir(name).join(SEEN_NAME);
    let mut seen = seen_chats(name);
    let known = seen.get(&chat).cloned().unwrap_or_default();
    // a message carries no title on WhatsApp; it must not erase the one the group list gave
    let entry = SeenChat {
        title: if title.is_empty() {
            known.title.clone()
        } else {
            title.to_string()
        },
        kind: kind.to_string(),
    };
    if known == entry {
        return false;
    }
    seen.insert(chat, entry);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("tmp");
    let _ = std::fs::write(&tmp, seen_json(&seen));
    let _ = std::fs::rename(&tmp, &path);
    true
}

fn seen_json(seen: &BTreeMap<String, SeenChat>) -> String {
    let sorted: BTreeMap<String, BTreeMap<String, String>> = seen
        .iter()
        .map(|(chat, entry)| {
            (
                chat.clone(),
                BTreeMap::from([
                    ("kind".to_string(), entry.kind.clone()),
                    ("title".to_string(), entry.title.clone()),
                ]),
            )
        })
        .collect();
    format!(
        "{}\n",
        serde_json::to_string_pretty(&sorted).unwrap_or_else(|_| "{}".into())
    )
}

/// {chat id: {"title", "kind"}} for every group or channel this gateway has seen.
pub fn seen_chats(name: &str) -> BTreeMap<String, SeenChat> {
    let text = match std::fs::read_to_string(state_dir(name).join(SEEN_NAME)) {
        Ok(text) => text,
        Err(_) => return BTreeMap::new(),
    };
    let Ok(Value::Object(data)) = serde_json::from_str::<Value>(&text) else {
        return BTreeMap::new();
    };
    data.iter()
        .filter_map(|(chat, value)| {
            let chat = chat_id(chat);
            let value = value.as_object()?;
            if chat.is_empty() {
                return None;
            }
            let read = |key: &str, default: &str| {
                value
                    .get(key)
                    .map(config::value_text)
                    .filter(|text| !text.is_empty())
                    .unwrap_or_else(|| default.to_string())
            };
            Some((
                chat,
                SeenChat {
                    title: read("title", ""),
                    kind: read("kind", "group"),
                },
            ))
        })
        .collect()
}

/// Every session store on this machine as (owner, path): the CLI's, then each gateway's.
pub fn stores(config: Option<&Config>) -> Result<Vec<(String, PathBuf)>> {
    let shared = match config {
        Some(config) => config.clone(),
        None => config::load(LoadOptions::default())?,
    };
    let mut found = vec![(
        "cli".to_string(),
        paths::expand(shared.str("session", "store", "")),
    )];
    for item in load()? {
        let store = item
            .settings
            .get("session")
            .and_then(|values| values.get("store"))
            .map(config::value_text)
            .filter(|store| !store.is_empty())
            .map(paths::expand)
            .unwrap_or_else(|| state_dir(&item.name).join("sessions.db"));
        found.push((item.name.clone(), store));
    }
    Ok(found)
}

/// The full config one gateway runs with: shared config.toml, then its own settings, then its
/// own chat overrides, with its own session store and log.
pub fn config_for(gateway: &Gateway, explicit: Option<&Path>) -> Result<Config> {
    let gateway = gateway.clone().normalize();
    let home = state_dir(&gateway.name);
    let mut layer: Map<String, Value> = gateway
        .settings
        .iter()
        .map(|(section, values)| (section.clone(), Value::Object(values.clone())))
        .collect();
    let session = layer
        .entry("session".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if let Value::Object(session) = session {
        session
            .entry("store".to_string())
            .or_insert_with(|| json!(home.join("sessions.db").to_string_lossy()));
    }
    let mut config = config::load(LoadOptions {
        explicit: explicit.map(Path::to_path_buf),
        layer: Some(layer),
        overrides_path: Some(home.join("overrides.json")),
        ..Default::default()
    })?;
    if !config.str("logging", "file", "").is_empty() {
        config.set(
            "logging",
            "file",
            json!(home.join(LOG_NAME).to_string_lossy()),
        );
    }
    Ok(apply(config, &gateway))
}

/// Write each gateway to its own directory; a gateway missing from `items` loses its file.
pub fn save(items: &[Gateway]) -> Result<PathBuf> {
    let root = gateways_dir();
    let keep: Vec<String> = items.iter().map(|item| item.name.clone()).collect();
    for item in items {
        let target = gateway_file(&item.name);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&target, render(std::slice::from_ref(item)))?;
    }
    if root.is_dir() {
        for directory in sorted_dirs(&root) {
            let Some(name) = directory
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
            else {
                continue;
            };
            let target = directory.join("gateway.toml");
            if target.is_file() && !keep.contains(&name) {
                let _ = std::fs::remove_file(&target);
                prune(&directory);
            }
        }
    }
    Ok(root)
}

/// Remove a gateway directory once nothing is left in it.
fn prune(directory: &Path) {
    let _ = std::fs::remove_dir(directory);
}

pub fn validate_name(name: &str) -> Result<String> {
    let value = name.trim().to_lowercase();
    if !NAME_RE.is_match(&value) {
        return Err(GatewayError(format!(
            "invalid gateway name {name:?}: use lowercase letters, digits and dashes, starting with a letter"
        )));
    }
    Ok(value)
}

pub fn add(name: &str) -> Result<Gateway> {
    add_with(name, "telegram", &[], None, true)
}

pub fn add_with(
    name: &str,
    kind: &str,
    allowed: &[String],
    home: Option<&str>,
    enabled: bool,
) -> Result<Gateway> {
    let name = validate_name(name)?;
    let kind = kind.trim().to_lowercase();
    if !KINDS.contains(&kind.as_str()) {
        return Err(GatewayError(format!(
            "unknown gateway type {kind:?}; known types: {}",
            KINDS.join(", ")
        )));
    }
    let items = load()?;
    if items.iter().any(|item| item.name == name) {
        return Err(GatewayError(format!(
            "a gateway named {name:?} already exists"
        )));
    }
    let home = home.map(user_id).filter(|home| !home.is_empty());
    let gateway = Gateway {
        name,
        kind,
        enabled,
        allowed: allowed.to_vec(),
        home,
        ..Default::default()
    }
    .normalize();
    save(&[items, vec![gateway.clone()]].concat())?;
    Ok(gateway)
}

pub fn remove(name: &str) -> Result<Gateway> {
    let items = load()?;
    let keep: Vec<Gateway> = items
        .iter()
        .filter(|item| item.name != name)
        .cloned()
        .collect();
    if keep.len() == items.len() {
        return Err(GatewayError(format!("no gateway named {name:?}")));
    }
    save(&keep)?;
    items
        .into_iter()
        .find(|item| item.name == name)
        .ok_or_else(|| GatewayError(format!("no gateway named {name:?}")))
}

pub fn get(name: &str) -> Result<Gateway> {
    let items = load()?;
    if let Some(found) = items.iter().find(|item| item.name == name) {
        return Ok(found.clone());
    }
    let known = if items.is_empty() {
        "none configured".to_string()
    } else {
        items
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    Err(GatewayError(format!(
        "no gateway named {name:?} (configured: {known})"
    )))
}

/// The gateway a command should act on: the named one, or the only one there is.
pub fn selected(config: Option<&Config>, name: &str) -> Result<Gateway> {
    let _ = config;
    let items = load()?;
    if !name.is_empty() {
        if let Some(found) = items.iter().find(|item| item.name == name) {
            return Ok(found.clone());
        }
        let known = if items.is_empty() {
            "none configured".to_string()
        } else {
            items
                .iter()
                .map(|item| item.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        return Err(GatewayError(format!(
            "no gateway named {name:?} (configured: {known})"
        )));
    }
    if items.is_empty() {
        return Err(GatewayError(
            "no gateway configured. Run `ompwire gateway start` first.".into(),
        ));
    }
    if items.len() == 1 {
        return Ok(items[0].clone());
    }
    let names = items
        .iter()
        .map(|item| item.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    Err(GatewayError(format!(
        "several gateways are configured ({names}); name one"
    )))
}

// ------------------------------------------------------------------ credentials

fn shared_env_file() -> PathBuf {
    paths::env_file()
}

pub fn read_env_file() -> BTreeMap<String, String> {
    read_env(&shared_env_file())
}

pub fn read_env(path: &Path) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    if !path.is_file() {
        return values;
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return values;
    };
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || !line.contains('=') {
            continue;
        }
        let (key, value) = line.split_once('=').unwrap();
        values.insert(
            key.trim().to_string(),
            value
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .to_string(),
        );
    }
    values
}

/// This gateway's credential: the environment wins, then its own .env. The shared .env of an
/// older install is read only by [`migrate`], which every `gateway` command runs first.
pub fn token(gateway: &Gateway) -> String {
    let name = gateway.token_var();
    if let Ok(value) = std::env::var(&name)
        && !value.is_empty()
    {
        return value;
    }
    read_env(&env_file(&gateway.name))
        .get(&name)
        .cloned()
        .unwrap_or_default()
}

/// Write this gateway's credential into its own .env, leaving any other keys alone.
pub fn set_token(gateway: &Gateway, value: &str) -> Result<PathBuf> {
    let path = env_file(&gateway.name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let key = gateway.token_var();
    let mut lines: Vec<String> = Vec::new();
    let mut replaced = false;
    if path.is_file() {
        for raw in std::fs::read_to_string(&path).unwrap_or_default().lines() {
            if raw.trim().starts_with(&format!("{key}=")) {
                lines.push(format!("{key}={value}"));
                replaced = true;
            } else {
                lines.push(raw.to_string());
            }
        }
    }
    if !replaced {
        lines.push(format!("{key}={value}"));
    }
    let body = format!("{}\n", lines.join("\n").trim_end_matches('\n'));
    std::fs::write(&path, body)?;
    set_mode(&path, 0o600)?;
    Ok(path)
}

fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn drop_key(path: &Path, key: &str) -> bool {
    if !path.is_file() {
        return false;
    }
    let lines: Vec<String> = std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    let kept: Vec<&String> = lines
        .iter()
        .filter(|raw| !raw.trim().starts_with(&format!("{key}=")))
        .collect();
    if kept.len() == lines.len() {
        return false;
    }
    let body = if kept.is_empty() {
        String::new()
    } else {
        format!(
            "{}\n",
            kept.iter()
                .map(|line| line.as_str())
                .collect::<Vec<_>>()
                .join("\n")
                .trim_end_matches('\n')
        )
    };
    let _ = std::fs::write(path, body);
    let _ = set_mode(path, 0o600);
    true
}

/// Remove this gateway's credential. Its own .env goes when nothing else is left in it, and the
/// gateway's config directory with it when that is empty too.
pub fn unset_token(gateway: &Gateway) -> Result<bool> {
    let key = gateway.token_var();
    let own = env_file(&gateway.name);
    let removed = drop_key(&own, &key);
    if own.is_file() && read_env(&own).is_empty() {
        let _ = std::fs::remove_file(&own);
    }
    if let Some(parent) = own.parent() {
        prune(parent);
    }
    Ok(removed)
}

// ------------------------------------------------------------------ migration

/// Move an install from the old layout; returns one line per thing moved.
///
/// Definitions and credentials move whenever this runs: a running gateway already holds its
/// credential in its environment, and [`token`] still finds a credential in either place. State
/// moves only for `state_for`, the gateway about to start, and only while nothing holds its old
/// lock, so no running process is writing the files being moved. Safe to run again.
pub fn migrate(state_for: &str) -> Vec<String> {
    let mut moved: Vec<String> = Vec::new();
    moved.extend(adopt_telegram_block());
    let legacy = gateways_file();
    if legacy.is_file()
        && !has_gateway_files()
        && let Ok(items) = read_file(&legacy)
        && !items.is_empty()
    {
        let _ = save(&items);
        let _ = std::fs::rename(&legacy, legacy.with_file_name("gateways.toml.migrated"));
        moved.push(format!(
            "definitions: {} -> {}/<name>/gateway.toml",
            legacy.display(),
            gateways_dir().display()
        ));
    }
    let shared = read_env_file();
    let mut took = false;
    for item in load().unwrap_or_default() {
        let key = item.token_var();
        if let Some(value) = shared.get(&key)
            && read_env(&env_file(&item.name))
                .get(&key)
                .is_none_or(String::is_empty)
        {
            let value = value.clone();
            let _ = set_token(&item, &value);
            drop_key(&shared_env_file(), &key);
            moved.push(format!(
                "credential {key}: shared .env -> {}",
                env_file(&item.name).display()
            ));
            took = true;
        }
    }
    moved.extend(retire_shared_env(took));

    let root = paths::state_dir();
    let old_store = root.join("sessions.db");
    if old_store.is_file() {
        moved.extend(copy_cli_rows(
            &old_store,
            &root.join("cli").join("sessions.db"),
        ));
    }
    if state_for == "telegram" && old_store.is_file() {
        moved.extend(move_root_state(&root));
    }
    if !state_for.is_empty() {
        let old_lock = root.join(format!("serve-{state_for}.lock"));
        if old_lock.is_file() && !held(&old_lock) {
            let _ = std::fs::remove_file(&old_lock);
        }
    }
    moved
}

fn has_gateway_files() -> bool {
    sorted_dirs(&gateways_dir())
        .iter()
        .any(|directory| directory.join("gateway.toml").is_file())
}

fn has_sessions(store: &Path) -> bool {
    if !store.is_file() {
        return false;
    }
    let Ok(connection) = rusqlite::Connection::open(store) else {
        return true;
    };
    for table in ["sessions", "inflight"] {
        let query = format!("SELECT 1 FROM {table} LIMIT 1");
        match connection.query_row(&query, [], |_| Ok(())) {
            Ok(()) => return true,
            Err(rusqlite::Error::QueryReturnedNoRows) => {}
            Err(_) => return true, // unreadable: do not overwrite it
        }
    }
    false
}

/// The shared .env held every bot's token. Once each gateway has its own, nothing reads it:
/// delete it when only comments are left, and say once what is still in it otherwise.
fn retire_shared_env(announce: bool) -> Vec<String> {
    let path = shared_env_file();
    if !path.is_file() {
        return Vec::new();
    }
    let left = read_env_file();
    if !left.is_empty() {
        if !announce {
            return Vec::new();
        }
        let keys = left.keys().cloned().collect::<Vec<_>>().join(", ");
        return vec![format!(
            "note: {} still holds {keys}; nothing reads it any more",
            path.display()
        )];
    }
    let _ = std::fs::remove_file(&path);
    vec![format!(
        "removed {}: every credential now lives in its gateway's folder",
        path.display()
    )]
}

/// Before gateways.toml (v0.9), the one bot lived in config.toml's [telegram] block and its
/// token in TELEGRAM_BOT_TOKEN, and v0.14 still read that as a gateway named `telegram`. Turn it
/// into a gateway directory once, when no gateway is defined any other way.
fn adopt_telegram_block() -> Vec<String> {
    if has_gateway_files() || gateways_file().is_file() {
        return Vec::new();
    }
    let config_file = paths::config_file();
    let Ok(text) = std::fs::read_to_string(&config_file) else {
        return Vec::new();
    };
    let Ok(data) = config::parse_toml(&text) else {
        return Vec::new();
    };
    let Some(Value::Object(block)) = data.get("telegram") else {
        return Vec::new();
    };
    let allowed: Vec<String> = string_list(block.get("allowed_users"))
        .iter()
        .map(|user| user_id(user))
        .filter(|user| !user.is_empty())
        .collect();
    let has_token = std::env::var("TELEGRAM_BOT_TOKEN")
        .map(|value| !value.is_empty())
        .unwrap_or(false)
        || read_env_file().contains_key("TELEGRAM_BOT_TOKEN");
    if allowed.is_empty() && !has_token {
        return Vec::new();
    }
    let home = user_id_value(block.get("home_channel"));
    let _ = save(&[Gateway {
        name: "telegram".to_string(),
        kind: "telegram".to_string(),
        allowed,
        home: if home.is_empty() { None } else { Some(home) },
        ..Default::default()
    }]);
    vec![format!(
        "definitions: [telegram] in {} -> {}",
        config_file.display(),
        gateway_file("telegram").display()
    )]
}

fn held(lock: &Path) -> bool {
    crate::lock::holder(Some(lock)).is_some()
}

/// The first gateway kept its state at the root of the state directory.
fn move_root_state(root: &Path) -> Vec<String> {
    let target = state_dir("telegram");
    if held(&root.join("serve-telegram.lock")) || has_sessions(&target.join("sessions.db")) {
        return Vec::new();
    }
    let store = target.join("sessions.db");
    if store.exists() {
        let _ = std::fs::remove_file(&store); // an empty store something opened before the move
    }
    let _ = std::fs::create_dir_all(&target);
    let mut names = vec![
        "sessions.db".to_string(),
        "sessions.db-journal".to_string(),
        "overrides.json".to_string(),
        LOG_NAME.to_string(),
    ];
    names.extend((1..10).map(|index| format!("{LOG_NAME}.{index}")));
    let mut moved = Vec::new();
    for name in names {
        let source = root.join(&name);
        if source.is_file() {
            let destination = target.join(&name);
            if std::fs::rename(&source, &destination).is_ok() {
                moved.push(format!(
                    "state: {} -> {}",
                    source.display(),
                    destination.display()
                ));
            }
        }
    }
    moved
}

/// `ompwire chat` kept its sessions in the same store; copy its rows to its own, once.
fn copy_cli_rows(old_store: &Path, cli_store: &Path) -> Vec<String> {
    if cli_store.exists() {
        return Vec::new();
    }
    if let Some(parent) = cli_store.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // the destination's schema
    let _ = crate::store::SessionStore::open(cli_store);
    let Ok(source) = rusqlite::Connection::open(old_store) else {
        return Vec::new();
    };
    let Ok(target) = rusqlite::Connection::open(cli_store) else {
        return Vec::new();
    };
    let mut copied = 0usize;
    for table in ["sessions", "prefs"] {
        let Ok(mut statement) = source.prepare(&format!("PRAGMA table_info({table})")) else {
            continue;
        };
        let Ok(columns) = statement.query_map([], |row| row.get::<_, String>(1)) else {
            continue;
        };
        let columns: Vec<String> = columns.flatten().collect();
        if columns.is_empty() {
            continue;
        }
        let names = columns.join(", ");
        let marks = vec!["?"; columns.len()].join(", ");
        let Ok(mut select) = source.prepare(&format!(
            "SELECT {names} FROM {table} WHERE key LIKE 'cli:%'"
        )) else {
            continue;
        };
        let Ok(rows) = select.query_map([], |row| {
            let mut values: Vec<rusqlite::types::Value> = Vec::new();
            for index in 0..columns.len() {
                values.push(row.get::<_, rusqlite::types::Value>(index)?);
            }
            Ok(values)
        }) else {
            continue;
        };
        let rows: Vec<Vec<rusqlite::types::Value>> = rows.flatten().collect();
        if rows.is_empty() {
            continue;
        }
        let Ok(mut insert) = target.prepare(&format!(
            "INSERT OR IGNORE INTO {table} ({names}) VALUES ({marks})"
        )) else {
            continue;
        };
        for row in &rows {
            let params: Vec<&dyn rusqlite::ToSql> = row
                .iter()
                .map(|value| value as &dyn rusqlite::ToSql)
                .collect();
            let _ = insert.execute(params.as_slice());
        }
        copied += rows.len();
    }
    drop(target);
    drop(source);
    if copied > 0 {
        vec![format!(
            "cli sessions: {copied} row(s) -> {}",
            cli_store.display()
        )]
    } else {
        Vec::new()
    }
}

/// Put this gateway's identity in the config its transport reads, under `[gateway]` whatever the
/// platform: a transport reads its credential and allow list from there, and keeps its own
/// platform section (`[telegram]`) for settings that only make sense on that platform.
pub fn apply(mut config: Config, gateway: &Gateway) -> Config {
    let gateway = gateway.clone().normalize();
    let credential = token(&gateway);
    config.data.insert(
        "gateway".to_string(),
        json!({
            "name": gateway.name,
            "type": gateway.kind,
            "credential": credential,
            "allowed_users": gateway.allowed,
            "home_channel": gateway.home,
            "groups": gateway.groups,
            "group_mode": gateway.group_mode,
            "group_modes": gateway.group_modes,
        }),
    );
    config
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;

    fn write(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, body).unwrap();
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    fn install_layout(sb: &Sandbox) -> PathBuf {
        let state = paths::config_dir();
        std::fs::create_dir_all(&state).unwrap();
        write(
            &state.join("gateways.toml"),
            "[gateway.telegram]\ntype = \"telegram\"\nallowed_users = [1]\n\n\
             [gateway.work]\ntype = \"telegram\"\nallowed_users = [2]\n\n\
             [gateway.work.agent]\nmodel = \"w/m\"\n",
        );
        write(
            &state.join(".env"),
            "# a comment\nTELEGRAM_BOT_TOKEN=1:main\nOMPWIRE_GATEWAY_WORK_TOKEN=2:work\nOTHER=keep\n",
        );
        let store = rusqlite::Connection::open(state.join("sessions.db")).unwrap();
        store
            .execute_batch(
                "CREATE TABLE sessions (key TEXT PRIMARY KEY, session_id TEXT NOT NULL, cwd TEXT NOT NULL, \
                 model TEXT NOT NULL DEFAULT '', mode TEXT NOT NULL DEFAULT '', created_at REAL NOT NULL, \
                 updated_at REAL NOT NULL);
                 CREATE TABLE prefs (key TEXT NOT NULL, name TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY (key, name));
                 CREATE TABLE inflight (key TEXT PRIMARY KEY, prompt TEXT NOT NULL, resumes INTEGER NOT NULL DEFAULT 0, \
                 started_at REAL NOT NULL);
                 INSERT INTO sessions (key, session_id, cwd, created_at, updated_at) VALUES ('tg:7', 'main-session', '/home', 1, 1);
                 INSERT INTO sessions (key, session_id, cwd, created_at, updated_at) VALUES ('cli:/repo', 'cli-session', '/repo', 1, 1);
                 INSERT INTO inflight (key, prompt, started_at) VALUES ('tg:7', 'unfinished prompt', 1);",
            )
            .unwrap();
        drop(store);
        write(
            &state.join("overrides.json"),
            r#"{"stream": {"show_reasoning": true}}"#,
        );
        write(&state.join("ompwire.log"), "old log\n");
        let _ = sb;
        state
    }

    #[test]
    fn add_writes_one_directory_per_gateway() {
        let _sb = Sandbox::new();
        add_with(
            "telegram",
            "telegram",
            &["42".to_string()],
            Some("42"),
            true,
        )
        .unwrap();
        add_with("telegram-2", "telegram", &["7".to_string()], None, true).unwrap();

        let first = read(&gateways_dir().join("telegram/gateway.toml"));
        let second = read(&gateways_dir().join("telegram-2/gateway.toml"));
        let first = config::parse_toml(&first).unwrap();
        let second = config::parse_toml(&second).unwrap();
        let gateway = first["gateway"].as_object().unwrap();
        assert_eq!(gateway["telegram"]["allowed_users"], json!([42]));
        assert_eq!(gateway["telegram"]["home_channel"], json!(42));
        assert!(gateway.get("telegram-2").is_none());
        assert_eq!(second["gateway"]["telegram-2"]["enabled"], json!(true));
    }

    #[test]
    fn load_round_trips() {
        let _sb = Sandbox::new();
        add_with(
            "telegram",
            "telegram",
            &["42".to_string(), "43".to_string()],
            Some("42"),
            true,
        )
        .unwrap();
        let items = load().unwrap();
        assert_eq!(
            items.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
            ["telegram"]
        );
        assert_eq!(items[0].allowed, ["42", "43"]);
        assert_eq!(items[0].home.as_deref(), Some("42"));
        assert_eq!(items[0].kind, "telegram");
    }

    #[test]
    fn a_duplicate_name_is_refused() {
        let _sb = Sandbox::new();
        add("telegram").unwrap();
        let error = add("telegram").unwrap_err();
        assert!(error.to_string().contains("already exists"));
    }

    #[test]
    fn an_unknown_type_is_refused() {
        let _sb = Sandbox::new();
        let error = add_with("signal", "signal", &[], None, true).unwrap_err();
        assert!(error.to_string().contains("unknown gateway type"));
    }

    #[test]
    fn names_are_restricted_to_something_a_unit_file_can_hold() {
        let _sb = Sandbox::new();
        for bad in ["Telegram Bot", "-x", "a", "with/slash", ""] {
            assert!(validate_name(bad).is_err(), "{bad:?} was accepted");
        }
        assert_eq!(validate_name("Telegram-2").unwrap(), "telegram-2");
    }

    #[test]
    fn remove_reports_a_missing_name() {
        let _sb = Sandbox::new();
        add("telegram").unwrap();
        assert_eq!(remove("telegram").unwrap().name, "telegram");
        assert!(
            remove("telegram")
                .unwrap_err()
                .to_string()
                .contains("no gateway named")
        );
    }

    #[test]
    fn a_whatsapp_gateway_keeps_its_groups_and_mode() {
        let _sb = Sandbox::new();
        save(&[Gateway {
            groups: vec!["120363@g.us".into()],
            group_mode: "all".into(),
            allowed: vec!["+62 812-2227".into()],
            ..Gateway::new("wa")
        }
        .normalize()])
        .unwrap();
        let item = get("wa").unwrap();
        assert_eq!(item.allowed, ["628122227"]); // a typed number matches what WhatsApp reports
        assert_eq!(item.groups, ["120363@g.us"]);
        assert_eq!(item.group_mode, "all");
    }

    #[test]
    fn a_telegram_gateway_keeps_its_signed_chats_and_their_own_modes() {
        let _sb = Sandbox::new();
        let item = Gateway {
            allowed: vec!["7".into()],
            home: Some("-1001234".into()),
            groups: vec!["-1001234".into(), "-1005678".into()],
            group_mode: "mention".into(),
            group_modes: BTreeMap::from([("-1005678".to_string(), "all".to_string())]),
            ..Gateway::new("tg")
        };
        save(&[item]).unwrap();
        let item = get("tg").unwrap();
        assert_eq!(item.home.as_deref(), Some("-1001234"));
        assert_eq!(item.groups, ["-1001234", "-1005678"]);
        assert_eq!(item.group_mode, "mention");
        assert_eq!(
            item.group_modes.get("-1005678").map(String::as_str),
            Some("all")
        );
    }

    #[test]
    fn an_unknown_group_mode_falls_back_to_mention() {
        let _sb = Sandbox::new();
        write(
            &gateways_dir().join("wa/gateway.toml"),
            "[gateway.wa]\ntype = \"whatsapp\"\nallowed_users = [1]\ngroup_mode = \"loud\"\n",
        );
        assert_eq!(get("wa").unwrap().group_mode, "mention");
    }

    #[test]
    fn selecting_by_name() {
        let _sb = Sandbox::new();
        add("telegram").unwrap();
        add("second").unwrap();
        assert_eq!(selected(None, "second").unwrap().name, "second");
    }

    #[test]
    fn one_gateway_needs_no_name() {
        let _sb = Sandbox::new();
        add("telegram").unwrap();
        assert_eq!(selected(None, "").unwrap().name, "telegram");
    }

    #[test]
    fn two_gateways_require_a_name() {
        let _sb = Sandbox::new();
        add("telegram").unwrap();
        add("second").unwrap();
        assert!(
            selected(None, "")
                .unwrap_err()
                .to_string()
                .contains("name one")
        );
    }

    #[test]
    fn no_gateway_says_what_to_run() {
        let _sb = Sandbox::new();
        assert!(
            selected(None, "")
                .unwrap_err()
                .to_string()
                .contains("gateway start")
        );
    }

    #[test]
    fn an_unknown_name_lists_what_exists() {
        let _sb = Sandbox::new();
        add("telegram").unwrap();
        assert!(
            get("nope")
                .unwrap_err()
                .to_string()
                .contains("configured: telegram")
        );
    }

    #[test]
    fn the_telegram_gateway_keeps_the_old_env_key() {
        let _sb = Sandbox::new();
        assert_eq!(Gateway::new("telegram").token_var(), "TELEGRAM_BOT_TOKEN");
    }

    #[test]
    fn other_gateways_get_their_own_key() {
        let _sb = Sandbox::new();
        assert_eq!(
            Gateway::new("telegram-2").token_var(),
            "OMPWIRE_GATEWAY_TELEGRAM_2_TOKEN"
        );
    }

    #[test]
    fn set_token_only_touches_its_own_line() {
        let _sb = Sandbox::new();
        let own = env_file("telegram");
        write(&own, "OTHER=keep\nTELEGRAM_BOT_TOKEN=old\n");
        let path = set_token(&Gateway::new("telegram"), "new").unwrap();
        assert_eq!(path, own);
        let text = read(&path);
        assert!(text.contains("OTHER=keep"));
        assert!(text.contains("TELEGRAM_BOT_TOKEN=new"));
        assert!(!text.contains("old"));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn two_gateways_do_not_share_a_credential() {
        let _sb = Sandbox::new();
        set_token(&Gateway::new("telegram"), "one").unwrap();
        set_token(&Gateway::new("telegram-2"), "two").unwrap();
        assert_eq!(token(&Gateway::new("telegram")), "one");
        assert_eq!(token(&Gateway::new("telegram-2")), "two");
    }

    #[test]
    fn the_environment_wins_over_the_file() {
        let _sb = Sandbox::new();
        set_token(&Gateway::new("telegram"), "from-file").unwrap();
        // the sandbox serialises every test that touches the machine
        unsafe { std::env::set_var("TELEGRAM_BOT_TOKEN", "from-env") };
        let value = token(&Gateway::new("telegram"));
        unsafe { std::env::remove_var("TELEGRAM_BOT_TOKEN") };
        assert_eq!(value, "from-env");
    }

    #[test]
    fn the_transport_reads_the_selected_gateway() {
        let _sb = Sandbox::new();
        set_token(&Gateway::new("telegram"), "tok").unwrap();
        let gateway = add_with(
            "telegram",
            "telegram",
            &["42".to_string()],
            Some("42"),
            true,
        )
        .unwrap();
        let config = Config {
            data: config::parse_toml("[telegram]\nbusy_message = \"queue\"\n").unwrap(),
            ..Default::default()
        };

        let config = apply(config, &gateway);

        assert_eq!(config.str("gateway", "credential", ""), "tok");
        assert_eq!(config.list("gateway", "allowed_users"), ["42"]);
        assert_eq!(config.str("gateway", "home_channel", ""), "42");
        assert_eq!(config.str("gateway", "name", ""), "telegram");
        // the platform section keeps only platform behaviour; no credential is copied into it
        assert_eq!(config.data["telegram"], json!({"busy_message": "queue"}));
    }

    #[test]
    fn migration_gives_every_gateway_its_own_files() {
        let sb = Sandbox::new();
        let state = install_layout(&sb);

        let moved = migrate("telegram");

        assert!(!moved.is_empty());
        assert_eq!(
            load()
                .unwrap()
                .iter()
                .map(|i| i.name.as_str())
                .collect::<Vec<_>>(),
            ["telegram", "work"]
        );
        assert_eq!(
            get("work").unwrap().settings["agent"]["model"],
            json!("w/m")
        );
        assert!(state.join("gateways.toml.migrated").is_file());
        assert_eq!(token(&get("telegram").unwrap()), "1:main");
        assert_eq!(token(&get("work").unwrap()), "2:work");
        assert!(!read(&state.join(".env")).contains("1:main")); // out of the shared file
        assert!(read(&state.join(".env")).contains("OTHER=keep")); // anything else stays

        let home = state.join("gateways/telegram");
        assert!(!state.join("sessions.db").exists());
        let store = rusqlite::Connection::open(home.join("sessions.db")).unwrap();
        let session: String = store
            .query_row(
                "SELECT session_id FROM sessions WHERE key = 'tg:7'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(session, "main-session");
        let prompt: String = store
            .query_row(
                "SELECT prompt FROM inflight WHERE key = 'tg:7'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(prompt, "unfinished prompt"); // resumes
        drop(store);
        assert!(home.join("overrides.json").is_file());
        assert!(home.join("ompwire.log").is_file());

        let cli = rusqlite::Connection::open(state.join("cli/sessions.db")).unwrap();
        let session: String = cli
            .query_row(
                "SELECT session_id FROM sessions WHERE key = 'cli:/repo'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(session, "cli-session");
    }

    #[test]
    fn migration_can_run_again() {
        let sb = Sandbox::new();
        install_layout(&sb);
        migrate("telegram");
        assert!(migrate("telegram").is_empty());
    }

    #[test]
    fn state_held_by_a_running_gateway_is_not_moved() {
        let sb = Sandbox::new();
        let state = install_layout(&sb);
        let lock = state.join("serve-telegram.lock");
        let handle = crate::lock::acquire(Some(&lock)).unwrap();
        migrate("telegram");
        crate::lock::release(Some(handle), Some(&lock));

        assert!(state.join("sessions.db").is_file());
        assert!(!state.join("gateways/telegram/sessions.db").exists());
        // definitions and credentials still move: they are read, not held
        assert_eq!(token(&get("telegram").unwrap()), "1:main");
    }

    #[test]
    fn a_gateway_config_points_inside_its_own_directory() {
        let sb = Sandbox::new();
        let state = install_layout(&sb);
        migrate("telegram");
        let work = config_for(&get("work").unwrap(), None).unwrap();
        let home = state.join("gateways/work");
        assert_eq!(
            work.str("session", "store", ""),
            home.join("sessions.db").display().to_string()
        );
        assert_eq!(
            work.overrides_path.as_deref(),
            Some(home.join("overrides.json").as_path())
        );
        assert_eq!(work.str("agent", "model", ""), "w/m");
    }

    #[test]
    fn removing_a_credential_removes_its_file() {
        let sb = Sandbox::new();
        install_layout(&sb);
        migrate("telegram");
        unset_token(&get("work").unwrap()).unwrap();
        assert!(!env_file("work").exists());
        assert!(gateway_file("work").is_file()); // the definition is remove()'s job
    }

    #[test]
    fn an_empty_store_at_the_target_does_not_block_the_move() {
        let sb = Sandbox::new();
        let state = install_layout(&sb);
        let target = state.join("gateways/telegram/sessions.db");
        let _ = crate::store::SessionStore::open(&target); // the schema, no rows
        migrate("telegram");
        let store = rusqlite::Connection::open(&target).unwrap();
        let session: String = store
            .query_row(
                "SELECT session_id FROM sessions WHERE key = 'tg:7'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(session, "main-session");
    }

    #[test]
    fn a_v09_telegram_block_becomes_a_gateway_on_migration() {
        // v0.14 still ran an install whose only bot was config.toml's [telegram] block.
        let _sb = Sandbox::new();
        write(
            &paths::config_file(),
            "[agent]\nmodel = \"m\"\n\n[telegram]\nallowed_users = [42]\nhome_channel = 42\n",
        );
        write(&paths::env_file(), "TELEGRAM_BOT_TOKEN=9:old\n");

        migrate("");

        let item = get("telegram").unwrap();
        assert_eq!(item.kind, "telegram");
        assert_eq!(item.allowed, ["42"]);
        assert_eq!(item.home.as_deref(), Some("42"));
        assert_eq!(token(&item), "9:old");
        assert!(migrate("").is_empty()); // once
    }

    #[test]
    fn no_telegram_block_means_no_gateway() {
        let _sb = Sandbox::new();
        write(&paths::config_file(), "[agent]\nmodel = \"m\"\n");
        migrate("");
        assert!(load().unwrap().is_empty());
    }

    #[test]
    fn a_telegram_block_with_the_token_only_in_the_environment() {
        let _sb = Sandbox::new();
        write(&paths::config_file(), "[telegram]\nallowed_users = [5]\n");
        unsafe { std::env::set_var("TELEGRAM_BOT_TOKEN", "7:env") };
        migrate("");
        let value = token(&get("telegram").unwrap());
        unsafe { std::env::remove_var("TELEGRAM_BOT_TOKEN") };

        let item = get("telegram").unwrap();
        assert_eq!(item.allowed, ["5"]);
        assert_eq!(value, "7:env");
    }

    #[test]
    fn the_shared_env_is_retired_once_it_holds_no_token() {
        let _sb = Sandbox::new();
        write(
            &gateways_file(),
            "[gateway.telegram]\ntype = \"telegram\"\n",
        );
        write(
            &paths::env_file(),
            "# Secrets for ompwire.\nTELEGRAM_BOT_TOKEN=1:a\n",
        );

        let moved = migrate("");

        assert!(!paths::env_file().exists());
        assert!(moved.iter().any(|line| line.contains("removed")));
        assert_eq!(token(&get("telegram").unwrap()), "1:a");
    }

    #[test]
    fn a_shared_env_with_other_keys_is_kept_and_named() {
        let _sb = Sandbox::new();
        write(
            &gateways_file(),
            "[gateway.telegram]\ntype = \"telegram\"\n",
        );
        write(
            &paths::env_file(),
            "TELEGRAM_BOT_TOKEN=1:a\nHONCHO_API_KEY=x\n",
        );

        let moved = migrate("");

        assert_eq!(read(&paths::env_file()).trim(), "HONCHO_API_KEY=x");
        assert!(moved.iter().any(|line| line.contains("HONCHO_API_KEY")));
    }

    #[test]
    fn a_token_left_in_the_shared_env_is_not_read() {
        // Only migrate() reads the old file: a stray key there must not become a gateway's token.
        let _sb = Sandbox::new();
        add("telegram").unwrap();
        write(&paths::env_file(), "TELEGRAM_BOT_TOKEN=stray\n");
        assert_eq!(token(&get("telegram").unwrap()), "");
    }

    #[test]
    fn settings_survive_a_save_and_reload() {
        let _sb = Sandbox::new();
        let item = Gateway {
            allowed: vec!["2".to_string()],
            settings: BTreeMap::from([
                (
                    "agent".to_string(),
                    Map::from([
                        ("model".to_string(), json!("a/b")),
                        ("cwd".to_string(), json!("/w")),
                    ]),
                ),
                (
                    "stream".to_string(),
                    Map::from([("show_reasoning".to_string(), json!(true))]),
                ),
            ]),
            ..Gateway::new("work")
        };

        save(std::slice::from_ref(&item)).expect("save");

        assert_eq!(load().expect("load")[0].settings, item.settings);
    }

    #[test]
    fn two_gateways_get_their_own_settings_and_state() {
        let _sb = Sandbox::new();
        write(
            &paths::config_file(),
            "[agent]\nmodel = \"shared/model\"\ncwd = \"/shared\"\n",
        );
        save(&[
            Gateway {
                allowed: vec!["1".to_string()],
                ..Gateway::new("telegram")
            },
            Gateway {
                allowed: vec!["2".to_string()],
                settings: BTreeMap::from([(
                    "agent".to_string(),
                    Map::from([
                        ("model".to_string(), json!("work/model")),
                        ("cwd".to_string(), json!("/work")),
                    ]),
                )]),
                ..Gateway::new("work")
            },
        ])
        .expect("save");

        let shared = config_for(&get("telegram").expect("telegram"), None).expect("shared");
        let own = config_for(&get("work").expect("work"), None).expect("own");

        // telegram follows config.toml; work overrides only what it set
        assert_eq!(shared.str("agent", "model", ""), "shared/model");
        assert_eq!(
            (own.str("agent", "model", ""), own.str("agent", "cwd", "")),
            ("work/model".to_string(), "/work".to_string())
        );
        assert_eq!(
            own.str("agent", "thinking", ""),
            shared.str("agent", "thinking", "")
        );
        // never the same session store or chat overrides, so /new or /reasoning stays in one bot
        assert_ne!(
            shared.str("session", "store", ""),
            own.str("session", "store", "")
        );
        assert_eq!(
            own.str("session", "store", ""),
            state_dir("work").join("sessions.db").display().to_string()
        );
        assert_ne!(shared.overrides_path(), own.overrides_path());
    }

    #[test]
    fn a_chat_toggle_in_one_gateway_does_not_reach_another() {
        let _sb = Sandbox::new();
        save(&[
            Gateway {
                allowed: vec!["1".to_string()],
                ..Gateway::new("telegram")
            },
            Gateway {
                allowed: vec!["2".to_string()],
                ..Gateway::new("work")
            },
        ])
        .expect("save");

        let work = config_for(&get("work").expect("work"), None).expect("work config");
        config::save_override(
            "stream",
            "show_reasoning",
            json!(true),
            Some(&work.overrides_path()),
        )
        .expect("override");

        let work = config_for(&get("work").expect("work"), None).expect("work config");
        let telegram = config_for(&get("telegram").expect("telegram"), None).expect("tg config");
        assert!(work.bool("stream", "show_reasoning", false));
        assert!(!telegram.bool("stream", "show_reasoning", false));
    }

    #[test]
    fn a_seen_chat_keeps_its_title_when_a_message_brings_none() {
        let _sb = Sandbox::new();

        assert!(remember_chat("bot", "120363001@g.us", "Family", "group"));
        assert!(!remember_chat("bot", "120363001@g.us", "", "group"));
        assert!(remember_chat("bot", "-1001", "Ops", "channel"));

        let seen = seen_chats("bot");
        assert_eq!(
            seen.get("120363001@g.us"),
            Some(&SeenChat {
                title: "Family".to_string(),
                kind: "group".to_string(),
            })
        );
        assert_eq!(
            seen.get("-1001"),
            Some(&SeenChat {
                title: "Ops".to_string(),
                kind: "channel".to_string(),
            })
        );
    }
}
