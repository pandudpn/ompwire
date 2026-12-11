//! `ompwire gateway update [NAME]`: change what an existing gateway does, on any platform.
//!
//! `start` connects a bot; `update` changes the gateway it already is: its groups and the mode it
//! answers in there, and its own settings over config.toml (model, working directory, approval
//! mode, thinking level, reasoning and activity in direct chats). Nothing here knows a platform:
//! groups come from the chats the running gateway has recorded (`gateways::seen_chats`), so a
//! group is picked by name and nobody has to fish for an id.
//!
//! Without flags it is a menu that loops until "save"; with flags it changes exactly those and
//! asks nothing. Either way the gateway restarts once at the end when it was running.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Map, Value};

use crate::config::{clear_override, load_config};
use crate::gateways::{self, GROUP_MODES, Gateway};
use crate::store::SessionStore;
use crate::update::{Console, Terminal};

/// The agent's levels as omp reports them; the live list replaces this when the agent answers.
pub const THINKING_LEVELS: [&str; 7] = ["off", "auto", "minimal", "low", "medium", "high", "xhigh"];
pub const APPROVAL_MODES: [&str; 2] = ["write", "yolo"];
/// a flag value that drops the gateway's own value
pub const INHERIT: &str = "inherit";

/// every setting `update` owns, in the order the menu shows them
pub const FIELDS: [&str; 6] = [
    "model",
    "cwd",
    "approval",
    "thinking",
    "reasoning",
    "verbose",
];

fn section_key(field: &str) -> Option<(&'static str, &'static str)> {
    match field {
        "model" => Some(("agent", "model")),
        "cwd" => Some(("agent", "cwd")),
        "approval" => Some(("agent", "approval_mode")),
        "thinking" => Some(("agent", "thinking")),
        "reasoning" => Some(("stream", "show_reasoning")),
        "verbose" => Some(("stream", "show_tool_calls")),
        _ => None,
    }
}

pub fn label(field: &str) -> &'static str {
    match field {
        "model" => "model",
        "cwd" => "working directory",
        "approval" => "approval mode",
        "thinking" => "thinking level",
        "reasoning" => "reasoning in direct chats",
        "verbose" => "activity (trace, todo list) in direct chats",
        _ => "",
    }
}

/// the per-chat toggle a direct chat stores under the same name; it would hide a new default
fn chat_pref(field: &str) -> Option<&'static str> {
    match field {
        "thinking" => Some("thinking"),
        "model" => Some("model"),
        "reasoning" => Some("reasoning"),
        "verbose" => Some("verbose"),
        _ => None,
    }
}

/// A value `update` refuses, with the reason in the message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct UpdateError(pub String);

impl UpdateError {
    fn new(message: impl Into<String>) -> UpdateError {
        UpdateError(message.into())
    }
}

/// Python's `repr()` for the strings these errors quote.
fn quoted(value: &str) -> String {
    if value.contains('\'') && !value.contains('"') {
        return format!("\"{value}\"");
    }
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn parse_bool(value: &str, field: &str) -> Result<bool, UpdateError> {
    match value.trim().to_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Ok(true),
        "off" | "false" | "no" | "0" => Ok(false),
        _ => Err(UpdateError::new(format!(
            "{field}: {} is not on or off",
            quoted(value)
        ))),
    }
}

/// The typed value a flag or an answer stands for, or `inherit` to drop the gateway's own.
pub fn parse_value(field: &str, raw: &str, thinking: &[String]) -> Result<Value, UpdateError> {
    let value = raw.trim();
    if value.to_lowercase() == INHERIT {
        return Ok(Value::String(INHERIT.to_string()));
    }
    if value.is_empty() {
        return Err(UpdateError::new(format!(
            "{field}: empty; use {INHERIT} to fall back to config.toml"
        )));
    }
    let lowered = value.to_lowercase();
    match field {
        "approval" => {
            if !APPROVAL_MODES.contains(&lowered.as_str()) {
                return Err(UpdateError::new(format!(
                    "approval: {}; choose {}",
                    quoted(value),
                    APPROVAL_MODES.join(", ")
                )));
            }
            Ok(Value::String(lowered))
        }
        "thinking" => {
            if !thinking.contains(&lowered) {
                return Err(UpdateError::new(format!(
                    "thinking: {}; choose {}",
                    quoted(value),
                    thinking.join(", ")
                )));
            }
            Ok(Value::String(lowered))
        }
        "reasoning" | "verbose" => parse_bool(value, field).map(Value::Bool),
        "cwd" => {
            let path = crate::paths::expand(value);
            if path.exists() && !path.is_dir() {
                return Err(UpdateError::new(format!(
                    "cwd: {} exists and is not a directory",
                    path.display()
                )));
            }
            if let Err(exc) = std::fs::create_dir_all(&path) {
                return Err(UpdateError::new(format!(
                    "cwd: cannot create {}: {exc}",
                    path.display()
                )));
            }
            Ok(Value::String(path.to_string_lossy().to_string()))
        }
        _ => Ok(Value::String(value.to_string())),
    }
}

pub fn apply_value(
    settings: &mut BTreeMap<String, Map<String, Value>>,
    field: &str,
    value: &Value,
) {
    let Some((section, key)) = section_key(field) else {
        return;
    };
    if value.as_str() == Some(INHERIT) {
        if let Some(values) = settings.get_mut(section) {
            values.remove(key);
            if values.is_empty() {
                settings.remove(section);
            }
        }
        return;
    }
    settings
        .entry(section.to_string())
        .or_default()
        .insert(key.to_string(), value.clone());
}

pub fn show(value: &Value) -> String {
    if let Some(flag) = value.as_bool() {
        return if flag { "on" } else { "off" }.to_string();
    }
    crate::config::value_text(value)
}

/// (value, where it comes from) for one field: the gateway's own, or config.toml's.
pub fn effective(gateway: &Gateway, field: &str) -> (String, String) {
    let Some((section, key)) = section_key(field) else {
        return (String::new(), "config.toml".into());
    };
    if let Some(own) = gateway
        .settings
        .get(section)
        .and_then(|values| values.get(key))
    {
        let empty = own.as_str().map(|text| text.is_empty()).unwrap_or(false);
        if !own.is_null() && !empty {
            return (show(own), "own".to_string());
        }
    }
    let shared = load_config(None)
        .map(|config| config.value(section, key).cloned())
        .unwrap_or(None);
    if field == "reasoning" || field == "verbose" {
        return (
            show(&Value::Bool(crate::config::truthy(
                shared.as_ref().unwrap_or(&Value::Null),
            ))),
            "config.toml".to_string(),
        );
    }
    match shared {
        Some(value) if !crate::config::value_text(&value).is_empty() => {
            (show(&value), "config.toml".to_string())
        }
        _ => ("agent default".to_string(), "config.toml".to_string()),
    }
}

// ------------------------------------------------------------------ groups

/// `-1001,-1002:all` or `1203...@g.us:read`: the chats, and the ones with a mode of their own.
pub fn parse_groups(given: &str, kind: &str) -> (Vec<String>, BTreeMap<String, String>) {
    let mut groups: Vec<String> = Vec::new();
    let mut modes: BTreeMap<String, String> = BTreeMap::new();
    for part in given.split(',').map(str::trim) {
        if part.is_empty() {
            continue;
        }
        let (head, own) = match part.rsplit_once(':') {
            Some((head, tail))
                if !head.is_empty() && GROUP_MODES.contains(&tail.to_lowercase().as_str()) =>
            {
                (head, tail)
            }
            _ => (part, ""),
        };
        let mut chat = head.to_string();
        if kind == "whatsapp" && !chat.contains('@') {
            chat = format!("{chat}@g.us");
        }
        let chat = gateways::chat_id(&chat);
        if chat.is_empty() {
            continue;
        }
        groups.push(chat.clone());
        if !own.is_empty() {
            modes.insert(chat, own.to_lowercase());
        }
    }
    (groups, modes)
}

pub fn chat_label(chat: &str, seen: &BTreeMap<String, gateways::SeenChat>) -> String {
    let entry = seen.get(chat).cloned().unwrap_or_default();
    let title = entry.title;
    let kind = if entry.kind.is_empty() {
        "group".to_string()
    } else {
        entry.kind
    };
    if title.is_empty() {
        format!("{kind} {chat}")
    } else {
        format!("{title}  ({kind} {chat})")
    }
}

/// Toggle groups by number from every chat the gateway has seen, plus the listed ones.
fn pick_groups(gateway: &Gateway, groups: &[String], console: &mut dyn Console) -> Vec<String> {
    let seen = gateways::seen_chats(&gateway.name);
    let mut known: Vec<String> = seen.keys().cloned().collect();
    for chat in groups {
        if !known.contains(chat) {
            known.push(chat.clone());
        }
    }
    known.sort_by_key(|chat| {
        (
            seen.get(chat)
                .map(|entry| entry.title.clone())
                .unwrap_or_else(|| "~".into()),
            chat.clone(),
        )
    });
    if known.is_empty() {
        console.say(
            "--   this gateway has seen no group or channel yet. Add the bot to one while the\n     \
             gateway runs (on WhatsApp, its number must be in the group), then run update\n     \
             again; it will be listed by name. An id you already have works too.",
        );
    }
    for (index, chat) in known.iter().enumerate() {
        let mark = if groups.contains(chat) { "x" } else { " " };
        console.say(&format!(
            "  [{mark}] {}. {}",
            index + 1,
            chat_label(chat, &seen)
        ));
    }
    let answer = console
        .input("numbers to switch on/off, or ids to add (comma separated, blank = keep): ")
        .unwrap_or_default()
        .trim()
        .to_string();
    if answer.is_empty() {
        return groups.to_vec();
    }
    let mut picked: Vec<String> = groups.to_vec();
    for part in answer.split(',').map(str::trim) {
        if part.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(number) = part.parse::<usize>() {
                if let Some(chat) = number.checked_sub(1).and_then(|index| known.get(index)) {
                    if picked.contains(chat) {
                        picked.retain(|item| item != chat);
                    } else {
                        picked.push(chat.clone());
                    }
                    continue;
                }
            }
        }
        let (added, _modes) = parse_groups(part, &gateway.kind);
        for chat in added {
            if !picked.contains(&chat) {
                picked.push(chat);
            }
        }
    }
    picked
        .into_iter()
        .map(|chat| gateways::chat_id(&chat))
        .filter(|chat| !chat.is_empty())
        .collect()
}

fn pick_mode(
    prompt: &str,
    current: &str,
    allow_default: bool,
    console: &mut dyn Console,
) -> Option<String> {
    let mut labels = vec![
        "mention: an @mention of the bot or a reply to it",
        "all: every message from an allowed member, every channel post",
        "read: never answer, only read",
    ];
    if allow_default {
        labels.push("same as the gateway's default");
    }
    let choices: Vec<&str> = {
        let mut choices = GROUP_MODES.to_vec();
        if allow_default {
            choices.push("");
        }
        choices
    };
    console.say(&format!("\n{prompt}:"));
    for (index, text) in labels.iter().enumerate() {
        let mark = if choices.get(index).copied().unwrap_or("") == current {
            "*"
        } else {
            " "
        };
        console.say(&format!("  {mark}{}. {text}", index + 1));
    }
    let answer = console
        .input(&format!("{prompt} [1-{}, blank = keep]: ", labels.len()))
        .unwrap_or_default()
        .trim()
        .to_string();
    if answer.is_empty() {
        return None;
    }
    if let Some(picked) = answer
        .parse::<usize>()
        .ok()
        .and_then(|number| number.checked_sub(1))
        .and_then(|index| choices.get(index))
    {
        return Some(picked.to_string());
    }
    console.say(&format!(
        "warn {} is not on the list; kept {}",
        quoted(&answer),
        if current.is_empty() {
            "default"
        } else {
            current
        }
    ));
    None
}

// ------------------------------------------------------------------ the agent's choices

/// The models and thinking levels the agent offers, asked once, or empty when it is down.
pub type CatalogFn<'a> = dyn Fn(&str) -> Result<Value, String> + 'a;

fn choices_from(
    catalog: Result<Value, String>,
    console: &mut dyn Console,
) -> BTreeMap<String, Vec<String>> {
    match catalog {
        Ok(value) => {
            let list = |key: &str| {
                value
                    .get(key)
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default()
            };
            BTreeMap::from([
                ("models".to_string(), list("models")),
                ("thinking".to_string(), list("thinking")),
            ])
        }
        Err(exc) => {
            // an empty list here read as "the agent offers nothing" and hid a broken agent
            console.say(&format!(
                "warn could not ask the agent for its models: {exc}; type the value instead"
            ));
            BTreeMap::new()
        }
    }
}

/// Bridges `setup::choose_with` onto the console this command talks to.
struct Menu<'a>(RefCell<&'a mut dyn Console>);

impl crate::setup::Prompter for Menu<'_> {
    fn print(&self, text: &str) {
        self.0.borrow_mut().say(text);
    }

    fn input(&self, prompt: &str) -> Option<String> {
        self.0.borrow_mut().input(prompt)
    }

    fn secret(&self, _prompt: &str, _yes: bool) -> String {
        String::new()
    }
}

fn ask_field(
    field: &str,
    gateway: &Gateway,
    choices: &BTreeMap<String, Vec<String>>,
    console: &mut dyn Console,
) -> Option<Value> {
    let (value, source) = effective(gateway, field);
    console.say(&format!("\n{}: {value} ({source})", label(field)));
    let thinking: Vec<String> = match choices.get("thinking") {
        Some(levels) if !levels.is_empty() => levels.clone(),
        _ => THINKING_LEVELS
            .iter()
            .map(|level| level.to_string())
            .collect(),
    };
    let mut options: Vec<String> = match field {
        "thinking" => thinking.clone(),
        "approval" => APPROVAL_MODES.iter().map(|mode| mode.to_string()).collect(),
        "reasoning" | "verbose" => vec!["on".to_string(), "off".to_string()],
        "model" => choices.get("models").cloned().unwrap_or_default(),
        _ => Vec::new(),
    };
    let raw = if options.is_empty() {
        let answer = console
            .input(&format!(
                "{} (blank = keep, {INHERIT} = use config.toml): ",
                label(field)
            ))
            .unwrap_or_default()
            .trim()
            .to_string();
        if answer.is_empty() {
            return None;
        }
        answer
    } else {
        let (section, key) = section_key(field).unwrap_or(("", ""));
        let base = load_config(None)
            .map(|config| config.value(section, key).cloned())
            .unwrap_or(None)
            .filter(|base| !crate::config::value_text(base).is_empty());
        let inherit = format!(
            "{INHERIT} ({} from config.toml)",
            base.as_ref()
                .map(show)
                .unwrap_or_else(|| "agent default".to_string())
        );
        options.push(inherit.clone());
        let shown = if source == "own" {
            value.clone()
        } else {
            inherit.clone()
        };
        if !options.contains(&shown) {
            options.insert(0, shown.clone()); // a model the agent no longer lists is still the current one
        }
        let menu = Menu(RefCell::new(&mut *console));
        let picked = crate::setup::choose_with(&menu, label(field), &options, &shown, false, 30);
        if picked == shown {
            return None;
        }
        if picked == inherit {
            INHERIT.to_string()
        } else {
            picked
        }
    };
    match parse_value(field, &raw, &thinking) {
        Ok(value) => Some(value),
        Err(exc) => {
            console.say(&format!("warn {exc}; kept {value}"));
            None
        }
    }
}

// ------------------------------------------------------------------ command

/// The flags `ompwire gateway update` accepts, as the command line parsed them.
#[derive(Debug, Clone, Default)]
pub struct UpdateArgs {
    pub name: String,
    pub model: String,
    pub cwd: String,
    pub approval: String,
    pub thinking: String,
    pub reasoning: String,
    pub verbose: String,
    pub groups: Option<String>,
    pub group_mode: String,
    pub yes: bool,
    pub no_start: bool,
}

impl UpdateArgs {
    fn field(&self, field: &str) -> &str {
        match field {
            "model" => &self.model,
            "cwd" => &self.cwd,
            "approval" => &self.approval,
            "thinking" => &self.thinking,
            "reasoning" => &self.reasoning,
            "verbose" => &self.verbose,
            _ => "",
        }
    }

    fn flagged(&self) -> bool {
        FIELDS.iter().any(|field| !self.field(field).is_empty())
            || self.groups.is_some()
            || !self.group_mode.is_empty()
    }
}

/// What the service half of a restart looks like; the real one is systemd.
pub trait ServiceControl {
    fn state(&self, name: &str) -> String;
    fn restart(&self, name: &str) -> i32;
}

pub struct SystemService;

impl ServiceControl for SystemService {
    fn state(&self, name: &str) -> String {
        crate::service::state(name)
    }

    fn restart(&self, name: &str) -> i32 {
        crate::service::restart(name)
    }
}

/// A numbered menu; the chosen index, or None for an answer that is not on it.
fn choose_index(
    console: &mut dyn Console,
    prompt: &str,
    options: &[String],
    default: usize,
) -> Option<usize> {
    for (index, label) in options.iter().enumerate() {
        console.say(&format!("  {}. {label}", index + 1));
    }
    let answer = console
        .input(&format!(
            "{prompt} [1-{}, enter for {default}]: ",
            options.len()
        ))
        .unwrap_or_default();
    let answer = match answer.trim() {
        "" => default.to_string(),
        other => other.to_string(),
    };
    answer
        .parse::<usize>()
        .ok()
        .and_then(|number| number.checked_sub(1))
        .filter(|index| *index < options.len())
}

fn select(
    args: &UpdateArgs,
    service: &dyn ServiceControl,
    items: &[Gateway],
    console: &mut dyn Console,
) -> Option<Gateway> {
    let name = args.name.trim().to_lowercase();
    if name.is_empty() {
        if items.len() == 1 {
            return Some(items[0].clone());
        }
        if args.yes {
            console.fail("FAIL name the gateway to update; --yes never picks one for you");
            return None;
        }
        console.say("gateways:");
        let labels: Vec<String> = items
            .iter()
            .map(|item| {
                format!(
                    "{}   ({}, {})",
                    item.name,
                    item.kind,
                    service.state(&item.name)
                )
            })
            .collect();
        let picked = choose_index(console, "which", &labels, 1)?;
        return Some(items[picked].clone());
    }
    match items.iter().find(|item| item.name == name) {
        Some(found) => Some(found.clone()),
        None => {
            let known: Vec<&str> = items.iter().map(|item| item.name.as_str()).collect();
            console.fail(&format!(
                "FAIL no gateway named {} (configured: {})",
                quoted(&name),
                known.join(", ")
            ));
            None
        }
    }
}

/// Apply every flag given; (updated gateway, what changed) or None after an error.
fn flag_changes(
    args: &UpdateArgs,
    gateway: &Gateway,
    console: &mut dyn Console,
) -> Option<(Gateway, Vec<String>)> {
    let mut updated = gateway.clone();
    let mut changed: Vec<String> = Vec::new();
    let thinking: Vec<String> = THINKING_LEVELS
        .iter()
        .map(|level| level.to_string())
        .collect();
    for field in FIELDS {
        let raw = args.field(field);
        if raw.is_empty() {
            continue;
        }
        match parse_value(field, raw, &thinking) {
            Ok(value) => {
                apply_value(&mut updated.settings, field, &value);
                changed.push(field.to_string());
            }
            Err(exc) => {
                console.fail(&format!("FAIL {exc}"));
                return None;
            }
        }
    }
    if let Some(groups) = &args.groups {
        let (parsed, modes) = parse_groups(groups, &gateway.kind);
        updated.groups = parsed;
        updated.group_modes = modes;
        changed.push("groups".to_string());
    }
    if !args.group_mode.is_empty() {
        updated.group_mode = args.group_mode.clone();
        changed.push("group mode".to_string());
    }
    updated
        .group_modes
        .retain(|chat, _mode| updated.groups.contains(chat));
    Some((updated, changed))
}

/// Change fields one at a time until "save"; None when it is left without saving.
fn menu(
    gateway: &Gateway,
    console: &mut dyn Console,
    catalog: &CatalogFn,
) -> Option<(Gateway, Vec<String>)> {
    let mut current = gateway.clone();
    let mut changed: Vec<String> = Vec::new();
    let mut choices: Option<BTreeMap<String, Vec<String>>> = None;
    loop {
        let seen = gateways::seen_chats(&current.name);
        let listed = if current.groups.is_empty() {
            "none".to_string()
        } else {
            current
                .groups
                .iter()
                .map(|chat| {
                    let mut text = chat_label(chat, &seen);
                    if let Some(mode) = current.group_modes.get(chat) {
                        text.push_str(&format!(" [{mode}]"));
                    }
                    text
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut rows: Vec<(String, String)> = vec![
            ("groups and channels".to_string(), listed),
            ("group mode".to_string(), current.group_mode.clone()),
        ];
        for field in FIELDS {
            let (value, source) = effective(&current, field);
            rows.push((label(field).to_string(), format!("{value} ({source})")));
        }
        console.say(&format!("\n{} ({}):", current.name, current.kind));
        for (index, (label, value)) in rows.iter().enumerate() {
            console.say(&format!("  {}. {label}: {value}", index + 1));
        }
        let save = rows.len() + 1;
        let quit = rows.len() + 2;
        console.say(&format!(
            "  {save}. save{}",
            if changed.is_empty() {
                String::new()
            } else {
                format!(" ({})", changed.join(", "))
            }
        ));
        console.say(&format!("  {quit}. quit without saving"));
        let answer = console
            .input(&format!("change [1-{quit}, blank = save]: "))
            .unwrap_or_default()
            .trim()
            .to_string();
        if answer.is_empty() {
            return Some((current, changed));
        }
        let Ok(pick) = answer.parse::<usize>() else {
            console.say(&format!("warn {} is not on the list", quoted(&answer)));
            continue;
        };
        if !(1..=quit).contains(&pick) {
            console.say(&format!("warn {} is not on the list", quoted(&answer)));
            continue;
        }
        if pick == save {
            return Some((current, changed));
        }
        if pick == quit {
            return None;
        }
        if pick == 1 {
            let before = current.groups.clone();
            let groups = pick_groups(&current, &before, console);
            if groups == before {
                continue;
            }
            let modes: BTreeMap<String, String> = current
                .group_modes
                .iter()
                .filter(|(chat, _mode)| groups.contains(chat))
                .map(|(chat, mode)| (chat.clone(), mode.clone()))
                .collect();
            current.groups = groups.clone();
            current.group_modes = modes;
            changed.push("groups".to_string());
            let added: Vec<String> = groups
                .iter()
                .filter(|chat| !before.contains(chat))
                .cloned()
                .collect();
            for chat in added {
                let prompt = format!("mode in {}", chat_label(&chat, &seen));
                if let Some(own) = pick_mode(&prompt, "", true, console) {
                    current.group_modes.insert(chat, own);
                }
            }
            continue;
        }
        if pick == 2 {
            let mode = pick_mode(
                "default mode in groups and channels",
                &current.group_mode,
                false,
                console,
            );
            if let Some(mode) = mode.filter(|mode| *mode != current.group_mode) {
                current.group_mode = mode;
                changed.push("group mode".to_string());
            }
            continue;
        }
        let field = FIELDS[pick - 3];
        if (field == "model" || field == "thinking") && choices.is_none() {
            console.say("--   asking the agent what it offers…");
            let cwd = effective(&current, "cwd").0;
            choices = Some(choices_from(catalog(&cwd), console));
        }
        let empty: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let value = ask_field(field, &current, choices.as_ref().unwrap_or(&empty), console);
        let Some(value) = value else { continue };
        apply_value(&mut current.settings, field, &value);
        changed.push(field.to_string());
    }
}

/// A setting changed here is the new default; a value stored for one direct chat (from
/// /model, /thinking, /reasoning, /verbose, or an overrides.json toggle) would hide it.
fn clear_chat_choices(gateway: &Gateway, fields: &[String]) -> Vec<String> {
    let mut cleared: Vec<String> = Vec::new();
    let home = gateways::state_dir(&gateway.name);
    let overrides = home.join("overrides.json");
    for field in fields {
        let Some((section, key)) = section_key(field) else {
            continue;
        };
        if overrides.is_file() && clear_override(section, key, Some(&overrides)) {
            cleared.push(format!("{field} (overrides.json)"));
        }
    }
    let names: Vec<&str> = fields.iter().filter_map(|field| chat_pref(field)).collect();
    if names.is_empty() {
        return cleared;
    }
    let store_path: PathBuf = gateway
        .settings
        .get("session")
        .and_then(|values| values.get("store"))
        .map(crate::config::value_text)
        .filter(|text| !text.is_empty())
        .map(|text| crate::paths::expand(&text))
        .unwrap_or_else(|| home.join("sessions.db"));
    if !store_path.is_file() {
        return cleared;
    }
    let Ok(store) = SessionStore::open(&store_path) else {
        return cleared;
    };
    let prefs = store.all_prefs().unwrap_or_default();
    for (key, values) in prefs {
        let chat = key.split(':').next_back().unwrap_or("").to_string();
        if chat.starts_with('-') || chat.ends_with("@g.us") {
            continue; // a group's own choice stays: it was made for that group
        }
        for name in &names {
            if values.contains_key(*name) {
                let _ = store.delete_pref(&key, name);
                cleared.push(format!("{name} ({key})"));
            }
        }
    }
    let _ = store.close();
    cleared
}

pub fn run(args: &UpdateArgs) -> i32 {
    run_with(
        args,
        &SystemService,
        &mut Terminal,
        &crate::setup::agent_catalog_json,
    )
}

pub fn run_with(
    args: &UpdateArgs,
    service: &dyn ServiceControl,
    console: &mut dyn Console,
    catalog: &CatalogFn,
) -> i32 {
    let items = match gateways::load() {
        Ok(items) => items,
        Err(exc) => {
            console.fail(&format!("FAIL {exc}"));
            return 1;
        }
    };
    if items.is_empty() {
        console.say("no gateway configured. Run `ompwire gateway start` first.");
        return 1;
    }
    let Some(gateway) = select(args, service, &items, console) else {
        return 1;
    };

    let flagged = args.flagged();
    let result = if flagged {
        flag_changes(args, &gateway, console)
    } else if args.yes || !console.tty() {
        console.fail(
            "FAIL nothing to change: pass a flag (ompwire gateway update --help), or run it in a \
             terminal for the menu",
        );
        return 1;
    } else {
        menu(&gateway, console, catalog)
    };
    let Some((updated, changed)) = result else {
        if !flagged {
            console.say("--   nothing saved");
        }
        return if flagged { 1 } else { 0 };
    };
    if changed.is_empty() {
        console.say(&format!("--   {}: nothing changed", gateway.name));
        return 0;
    }

    let mut saved = items.clone();
    for item in &mut saved {
        if item.name == updated.name {
            *item = updated.clone();
        }
    }
    if let Err(exc) = gateways::save(&saved) {
        console.fail(&format!("FAIL {exc}"));
        return 1;
    }
    let mut seen_fields: Vec<&str> = Vec::new();
    for field in &changed {
        if !seen_fields.contains(&field.as_str()) {
            seen_fields.push(field);
        }
    }
    console.say(&format!(
        "ok   {} updated: {}",
        updated.name,
        seen_fields.join(", ")
    ));
    for line in clear_chat_choices(&updated, &changed) {
        console.say(&format!(
            "ok   cleared a per-chat choice that would hide it: {line}"
        ));
    }
    if service.state(&updated.name) != "active" {
        console.say(&format!(
            "--   {} is not running; the change applies when it starts",
            updated.name
        ));
        return 0;
    }
    if args.no_start {
        console.say(&format!(
            "--   not restarted (--no-start); `ompwire gateway restart {}` applies it",
            updated.name
        ));
        return 0;
    }
    console.say(&format!("--   restarting {} to apply it", updated.name));
    service.restart(&updated.name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;
    use std::cell::RefCell;

    struct Fake {
        replies: RefCell<Vec<String>>,
        out: String,
        err: String,
        tty: bool,
    }

    impl Fake {
        fn new(replies: &[&str]) -> Fake {
            Fake {
                replies: RefCell::new(replies.iter().map(|reply| reply.to_string()).collect()),
                out: String::new(),
                err: String::new(),
                tty: true,
            }
        }
    }

    impl Console for Fake {
        fn say(&mut self, text: &str) {
            self.out.push_str(text);
            self.out.push('\n');
        }

        fn fail(&mut self, text: &str) {
            self.err.push_str(text);
            self.err.push('\n');
        }

        fn input(&mut self, prompt: &str) -> Option<String> {
            self.out.push_str(prompt);
            let mut replies = self.replies.borrow_mut();
            if replies.is_empty() {
                None
            } else {
                Some(replies.remove(0))
            }
        }

        fn tty(&self) -> bool {
            self.tty
        }
    }

    #[derive(Default)]
    struct Units {
        active: Vec<String>,
        restarted: RefCell<Vec<String>>,
    }

    impl ServiceControl for Units {
        fn state(&self, name: &str) -> String {
            if self.active.iter().any(|unit| unit == name) {
                "active".into()
            } else {
                "no unit".into()
            }
        }

        fn restart(&self, name: &str) -> i32 {
            self.restarted.borrow_mut().push(name.to_string());
            0
        }
    }

    fn empty_catalog(_cwd: &str) -> Result<Value, String> {
        Ok(serde_json::json!({"models": [], "thinking": []}))
    }

    fn bot(name: &str, kind: &str) -> Gateway {
        Gateway {
            kind: kind.to_string(),
            ..Gateway::new(name)
        }
    }

    fn run(args: &UpdateArgs, units: &Units, console: &mut Fake) -> i32 {
        run_with(args, units, console, &empty_catalog)
    }

    #[test]
    fn flags_set_every_setting_on_any_platform() {
        let _sb = Sandbox::new();
        for kind in ["telegram", "whatsapp"] {
            let _ = std::fs::remove_dir_all(crate::paths::gateways_dir());
            gateways::save(&[bot("bot", kind)]).expect("save");
            let work = crate::paths::home().join(format!("work-{kind}"));
            std::fs::create_dir_all(&work).expect("work");
            let args = UpdateArgs {
                name: "bot".into(),
                model: "a/b".into(),
                cwd: work.to_string_lossy().to_string(),
                approval: "yolo".into(),
                thinking: "high".into(),
                reasoning: "on".into(),
                verbose: "off".into(),
                ..Default::default()
            };
            let mut console = Fake::new(&[]);
            assert_eq!(run(&args, &Units::default(), &mut console), 0);
            let item = gateways::get("bot").expect("gateway");
            let agent = item.settings.get("agent").cloned().unwrap_or_default();
            assert_eq!(agent.get("model").and_then(Value::as_str), Some("a/b"));
            assert_eq!(
                agent.get("cwd").and_then(Value::as_str),
                Some(work.to_string_lossy().as_ref())
            );
            assert_eq!(
                agent.get("approval_mode").and_then(Value::as_str),
                Some("yolo")
            );
            assert_eq!(agent.get("thinking").and_then(Value::as_str), Some("high"));
            let stream = item.settings.get("stream").cloned().unwrap_or_default();
            assert_eq!(
                stream.get("show_reasoning").and_then(Value::as_bool),
                Some(true)
            );
            assert_eq!(
                stream.get("show_tool_calls").and_then(Value::as_bool),
                Some(false)
            );
        }
    }

    #[test]
    fn inherit_drops_the_gateway_s_own_value() {
        let _sb = Sandbox::new();
        let mut gateway = bot("bot", "telegram");
        gateway.settings.insert(
            "agent".into(),
            [
                ("model".to_string(), Value::String("a/b".into())),
                ("thinking".to_string(), Value::String("low".into())),
            ]
            .into_iter()
            .collect(),
        );
        gateways::save(&[gateway]).expect("save");
        let args = UpdateArgs {
            name: "bot".into(),
            model: "inherit".into(),
            ..Default::default()
        };
        let mut console = Fake::new(&[]);
        assert_eq!(run(&args, &Units::default(), &mut console), 0);
        let item = gateways::get("bot").expect("gateway");
        assert_eq!(
            item.settings
                .get("agent")
                .and_then(|agent| agent.get("thinking"))
                .and_then(Value::as_str),
            Some("low")
        );
        assert!(
            item.settings
                .get("agent")
                .and_then(|agent| agent.get("model"))
                .is_none()
        );
    }

    #[test]
    fn a_bad_value_writes_nothing() {
        let _sb = Sandbox::new();
        gateways::save(&[bot("bot", "telegram")]).expect("save");
        let work = crate::paths::home().join("work");
        std::fs::create_dir_all(&work).expect("work");
        let blocker = work.join("blocker");
        std::fs::write(&blocker, "not a directory").expect("blocker");
        let args = UpdateArgs {
            name: "bot".into(),
            model: "x/y".into(),
            cwd: blocker.to_string_lossy().to_string(),
            ..Default::default()
        };
        let mut console = Fake::new(&[]);
        assert_eq!(run(&args, &Units::default(), &mut console), 1);
        assert_eq!(
            gateways::get("bot").expect("gateway").settings,
            BTreeMap::new()
        );
        assert!(
            console.err.contains("is not a directory"),
            "{}",
            console.err
        );
    }

    #[test]
    fn a_missing_cwd_is_created() {
        let _sb = Sandbox::new();
        gateways::save(&[bot("bot", "telegram")]).expect("save");
        let fresh = crate::paths::home().join("made/now");
        let args = UpdateArgs {
            name: "bot".into(),
            cwd: fresh.to_string_lossy().to_string(),
            ..Default::default()
        };
        let mut console = Fake::new(&[]);
        assert_eq!(run(&args, &Units::default(), &mut console), 0);
        assert_eq!(
            gateways::get("bot")
                .expect("gateway")
                .settings
                .get("agent")
                .and_then(|agent| agent.get("cwd"))
                .and_then(Value::as_str),
            Some(fresh.to_string_lossy().as_ref())
        );
        assert!(fresh.is_dir());
    }

    #[test]
    fn groups_and_mode_by_flag_keep_the_rest() {
        let _sb = Sandbox::new();
        let mut gateway = bot("bot", "telegram");
        gateway.settings.insert(
            "agent".into(),
            [("model".to_string(), Value::String("a/b".into()))]
                .into_iter()
                .collect(),
        );
        gateways::save(&[gateway]).expect("save");
        let args = UpdateArgs {
            name: "bot".into(),
            groups: Some("-1001,-1002:all".into()),
            group_mode: "read".into(),
            ..Default::default()
        };
        let mut console = Fake::new(&[]);
        assert_eq!(run(&args, &Units::default(), &mut console), 0);
        let item = gateways::get("bot").expect("gateway");
        assert_eq!(item.groups, vec!["-1001".to_string(), "-1002".to_string()]);
        assert_eq!(
            item.group_modes.get("-1002").map(String::as_str),
            Some("all")
        );
        assert_eq!(item.group_mode, "read");
        assert_eq!(
            item.settings
                .get("agent")
                .and_then(|agent| agent.get("model"))
                .and_then(Value::as_str),
            Some("a/b")
        );
    }

    #[test]
    fn a_running_gateway_restarts_once_and_a_stopped_one_does_not() {
        let _sb = Sandbox::new();
        gateways::save(&[bot("on", "telegram"), bot("off", "telegram")]).expect("save");
        let units = Units {
            active: vec!["on".to_string()],
            ..Default::default()
        };
        let mut console = Fake::new(&[]);
        assert_eq!(
            run(
                &UpdateArgs {
                    name: "on".into(),
                    thinking: "high".into(),
                    verbose: "off".into(),
                    ..Default::default()
                },
                &units,
                &mut console
            ),
            0
        );
        assert_eq!(
            run(
                &UpdateArgs {
                    name: "off".into(),
                    thinking: "high".into(),
                    ..Default::default()
                },
                &units,
                &mut console
            ),
            0
        );
        assert_eq!(
            run(
                &UpdateArgs {
                    name: "on".into(),
                    reasoning: "on".into(),
                    no_start: true,
                    ..Default::default()
                },
                &units,
                &mut console
            ),
            0
        );
        assert_eq!(*units.restarted.borrow(), vec!["on".to_string()]);
    }

    #[test]
    fn two_gateways_need_a_name_without_a_terminal() {
        let _sb = Sandbox::new();
        gateways::save(&[bot("a", "telegram"), bot("b", "telegram")]).expect("save");
        let mut console = Fake::new(&[]);
        let args = UpdateArgs {
            thinking: "high".into(),
            yes: true,
            ..Default::default()
        };
        assert_eq!(run(&args, &Units::default(), &mut console), 1);
        assert!(
            gateways::load()
                .expect("load")
                .iter()
                .all(|item| item.settings.is_empty())
        );
        assert!(console.err.contains("name the gateway to update"));
    }

    #[test]
    fn a_new_default_clears_the_direct_chat_choice_that_would_hide_it() {
        let _sb = Sandbox::new();
        gateways::save(&[bot("bot", "telegram")]).expect("save");
        let home = gateways::state_dir("bot");
        std::fs::create_dir_all(&home).expect("home");
        let store = SessionStore::open(home.join("sessions.db")).expect("store");
        store.set_pref("tg:42", "thinking", "low").expect("pref");
        store.set_pref("tg:42", "model", "keep/me").expect("pref");
        store
            .set_pref("tg:-1001", "thinking", "minimal")
            .expect("pref");
        store.close().expect("close");
        std::fs::write(
            home.join("overrides.json"),
            "{\"stream\": {\"show_reasoning\": true}}",
        )
        .expect("overrides");

        let args = UpdateArgs {
            name: "bot".into(),
            thinking: "high".into(),
            reasoning: "off".into(),
            ..Default::default()
        };
        let mut console = Fake::new(&[]);
        assert_eq!(run(&args, &Units::default(), &mut console), 0);

        let store = SessionStore::open(home.join("sessions.db")).expect("store");
        assert_eq!(
            store.prefs("tg:42").expect("prefs"),
            BTreeMap::from([("model".to_string(), "keep/me".to_string())])
        );
        assert_eq!(
            store.prefs("tg:-1001").expect("prefs"),
            BTreeMap::from([("thinking".to_string(), "minimal".to_string())])
        );
        store.close().expect("close");
        let overrides: Value = serde_json::from_str(
            &std::fs::read_to_string(home.join("overrides.json")).expect("read"),
        )
        .expect("json");
        assert_eq!(overrides, serde_json::json!({}));
    }

    #[test]
    fn the_menu_picks_a_seen_group_by_number_and_saves() {
        let _sb = Sandbox::new();
        gateways::save(&[bot("bot", "whatsapp")]).expect("save");
        gateways::remember_chat("bot", "120363001@g.us", "Family", "group");
        gateways::remember_chat("bot", "120363002@g.us", "Office", "group");
        // 1 = groups; "2" switches on Office (sorted by name); mode "2" = all; then 9 = save
        let mut console = Fake::new(&["1", "2", "2", "9"]);
        assert_eq!(
            run(
                &UpdateArgs {
                    name: "bot".into(),
                    ..Default::default()
                },
                &Units::default(),
                &mut console
            ),
            0
        );
        let item = gateways::get("bot").expect("gateway");
        assert_eq!(item.groups, vec!["120363002@g.us".to_string()]);
        assert_eq!(
            item.group_modes.get("120363002@g.us").map(String::as_str),
            Some("all")
        );
    }

    #[test]
    fn the_menu_sets_thinking_from_a_list_and_quit_saves_nothing() {
        let _sb = Sandbox::new();
        gateways::save(&[bot("bot", "telegram")]).expect("save");
        let catalog =
            |_cwd: &str| Ok(serde_json::json!({"models": [], "thinking": ["off", "low", "high"]}));
        // 6 = thinking level; "3" = high; then 10 = quit without saving
        let mut console = Fake::new(&["6", "3", "10"]);
        assert_eq!(
            run_with(
                &UpdateArgs {
                    name: "bot".into(),
                    ..Default::default()
                },
                &Units::default(),
                &mut console,
                &catalog
            ),
            0
        );
        assert_eq!(
            gateways::get("bot").expect("gateway").settings,
            BTreeMap::new()
        );

        let mut console = Fake::new(&["6", "3", "9"]);
        assert_eq!(
            run_with(
                &UpdateArgs {
                    name: "bot".into(),
                    ..Default::default()
                },
                &Units::default(),
                &mut console,
                &catalog
            ),
            0
        );
        let item = gateways::get("bot").expect("gateway");
        assert_eq!(
            item.settings
                .get("agent")
                .and_then(|agent| agent.get("thinking"))
                .and_then(Value::as_str),
            Some("high")
        );
    }

    #[test]
    fn a_broken_agent_is_named_instead_of_offering_no_models() {
        let mut console = Fake::new(&[]);
        let choices = choices_from(Err("omp exited 127".to_string()), &mut console);
        assert!(choices.is_empty());
        assert!(
            console
                .out
                .contains("could not ask the agent for its models: omp exited 127"),
            "{}",
            console.out
        );
    }

    #[test]
    fn a_list_of_negative_telegram_ids_is_a_value_not_a_flag() {
        let (groups, modes) = parse_groups("-1001234,-1009876:all", "telegram");
        assert_eq!(groups, vec!["-1001234".to_string(), "-1009876".to_string()]);
        assert_eq!(modes.get("-1009876").map(String::as_str), Some("all"));
    }

    #[test]
    fn a_whatsapp_group_id_gets_its_server() {
        let (groups, _modes) = parse_groups("6281234567890,120363001", "whatsapp");
        assert_eq!(
            groups,
            vec![
                "6281234567890@g.us".to_string(),
                "120363001@g.us".to_string()
            ]
        );
    }

    #[test]
    fn a_value_is_typed_or_refused_with_the_reason() {
        let thinking: Vec<String> = THINKING_LEVELS
            .iter()
            .map(|level| level.to_string())
            .collect();
        assert_eq!(
            parse_value("approval", "YOLO", &thinking).expect("ok"),
            Value::String("yolo".into())
        );
        assert_eq!(
            parse_value("reasoning", "on", &thinking).expect("ok"),
            Value::Bool(true)
        );
        assert_eq!(
            parse_value("thinking", "inherit", &thinking).expect("ok"),
            Value::String("inherit".into())
        );
        for (field, raw, needle) in [
            ("approval", "deny", "choose write, yolo"),
            ("thinking", "loud", "choose off, auto"),
            ("reasoning", "maybe", "is not on or off"),
            ("model", "   ", "use inherit to fall back"),
        ] {
            let error = parse_value(field, raw, &thinking).expect_err("refused");
            assert!(error.to_string().contains(needle), "{field}: {error}");
        }
    }

    #[test]
    fn apply_value_inherits_by_dropping_the_key_and_the_empty_section() {
        let mut settings: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
        apply_value(&mut settings, "thinking", &Value::String("low".into()));
        assert_eq!(settings.len(), 1);
        apply_value(&mut settings, "thinking", &Value::String(INHERIT.into()));
        assert!(settings.is_empty());
    }
}
