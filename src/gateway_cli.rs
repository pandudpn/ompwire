//! Port of src/ompwire/gateway_cli.py: `ompwire gateway ...` — start, update, remove, list and
//! control the bots.
//!
//! `start` asks only what it does not know (platform, profile, credential, allow list, own
//! settings) and is safe to run again; `update` changes an existing gateway (gateway_update.rs);
//! `remove` asks which gateway and how far. `_run` is what a gateway's systemd unit executes. The
//! platform details come from `gateways::platform()`, so nothing here is specific to Telegram.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use crate::commands::GatewayArgs;
use crate::config;
use crate::gateway_update::{self, UpdateError};
use crate::gateways::{self, Gateway};
use crate::service;
use crate::setup;
use crate::update::{Console, Terminal};

/// Everything this CLI asks of the machine, so a test answers without systemd, the network or a
/// linked phone.
pub trait Rig {
    fn service_state(&self, gateway: &str) -> String;
    fn service_start(&self, gateway: &str, force: bool) -> i32;
    fn service_stop(&self, gateway: &str, disable: bool) -> i32;
    fn service_restart(&self, gateway: &str) -> i32;
    fn service_remove(&self, gateway: &str) -> i32;
    /// The bot behind a credential, "" when the platform rejects it.
    fn verify(&self, kind: &str, credential: &str) -> String;
    /// `@name` or `+number`: who this gateway is.
    fn identity(&self, gateway: &Gateway) -> String;
    /// The number this machine is linked as, as far as the store file knows.
    fn linked(&self, gateway: &str) -> Option<String>;
    /// Ask WhatsApp whether the link is still alive. `None` when it did not answer.
    fn check_link(&self, gateway: &str) -> Option<String>;
    /// Forget the link on this machine.
    fn unlink(&self, gateway: &str);
    /// Link a new device; the callbacks show the QR or the pairing code.
    fn link(
        &self,
        gateway: &str,
        phone: &str,
        on_qr: &(dyn Fn(&str) + Send + Sync),
        on_code: &(dyn Fn(&str) + Send + Sync),
    ) -> Result<String, String>;
    /// The groups the linked number is in, as (jid, name).
    fn joined_groups(&self, gateway: &str) -> Result<Vec<(String, String)>, String>;
    /// The last lines of this gateway's journal, or why they could not be read.
    fn logs(&self, gateway: &str) -> Result<String, String>;
    /// A credential typed into a hidden prompt; "" when there is nothing to read.
    fn secret(&self, prompt: &str) -> String;
    /// Ask for a persona and draft this gateway's SOUL.md. Not a question a script can answer.
    fn persona(&self, state_dir: &Path, model: &str);
}

pub struct Real;

impl Rig for Real {
    fn service_state(&self, gateway: &str) -> String {
        service::state(gateway)
    }

    fn service_start(&self, gateway: &str, force: bool) -> i32 {
        service::start(gateway, force, true)
    }

    fn service_stop(&self, gateway: &str, disable: bool) -> i32 {
        service::stop(gateway, disable)
    }

    fn service_restart(&self, gateway: &str) -> i32 {
        service::restart(gateway)
    }

    fn service_remove(&self, gateway: &str) -> i32 {
        service::remove(gateway, false, None, true)
    }

    fn verify(&self, kind: &str, credential: &str) -> String {
        gateways::verify(kind, credential)
    }

    fn identity(&self, gateway: &Gateway) -> String {
        gateways::identity(gateway)
    }

    fn linked(&self, gateway: &str) -> Option<String> {
        crate::wa_client::linked_number(&crate::wa_client::session_path(gateway))
    }

    fn check_link(&self, gateway: &str) -> Option<String> {
        let path = crate::wa_client::session_path(gateway);
        runtime().ok().and_then(|runtime| {
            runtime
                .block_on(crate::wa_client::check_link(&path))
                .filter(|number| !number.is_empty())
        })
    }

    fn unlink(&self, gateway: &str) {
        let _ = crate::wa_client::unlink(&crate::wa_client::session_path(gateway));
    }

    fn link(
        &self,
        gateway: &str,
        phone: &str,
        on_qr: &(dyn Fn(&str) + Send + Sync),
        on_code: &(dyn Fn(&str) + Send + Sync),
    ) -> Result<String, String> {
        let runtime = runtime().map_err(|exc| exc.to_string())?;
        // Linking happens in a scratch directory and only a finished link is moved into the
        // gateway's folder: a closed terminal or a kill cannot be relied on to run any cleanup.
        let scratch = paths_scratch();
        let path = crate::wa_client::session_path(gateway);
        let draft = scratch.join(path.file_name().unwrap_or_default());
        let result = runtime.block_on(crate::wa_client::link(&draft, on_qr, phone, on_code));
        if result.is_ok() {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            // whatsmeow held the thread; here only a finished link is moved into the gateway
            for suffix in ["", "-wal", "-shm"] {
                let from = PathBuf::from(format!("{}{suffix}", draft.display()));
                let to = PathBuf::from(format!("{}{suffix}", path.display()));
                if from.exists() {
                    let _ = std::fs::rename(&from, &to);
                }
            }
        }
        let _ = std::fs::remove_dir_all(&scratch);
        result.map_err(|exc| exc.to_string())
    }

    fn joined_groups(&self, gateway: &str) -> Result<Vec<(String, String)>, String> {
        let runtime = runtime().map_err(|exc| exc.to_string())?;
        runtime
            .block_on(crate::wa_client::joined_groups(
                &crate::wa_client::session_path(gateway),
            ))
            .map_err(|exc| exc.to_string())
    }

    fn logs(&self, gateway: &str) -> Result<String, String> {
        journal(gateway)
    }

    fn secret(&self, prompt: &str) -> String {
        ask_secret_line(prompt)
    }

    fn persona(&self, state_dir: &Path, model: &str) {
        crate::soul::wizard(state_dir, model);
    }
}

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
}

fn paths_scratch() -> PathBuf {
    let path = std::env::temp_dir().join(format!("ompwire-link-{}", uuid::Uuid::new_v4()));
    let _ = std::fs::create_dir_all(&path);
    path
}

/// Python's `!r` for a name a person typed: single quotes, so the message reads the same.
fn quoted(text: &str) -> String {
    format!("'{text}'")
}

/// A credential, read hidden when a terminal is available.
fn ask_secret_line(prompt: &str) -> String {
    setup::normalise_token(&setup::ask_secret(prompt, false))
}

/// A numbered menu; the chosen index, or None for an answer that is not on it.
fn choose(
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
    let answer = answer.trim();
    let answer = if answer.is_empty() {
        default.to_string()
    } else {
        answer.to_string()
    };
    answer
        .parse::<usize>()
        .ok()
        .filter(|chosen| (1..=options.len()).contains(chosen))
        .map(|chosen| chosen - 1)
}

/// Numbered how-to before a question, wrapped to the terminal.
fn print_steps(console: &mut dyn Console, title: &str, steps: &[&str]) {
    if steps.is_empty() {
        return;
    }
    let width = std::env::var("COLUMNS")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(88)
        .min(88);
    console.say(&format!("\n{title}:"));
    for (index, step) in steps.iter().enumerate() {
        for (offset, line) in wrap(step, width.saturating_sub(6)).iter().enumerate() {
            if offset == 0 {
                console.say(&format!("  {}. {line}", index + 1));
            } else {
                console.say(&format!("     {line}"));
            }
        }
    }
    console.say("");
}

fn wrap(text: &str, at: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        if line.is_empty() {
            line.push_str(word);
        } else if line.chars().count() + 1 + word.chars().count() <= at {
            line.push(' ');
            line.push_str(word);
        } else {
            lines.push(std::mem::take(&mut line));
            line.push_str(word);
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

fn allowed_ids(args: &GatewayArgs) -> Option<Vec<String>> {
    if args
        .allowed
        .split(',')
        .collect::<String>()
        .trim()
        .is_empty()
    {
        return None;
    }
    let ids: Vec<String> = args
        .allowed
        .split(',')
        .map(gateways::user_id)
        .filter(|id| !id.is_empty())
        .collect();
    Some(ids)
}

/// `--token` or `--token-stdin`, "" when neither, None when stdin was asked for but empty.
fn given_credential(args: &GatewayArgs, console: &mut dyn Console) -> Option<String> {
    let mut token = setup::normalise_token(&args.token);
    if token.is_empty() && args.token_stdin {
        token = setup::normalise_token(&console.input("").unwrap_or_default());
        if token.is_empty() {
            console.fail("FAIL --token-stdin was given but stdin was empty");
            return None;
        }
    }
    Some(token)
}

fn wants_new_credential(
    console: &mut dyn Console,
    current: &str,
    spec: &gateways::Platform,
) -> bool {
    console.say(&format!(
        "current {}: {}",
        spec.credential,
        gateways::mask(current)
    ));
    let answer = console
        .input("enter a new one? [y/N]: ")
        .unwrap_or_default();
    let answer = answer.trim().to_lowercase();
    answer == "y" || answer == "yes"
}

fn new_name(
    args: &GatewayArgs,
    console: &mut dyn Console,
    kind: &str,
    items: &[Gateway],
    ask: bool,
) -> Option<String> {
    let taken: Vec<&str> = items.iter().map(|item| item.name.as_str()).collect();
    let mut suggestion = kind.to_string();
    let mut counter = 2;
    while taken.contains(&suggestion.as_str()) {
        suggestion = format!("{kind}-{counter}");
        counter += 1;
    }
    if !ask || args.yes {
        return Some(suggestion);
    }
    loop {
        let answer = console
            .input(&format!(
                "name for the new {kind} gateway, used for its service and logs [{suggestion}]: "
            ))
            .unwrap_or_default();
        let answer = answer.trim().to_lowercase();
        let name = if answer.is_empty() {
            suggestion.clone()
        } else {
            answer
        };
        if taken.contains(&name.as_str()) {
            console.say(&format!(
                "     {} already exists; pick another name",
                quoted(&name)
            ));
            continue;
        }
        match gateways::validate_name(&name) {
            Ok(name) => return Some(name),
            Err(exc) => console.say(&format!("     {exc}")),
        }
    }
}

fn identity_line(rig: &dyn Rig, item: &Gateway) -> String {
    let credential = gateways::token(item);
    if credential.is_empty() {
        "no credential".to_string()
    } else {
        let found = rig.identity(item);
        if found.is_empty() {
            "credential rejected".to_string()
        } else {
            format!("credential {}", gateways::mask(&credential))
        }
    }
}

/// The platform to start, from `--platform` or a menu of the implemented ones.
fn start_platform(args: &GatewayArgs, console: &mut dyn Console) -> Option<String> {
    let mut kind = args.platform.trim().to_lowercase();
    if kind.is_empty() {
        if args.yes {
            kind = gateways::IMPLEMENTED[0].to_string();
        } else {
            console.say("platform:");
            let labels: Vec<String> = gateways::KINDS
                .iter()
                .map(|kind| {
                    if gateways::IMPLEMENTED.contains(kind) {
                        (*kind).to_string()
                    } else {
                        format!("{kind}   (not implemented yet)")
                    }
                })
                .collect();
            let Some(picked) = choose(console, "platform", &labels, 1) else {
                console.fail("FAIL that is not one of the platforms listed");
                return None;
            };
            kind = gateways::KINDS[picked].to_string();
        }
    }
    if !gateways::KINDS.contains(&kind.as_str()) {
        console.fail(&format!(
            "FAIL unknown platform {}; known: {}",
            quoted(&kind),
            gateways::KINDS.join(", ")
        ));
        return None;
    }
    if !gateways::IMPLEMENTED.contains(&kind.as_str()) {
        console.fail(&format!(
            "FAIL the {kind} transport is not implemented yet, so nothing is written. `ompwire \
             gateway types` shows what can run today."
        ));
        return None;
    }
    Some(kind)
}

/// Which gateway of this platform to start: (name, is_new). A menu when several exist.
fn start_profile(
    args: &GatewayArgs,
    console: &mut dyn Console,
    rig: &dyn Rig,
    kind: &str,
    items: &[Gateway],
) -> Option<(String, bool)> {
    let named = args.name.trim().to_lowercase();
    let mine: Vec<&Gateway> = items.iter().filter(|item| item.kind == kind).collect();
    if !named.is_empty() {
        if let Some(clash) = items
            .iter()
            .find(|item| item.name == named && item.kind != kind)
        {
            console.fail(&format!(
                "FAIL {} is a {} gateway, not {kind}",
                quoted(&named),
                clash.kind
            ));
            return None;
        }
        return match gateways::validate_name(&named) {
            Ok(name) => Some((name.clone(), items.iter().all(|item| item.name != name))),
            Err(exc) => {
                console.fail(&format!("FAIL {exc}"));
                None
            }
        };
    }
    if mine.is_empty() {
        // the first gateway of a platform gets a name too: it names the unit and the logs, and
        // renaming later means a new gateway, so the question belongs here and not after
        let name = new_name(args, console, kind, items, true)?;
        return Some((name, true));
    }
    if args.yes {
        if mine.len() == 1 {
            return Some((mine[0].name.clone(), false));
        }
        let names: Vec<&str> = mine.iter().map(|item| item.name.as_str()).collect();
        console.fail(&format!(
            "FAIL several {kind} gateways exist ({}); name one",
            names.join(", ")
        ));
        return None;
    }
    let mut labels: Vec<String> = mine
        .iter()
        .map(|item| format!("{}   ({})", item.name, identity_line(rig, item)))
        .collect();
    labels.push("add a new profile".to_string());
    console.say(&format!("{kind} gateways:"));
    let picked = choose(console, "which", &labels, 1)?;
    if picked < mine.len() {
        return Some((mine[picked].name.clone(), false));
    }
    let name = new_name(args, console, kind, items, true)?;
    Some((name, true))
}

/// A verified credential for this gateway, asking for one when there is none or it is rejected,
/// or when the person chose to replace it.
fn start_credential(
    args: &GatewayArgs,
    console: &mut dyn Console,
    rig: &dyn Rig,
    gateway: &Gateway,
    is_new: bool,
) -> Option<String> {
    let spec = match gateways::platform(&gateway.kind) {
        Ok(spec) => spec,
        Err(exc) => {
            console.fail(&format!("FAIL {exc}"));
            return None;
        }
    };
    let given = given_credential(args, console)?;
    let current = if is_new {
        String::new()
    } else {
        gateways::token(gateway)
    };
    let mut candidate = if !given.is_empty() {
        given.clone()
    } else if !current.is_empty()
        && !is_new
        && !args.yes
        && wants_new_credential(console, &current, &spec)
    {
        String::new()
    } else {
        current.clone()
    };
    let mut shown_steps = false;
    for attempt in 0..3 {
        if candidate.is_empty() {
            if args.yes {
                console.fail(&format!(
                    "FAIL no {} given; pass --token-stdin",
                    spec.credential
                ));
                return None;
            }
            if !shown_steps {
                // once, before the first question, also when a stored credential was rejected
                print_steps(
                    console,
                    &format!("how to get a {}", spec.credential),
                    spec.credential_steps,
                );
                shown_steps = true;
            }
            candidate = rig.secret(spec.credential);
            if candidate.is_empty() {
                console.fail("FAIL no credential given; nothing was written");
                return None;
            }
        }
        let identity = rig.verify(&gateway.kind, &candidate);
        if !identity.is_empty() {
            console.say(&format!("ok   credential valid: @{identity}"));
            return Some(candidate);
        }
        console.say(&format!("warn {} rejected that credential", gateway.kind));
        if !given.is_empty() || args.yes || attempt == 2 {
            console.fail("FAIL no valid credential; nothing was written");
            return None;
        }
        candidate = String::new();
    }
    None
}

/// A linked WhatsApp device for this gateway: kept when WhatsApp still knows it, linked by QR (or
/// a pairing code) when there is none, the phone removed it, or `--relink` asks for a new one.
fn start_link(
    args: &GatewayArgs,
    console: &mut dyn Console,
    rig: &dyn Rig,
    gateway: &Gateway,
) -> Option<String> {
    let current = rig.linked(&gateway.name);
    if let Some(_current) = &current
        && rig.service_state(&gateway.name) == "active"
    {
        // one device, one connection: the running gateway must let go before anything connects
        rig.service_stop(&gateway.name, false);
    }
    if let Some(current) = current.clone()
        && !args.relink
    {
        // the file says linked; only WhatsApp knows whether the phone still lists the device
        console.say(&format!(
            "--   checking the link to +{current} with WhatsApp…"
        ));
        match rig.check_link(&gateway.name) {
            None => {
                console.fail(
                    "FAIL WhatsApp did not answer within 30s; check the network and run again",
                );
                return None;
            }
            Some(alive) if !alive.is_empty() => {
                console.say(&format!("ok   linked as +{alive}"));
                return Some(alive);
            }
            Some(_) => {
                console.say(&format!(
                    "--   the phone no longer lists this device (+{current}); linking again"
                ));
            }
        }
    }
    if args.yes && args.pair_phone.is_empty() {
        console.fail(
            "FAIL a WhatsApp link needs the phone in hand; run without --yes, or pass \
             --pair-phone <number>",
        );
        return None;
    }
    if let Some(current) = &current {
        rig.unlink(&gateway.name);
        if args.relink {
            console.say(&format!(
                "--   forgot the link to +{current} on this machine; remove it on the phone too \
                 (Linked devices)"
            ));
        }
    }
    let spec = match gateways::platform("whatsapp") {
        Ok(spec) => spec,
        Err(exc) => {
            console.fail(&format!("FAIL {exc}"));
            return None;
        }
    };
    print_steps(
        console,
        "link the bot's WhatsApp number",
        spec.credential_steps,
    );
    let phone = gateways::user_id(&args.pair_phone);
    let scratch = paths_scratch();
    let qr_path = scratch.join("link-qr.svg");
    // the QR has to be visible while `link` waits for the scan, so it goes to the terminal the
    // command is running in, not through a console a test could be watching
    let on_qr = |data: &str| match qrcode::QrCode::new(data.as_bytes()) {
        Ok(code) => {
            let blocks = code
                .render::<qrcode::render::unicode::Dense1x2>()
                .quiet_zone(true)
                .build();
            println!("{blocks}");
            let svg = code
                .render::<qrcode::render::svg::Color>()
                .min_dimensions(320, 320)
                .build();
            let _ = std::fs::write(&qr_path, svg);
            println!(
                "     scan within ~20s; a new one follows if it expires (also saved: {})",
                qr_path.display()
            );
        }
        Err(exc) => println!("warn could not draw the QR code: {exc}"),
    };
    let on_code = |code: &str| {
        println!(
            "\n     on +{phone}: tap the WhatsApp notification, or Linked devices > Link with \
             phone number instead, and type:  {code}\n"
        );
    };
    let linked = rig.link(&gateway.name, &phone, &on_qr, &on_code);
    let _ = std::fs::remove_dir_all(&scratch);
    match linked {
        Ok(number) => {
            console.say(&format!("ok   linked as +{number}"));
            Some(number)
        }
        Err(_) => {
            console.fail("FAIL no device was linked in time; nothing was written");
            None
        }
    }
}

/// The groups (and, on Telegram, channels) a gateway listens in, and when it answers there.
fn start_groups(
    args: &GatewayArgs,
    console: &mut dyn Console,
    rig: &dyn Rig,
    gateway: &Gateway,
    is_new: bool,
) -> (
    Vec<String>,
    String,
    std::collections::BTreeMap<String, String>,
) {
    let mut groups = gateway.groups.clone();
    let mut modes = gateway.group_modes.clone();
    let mut mode = if args.group_mode.is_empty() {
        if gateway.group_mode.is_empty() {
            "mention".to_string()
        } else {
            gateway.group_mode.clone()
        }
    } else {
        args.group_mode.clone()
    }
    .to_lowercase();
    if let Some(given) = &args.groups {
        let (parsed_groups, parsed_modes) = gateway_update::parse_groups(given, &gateway.kind);
        groups = parsed_groups;
        modes = parsed_modes;
    } else if !args.yes && (is_new || groups.is_empty()) && std::io::stdin().is_terminal() {
        if gateway.kind == "whatsapp" {
            if rig.service_state(&gateway.name) == "active" {
                // one linked device, one connection: reading its groups would knock it off
                rig.service_stop(&gateway.name, false);
            }
            groups = pick_groups(console, rig, gateway, &groups);
        } else {
            let (parsed_groups, parsed_modes) = ask_telegram_chats(console, &groups);
            groups = parsed_groups;
            modes = parsed_modes;
        }
        if !groups.is_empty() && args.group_mode.is_empty() {
            console.say("\nin those chats, when should it answer?");
            let labels = [
                "mention: an @mention of the bot or a reply to it (groups)",
                "all: every message from an allowed member, every channel post",
                "read: never, it only reads",
            ];
            let default = gateways::GROUP_MODES
                .iter()
                .position(|candidate| *candidate == mode)
                .map(|index| index + 1)
                .unwrap_or(1);
            let labels: Vec<String> = labels.iter().map(|label| (*label).to_string()).collect();
            match choose(console, "mode", &labels, default) {
                Some(picked) => mode = gateways::GROUP_MODES[picked].to_string(),
                None => mode = "mention".to_string(),
            }
        }
    }
    if !gateways::GROUP_MODES.contains(&mode.as_str()) {
        console.say(&format!(
            "warn unknown group mode {}; using mention",
            quoted(&mode)
        ));
        mode = "mention".to_string();
    }
    let groups: Vec<String> = groups
        .iter()
        .map(|group| gateways::chat_id(group))
        .filter(|group| !group.is_empty())
        .collect();
    let modes = modes
        .into_iter()
        .filter(|(chat, _)| groups.contains(chat))
        .collect();
    (groups, mode, modes)
}

/// Telegram has no call that lists a bot's chats, so the ids are typed in.
fn ask_telegram_chats(
    console: &mut dyn Console,
    current: &[String],
) -> (Vec<String>, std::collections::BTreeMap<String, String>) {
    console.say(
        "\ngroups and channels (optional): the bot answers only in chats listed here.\n  1. \
         Easiest: leave this blank, add the bot to the group or channel once it runs, then\n      \
         `ompwire gateway update` lists that chat by name. The bot also sends you its id.\n  2. In \
         a group, to see an @mention of it, make the bot an admin, or turn privacy\n      mode off \
         in @BotFather (/setprivacy) and add it again. A reply to the bot and\n      \
         /command@the_bot reach it either way.\n  3. In a channel the bot must be an admin. A \
         channel has no sender: anyone who can\n      post there can talk to the agent, so list \
         only channels you control.",
    );
    let answer = console
        .input(&format!(
            "chat ids (comma separated, id:mode for its own mode, blank = {}): ",
            if current.is_empty() { "none" } else { "keep" }
        ))
        .unwrap_or_default();
    if answer.trim().is_empty() {
        return (current.to_vec(), Default::default());
    }
    gateway_update::parse_groups(&answer, "telegram")
}

/// Numbers from the list of groups the linked number is in; blank keeps it out of groups.
fn pick_groups(
    console: &mut dyn Console,
    rig: &dyn Rig,
    gateway: &Gateway,
    current: &[String],
) -> Vec<String> {
    console
        .say("\ngroups: the bot answers only in groups you list here (and only allowed numbers)");
    let found = match rig.joined_groups(&gateway.name) {
        Ok(found) => found,
        Err(exc) => {
            console.say(&format!(
                "warn could not read its groups ({exc}); add them later with --groups"
            ));
            return current.to_vec();
        }
    };
    if found.is_empty() {
        console.say(
            "--   this number is in no group yet; add it to one, then run gateway start again",
        );
        return current.to_vec();
    }
    for (index, (jid, name)) in found.iter().enumerate() {
        let mark = if current.contains(jid) {
            " (listed)"
        } else {
            ""
        };
        console.say(&format!("  {}. {name}  {jid}{mark}", index + 1));
    }
    let answer = console
        .input("which groups (numbers, comma separated, blank = none): ")
        .unwrap_or_default();
    answer
        .replace(' ', "")
        .split(',')
        .filter_map(|part| part.parse::<usize>().ok())
        .filter(|number| (1..=found.len()).contains(number))
        .map(|number| found[number - 1].0.clone())
        .collect()
}

/// The allow list: `--allowed` wins, otherwise the current one, asked for when empty.
fn start_allowed(
    args: &GatewayArgs,
    console: &mut dyn Console,
    gateway: &Gateway,
    spec: &gateways::Platform,
) -> Vec<String> {
    if let Some(given) = allowed_ids(args) {
        return given;
    }
    if !gateway.allowed.is_empty() || args.yes {
        return gateway.allowed.clone();
    }
    print_steps(
        console,
        &format!("who may talk to it: {}", spec.user_ids),
        spec.user_id_steps,
    );
    let answer = console
        .input(&format!(
            "allowed {} (comma separated, blank = nobody): ",
            spec.user_ids
        ))
        .unwrap_or_default();
    answer
        .split(',')
        .map(gateways::user_id)
        .filter(|user| !user.is_empty())
        .collect()
}

/// Settings a gateway is asked about on creation, as (section, key, question).
const OWN_QUESTIONS: [(&str, &str, &str); 3] = [
    ("agent", "model", "model (provider/id)"),
    ("agent", "cwd", "working directory"),
    ("agent", "approval_mode", "approval mode (write, yolo)"),
];

/// This gateway's own settings over config.toml.
fn start_settings(
    args: &GatewayArgs,
    console: &mut dyn Console,
    gateway: &Gateway,
    is_new: bool,
) -> std::collections::BTreeMap<String, serde_json::Map<String, serde_json::Value>> {
    let mut settings = gateway.settings.clone();
    let flags = [
        ("model", &args.model),
        ("cwd", &args.cwd),
        ("approval", &args.approval),
    ];
    for (field, raw) in flags {
        if raw.is_empty() {
            continue;
        }
        let thinking: Vec<String> = Vec::new();
        match gateway_update::parse_value(field, raw, &thinking) {
            Ok(value) => gateway_update::apply_value(&mut settings, field, &value),
            Err(UpdateError(message)) => console.say(&format!("warn {message}; not set")),
        }
    }
    if !is_new || args.yes || flags.iter().any(|(_, raw)| !raw.is_empty()) {
        return settings;
    }
    let shared = match config::load_config(None) {
        Ok(shared) => shared,
        Err(exc) => {
            console.say(&format!("warn {exc}"));
            return settings;
        }
    };
    console.say(
        "\nthis gateway can share config.toml with the others, or use its own model, working \
         directory and approval mode. Sessions, chat toggles and the log are its own either way.",
    );
    if choose(
        console,
        "settings",
        &["share config.toml".to_string(), "set its own".to_string()],
        1,
    ) != Some(1)
    {
        return settings;
    }
    for (section, key, question) in OWN_QUESTIONS {
        let current = shared.str(section, key, "");
        let answer = console
            .input(&format!(
                "{question} [{}]: ",
                if current.is_empty() {
                    "agent default".to_string()
                } else {
                    current
                }
            ))
            .unwrap_or_default();
        if !answer.trim().is_empty() {
            settings
                .entry(section.to_string())
                .or_default()
                .insert(key.to_string(), serde_json::json!(answer.trim()));
        }
    }
    settings
}

/// One command for the first start, a token reset and a plain restart.
fn gateway_start(
    args: &GatewayArgs,
    config_path: Option<&Path>,
    console: &mut dyn Console,
    rig: &dyn Rig,
) -> i32 {
    gateway_start_steps(args, config_path, console, rig).unwrap_or(1)
}

fn gateway_start_steps(
    args: &GatewayArgs,
    config_path: Option<&Path>,
    console: &mut dyn Console,
    rig: &dyn Rig,
) -> Option<i32> {
    let config = match config::load_config(config_path) {
        Ok(config) => config,
        Err(exc) => {
            console.fail(&format!("FAIL {exc}"));
            return Some(1);
        }
    };
    let items = match gateways::load() {
        Ok(items) => items,
        Err(exc) => {
            console.fail(&format!("FAIL {exc}"));
            return Some(1);
        }
    };

    let named = args.name.trim().to_lowercase();
    let existing = items.iter().find(|item| item.name == named);
    let mut platform = args.platform.clone();
    if let Some(existing) = existing
        && platform.is_empty()
    {
        platform = existing.kind.clone();
    }
    let platform_args = GatewayArgs {
        platform: platform.clone(),
        ..args.clone()
    };
    let kind = start_platform(&platform_args, console)?;
    let (name, is_new) = start_profile(args, console, rig, &kind, &items)?;
    let gateway = items
        .iter()
        .find(|item| item.name == name)
        .cloned()
        .unwrap_or_else(|| Gateway::new(name.clone()));
    let spec = match gateways::platform(&kind) {
        Ok(spec) => spec,
        Err(exc) => {
            console.fail(&format!("FAIL {exc}"));
            return Some(1);
        }
    };

    let credential = if kind == "whatsapp" {
        if start_link(args, console, rig, &gateway).is_none() {
            return Some(1);
        }
        String::new()
    } else {
        match start_credential(args, console, rig, &gateway, is_new) {
            Some(credential) => credential,
            None => return Some(1),
        }
    };
    let allowed = start_allowed(args, console, &gateway, &spec);
    let (groups, group_mode, group_modes) = start_groups(args, console, rig, &gateway, is_new);
    let settings = start_settings(args, console, &gateway, is_new);

    let changed_credential = kind != "whatsapp"
        && credential
            != if is_new {
                String::new()
            } else {
                gateways::token(&gateway)
            };
    if !is_new && changed_credential && rig.service_state(&name) == "active" {
        // one poller per credential: the old token must stop before the new one is stored
        rig.service_stop(&name, false);
    }

    // home is where schedules report; it follows the allow list only when that list changed
    let home = if allowed == gateway.allowed {
        gateway.home.clone()
    } else {
        allowed.first().cloned()
    };
    let updated = Gateway {
        name: name.clone(),
        kind: kind.clone(),
        enabled: gateway.enabled,
        allowed: allowed.clone(),
        home,
        groups,
        group_mode: group_mode.clone(),
        group_modes,
        settings,
    };
    let mut saved: Vec<Gateway> = items
        .iter()
        .map(|item| {
            if item.name == name {
                updated.clone()
            } else {
                item.clone()
            }
        })
        .collect();
    if is_new {
        saved.push(updated.clone());
    }
    if let Err(exc) = gateways::save(&saved) {
        console.fail(&format!("FAIL {exc}"));
        return Some(1);
    }
    if changed_credential {
        match gateways::set_token(&updated, &credential) {
            Ok(env_path) => console.say(&format!(
                "ok   credential stored in {} (0600)",
                env_path.display()
            )),
            Err(exc) => {
                console.fail(&format!("FAIL {exc}"));
                return Some(1);
            }
        }
    }
    console.say(&format!(
        "ok   gateway {}: {name} ({kind})",
        if is_new { "added" } else { "updated" }
    ));
    if allowed.is_empty() {
        console.say("warn no allowed users: nobody can talk to this gateway yet");
    } else {
        console.say(&format!(
            "ok   allowed {}: {}",
            spec.user_ids,
            allowed.join(", ")
        ));
    }
    let own: String = updated
        .group_modes
        .iter()
        .map(|(chat, mode)| format!(" ({chat}: {mode})"))
        .collect();
    console.say(&format!(
        "ok   groups and channels: {} · mode {group_mode}{own}",
        if updated.groups.is_empty() {
            "none".to_string()
        } else {
            updated.groups.join(", ")
        }
    ));
    let own: Vec<String> = updated
        .settings
        .values()
        .flat_map(|values| {
            values
                .iter()
                .map(|(key, value)| format!("{key}={}", config::value_text(value)))
        })
        .collect();
    console.say(&format!(
        "ok   settings: {} · state in {}",
        if own.is_empty() {
            "shared config.toml".to_string()
        } else {
            own.join(", ")
        },
        gateways::state_dir(&name).display()
    ));
    if is_new && !args.yes {
        let model = updated
            .settings
            .get("agent")
            .and_then(|values| values.get("model"))
            .map(config::value_text)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| config.str("agent", "model", ""));
        rig.persona(&gateways::state_dir(&name), &model);
    }

    if args.no_start {
        console.say(&format!(
            "--   not started (--no-start); `ompwire gateway start {name}` starts it"
        ));
        return Some(0);
    }
    if rig.service_state(&name) == "active" {
        return Some(rig.service_restart(&name));
    }
    Some(rig.service_start(&name, args.force))
}

/// Take one gateway away: its unit, its definition, its credential, and (if asked) its state.
fn gateway_remove(
    args: &GatewayArgs,
    config_path: Option<&Path>,
    console: &mut dyn Console,
    rig: &dyn Rig,
) -> i32 {
    if let Err(exc) = config::load_config(config_path) {
        console.fail(&format!("FAIL {exc}"));
        return 1;
    }
    let items = match gateways::load() {
        Ok(items) => items,
        Err(exc) => {
            console.fail(&format!("FAIL {exc}"));
            return 1;
        }
    };
    if items.is_empty() {
        console.say("no gateway configured; nothing to remove");
        return 0;
    }

    let mut name = args.name.trim().to_lowercase();
    if name.is_empty() {
        if args.yes {
            console.fail("FAIL name the gateway to remove; --yes never picks one for you");
            return 1;
        }
        console.say("gateways:");
        let labels: Vec<String> = items
            .iter()
            .map(|item| {
                format!(
                    "{}   ({}, {})",
                    item.name,
                    item.kind,
                    rig.service_state(&item.name)
                )
            })
            .collect();
        let Some(picked) = choose(console, "which", &labels, 1) else {
            console.fail("FAIL that is not one of the gateways listed");
            return 1;
        };
        name = items[picked].name.clone();
    }
    let Some(item) = items.iter().find(|entry| entry.name == name).cloned() else {
        let known: Vec<&str> = items.iter().map(|entry| entry.name.as_str()).collect();
        console.fail(&format!(
            "FAIL no gateway named {} (configured: {})",
            quoted(&name),
            known.join(", ")
        ));
        return 1;
    };

    let mut reporting: Vec<String> = crate::schedules::load()
        .map(|items| {
            items
                .into_iter()
                .filter(|(_, entry)| entry.gateway == name)
                .map(|(schedule, _)| schedule)
                .collect()
        })
        .unwrap_or_default();
    reporting.sort();
    if !reporting.is_empty() && !args.force {
        console.fail(&format!(
            "FAIL schedules still report to {}: {}. Remove them (`ompwire schedule remove \
             <name>`) or point them elsewhere first; --force removes the gateway anyway and their \
             next run fails.",
            quoted(&name),
            reporting.join(", ")
        ));
        return 1;
    }

    // the gateway's folder holds its definition and credential too; state is everything else
    let home = gateways::state_dir(&name);
    let own_state = home.is_dir()
        && std::fs::read_dir(&home)
            .map(|entries| {
                entries.flatten().any(|entry| {
                    let file = entry.file_name().to_string_lossy().into_owned();
                    file != "gateway.toml" && file != ".env"
                })
            })
            .unwrap_or(false);
    let keep_state;
    if args.yes {
        keep_state = !args.purge;
    } else {
        console.say(&format!("remove {}:", quoted(&name)));
        let choices = [
            "remove the gateway: unit, definition and credential; keep its sessions and log"
                .to_string(),
            format!(
                "full delete: also its sessions, chat toggles and log{}",
                if own_state {
                    ""
                } else {
                    " (none of its own to delete)"
                }
            ),
        ];
        let Some(choice) = choose(console, "how", &choices, 1) else {
            console.fail("FAIL that is not one of the choices listed");
            return 1;
        };
        keep_state = choice == 0;
        let typed = console
            .input(&format!("type {name} to confirm: "))
            .unwrap_or_default();
        if typed.trim() != name {
            console.say("--   not confirmed; nothing was removed");
            return 1;
        }
    }

    rig.service_remove(&name);
    if let Err(exc) = gateways::remove(&name) {
        console.fail(&format!("FAIL {exc}"));
        return 1;
    }
    console.say(&format!(
        "ok   removed gateway {} and its unit",
        quoted(&name)
    ));
    if gateways::unset_token(&item).unwrap_or(false) {
        console.say(&format!(
            "ok   credential removed from .env ({})",
            item.token_var()
        ));
    }
    if own_state && !keep_state {
        let _ = std::fs::remove_dir_all(&home);
        console.say(&format!(
            "ok   removed its sessions and log: {}",
            home.display()
        ));
    } else if own_state {
        console.say(&format!(
            "--   kept its sessions and log: {}",
            home.display()
        ));
    }
    if !reporting.is_empty() {
        console.say(&format!(
            "warn schedules that still report to {} will fail: {}",
            quoted(&name),
            reporting.join(", ")
        ));
    }
    0
}

/// One line per gateway: what runs it, and where its logs are.
fn gateway_status(
    args: &GatewayArgs,
    config_path: Option<&Path>,
    console: &mut dyn Console,
    rig: &dyn Rig,
) -> i32 {
    if let Err(exc) = config::load_config(config_path) {
        console.fail(&format!("FAIL {exc}"));
        return 1;
    }
    let items = match gateways::load() {
        Ok(items) => items,
        Err(exc) => {
            console.fail(&format!("FAIL {exc}"));
            return 1;
        }
    };
    let wanted = args.name.trim();
    let items: Vec<Gateway> = if wanted.is_empty() {
        items
    } else {
        items
            .into_iter()
            .filter(|item| item.name == wanted)
            .collect()
    };
    if wanted.is_empty() && items.is_empty() {
        console.say("no gateway configured. Run `ompwire gateway start`.");
        return 0;
    }
    if items.is_empty() {
        console.fail(&format!("FAIL no gateway named {}", quoted(wanted)));
        return 1;
    }
    for item in &items {
        let state = rig.service_state(&item.name);
        let unit = service::unit_name(&item.name);
        console.say(&format!("{}  {}  {state}", item.name, item.kind));
        console.say(&format!(
            "  unit   {}",
            service::unit_path(&item.name).display()
        ));
        console.say(&format!("  logs   journalctl --user -u {unit} -f"));
        if ["inactive", "failed", "no unit"].contains(&state.as_str()) {
            console.say(&format!("  start  ompwire gateway start {}", item.name));
        }
    }
    0
}

/// `journalctl --user` for one gateway's unit: the lines, or the reason there are none.
fn journal(gateway: &str) -> Result<String, String> {
    let unit = service::unit_name(gateway);
    match std::process::Command::new("journalctl")
        .args(["--user", "-u", &unit, "-n", "40", "--no-pager"])
        .output()
    {
        Ok(output) if output.status.success() => Ok(String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_string()),
        Ok(output) => Err(if output.stderr.is_empty() {
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        } else {
            String::from_utf8_lossy(&output.stderr).trim().to_string()
        }),
        Err(exc) => Err(exc.to_string()),
    }
}

fn gateway_logs(item: &Gateway, console: &mut dyn Console, rig: &dyn Rig) -> i32 {
    match rig.logs(&item.name) {
        Ok(text) => {
            console.say(&text);
            0
        }
        Err(exc) => {
            console.fail(&format!("FAIL journalctl: {exc}"));
            1
        }
    }
}

/// What the unit calls. Not a user-facing mode: systemd needs a foreground process, the CLI does
/// not offer one.
fn run_gateway(config_path: Option<&Path>, name: &str, force: bool) -> i32 {
    let config = match config::load_config(config_path) {
        Ok(config) => config,
        Err(exc) => {
            eprintln!("FAIL {exc}");
            return 1;
        }
    };
    for warning in &config.warnings {
        eprintln!("warn: {warning}");
    }

    let gateway = match gateways::selected(Some(&config), name) {
        Ok(gateway) => gateway,
        Err(exc) => {
            eprintln!("FAIL {exc}");
            return 1;
        }
    };
    if !gateway.implemented() {
        eprintln!(
            "FAIL the {} transport is not implemented yet; `ompwire gateway list` shows what can \
             run today",
            quoted(&gateway.kind)
        );
        return 1;
    }
    // before the lock: the old state is only moved while no process holds it
    for line in config::migrate_state_dir(None) {
        eprintln!("migrated {line}");
    }
    for line in gateways::migrate(&gateway.name) {
        eprintln!("migrated {line}");
    }

    // the agent comes after the gateway: a mistyped gateway name is the question the user just
    // asked, so answer that before complaining about something else
    let command = config.str("acp", "command", "omp");
    if setup::agent_path(&command).is_none() {
        eprintln!("FAIL agent not found: {command}. Run `ompwire setup` first.");
        return 1;
    }
    // this gateway's own config: its settings over config.toml, its own sessions, overrides, log
    let config = match gateways::config_for(&gateway, config_path) {
        Ok(config) => config,
        Err(exc) => {
            eprintln!("FAIL {exc}");
            return 1;
        }
    };
    if !gateways::ready(&gateway) {
        let hint = if gateway.kind == "telegram" {
            format!(" or set {}.", gateway.token_var())
        } else {
            ".".to_string()
        };
        eprintln!(
            "FAIL gateway {} is not connected to {}. Run `ompwire gateway start {}`{hint}",
            quoted(&gateway.name),
            gateway.kind,
            gateway.name
        );
        return 1;
    }

    let path = crate::lock::lock_path(&gateway.name);
    let handle = if force {
        eprintln!(
            "warn: --force skips the single-instance lock; two pollers make Telegram answer 409 \
             Conflict and drop updates"
        );
        None
    } else {
        match crate::lock::acquire(Some(&path)) {
            Ok(handle) => Some(handle),
            Err(crate::lock::LockError::AlreadyRunning { pid, .. }) => {
                eprintln!(
                    "FAIL gateway {} is already running (pid {pid}).\n     stop it, or use \
                     `ompwire gateway restart {}`;\n     `ompwire gateway list` shows it. --force \
                     starts anyway, at the risk of Telegram 409 Conflict.",
                    quoted(&gateway.name),
                    gateway.name
                );
                return 1;
            }
            Err(crate::lock::LockError::Io(exc)) => {
                eprintln!("FAIL {exc}");
                return 1;
            }
        }
    };

    let code = if gateway.kind == "whatsapp" {
        crate::wa_outbox::register_delivery();
        match runtime() {
            Ok(runtime) => match runtime.block_on(crate::whatsapp::serve(config)) {
                Ok(code) => code,
                Err(exc) => {
                    eprintln!("error: {exc}");
                    1
                }
            },
            Err(exc) => {
                eprintln!("FAIL {exc}");
                1
            }
        }
    } else {
        crate::tg_surface::register_delivery();
        crate::telegram::serve(config)
    };
    crate::lock::release(handle, Some(&path));
    code
}

fn gateway(
    args: &GatewayArgs,
    config_path: Option<&Path>,
    console: &mut dyn Console,
    rig: &dyn Rig,
) -> i32 {
    let action = args.action.clone();
    if action.is_empty() {
        console.say(&help_text());
        return 0;
    }
    if action != "_run" {
        // an older install's definitions and credentials, so list/start/remove see its bots;
        // `_run` migrates for itself, state included, before it takes its lock
        for line in gateways::migrate("") {
            console.say(&format!("migrated {line}"));
        }
    }
    let name = if args.name_flag.is_empty() {
        args.name.clone()
    } else {
        args.name_flag.clone()
    };
    let args = GatewayArgs {
        name: name.clone(),
        ..args.clone()
    };

    if action == "types" {
        for (index, kind) in gateways::KINDS.iter().enumerate() {
            let mark = if gateways::IMPLEMENTED.contains(kind) {
                "implemented"
            } else {
                "not implemented yet"
            };
            console.say(&format!("  {}. {kind:<9} {mark}", index + 1));
        }
        return 0;
    }

    if action == "list" {
        if let Err(exc) = config::load_config(config_path) {
            console.fail(&format!("FAIL {exc}"));
            return 1;
        }
        let items = match gateways::load() {
            Ok(items) => items,
            Err(exc) => {
                console.fail(&format!("FAIL {exc}"));
                return 1;
            }
        };
        if items.is_empty() {
            console.say("no gateway configured. Run `ompwire gateway start`.");
            return 0;
        }
        let width = items
            .iter()
            .map(|item| item.name.chars().count())
            .max()
            .unwrap_or(0);
        for item in &items {
            let identity = if !gateways::ready(item) {
                if item.kind == "whatsapp" {
                    "not linked".to_string()
                } else {
                    "no credential".to_string()
                }
            } else {
                let found = rig.identity(item);
                if found.is_empty() {
                    "credential rejected".to_string()
                } else {
                    found
                }
            };
            let allowed = if item.allowed.is_empty() {
                "none".to_string()
            } else {
                item.allowed.join(", ")
            };
            console.say(&format!(
                "{:<width$}  {:<9} {identity:<24} users {allowed:<12} {}",
                item.name,
                item.kind,
                rig.service_state(&item.name)
            ));
        }
        return 0;
    }

    if action == "remove" || action == "rm" {
        return gateway_remove(&args, config_path, console, rig);
    }

    if action == "start" {
        return gateway_start(&args, config_path, console, rig);
    }
    if action == "update" {
        let update_args = gateway_update::UpdateArgs {
            name: name.clone(),
            model: args.model.clone(),
            cwd: args.cwd.clone(),
            approval: args.approval.clone(),
            thinking: args.thinking.clone(),
            reasoning: args.reasoning.clone(),
            verbose: args.verbose.clone(),
            groups: args.groups.clone(),
            group_mode: args.group_mode.clone(),
            yes: args.yes,
            no_start: args.no_start,
        };
        return gateway_update::run(&update_args);
    }
    if action == "status" {
        return gateway_status(&args, config_path, console, rig);
    }
    if action == "logs" {
        let item = match gateways::selected(None, &name) {
            Ok(item) => item,
            Err(exc) => {
                console.fail(&format!("FAIL {exc}"));
                return 1;
            }
        };
        return gateway_logs(&item, console, rig);
    }
    let gateway = match gateways::selected(None, &name) {
        Ok(gateway) => gateway,
        Err(exc) => {
            console.fail(&format!("FAIL {exc}"));
            return 1;
        }
    };
    if ["stop", "restart", "_run"].contains(&action.as_str()) && !gateway.implemented() {
        console.fail(&format!(
            "FAIL the {} transport is not implemented yet; `ompwire gateway types` shows what can \
             run today",
            quoted(&gateway.kind)
        ));
        return 1;
    }
    match action.as_str() {
        "_run" => run_gateway(config_path, &gateway.name, args.force),
        "stop" => rig.service_stop(&gateway.name, true),
        "restart" => rig.service_restart(&gateway.name),
        other => {
            console.fail(&format!("FAIL unknown action {other}"));
            1
        }
    }
}

fn help_text() -> String {
    crate::commands::help_for("gateway")
}

pub fn run(args: &GatewayArgs, config_path: Option<&Path>) -> i32 {
    run_with(args, config_path, &Real, &mut Terminal)
}

pub fn run_with(
    args: &GatewayArgs,
    config_path: Option<&Path>,
    rig: &dyn Rig,
    console: &mut dyn Console,
) -> i32 {
    gateway(args, config_path, console, rig)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;

    struct Fake {
        state: String,
        identity: String,
        verified: String,
        /// what `systemctl start` would answer: 1 on a machine with no systemd --user
        start_code: i32,
        /// every credential this platform accepts, when a test needs more than one
        accepted: std::cell::RefCell<Vec<String>>,
        secrets: std::cell::RefCell<std::collections::VecDeque<String>>,
        calls: std::cell::RefCell<Vec<(String, String)>>,
        running: std::cell::RefCell<Vec<String>>,
        /// every question a hidden prompt asked
        prompts: std::cell::RefCell<Vec<String>>,
        journal: String,
        personas: std::cell::RefCell<Vec<String>>,
    }

    impl Fake {
        fn new() -> Fake {
            Fake {
                state: "no unit".into(),
                identity: String::new(),
                verified: String::new(),
                start_code: 0,
                accepted: std::cell::RefCell::new(Vec::new()),
                secrets: std::cell::RefCell::new(std::collections::VecDeque::new()),
                calls: std::cell::RefCell::new(Vec::new()),
                running: std::cell::RefCell::new(Vec::new()),
                prompts: std::cell::RefCell::new(Vec::new()),
                journal: String::new(),
                personas: std::cell::RefCell::new(Vec::new()),
            }
        }

        fn record(&self, action: &str, name: &str, value: &str) {
            self.calls
                .borrow_mut()
                .push((action.to_string(), format!("{name}|{value}")));
        }
    }

    impl Rig for Fake {
        fn service_state(&self, name: &str) -> String {
            if self.running.borrow().iter().any(|run| run == name) {
                "active".to_string()
            } else {
                self.state.clone()
            }
        }

        fn service_start(&self, gateway: &str, force: bool) -> i32 {
            self.record("start", gateway, if force { "force" } else { "" });
            self.running.borrow_mut().push(gateway.to_string());
            self.start_code
        }

        fn service_stop(&self, gateway: &str, disable: bool) -> i32 {
            self.record("stop", gateway, if disable { "disable" } else { "" });
            self.running.borrow_mut().retain(|run| run != gateway);
            0
        }

        fn service_restart(&self, gateway: &str) -> i32 {
            self.record("restart", gateway, "");
            0
        }

        fn service_remove(&self, gateway: &str) -> i32 {
            self.record("remove", gateway, "");
            0
        }

        fn verify(&self, _kind: &str, credential: &str) -> String {
            self.record("verify", "", credential);
            let accepted = self.accepted.borrow();
            let valid = if accepted.is_empty() {
                credential == self.verified
            } else {
                accepted.iter().any(|token| token == credential)
            };
            if valid {
                "good_bot".to_string()
            } else {
                String::new()
            }
        }

        fn identity(&self, _gateway: &Gateway) -> String {
            self.identity.clone()
        }

        fn linked(&self, _gateway: &str) -> Option<String> {
            None
        }

        fn check_link(&self, _gateway: &str) -> Option<String> {
            None
        }

        fn unlink(&self, _gateway: &str) {}

        fn link(
            &self,
            _gateway: &str,
            _phone: &str,
            _on_qr: &(dyn Fn(&str) + Send + Sync),
            _on_code: &(dyn Fn(&str) + Send + Sync),
        ) -> Result<String, String> {
            Err("time out".into())
        }

        fn joined_groups(&self, _gateway: &str) -> Result<Vec<(String, String)>, String> {
            Ok(Vec::new())
        }

        fn logs(&self, _gateway: &str) -> Result<String, String> {
            Ok(self.journal.clone())
        }

        fn secret(&self, prompt: &str) -> String {
            self.prompts.borrow_mut().push(prompt.to_string());
            self.secrets.borrow_mut().pop_front().unwrap_or_default()
        }

        fn persona(&self, _state_dir: &Path, model: &str) {
            self.personas.borrow_mut().push(model.to_string());
        }
    }

    struct Answers {
        lines: std::cell::RefCell<std::collections::VecDeque<String>>,
        said: std::cell::RefCell<Vec<String>>,
        failed: std::cell::RefCell<Vec<String>>,
        /// every question asked, in order
        prompts: std::cell::RefCell<Vec<String>>,
    }

    impl Answers {
        fn new(lines: &[&str]) -> Answers {
            Answers {
                lines: std::cell::RefCell::new(lines.iter().map(|line| line.to_string()).collect()),
                said: std::cell::RefCell::new(Vec::new()),
                failed: std::cell::RefCell::new(Vec::new()),
                prompts: std::cell::RefCell::new(Vec::new()),
            }
        }

        fn out(&self) -> String {
            self.said.borrow().join("\n")
        }

        fn err(&self) -> String {
            self.failed.borrow().join("\n")
        }

        fn asked(&self) -> String {
            self.prompts.borrow().join("\n")
        }
    }

    impl Console for Answers {
        fn say(&mut self, text: &str) {
            self.said.borrow_mut().push(text.to_string());
        }

        fn fail(&mut self, text: &str) {
            self.failed.borrow_mut().push(text.to_string());
        }

        fn input(&mut self, prompt: &str) -> Option<String> {
            self.prompts.borrow_mut().push(prompt.to_string());
            self.lines.borrow_mut().pop_front()
        }

        fn tty(&self) -> bool {
            true
        }
    }

    fn args(action: &str) -> GatewayArgs {
        GatewayArgs {
            action: action.into(),
            ..GatewayArgs::default()
        }
    }

    fn add(name: &str) -> Gateway {
        gateways::add(name).expect("add")
    }

    #[test]
    fn list_says_how_to_add_the_first_gateway() {
        let _sandbox = Sandbox::new();
        let mut console = Answers::new(&[]);
        assert_eq!(gateway(&args("list"), None, &mut console, &Fake::new()), 0);
        assert!(console.out().contains("gateway start"));
    }

    #[test]
    fn list_shows_identity_users_and_state() {
        let _sandbox = Sandbox::new();
        let mut fake = Fake::new();
        fake.identity = "@vidura_omp_bot".into();
        gateways::add_with(
            "telegram",
            "telegram",
            &["749994884".to_string()],
            None,
            true,
        )
        .expect("add");
        gateways::set_token(&Gateway::new("telegram"), "tok").expect("token");

        let mut console = Answers::new(&[]);
        assert_eq!(gateway(&args("list"), None, &mut console, &fake), 0);
        let out = console.out();
        assert!(out.contains("@vidura_omp_bot"));
        assert!(out.contains("749994884"));
        assert!(out.contains("no unit"));
    }

    #[test]
    fn list_marks_a_dead_credential() {
        let _sandbox = Sandbox::new();
        add("telegram");
        gateways::set_token(&Gateway::new("telegram"), "tok").expect("token");
        let mut console = Answers::new(&[]);
        assert_eq!(gateway(&args("list"), None, &mut console, &Fake::new()), 0);
        assert!(console.out().contains("credential rejected"));
    }

    #[test]
    fn remove_deletes_the_definition() {
        let _sandbox = Sandbox::new();
        add("telegram");
        let mut console = Answers::new(&[]);
        let mut args = args("remove");
        args.name = "telegram".into();
        args.yes = true;
        assert_eq!(gateway(&args, None, &mut console, &Fake::new()), 0);
        assert!(gateways::load().expect("load").is_empty());
        assert!(console.out().contains("removed gateway"));
    }

    #[test]
    fn a_second_gateway_must_be_named() {
        let _sandbox = Sandbox::new();
        add("telegram");
        add("telegram-2");
        let mut console = Answers::new(&[]);
        assert_eq!(gateway(&args("stop"), None, &mut console, &Fake::new()), 1);
        assert!(console.err().contains("name one"));
    }

    #[test]
    fn status_reports_state_unit_and_logs() {
        let _sandbox = Sandbox::new();
        gateways::add_with("telegram", "telegram", &["42".to_string()], None, true).expect("add");
        let mut console = Answers::new(&[]);
        assert_eq!(
            gateway(&args("status"), None, &mut console, &Fake::new()),
            0
        );
        let out = console.out();
        assert!(out.contains("telegram  telegram  no unit"));
        assert!(out.contains("ompwire-telegram.service"));
        assert!(out.contains("gateway start telegram"));
    }

    #[test]
    fn status_for_one_gateway_only() {
        let _sandbox = Sandbox::new();
        add("telegram");
        add("telegram-2");
        let mut console = Answers::new(&[]);
        let mut flags = args("status");
        flags.name = "telegram-2".into();
        assert_eq!(gateway(&flags, None, &mut console, &Fake::new()), 0);
        let out = console.out();
        assert!(out.contains("telegram-2"));
        assert!(!out.contains("telegram  telegram"));
    }

    #[test]
    fn bare_gateway_prints_its_help() {
        let _sandbox = Sandbox::new();
        let mut console = Answers::new(&[]);
        assert_eq!(gateway(&args(""), None, &mut console, &Fake::new()), 0);
        let out = console.out();
        assert!(out.contains("usage: ompwire gateway"));
        assert!(out.contains("--platform"));
    }

    #[test]
    fn a_scripted_start_needs_no_prompt_and_stores_the_credential() {
        let _sandbox = Sandbox::new();
        let mut fake = Fake::new();
        fake.verified = "123:abcdef".into();
        let mut console = Answers::new(&["123:abcdef", ""]);
        let mut flags = args("start");
        flags.platform = "telegram".into();
        flags.token_stdin = true;
        flags.yes = true;
        flags.allowed = "11, 22".into();

        assert_eq!(gateway(&flags, None, &mut console, &fake), 0);
        let items = gateways::load().expect("load");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "telegram");
        assert_eq!(items[0].allowed, vec!["11", "22"]);
        assert!(console.out().contains("credential valid: @good_bot"));
        assert_eq!(
            fake.calls.borrow().last().map(|call| call.0.as_str()),
            Some("start")
        );
    }

    #[test]
    fn a_rejected_credential_writes_nothing() {
        let _sandbox = Sandbox::new();
        let mut fake = Fake::new();
        fake.verified = "good:token".into();
        let mut console = Answers::new(&["123:wrong"]);
        let mut flags = args("start");
        flags.platform = "telegram".into();
        flags.token_stdin = true;
        flags.yes = true;

        assert_eq!(gateway(&flags, None, &mut console, &fake), 1);
        assert!(console.err().contains("no valid credential"));
        assert!(gateways::load().expect("load").is_empty());
        assert!(fake.calls.borrow().iter().all(|call| call.0 != "start"));
    }

    #[test]
    fn a_scripted_start_sets_its_own_settings_with_flags() {
        let _sandbox = Sandbox::new();
        let mut fake = Fake::new();
        fake.verified = "123:abcdef".into();
        let mut console = Answers::new(&["123:abcdef"]);
        let mut flags = args("start");
        flags.name = "work".into();
        flags.platform = "telegram".into();
        flags.token_stdin = true;
        flags.allowed = "5".into();
        flags.model = "x/y".into();
        flags.approval = "yolo".into();
        flags.yes = true;

        assert_eq!(gateway(&flags, None, &mut console, &fake), 0);
        let work = gateways::get("work").expect("work");
        assert_eq!(work.settings.get("agent").expect("agent")["model"], "x/y");
        assert_eq!(
            work.settings.get("agent").expect("agent")["approval_mode"],
            "yolo"
        );
    }

    #[test]
    fn an_unattended_whatsapp_start_cannot_link_and_writes_nothing() {
        let _sandbox = Sandbox::new();
        let mut console = Answers::new(&[]);
        let mut flags = args("start");
        flags.platform = "whatsapp".into();
        flags.yes = true;
        flags.allowed = "6281234567890".into();

        assert_eq!(gateway(&flags, None, &mut console, &Fake::new()), 1);
        assert!(console.err().contains("needs the phone in hand"));
        assert!(gateways::load().expect("load").is_empty());
    }

    #[test]
    fn an_out_of_range_menu_answer_stops_before_writing() {
        let _sandbox = Sandbox::new();
        let mut console = Answers::new(&["9"]);
        let mut flags = args("start");
        flags.name = "x".into();
        assert_eq!(gateway(&flags, None, &mut console, &Fake::new()), 1);
        assert!(console.err().contains("not one of the platforms"));
    }

    #[test]
    fn remove_refuses_while_a_schedule_reports_to_it() {
        let _sandbox = Sandbox::new();
        add("telegram");
        add("work");
        crate::schedules::save_to(
            &std::collections::BTreeMap::from([(
                "morning".to_string(),
                crate::schedules::Schedule {
                    name: "morning".into(),
                    cron: "0 7 * * *".into(),
                    prompt: "p".into(),
                    gateway: "work".into(),
                    ..Default::default()
                },
            )]),
            &crate::paths::schedules_file(),
        )
        .expect("save");
        let mut console = Answers::new(&[]);
        let mut flags = args("remove");
        flags.name = "work".into();
        flags.yes = true;
        assert_eq!(gateway(&flags, None, &mut console, &Fake::new()), 1);
        assert!(console.err().contains("morning"));
        assert_eq!(gateways::load().expect("load").len(), 2);
    }

    #[test]
    fn yes_never_picks_a_gateway_to_remove() {
        let _sandbox = Sandbox::new();
        add("telegram");
        add("work");
        let mut console = Answers::new(&[]);
        let mut flags = args("remove");
        flags.yes = true;
        assert_eq!(gateway(&flags, None, &mut console, &Fake::new()), 1);
        assert_eq!(gateways::load().expect("load").len(), 2);
    }

    #[test]
    fn remove_asks_which_then_keeps_state_by_default() {
        let _sandbox = Sandbox::new();
        add("telegram");
        add("work");
        let state = gateways::state_dir("work");
        std::fs::create_dir_all(&state).expect("state");
        std::fs::write(state.join("sessions.db"), "x").expect("sessions");
        let mut console = Answers::new(&["2", "1", "work"]);

        assert_eq!(
            gateway(&args("remove"), None, &mut console, &Fake::new()),
            0
        );
        assert_eq!(
            gateways::load()
                .expect("load")
                .iter()
                .map(|item| item.name.clone())
                .collect::<Vec<_>>(),
            vec!["telegram"]
        );
        assert!(state.is_dir(), "kept");
        assert!(console.out().contains("kept its sessions and log"));
    }

    #[test]
    fn full_delete_removes_the_state_too() {
        let _sandbox = Sandbox::new();
        add("telegram");
        add("work");
        let state = gateways::state_dir("work");
        std::fs::create_dir_all(&state).expect("state");
        std::fs::write(state.join("sessions.db"), "x").expect("sessions");
        let mut console = Answers::new(&["2", "2", "work"]);

        assert_eq!(
            gateway(&args("remove"), None, &mut console, &Fake::new()),
            0
        );
        assert!(!state.exists());
    }

    #[test]
    fn remove_needs_the_name_typed_back() {
        let _sandbox = Sandbox::new();
        add("telegram");
        add("work");
        let mut console = Answers::new(&["2", "2", "wrok"]);
        assert_eq!(
            gateway(&args("remove"), None, &mut console, &Fake::new()),
            1
        );
        assert_eq!(gateways::load().expect("load").len(), 2);
        assert!(console.out().contains("not confirmed"));
    }

    #[test]
    fn input_that_ends_mid_question_is_a_message_not_a_panic() {
        let _sandbox = Sandbox::new();
        let mut console = Answers::new(&[]);
        let mut flags = args("start");
        flags.name = "x".into();
        assert_eq!(gateway_start(&flags, None, &mut console, &Fake::new()), 1);
        assert!(gateways::load().expect("load").is_empty());
    }

    #[test]
    fn an_old_installs_bot_is_found_by_gateway_list() {
        let _sandbox = Sandbox::new();
        std::fs::create_dir_all(crate::paths::config_dir()).expect("config dir");
        std::fs::write(
            crate::paths::config_file(),
            "[telegram]\nallowed_users = [42]\n",
        )
        .expect("config");
        std::fs::write(crate::paths::env_file(), "TELEGRAM_BOT_TOKEN=9:old\n").expect(".env");
        let mut fake = Fake::new();
        fake.identity = "@old_bot".into();
        let mut console = Answers::new(&[]);
        assert_eq!(gateway(&args("list"), None, &mut console, &fake), 0);
        let out = console.out();
        assert!(out.contains("migrated definitions"));
        assert!(out.contains("@old_bot"));
        assert!(out.contains("42"));
    }

    #[test]
    fn a_group_list_is_parsed_with_a_mode_of_its_own() {
        let (groups, modes) = gateway_update::parse_groups("-1001,-1002:all", "telegram");
        assert_eq!(groups, vec!["-1001", "-1002"]);
        assert_eq!(modes.get("-1002").map(String::as_str), Some("all"));
    }

    fn env_text() -> String {
        let mut text = String::new();
        for (_, path) in crate::gateways::stores(None).unwrap_or_default() {
            let _ = path;
        }
        for entry in std::fs::read_dir(crate::paths::gateways_dir())
            .into_iter()
            .flatten()
        {
            let Ok(entry) = entry else { continue };
            let file = entry.path().join(".env");
            if let Ok(body) = std::fs::read_to_string(file) {
                text.push_str(&body);
            }
        }
        text
    }

    #[test]
    fn existing_profiles_are_listed_with_a_masked_credential() {
        let _sandbox = Sandbox::new();
        let mut fake = Fake::new();
        fake.identity = "@telegram_bot".into();
        fake.verified = "123456:secretvalue".into();
        gateways::add_with("telegram", "telegram", &["42".to_string()], None, true).expect("add");
        gateways::set_token(&Gateway::new("telegram"), "123456:secretvalue").expect("token");
        fake.running.borrow_mut().push("telegram".into());

        let mut console = Answers::new(&["1", "1", "n"]);
        assert_eq!(gateway(&args("start"), None, &mut console, &fake), 0);
        let out = console.out();
        assert!(out.contains("credential 1234…alue"), "{out}");
        assert!(out.contains("add a new profile"));
        assert!(
            !out.contains("secretvalue"),
            "the credential itself is never printed"
        );
        assert!(
            !out.contains("/newbot"),
            "a stored credential is not asked for again"
        );
        // it was running, so the unit is restarted rather than started twice
        assert_eq!(
            fake.calls.borrow().last().map(|call| call.0.as_str()),
            Some("restart")
        );
    }

    #[test]
    fn rerunning_start_is_safe_and_asks_for_nothing() {
        let _sandbox = Sandbox::new();
        let mut fake = Fake::new();
        fake.identity = "@telegram_bot".into();
        fake.verified = "123:abc".into();
        gateways::add_with("telegram", "telegram", &["42".to_string()], None, true).expect("add");
        gateways::set_token(&Gateway::new("telegram"), "123:abc").expect("token");
        let definition = gateways::gateway_file("telegram");
        let before = (
            env_text(),
            std::fs::read_to_string(&definition).expect("definition"),
        );

        let mut console = Answers::new(&["1", "1", "n"]);
        let mut flags = args("start");
        flags.name = "telegram".into();
        flags.yes = true;
        assert_eq!(gateway(&flags, None, &mut console, &fake), 0);
        assert!(!console.out().contains("/newbot"));
        // nothing left to learn: no credential and no user-id how-to on a rerun
        assert!(!console.out().contains("@userinfobot"));
        assert_eq!(
            (
                env_text(),
                std::fs::read_to_string(&definition).expect("definition")
            ),
            before,
            "a rerun rewrites nothing"
        );
    }

    #[test]
    fn replacing_a_credential_stops_the_old_poller_first() {
        let _sandbox = Sandbox::new();
        let mut fake = Fake::new();
        fake.identity = "@telegram_bot".into();
        fake.verified = "222:new".into();
        fake.secrets.borrow_mut().push_back("222:new".into());
        gateways::add_with("telegram", "telegram", &["42".to_string()], None, true).expect("add");
        gateways::set_token(&Gateway::new("telegram"), "111:old").expect("token");
        fake.running.borrow_mut().push("telegram".into());

        let mut console = Answers::new(&["1", "1", "y"]);
        assert_eq!(gateway(&args("start"), None, &mut console, &fake), 0);

        let calls: Vec<String> = fake
            .calls
            .borrow()
            .iter()
            .map(|call| call.0.clone())
            .collect();
        // the new credential is verified, then the old poller stops before the new token lands
        assert_eq!(calls, vec!["verify", "stop", "start"], "{calls:?}");
        assert!(env_text().contains("222:new"));
        assert_eq!(
            gateways::get("telegram").expect("gateway").allowed,
            vec!["42"]
        );
    }

    #[test]
    fn no_start_saves_without_starting() {
        let _sandbox = Sandbox::new();
        let mut fake = Fake::new();
        fake.verified = "123:abcdef".into();
        let mut console = Answers::new(&["123:abcdef"]);
        let mut flags = args("start");
        flags.platform = "telegram".into();
        flags.name = "telegram".into();
        flags.token_stdin = true;
        flags.allowed = "1".into();
        flags.yes = true;
        flags.no_start = true;

        assert_eq!(gateway(&flags, None, &mut console, &fake), 0);
        assert!(fake.calls.borrow().iter().all(|call| call.0 == "verify"));
        assert_eq!(gateways::load().expect("load")[0].name, "telegram");
        assert!(console.out().contains("not started (--no-start)"));
    }

    #[test]
    fn start_preserves_a_disabled_gateway() {
        let _sandbox = Sandbox::new();
        let mut fake = Fake::new();
        fake.verified = "123:abcdef".into();
        gateways::add_with("telegram", "telegram", &["1".to_string()], None, false).expect("add");
        let mut console = Answers::new(&["123:abcdef"]);
        let mut flags = args("start");
        flags.name = "telegram".into();
        flags.token_stdin = true;
        flags.yes = true;

        assert_eq!(gateway(&flags, None, &mut console, &fake), 0);
        assert!(!gateways::get("telegram").expect("gateway").enabled);
    }

    #[test]
    fn add_a_new_profile_on_a_platform_that_has_one() {
        let _sandbox = Sandbox::new();
        let mut fake = Fake::new();
        fake.identity = "@first_bot".into();
        fake.verified = "222:second".into();
        fake.secrets.borrow_mut().push_back("222:second".into());
        gateways::add_with("telegram", "telegram", &["42".to_string()], None, true).expect("add");
        gateways::set_token(&Gateway::new("telegram"), "111:first").expect("token");

        let mut console = Answers::new(&["1", "2", "work", "77"]);
        assert_eq!(gateway(&args("start"), None, &mut console, &fake), 0);

        let items = gateways::load().expect("load");
        let mut names: Vec<&str> = items.iter().map(|item| item.name.as_str()).collect();
        names.sort();
        assert_eq!(names, vec!["telegram", "work"]);
        assert_eq!(gateways::get("work").expect("work").allowed, vec!["77"]);
        let env = env_text();
        assert!(
            env.contains("111:first") && env.contains("222:second"),
            "one credential each"
        );
        assert_eq!(
            fake.calls.borrow().last().map(|call| call.0.as_str()),
            Some("start")
        );
    }

    #[test]
    fn purge_removes_the_first_gateways_state_too() {
        let _sandbox = Sandbox::new();
        let mut fake = Fake::new();
        fake.verified = "111:first".into();
        gateways::add_with("telegram", "telegram", &["1".to_string()], None, true).expect("add");
        gateways::set_token(&Gateway::new("telegram"), "111:first").expect("token");
        let home = gateways::state_dir("telegram");
        std::fs::create_dir_all(&home).expect("state");
        std::fs::write(home.join("sessions.db"), "x").expect("sessions");

        let mut console = Answers::new(&[]);
        let mut flags = args("remove");
        flags.name = "telegram".into();
        flags.yes = true;
        flags.purge = true;
        assert_eq!(gateway(&flags, None, &mut console, &fake), 0);
        assert!(
            !home.exists(),
            "purge empties the first gateway's folder too"
        );
        assert!(
            !env_text().contains("111:first"),
            "and only its own credential goes"
        );
    }

    fn first_start(fake: &Fake, answers: &[&str], secrets: &[&str]) -> (i32, Answers) {
        for secret in secrets {
            fake.secrets.borrow_mut().push_back((*secret).to_string());
        }
        let mut console = Answers::new(answers);
        let code = gateway(&args("start"), None, &mut console, fake);
        (code, console)
    }

    #[test]
    fn first_start_asks_platform_name_credential_and_users_then_starts() {
        let _sandbox = Sandbox::new();
        let mut fake = Fake::new();
        fake.verified = "123:abcdef".into();

        let (code, console) = first_start(&fake, &["1", "", "42"], &["123:abcdef"]);

        assert_eq!(code, 0);
        let asked = console.asked();
        assert!(asked.contains("platform"), "{asked}");
        assert!(
            asked.contains("used for its service and logs [telegram]"),
            "{asked}"
        );
        assert!(asked.contains("allowed telegram user ids"), "{asked}");
        assert!(
            fake.prompts.borrow().join("\n").contains("bot token"),
            "the credential question names what it wants"
        );
        let items = gateways::load().expect("load");
        assert_eq!(
            (
                items[0].name.as_str(),
                items[0].kind.as_str(),
                items[0].allowed.clone()
            ),
            ("telegram", "telegram", vec!["42".to_string()])
        );
        assert!(env_text().contains("123:abcdef"));
        assert_eq!(
            fake.calls.borrow().last().map(|call| call.0.as_str()),
            Some("start")
        );
        assert!(console.out().contains("credential valid: @good_bot"));
    }

    #[test]
    fn the_first_gateway_of_a_platform_takes_the_typed_name() {
        let _sandbox = Sandbox::new();
        let mut fake = Fake::new();
        fake.verified = "123:abcdef".into();

        let (code, _console) = first_start(&fake, &["1", "Vidura", "42"], &["123:abcdef"]);

        assert_eq!(code, 0);
        let items = gateways::load().expect("load");
        assert_eq!(
            items
                .iter()
                .map(|item| (item.name.as_str(), item.kind.as_str()))
                .collect::<Vec<_>>(),
            vec![("vidura", "telegram")]
        );
        assert_eq!(
            fake.calls.borrow().last().map(|call| call.1.as_str()),
            Some("vidura|")
        );
    }

    #[test]
    fn a_rejected_credential_is_asked_again() {
        let _sandbox = Sandbox::new();
        let mut fake = Fake::new();
        *fake.accepted.borrow_mut() = vec!["good:token".to_string()];

        let (code, _console) = first_start(&fake, &["1", "", "7"], &["bad:token", "good:token"]);

        assert_eq!(code, 0);
        assert!(env_text().contains("good:token"));
    }

    #[test]
    fn every_implemented_platform_explains_its_credential_and_user_ids() {
        // the how-to is part of a platform, not an afterthought of the first one
        for kind in gateways::IMPLEMENTED {
            let spec = gateways::platform(kind).expect("platform");
            assert!(!spec.credential_steps.is_empty(), "{kind}");
            assert!(!spec.user_id_steps.is_empty(), "{kind}");
        }
    }

    #[test]
    fn first_start_shows_how_to_get_a_token_and_a_user_id() {
        let _sandbox = Sandbox::new();
        let mut fake = Fake::new();
        fake.verified = "123:abcdef".into();

        let (code, console) = first_start(&fake, &["1", "", "42"], &["123:abcdef"]);

        assert_eq!(code, 0);
        let out = console.out();
        assert!(
            out.contains("how to get a bot token from @BotFather:"),
            "{out}"
        );
        assert!(out.contains("/newbot"), "{out}");
        assert!(
            out.contains("who may talk to it: telegram user ids:"),
            "{out}"
        );
        assert!(out.contains("@userinfobot"), "{out}");
        // before the question, so nobody has to leave the terminal to find out how
        assert!(out.find("/newbot") < out.find("credential valid"), "{out}");
    }

    #[test]
    fn start_without_a_unit_says_how_to_install_it() {
        // a gateway only runs as a unit, so a machine with no systemd --user cannot start one;
        // the CLI reports that refusal (the message itself: service::no_systemd_message)
        let _sandbox = Sandbox::new();
        let mut fake = Fake::new();
        fake.verified = "123:abc".into();
        fake.start_code = 1;
        gateways::add_with("telegram", "telegram", &["42".to_string()], None, true).expect("add");
        gateways::set_token(&Gateway::new("telegram"), "123:abc").expect("token");
        let mut console = Answers::new(&[]);
        let mut flags = args("start");
        flags.name = "telegram".into();
        flags.yes = true;

        assert_eq!(gateway(&flags, None, &mut console, &fake), 1);
        assert!(!service::unit_path("telegram").exists());
        assert!(service::no_systemd_message("telegram").contains("not available"));
    }

    #[test]
    fn stop_refuses_a_gateway_that_does_not_exist() {
        let _sandbox = Sandbox::new();
        add("telegram");
        add("telegram-2");
        let mut console = Answers::new(&[]);
        let mut flags = args("stop");
        flags.name = "nope".into();
        assert_eq!(gateway(&flags, None, &mut console, &Fake::new()), 1);
        assert!(
            console.err().contains("no gateway named"),
            "{}",
            console.err()
        );
    }

    #[test]
    fn logs_falls_back_to_journalctl() {
        let _sandbox = Sandbox::new();
        add("telegram");
        let mut fake = Fake::new();
        fake.journal = "line one\nline two".into();
        let mut console = Answers::new(&[]);
        let mut flags = args("logs");
        flags.name = "telegram".into();
        assert_eq!(gateway(&flags, None, &mut console, &fake), 0);
        assert!(console.out().contains("line one"));
    }

    #[test]
    fn start_rejects_an_invalid_name() {
        let _sandbox = Sandbox::new();
        let mut fake = Fake::new();
        fake.verified = "123:abcdef".into();
        let mut console = Answers::new(&[]);
        let mut flags = args("start");
        flags.name = "bad name!".into();
        flags.platform = "telegram".into();
        flags.token_stdin = true;
        flags.yes = true;

        assert_eq!(gateway(&flags, None, &mut console, &fake), 1);
        assert!(console.err().contains("FAIL"), "{}", console.err());
        assert!(gateways::load().expect("load").is_empty());
    }

    #[test]
    fn a_new_profile_can_set_its_own_model_and_cwd() {
        let _sandbox = Sandbox::new();
        let mut fake = Fake::new();
        fake.verified = "222:second".into();
        gateways::add_with("telegram", "telegram", &["42".to_string()], None, true).expect("add");
        gateways::set_token(&Gateway::new("telegram"), "111:first").expect("token");

        let (code, _console) = first_start(
            &fake,
            &[
                "1",
                "2",
                "work",
                "77",
                "2",
                "other/model",
                "/srv/work",
                "",
            ],
            &["222:second"],
        );

        assert_eq!(code, 0);
        let work = gateways::get("work").expect("work");
        assert_eq!(work.settings.len(), 1);
        assert_eq!(work.settings["agent"]["model"], "other/model");
        assert_eq!(work.settings["agent"]["cwd"], "/srv/work");
        assert!(
            gateways::get("telegram")
                .expect("telegram")
                .settings
                .is_empty()
        );
    }
}
