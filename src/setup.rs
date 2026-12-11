//! `ompwire setup`: get a machine from nothing to a runnable transport.
//!
//! Order follows the dependency chain: the agent must exist before anything else, a provider
//! must be logged in before a model means anything, and only then do preferences and MCP servers
//! make sense.
//!
//! Settings go to `config.toml`, each bot's token to its gateway folder (`gateway start`), and
//! MCP servers to omp's own `~/.omp/agent/mcp.json` — that is the file omp reads, so ompwire does
//! not re-inject servers omp already knows about.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::config;
use crate::paths;

pub const OMP_INSTALL_CMD: &str = "curl -fsSL https://omp.sh/install | sh";
pub const MCP_SCHEMA: &str = "https://raw.githubusercontent.com/can1357/oh-my-pi/main/\
                              packages/coding-agent/src/config/mcp-schema.json";

pub const TEMPLATE: &str = r#"# ompwire configuration — written by `ompwire setup`
#
# Settings every gateway shares; each bot's token lives in gateways/<name>/.env.
# `ompwire config` prints the merged result.

[acp]
command = "omp"
args = ["--mode", "rpc-ui"]
startup_timeout = 60.0
turn_timeout = 900.0

[agent]
cwd = "{cwd}"
model = "{model}"
mode = "{mode}"
thinking = "{thinking}"
yolo = {yolo}
approval_mode = "{approval}"
persona = """{persona}"""
chat_format_hint = """{hint}"""

[stream]
verbose = true
show_tool_calls = true
show_usage = false
show_reasoning = {show_reasoning}

[files]
max_mb = 20
incoming_dir = "{incoming_dir}"

[approval]
policy = "{approval_policy}"

[logging]
level = "INFO"
file = "{log_file}"
"#;

pub fn config_file() -> PathBuf {
    paths::config_file()
}

/// omp's own MCP file: the one omp reads, so ompwire does not re-inject servers it already has.
pub fn mcp_file() -> PathBuf {
    paths::omp_mcp_file()
}

/// One value from a numbered window, or from a typed answer.
pub trait Prompter {
    fn print(&self, text: &str);

    /// One line from the terminal; `None` when there is nothing to read (a pipe, no tty).
    fn input(&self, prompt: &str) -> Option<String>;

    /// Yes/no question that survives a pipe or a missing tty (returns "").
    fn confirm(&self, prompt: &str) -> String {
        self.input(prompt)
            .map(|answer| answer.trim().to_lowercase())
            .unwrap_or_default()
    }

    fn ask(&self, prompt: &str, default: &str, yes: bool) -> String {
        if yes {
            return default.to_string();
        }
        match self.input(&format!("{prompt} [{default}]: ")) {
            Some(answer) if !answer.trim().is_empty() => answer.trim().to_string(),
            _ => default.to_string(),
        }
    }

    /// A secret, read without echoing it when the terminal allows.
    fn secret(&self, prompt: &str, yes: bool) -> String;
}

/// A numbered window over `choices`, for any prompter: tests answer through [`Prompter::input`].
pub fn choose_with(
    prompt: &dyn Prompter,
    question: &str,
    choices: &[String],
    default: &str,
    yes: bool,
    limit: usize,
) -> String {
    choose_values(prompt, question, choices, default, yes, limit)
}

/// The real terminal: prompts on stdout, answers from stdin.
pub struct Terminal;

impl Terminal {
    fn line(&self) -> Option<String> {
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => Some(line.trim_end_matches(['\n', '\r']).to_string()),
            Err(_) => None,
        }
    }
}

impl Prompter for Terminal {
    fn print(&self, text: &str) {
        println!("{text}");
    }

    fn input(&self, prompt: &str) -> Option<String> {
        print!("{prompt}");
        let _ = std::io::stdout().flush();
        self.line()
    }

    fn secret(&self, prompt: &str, yes: bool) -> String {
        if yes {
            return String::new();
        }
        for attempt in 1..=3 {
            let raw = match read_hidden(&format!("{prompt} (input hidden, paste is fine): ")) {
                Some(raw) => raw,
                None => {
                    // no controlling terminal: a visible prompt still beats refusing to work
                    println!(
                        "     no terminal for a hidden prompt, the value will be visible while you paste it"
                    );
                    match self.input(&format!("{prompt}: ")) {
                        Some(raw) => raw,
                        None => return String::new(),
                    }
                }
            };
            let value = normalise_token(&raw);
            if !value.is_empty() {
                return value;
            }
            println!(
                "--   nothing was read (attempt {attempt}/3). Paste the token and press enter; an empty line reads as empty."
            );
        }
        String::new()
    }
}

/// One secret from the terminal, for call sites that have no prompter in hand (the gateway CLI).
pub fn ask_secret(prompt: &str, yes: bool) -> String {
    Terminal.secret(prompt, yes)
}

/// Read a line with the terminal's echo off; `None` when there is no terminal to hide it on.
fn read_hidden(prompt: &str) -> Option<String> {
    use nix::sys::termios::{LocalFlags, SetArg, tcgetattr, tcsetattr};
    use std::os::fd::BorrowedFd;

    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let fd = unsafe { BorrowedFd::borrow_raw(libc::STDIN_FILENO) };
    let original = tcgetattr(fd).ok()?;
    let mut hidden = original.clone();
    hidden.local_flags.remove(LocalFlags::ECHO);
    tcsetattr(fd, SetArg::TCSANOW, &hidden).ok()?;
    let mut line = String::new();
    let read = std::io::stdin().read_line(&mut line);
    let _ = tcsetattr(fd, SetArg::TCSANOW, &original);
    println!();
    match read {
        Ok(_) => Some(line.trim_end_matches(['\n', '\r']).to_string()),
        Err(_) => None,
    }
}

/// Whatever got pasted, keep only the token.
///
/// People paste the whole line from BotFather, or `TELEGRAM_BOT_TOKEN=…`, or with a trailing
/// newline from a clipboard. All of that used to reach getMe verbatim and fail there, which looks
/// like "the token is wrong" instead of "the paste was noisy".
pub fn normalise_token(raw: &str) -> String {
    let mut value = crate::catalog::strip_ansi(raw)
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .to_string();
    for prefix in ["TELEGRAM_BOT_TOKEN=", "export TELEGRAM_BOT_TOKEN="] {
        if let Some(rest) = value.strip_prefix(prefix) {
            value = rest.trim().to_string();
        }
    }
    if value.to_lowercase().starts_with("bot") {
        value = value[3..].to_string();
    }
    value.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Where the agent is: on PATH, or where the installer puts it.
pub fn agent_path(command: &str) -> Option<String> {
    let command = if command.is_empty() { "omp" } else { command };
    if let Ok(found) = which::which(command) {
        return Some(found.to_string_lossy().into_owned());
    }
    let fallback = paths::home().join(".local/bin").join(command);
    fallback
        .is_file()
        .then(|| fallback.to_string_lossy().into_owned())
}

/// Run the official installer. Only called after the user says yes.
pub fn install_agent() -> bool {
    println!("running: {OMP_INSTALL_CMD}");
    match std::process::Command::new("sh")
        .arg("-lc")
        .arg(OMP_INSTALL_CMD)
        .status()
    {
        Ok(status) if status.success() => true,
        Ok(status) => {
            eprintln!("installer exited {}", status.code().unwrap_or(-1));
            false
        }
        Err(exc) => {
            eprintln!("installer failed: {exc}");
            false
        }
    }
}

/// getMe, so setup proves the token works instead of hoping.
pub fn bot_identity(token: &str, timeout: f64) -> String {
    if token.is_empty() {
        return String::new();
    }
    let url = format!("https://api.telegram.org/bot{token}/getMe");
    let seconds = if timeout.is_finite() && timeout > 0.0 {
        timeout
    } else {
        10.0
    };
    let handle = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;
        runtime.block_on(async move {
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs_f64(seconds))
                .build()
                .ok()?;
            let payload: Value = client.get(url).send().await.ok()?.json().await.ok()?;
            if payload.get("ok").and_then(Value::as_bool) != Some(true) {
                return None;
            }
            payload
                .get("result")?
                .get("username")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
    });
    handle.join().ok().flatten().unwrap_or_default()
}

/// Logged-in providers, read from omp's credential store.
pub fn providers() -> BTreeMap<String, (String, String)> {
    crate::catalog::credential_snapshot().unwrap_or_default()
}

/// Run `omp login` in this terminal, so the OAuth flow happens where the user is.
fn login_provider_terminal(prompt: &dyn Prompter, yes: bool) -> bool {
    if yes {
        prompt.print(
            "--   no provider logged in yet. Run `omp login`, or `/login` in the chat later.",
        );
        return false;
    }
    prompt.print("--   no provider is logged in yet, and without one the bot cannot answer");
    let answer = prompt.confirm("     log in to a provider now? [Y/n]: ");
    if !matches!(answer.as_str(), "" | "y" | "yes") {
        return false;
    }
    // inherit the terminal: omp prints a URL and waits for the pasted code
    match std::process::Command::new("omp").arg("login").status() {
        Ok(_) => true,
        Err(exc) => {
            eprintln!("     login failed: {exc}");
            false
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Current {
    pub model: String,
    pub mode: String,
    pub thinking: String,
}

/// The options the agent actually offers, so setup picks from facts not guesses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Catalog {
    pub models: Vec<String>,
    pub modes: Vec<String>,
    pub thinking: Vec<String>,
    pub current: Current,
}

impl Catalog {
    pub fn as_json(&self) -> Value {
        json!({
            "models": self.models,
            "modes": self.modes,
            "thinking": self.thinking,
            "current": {
                "model": self.current.model,
                "mode": self.current.mode,
                "thinking": self.current.thinking,
            },
        })
    }
}

/// The agent's own menu, asked once; `Err` when the agent could not be asked at all.
pub fn agent_catalog(cwd: &str) -> Result<Catalog, String> {
    agent_catalog_with(cwd, "omp")
}

/// The JSON shape `gateway update` reads: models and thinking levels.
pub fn agent_catalog_json(cwd: &str) -> Result<Value, String> {
    agent_catalog(cwd).map(|catalog| catalog.as_json())
}

pub fn agent_catalog_with(cwd: &str, command: &str) -> Result<Catalog, String> {
    use crate::rpc::{AgentClient, ClientOptions};
    let command = if command.is_empty() { "omp" } else { command };
    let options = ClientOptions {
        command: command.to_string(),
        args: vec!["--mode".into(), "rpc-ui".into(), "--no-session".into()],
        cwd: Some(paths::expand(cwd)),
        startup_timeout: std::time::Duration::from_secs(60),
        ..Default::default()
    };
    let handle = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        runtime.block_on(async move {
            let client = AgentClient::new(options);
            client.start().await.map_err(|e| e.to_string())?;
            let state = client.state().await.map_err(|e| e.to_string())?;
            let models = client.models().await.map_err(|e| e.to_string())?;
            let thinking = client.thinking_levels().await.map_err(|e| e.to_string())?;
            client.close().await;
            let models: Vec<String> = models
                .iter()
                .filter(|entry| entry.get("id").map(config::truthy).unwrap_or(false))
                .map(|entry| {
                    format!(
                        "{}/{}",
                        entry
                            .get("provider")
                            .map(config::value_text)
                            .unwrap_or_default(),
                        entry.get("id").map(config::value_text).unwrap_or_default()
                    )
                })
                .collect();
            let model = state.get("model").cloned().unwrap_or(Value::Null);
            let model = if model.get("id").map(config::truthy).unwrap_or(false) {
                format!(
                    "{}/{}",
                    model
                        .get("provider")
                        .map(config::value_text)
                        .unwrap_or_default(),
                    model.get("id").map(config::value_text).unwrap_or_default()
                )
            } else {
                String::new()
            };
            Ok(Catalog {
                models,
                modes: vec!["default".into(), "plan".into()],
                thinking,
                current: Current {
                    model,
                    mode: "default".into(),
                    thinking: state
                        .get("thinkingLevel")
                        .map(config::value_text)
                        .unwrap_or_default(),
                },
            })
        })
    });
    match handle.join() {
        Ok(result) => result,
        Err(_) => Err("the agent process could not be asked".to_string()),
    }
}

/// Pick one value, showing a numbered window instead of 240 model ids.
pub fn choose(prompt: &str, choices: &[String], default: &str, yes: bool, limit: usize) -> String {
    choose_values(&Terminal, prompt, choices, default, yes, limit)
}

pub fn choose_values(
    prompt_source: &dyn Prompter,
    prompt: &str,
    choices: &[String],
    default: &str,
    yes: bool,
    limit: usize,
) -> String {
    if choices.is_empty() {
        return prompt_source.ask(prompt, default, yes);
    }
    let fallback = || {
        if choices.iter().any(|choice| choice == default) {
            default.to_string()
        } else {
            choices[0].clone()
        }
    };
    if yes {
        return fallback();
    }
    let mut shown: Vec<String> = choices.iter().take(limit).cloned().collect();
    if !default.is_empty()
        && choices.iter().any(|choice| choice == default)
        && !shown.iter().any(|choice| choice == default)
    {
        // the current value must be visible even when the list starts alphabetically
        shown = std::iter::once(default.to_string())
            .chain(
                shown
                    .into_iter()
                    .filter(|choice| choice != default)
                    .take(limit.saturating_sub(1)),
            )
            .collect();
    }
    prompt_source.print(&format!("\n{prompt}:"));
    for (index, choice) in shown.iter().enumerate() {
        let mark = if choice == default { "*" } else { " " };
        prompt_source.print(&format!("  {mark}{:3}. {choice}", index + 1));
    }
    if choices.len() > limit {
        prompt_source.print(&format!(
            "      … {} more, type part of a name to filter",
            choices.len() - limit
        ));
    }
    let answer = match prompt_source.input(&format!(
        "{prompt} [number, text, or empty for {default}]: "
    )) {
        Some(answer) => answer.trim().to_string(),
        None => return fallback(),
    };
    if answer.is_empty() {
        return fallback();
    }
    if answer.chars().all(|c| c.is_ascii_digit())
        && let Ok(number) = answer.parse::<usize>()
        && (1..=shown.len()).contains(&number)
    {
        return shown[number - 1].clone();
    }
    let needle = answer.to_lowercase();
    let matches: Vec<String> = choices
        .iter()
        .filter(|choice| choice.to_lowercase().contains(&needle))
        .cloned()
        .collect();
    if matches.is_empty() {
        prompt_source.print(&format!("      no match for {answer:?}, keeping {default}"));
        return default.to_string();
    }
    if matches.len() == 1 {
        return matches[0].clone();
    }
    choose_values(prompt_source, prompt, &matches, default, false, limit)
}

/// The chat-format hint the written config ships, straight from the loader's defaults.
pub fn default_hint() -> String {
    config::defaults()
        .get("agent")
        .and_then(|agent| agent.get("chat_format_hint"))
        .map(config::value_text)
        .unwrap_or_default()
}

pub fn read_mcp_servers(path: Option<&Path>) -> Map<String, Value> {
    let target = path.map(Path::to_path_buf).unwrap_or_else(mcp_file);
    let Ok(text) = std::fs::read_to_string(&target) else {
        return Map::new();
    };
    let Ok(Value::Object(data)) = serde_json::from_str::<Value>(&text) else {
        return Map::new();
    };
    match data.get("mcpServers") {
        Some(Value::Object(servers)) => servers.clone(),
        _ => Map::new(),
    }
}

/// Write one stdio server into omp's own MCP file, keeping what is already there.
pub fn add_mcp_server(
    name: &str,
    command: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
    path: Option<&Path>,
) -> std::io::Result<PathBuf> {
    let target = path.map(Path::to_path_buf).unwrap_or_else(mcp_file);
    let mut existing: Map<String, Value> = Map::new();
    if target.is_file()
        && let Ok(text) = std::fs::read_to_string(&target)
        && let Ok(Value::Object(loaded)) = serde_json::from_str::<Value>(&text)
    {
        existing = loaded;
    }
    let mut servers = match existing.get("mcpServers") {
        Some(Value::Object(servers)) => servers.clone(),
        _ => Map::new(),
    };
    let mut entry = Map::new();
    entry.insert("type".into(), json!("stdio"));
    entry.insert("command".into(), json!(command));
    if !args.is_empty() {
        entry.insert("args".into(), json!(args));
    }
    if !env.is_empty() {
        entry.insert("env".into(), json!(env));
    }
    servers.insert(name.to_string(), Value::Object(entry));
    existing.insert("mcpServers".into(), Value::Object(servers));
    existing
        .entry("$schema".to_string())
        .or_insert_with(|| json!(MCP_SCHEMA));
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(
        &target,
        format!(
            "{}\n",
            serde_json::to_string_pretty(&existing).unwrap_or_default()
        ),
    )?;
    Ok(target)
}

/// Collect servers from the terminal, one at a time.
pub fn mcp_wizard(prompt: &dyn Prompter, yes: bool, path: Option<&Path>) -> Option<PathBuf> {
    if yes {
        return None;
    }
    let target = path.map(Path::to_path_buf).unwrap_or_else(mcp_file);
    let known = read_mcp_servers(Some(&target));
    if !known.is_empty() {
        prompt.print(&format!(
            "     omp already has {} server(s): {}",
            known.len(),
            known.keys().cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    if !matches!(
        prompt
            .confirm(&format!(
                "     add an MCP server to {}? [y/N]: ",
                target.display()
            ))
            .as_str(),
        "y" | "yes"
    ) {
        return None;
    }
    let mut written: Option<PathBuf> = None;
    loop {
        let name = prompt
            .ask("       server name", "", false)
            .trim()
            .to_string();
        let command = prompt.ask("       command", "", false).trim().to_string();
        let args_raw = prompt
            .ask("       args (space separated)", "", false)
            .trim()
            .to_string();
        let env_raw = prompt
            .ask("       env KEY=VAL,KEY2=VAL2", "", false)
            .trim()
            .to_string();
        if name.is_empty() || command.is_empty() {
            prompt.print("       name and command are required, skipped");
        } else {
            let mut env = BTreeMap::new();
            for pair in env_raw.split(',').map(str::trim) {
                if !pair.is_empty()
                    && let Some((key, value)) = pair.split_once('=')
                {
                    env.insert(key.trim().to_string(), value.trim().to_string());
                }
            }
            let args: Vec<String> = if args_raw.is_empty() {
                Vec::new()
            } else {
                args_raw.split_whitespace().map(str::to_string).collect()
            };
            match add_mcp_server(&name, &command, &args, &env, Some(&target)) {
                Ok(path) => {
                    prompt.print(&format!("       added {name} to {}", path.display()));
                    written = Some(path);
                }
                Err(exc) => prompt.print(&format!(
                    "       could not write {}: {exc}",
                    target.display()
                )),
            }
        }
        if !matches!(
            prompt.confirm("       add another? [y/N]: ").as_str(),
            "y" | "yes"
        ) {
            return written;
        }
    }
}

fn next_steps(prompt: &dyn Prompter) {
    prompt.print("\nnext:");
    prompt.print("  ompwire doctor                 # verify agent and store");
    prompt.print("  ompwire gateway list           # bots, credentials, services");
}

pub fn provider_of(model: &str) -> String {
    model
        .split_once('/')
        .map(|(provider, _)| provider.to_string())
        .unwrap_or_default()
}

/// One step, two answers: a model id is meaningless without its provider.
pub fn pick_provider_and_model(
    prompt: &dyn Prompter,
    catalog: &Catalog,
    logged_in: &BTreeMap<String, (String, String)>,
    yes: bool,
    default_model: &str,
) -> String {
    let models = catalog.models.clone();
    let current = if default_model.is_empty() {
        catalog.current.model.clone()
    } else {
        default_model.to_string()
    };
    if models.is_empty() {
        return prompt.ask("model (provider/model)", &current, yes);
    }

    let mut providers: Vec<String> = models
        .iter()
        .map(|model| provider_of(model))
        .filter(|provider| !provider.is_empty())
        .collect();
    providers.sort();
    providers.dedup();
    let mut default_provider = provider_of(&current);
    if !providers.contains(&default_provider) {
        default_provider = providers
            .iter()
            .find(|name| logged_in.contains_key(name.as_str()))
            .cloned()
            .or_else(|| providers.first().cloned())
            .unwrap_or_default();
    }
    let provider = choose_with(prompt, "provider", &providers, &default_provider, yes, 30);

    let mut pool: Vec<String> = models
        .iter()
        .filter(|model| provider_of(model) == provider)
        .cloned()
        .collect();
    if pool.is_empty() {
        pool = models.clone();
    }
    let default_model = if pool.iter().any(|model| model == &current) {
        current.clone()
    } else {
        pool[0].clone()
    };
    choose_with(
        prompt,
        &format!("model ({provider})"),
        &pool,
        &default_model,
        yes,
        30,
    )
}

/// What the config file says, not the merged view: a per-chat override is not a choice.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Settings {
    pub cwd: String,
    pub model: String,
    pub mode: String,
    pub thinking: String,
    pub yolo: bool,
    pub approval_mode: String,
    pub approval_policy: String,
    pub show_reasoning: bool,
    pub allowed: Vec<i64>,
}

pub fn existing_settings(config_file: &Path) -> Option<Settings> {
    let text = std::fs::read_to_string(config_file).ok()?;
    let data = config::parse_toml(&text).ok()?;
    let agent = data.get("agent").and_then(Value::as_object);
    let telegram = data.get("telegram").and_then(Value::as_object);
    let read = |key: &str| {
        agent
            .and_then(|agent| agent.get(key))
            .map(config::value_text)
            .unwrap_or_default()
    };
    let allowed = match telegram.and_then(|block| block.get("allowed_users")) {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|value| match value {
                Value::Number(number) => number.as_i64(),
                Value::String(text) => text.trim().parse().ok(),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    Some(Settings {
        cwd: read("cwd"),
        model: read("model"),
        mode: if read("mode").is_empty() {
            "default".into()
        } else {
            read("mode")
        },
        thinking: if read("thinking").is_empty() {
            "xhigh".into()
        } else {
            read("thinking")
        },
        yolo: agent
            .and_then(|agent| agent.get("yolo"))
            .map(config::truthy)
            .unwrap_or(false),
        approval_mode: if read("approval_mode").is_empty() {
            "write".into()
        } else {
            read("approval_mode")
        },
        approval_policy: data
            .get("approval")
            .and_then(Value::as_object)
            .and_then(|approval| approval.get("policy"))
            .map(config::value_text)
            .filter(|policy| !policy.is_empty())
            .unwrap_or_else(|| "ask".to_string()),
        show_reasoning: data
            .get("stream")
            .and_then(Value::as_object)
            .and_then(|stream| stream.get("show_reasoning"))
            .map(config::truthy)
            .unwrap_or(false),
        allowed,
    })
}

fn summary(settings: &Settings) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !settings.model.is_empty() {
        parts.push(settings.model.clone());
    }
    parts.push(format!("mode={}", settings.mode));
    parts.push(format!("thinking={}", settings.thinking));
    parts.push(if settings.yolo {
        "yolo".to_string()
    } else {
        format!("approval={}", settings.approval_mode)
    });
    if !settings.cwd.is_empty() {
        parts.push(format!("cwd={}", settings.cwd));
    }
    if !settings.allowed.is_empty() {
        parts.push(format!(
            "users={}",
            settings
                .allowed
                .iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(",")
        ));
    }
    parts.join(" · ")
}

/// One pass of `{name}` substitution: a value is never re-scanned for placeholders, so a path or
/// a persona that contains braces survives intact.
fn fill_template(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let tail = &rest[open + 1..];
        let known = tail.find('}').and_then(|close| {
            let key = &tail[..close];
            values
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| (close, *value))
        });
        match known {
            Some((close, value)) => {
                out.push_str(value);
                rest = &tail[close + 1..];
            }
            None => {
                out.push('{');
                rest = tail;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Everything the wizard reaches outside itself, so a test can answer without a machine.
pub struct Deps {
    pub agent_path: AgentPathFn,
    pub install_agent: Box<dyn Fn() -> bool>,
    pub providers: ProvidersFn,
    pub login_provider: LoginFn,
    pub catalog: CatalogFn,
    pub mcp_wizard: McpWizardFn,
    pub soul_wizard: SoulWizardFn,
}

pub type AgentPathFn = Box<dyn Fn(&str) -> Option<String>>;
pub type ProvidersFn = Box<dyn Fn() -> BTreeMap<String, (String, String)>>;
pub type LoginFn = Box<dyn Fn(&dyn Prompter, bool) -> bool>;
pub type CatalogFn = Box<dyn Fn(&str) -> Catalog>;
pub type McpWizardFn = Box<dyn Fn(&dyn Prompter, bool, Option<&Path>) -> Option<PathBuf>>;
pub type SoulWizardFn = Box<dyn Fn(&Path, &str)>;

impl Deps {
    pub fn real() -> Deps {
        Deps {
            agent_path: Box::new(agent_path),
            install_agent: Box::new(install_agent),
            providers: Box::new(providers),
            login_provider: Box::new(login_provider_terminal),
            catalog: Box::new(|cwd| agent_catalog(cwd).unwrap_or_default()),
            mcp_wizard: Box::new(mcp_wizard),
            soul_wizard: Box::new(crate::soul::wizard),
        }
    }
}

pub fn run(yes: bool, force: bool, install_omp: bool) -> i32 {
    run_with(&Terminal, &Deps::real(), yes, force, install_omp)
}

pub fn run_with(
    prompt: &dyn Prompter,
    deps: &Deps,
    yes: bool,
    force: bool,
    install_omp: bool,
) -> i32 {
    let config_dir = paths::config_dir();
    let config_file = paths::config_file();
    prompt.print("ompwire setup\n");

    // 1. agent
    let mut found = (deps.agent_path)("omp");
    if let Some(found) = &found {
        prompt.print(&format!("ok   agent found: {found}"));
    } else {
        prompt.print("--   agent not found: `omp` is required before ompwire can run");
        prompt.print(&format!("     official installer: {OMP_INSTALL_CMD}"));
        let mut wanted = install_omp;
        if !wanted && !yes {
            wanted = matches!(
                prompt.confirm("     install omp now? [Y/n]: ").as_str(),
                "" | "y" | "yes"
            );
        }
        if wanted {
            if !(deps.install_agent)() {
                return 1;
            }
            found = (deps.agent_path)("omp");
            if let Some(found) = &found {
                prompt.print(&format!("ok   agent installed: {found}"));
            } else {
                prompt.print("--   installer finished but `omp` is not on PATH yet; open a new shell and re-run `ompwire setup`");
                return 1;
            }
        } else {
            prompt.print("     skipping. Install omp, then re-run `ompwire setup`.");
            return 1;
        }
    }

    // 2. provider and model, together: a model id means nothing without its provider
    let mut logged_in = (deps.providers)();
    if !logged_in.is_empty() {
        let detail = logged_in
            .iter()
            .map(|(name, (kind, _))| format!("{name} ({kind})"))
            .collect::<Vec<_>>()
            .join(", ");
        prompt.print(&format!("ok   providers logged in: {detail}"));
    } else {
        (deps.login_provider)(prompt, yes);
        logged_in = (deps.providers)();
        if !logged_in.is_empty() {
            prompt.print(&format!(
                "ok   providers logged in: {}",
                logged_in.keys().cloned().collect::<Vec<_>>().join(", ")
            ));
        } else {
            prompt.print("warn no provider logged in: the bot starts but cannot answer until you run `omp login` or `/login` in the chat");
        }
    }

    // an existing config is the starting point, not a wall: every prompt is pre-filled
    let current_settings = if force {
        None
    } else {
        existing_settings(&config_file)
    };
    if let Some(current) = &current_settings {
        prompt.print(&format!("ok   editing {}", config_file.display()));
        prompt.print(&format!("     now: {}", summary(current)));
        prompt.print("     press enter to keep a value, type to change it");
    } else if config_file.is_file() {
        prompt.print(&format!(
            "ok   rewriting {} from defaults (--force)",
            config_file.display()
        ));
    }

    let current = current_settings.clone().unwrap_or_default();
    let cwd = if current.cwd.is_empty() {
        "~".to_string()
    } else {
        current.cwd.clone()
    };
    let catalog = (deps.catalog)(&paths::expand(&cwd).to_string_lossy());
    let model = pick_provider_and_model(
        prompt,
        &catalog,
        &logged_in,
        yes,
        &first_of(&[current.model.as_str(), catalog.current.model.as_str()]),
    );

    // 3. thinking, 4. mode
    let thinking_default = first_of(&[
        current.thinking.as_str(),
        catalog.current.thinking.as_str(),
        "xhigh",
    ]);
    let thinking = choose_with(
        prompt,
        "thinking",
        &catalog.thinking,
        &thinking_default,
        yes,
        30,
    );
    let mode_default = first_of(&[
        current.mode.as_str(),
        catalog.current.mode.as_str(),
        "default",
    ]);
    let mode = choose_with(prompt, "mode", &catalog.modes, &mode_default, yes, 30);

    // 5. yolo decides whether an approval policy is needed at all
    let yolo_default = if current.yolo { "yes" } else { "no" };
    let yolo_answer = prompt.ask("yolo mode (approvals bypassed)", yolo_default, yes);
    let yolo = matches!(
        yolo_answer.trim().to_lowercase().as_str(),
        "yes" | "y" | "true" | "on" | "1"
    );
    // omp's own vocabulary: always-ask | always-ask-cached | write. Writing "yolo" here would keep
    // bypassing approvals even after the chat turns yolo off, so it is never written: the boolean
    // above is the only switch.
    let mut approval = if current.approval_mode.is_empty() {
        "write".to_string()
    } else {
        current.approval_mode.clone()
    };
    if approval == "yolo" {
        approval = "always-ask".to_string();
    }
    if !yolo {
        approval = prompt.ask(
            "agent approval mode (always-ask|always-ask-cached|write)",
            &approval,
            yes,
        );
    }
    let approval_policy = if current.approval_policy.is_empty() {
        "ask".to_string()
    } else {
        current.approval_policy.clone()
    };

    // 6. working directory
    let home = paths::home().to_string_lossy().into_owned();
    let cwd = prompt.ask(
        "agent working directory",
        if current.cwd.is_empty() {
            &home
        } else {
            &current.cwd
        },
        yes,
    );

    // 7. does the chat show what the agent is thinking?
    let reasoning_default = if current.show_reasoning { "yes" } else { "no" };
    let reasoning = matches!(
        prompt
            .ask(
                "show the agent's thinking in the chat (thinking=high is verbose)",
                reasoning_default,
                yes
            )
            .trim()
            .to_lowercase()
            .as_str(),
        "yes" | "y" | "true" | "on" | "1"
    );

    // 8. MCP belongs to omp itself; it loads its mcp.json on its own
    prompt.print("\nmcp: server definitions live in omp itself (~/.omp/agent/mcp.json)");
    (deps.mcp_wizard)(prompt, yes, None);

    let state = paths::state_dir();
    let body = fill_template(
        TEMPLATE,
        &[
            ("cwd", &cwd),
            ("approval", &approval),
            ("hint", &default_hint()),
            ("persona", ""),
            ("model", &model),
            ("mode", &mode),
            ("thinking", &thinking),
            ("yolo", if yolo { "true" } else { "false" }),
            ("approval_policy", &approval_policy),
            ("show_reasoning", if reasoning { "true" } else { "false" }),
            ("incoming_dir", &state.join("files").to_string_lossy()),
            (
                "log_file",
                &state.join("cli").join("ompwire.log").to_string_lossy(),
            ),
        ],
    );
    let _ = std::fs::create_dir_all(&config_dir);
    if config_file.is_file() {
        let backup = config_file.with_extension("toml.bak");
        let _ = std::fs::rename(&config_file, &backup);
        prompt.print(&format!(
            "     previous config moved to {}",
            backup.display()
        ));
    }
    if std::fs::write(&config_file, body).is_err() {
        prompt.print(&format!("FAIL could not write {}", config_file.display()));
        return 1;
    }
    prompt.print(&format!("ok   config written: {}", config_file.display()));
    let written = Settings {
        model: model.clone(),
        mode: mode.clone(),
        thinking: thinking.clone(),
        yolo,
        show_reasoning: reasoning,
        approval_mode: approval.clone(),
        cwd: cwd.clone(),
        ..Default::default()
    };
    prompt.print(&format!("     now: {}", summary(&written)));

    // 9. persona for `ompwire chat`; each gateway gets its own when it is added
    if !yes {
        (deps.soul_wizard)(&paths::state_dir().join("cli"), &model);
    }

    gateway_hint(prompt);
    next_steps(prompt);
    0
}

fn first_of(values: &[&str]) -> String {
    values
        .iter()
        .find(|value| !value.is_empty())
        .map(|value| value.to_string())
        .unwrap_or_default()
}

/// A gateway is its own thing now, so setup points at it instead of asking.
fn gateway_hint(prompt: &dyn Prompter) {
    let items = crate::gateways::load().unwrap_or_default();
    if !items.is_empty() {
        let names = items
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        prompt.print(&format!("\nok   gateways already configured: {names}"));
        prompt.print("     ompwire gateway list          # credential, allow list, service state");
        return;
    }
    prompt.print("\n--   no gateway yet: an agent alone cannot be talked to");
    prompt.print(
        "     ompwire gateway start           # pick a platform, credential, allow list, run it",
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;
    use std::sync::Mutex;

    /// A terminal that answers from a table, records what it was asked, and prints to a buffer.
    struct Scripted {
        answers: BTreeMap<String, String>,
        asked: Mutex<Vec<String>>,
        printed: Mutex<Vec<String>>,
        secret: Option<String>,
    }

    impl Scripted {
        fn new(answers: &[(&str, &str)]) -> Scripted {
            Scripted {
                answers: answers
                    .iter()
                    .map(|(needle, value)| (needle.to_string(), value.to_string()))
                    .collect(),
                asked: Mutex::new(Vec::new()),
                printed: Mutex::new(Vec::new()),
                secret: None,
            }
        }

        fn output(&self) -> String {
            self.printed.lock().unwrap().join("\n")
        }
    }

    impl Prompter for Scripted {
        fn print(&self, text: &str) {
            self.printed.lock().unwrap().push(text.to_string());
        }

        fn input(&self, prompt: &str) -> Option<String> {
            self.asked.lock().unwrap().push(prompt.to_string());
            for (needle, value) in &self.answers {
                if prompt.contains(needle) {
                    return Some(value.clone());
                }
            }
            Some(String::new())
        }

        fn secret(&self, _prompt: &str, _yes: bool) -> String {
            match &self.secret {
                Some(value) => value.clone(),
                None => panic!("setup asked for a secret"),
            }
        }
    }

    fn catalog() -> Catalog {
        Catalog {
            models: vec![
                "zai/glm-5.1".into(),
                "zai/glm-5.3-flash".into(),
                "anthropic/claude-opus-5".into(),
                "web/zai".into(),
            ],
            modes: vec!["default".into(), "plan".into()],
            thinking: vec!["off".into(), "low".into(), "high".into(), "xhigh".into()],
            current: Current {
                model: "zai/glm-5.1".into(),
                mode: "default".into(),
                thinking: "xhigh".into(),
            },
        }
    }

    fn deps(found: Option<&'static str>, catalog_fn: fn(&str) -> Catalog) -> Deps {
        Deps {
            agent_path: Box::new(move |_command| found.map(str::to_string)),
            install_agent: Box::new(|| true),
            providers: Box::new(|| {
                BTreeMap::from([(
                    "zai".to_string(),
                    ("api_key".to_string(), "2026-10-24".to_string()),
                )])
            }),
            login_provider: Box::new(|_: &dyn Prompter, _yes: bool| false),
            catalog: Box::new(catalog_fn),
            mcp_wizard: Box::new(|_: &dyn Prompter, _yes: bool, _path: Option<&Path>| None),
            soul_wizard: Box::new(|_: &Path, _model: &str| {}),
        }
    }

    fn write(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, body).unwrap();
    }

    /// The numbered choices printed under one window header.
    fn window(printed: &[String], header: usize) -> Vec<String> {
        printed[header + 1..]
            .iter()
            .take_while(|line| !line.starts_with('\n'))
            .map(|line| {
                line.split_once(". ")
                    .map(|(_, choice)| choice.to_string())
                    .unwrap_or_default()
            })
            .collect()
    }

    fn parse(path: &Path) -> Map<String, Value> {
        config::parse_toml(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn missing_agent_stops_before_writing_anything() {
        let _sb = Sandbox::new();
        let script = Scripted::new(&[]);
        assert_eq!(
            run_with(&script, &deps(None, |_| catalog()), true, false, false),
            1
        );
        assert!(script.output().contains("omp.sh/install"));
        assert!(!paths::config_file().exists());
    }

    #[test]
    fn agent_is_installed_before_the_config_is_written() {
        let _sb = Sandbox::new();
        let calls = std::sync::Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let state = std::sync::Arc::new(Mutex::new(None::<String>));
        let lookup = state.clone();
        let installed = state.clone();
        let mut deps = deps(Some("/usr/bin/omp"), |_| catalog());
        deps.agent_path = Box::new(move |_command| lookup.lock().unwrap().clone());
        deps.install_agent = Box::new(move || {
            recorded.lock().unwrap().push("install-omp");
            *installed.lock().unwrap() = Some("/home/x/.local/bin/omp".to_string());
            true
        });

        assert_eq!(run_with(&Scripted::new(&[]), &deps, true, false, true), 0);
        assert_eq!(*calls.lock().unwrap(), ["install-omp"]);
        assert!(paths::config_file().is_file());
    }

    #[test]
    fn config_is_written_and_parses() {
        let _sb = Sandbox::new();
        assert_eq!(
            run_with(
                &Scripted::new(&[]),
                &deps(Some("/usr/bin/omp"), |_| catalog()),
                true,
                false,
                false
            ),
            0
        );

        let data = parse(&paths::config_file());
        assert_eq!(data["acp"]["command"], json!("omp"));
        assert_eq!(data["acp"]["args"], json!(["--mode", "rpc-ui"]));
        assert!(data.get("gateway").is_none() && data.get("telegram").is_none());
        assert_eq!(data["agent"]["mode"], json!("default"));
        assert_eq!(data["agent"]["thinking"], json!("xhigh"));
        assert_eq!(data["agent"]["yolo"], json!(false)); // approvals stay on unless someone asks
        assert!(data.get("mcp").is_none()); // omp owns its servers in its own mcp.json
        assert!(
            data["agent"]["chat_format_hint"]
                .as_str()
                .unwrap()
                .contains("fenced blocks")
        );
        assert_eq!(data["agent"]["persona"], json!(""));
    }

    const EXISTING: &str = r#"[agent]
cwd = "/srv/app"
model = "anthropic/claude-opus-5"
mode = "plan"
thinking = "low"
yolo = false
approval_mode = "write"

[approval]
policy = "deny"

[telegram]
allowed_users = [42, 43]
home_channel = 42

[mcp]
source = "none"
"#;

    #[test]
    fn rerunning_setup_prefills_and_keeps_the_existing_values() {
        // A second run edits the config; it does not silently replace it.
        let _sb = Sandbox::new();
        write(&paths::config_file(), EXISTING);

        let script = Scripted::new(&[]);
        assert_eq!(
            run_with(
                &script,
                &deps(Some("/usr/bin/omp"), |_| catalog()),
                true,
                false,
                false
            ),
            0
        );

        let data = parse(&paths::config_file());
        assert_eq!(data["agent"]["model"], json!("anthropic/claude-opus-5"));
        assert_eq!(data["agent"]["mode"], json!("plan"));
        assert_eq!(data["agent"]["thinking"], json!("low"));
        assert_eq!(data["agent"]["yolo"], json!(false));
        assert_eq!(data["agent"]["approval_mode"], json!("write"));
        assert_eq!(data["approval"]["policy"], json!("deny")); // ompwire's own policy, untouched
        assert_eq!(data["agent"]["cwd"], json!("/srv/app"));
        assert!(data.get("telegram").is_none()); // gateways live in their own folders now
        assert!(paths::config_file().with_extension("toml.bak").is_file());
        let out = script.output();
        assert!(out.contains("editing") && out.contains("press enter to keep"));
    }

    #[test]
    fn a_typed_answer_replaces_one_value_and_leaves_the_rest() {
        let _sb = Sandbox::new();
        write(&paths::config_file(), EXISTING);
        let script = Scripted::new(&[("agent working directory", "/srv/new"), ("thinking [", "3")]);

        assert_eq!(
            run_with(
                &script,
                &deps(Some("/usr/bin/omp"), |_| catalog()),
                false,
                false,
                false
            ),
            0
        );
        let data = parse(&paths::config_file());
        assert_eq!(data["agent"]["thinking"], json!("high")); // changed
        assert_eq!(data["agent"]["model"], json!("anthropic/claude-opus-5")); // kept
        assert_eq!(data["agent"]["mode"], json!("plan")); // kept
        assert_eq!(data["agent"]["cwd"], json!("/srv/new"));
    }

    #[test]
    fn force_starts_from_the_agent_defaults_instead_of_the_file() {
        let _sb = Sandbox::new();
        write(&paths::config_file(), EXISTING);
        assert_eq!(
            run_with(
                &Scripted::new(&[]),
                &deps(Some("/usr/bin/omp"), |_| catalog()),
                true,
                true,
                false
            ),
            0
        );
        let data = parse(&paths::config_file());
        assert_eq!(data["agent"]["model"], json!("zai/glm-5.1")); // the agent's current model
        assert_eq!(data["agent"]["yolo"], json!(false));
        assert!(data.get("telegram").is_none());
    }

    #[test]
    fn a_fresh_install_does_not_turn_approvals_off() {
        // A coding agent with blanket approval and a home-directory workspace rewrites things.
        let _sb = Sandbox::new();
        assert_eq!(
            run_with(
                &Scripted::new(&[]),
                &deps(Some("/usr/bin/omp"), |_| catalog()),
                true,
                false,
                false
            ),
            0
        );
        let data = parse(&paths::config_file());
        assert_eq!(data["agent"]["yolo"], json!(false));
        assert_eq!(data["agent"]["approval_mode"], json!("write"));
    }

    #[test]
    fn setup_never_asks_for_a_bot_token() {
        // The gateway is its own command now; setup configures the agent only.
        let _sb = Sandbox::new();
        let script = Scripted::new(&[]);
        assert_eq!(
            run_with(
                &script,
                &deps(Some("/usr/bin/omp"), |_| catalog()),
                false,
                false,
                false
            ),
            0
        );
        assert!(
            !script
                .asked
                .lock()
                .unwrap()
                .iter()
                .any(|prompt| prompt.contains("token"))
        );
        assert!(!paths::env_file().exists());
        assert!(script.output().contains("ompwire gateway start"));
    }

    #[test]
    fn setup_says_when_a_gateway_already_exists() {
        let _sb = Sandbox::new();
        write(
            &crate::gateways::gateways_dir().join("telegram/gateway.toml"),
            "[gateway.telegram]\ntype = \"telegram\"\nallowed_users = [42]\n",
        );
        let script = Scripted::new(&[]);
        assert_eq!(
            run_with(
                &script,
                &deps(Some("/usr/bin/omp"), |_| catalog()),
                true,
                false,
                false
            ),
            0
        );
        let out = script.output();
        assert!(out.contains("gateways already configured: telegram"));
        assert!(!out.contains("no gateway yet"));
    }

    #[test]
    fn the_written_config_has_no_gateway_or_telegram_section() {
        let _sb = Sandbox::new();
        assert_eq!(
            run_with(
                &Scripted::new(&[]),
                &deps(Some("/usr/bin/omp"), |_| catalog()),
                true,
                false,
                false
            ),
            0
        );
        let data = parse(&paths::config_file());
        assert!(data.get("gateway").is_none());
        assert!(data.get("telegram").is_none());
    }

    #[test]
    fn a_rerun_leaves_the_gateway_file_alone() {
        let _sb = Sandbox::new();
        let target = crate::gateways::gateways_dir().join("telegram/gateway.toml");
        write(
            &target,
            "[gateway.telegram]\ntype = \"telegram\"\nallowed_users = [7]\n",
        );
        let before = std::fs::read_to_string(&target).unwrap();
        assert_eq!(
            run_with(
                &Scripted::new(&[]),
                &deps(Some("/usr/bin/omp"), |_| catalog()),
                true,
                false,
                false
            ),
            0
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), before);
    }

    #[test]
    fn approval_policy_is_asked_when_yolo_is_off() {
        let _sb = Sandbox::new();
        let script = Scripted::new(&[("yolo mode", "no"), ("agent approval mode", "write")]);
        assert_eq!(
            run_with(
                &script,
                &deps(Some("/usr/bin/omp"), |_| catalog()),
                false,
                false,
                false
            ),
            0
        );
        let data = parse(&paths::config_file());
        assert_eq!(data["agent"]["yolo"], json!(false));
        assert_eq!(data["agent"]["approval_mode"], json!("write"));
        assert_eq!(data["approval"]["policy"], json!("ask")); // ompwire's own policy, separate
        assert!(
            script
                .asked
                .lock()
                .unwrap()
                .iter()
                .any(|prompt| prompt.contains("agent approval mode"))
        );
    }

    #[test]
    fn yolo_on_skips_the_approval_question() {
        let _sb = Sandbox::new();
        let script = Scripted::new(&[("yolo mode", "yes")]);
        assert_eq!(
            run_with(
                &script,
                &deps(Some("/usr/bin/omp"), |_| catalog()),
                false,
                false,
                false
            ),
            0
        );
        assert!(
            !script
                .asked
                .lock()
                .unwrap()
                .iter()
                .any(|prompt| prompt.contains("agent approval mode"))
        );
        let data = parse(&paths::config_file());
        assert_eq!(data["agent"]["approval_mode"], json!("write")); // the fallback that reaches a human
    }

    #[test]
    fn missing_provider_warns_but_does_not_block() {
        let _sb = Sandbox::new();
        let mut deps = deps(Some("/usr/bin/omp"), |_| catalog());
        deps.providers = Box::new(BTreeMap::new);
        let script = Scripted::new(&[]);
        assert_eq!(run_with(&script, &deps, true, false, false), 0);
        assert!(script.output().contains("no provider logged in"));
    }

    #[test]
    fn choose_pins_the_current_value_into_the_window() {
        // Alphabetical lists can put the current model past the cut-off.
        let _sb = Sandbox::new();
        let mut choices: Vec<String> = (0..40).map(|index| format!("prov/model-{index}")).collect();
        let current = "zzz/current-model".to_string();
        choices.push(current.clone());
        let script = Scripted::new(&[]);
        let chosen = choose_values(&script, "model", &choices, &current, false, 5);
        assert_eq!(chosen, current);
        assert!(
            script
                .printed
                .lock()
                .unwrap()
                .iter()
                .any(|line| line.contains(&current))
        );
    }

    #[test]
    fn mcp_server_is_written_into_omps_own_file() {
        let _sb = Sandbox::new();
        let target = paths::omp_dir().join("mcp.json");
        write(
            &target,
            &json!({
                "$schema": "keep-me",
                "mcpServers": {"existing": {"command": "/bin/true"}},
                "disabledServers": ["noisy"],
            })
            .to_string(),
        );

        add_mcp_server(
            "filesystem",
            "npx",
            &[
                "-y".into(),
                "@modelcontextprotocol/server-filesystem".into(),
                "/tmp".into(),
            ],
            &BTreeMap::from([("ROOT".to_string(), "/tmp".to_string())]),
            Some(&target),
        )
        .unwrap();

        let data: Value = serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(data["$schema"], json!("keep-me")); // untouched
        assert_eq!(data["disabledServers"], json!(["noisy"])); // untouched
        let mut names: Vec<&String> = data["mcpServers"].as_object().unwrap().keys().collect();
        names.sort();
        assert_eq!(names, ["existing", "filesystem"]);
        let entry = &data["mcpServers"]["filesystem"];
        assert_eq!(entry["type"], json!("stdio"));
        assert_eq!(entry["command"], json!("npx"));
        assert_eq!(entry["args"][0], json!("-y"));
        assert_eq!(entry["env"], json!({"ROOT": "/tmp"}));
        assert_eq!(
            read_mcp_servers(Some(&target))["existing"]["command"],
            json!("/bin/true")
        );
    }

    #[test]
    fn mcp_file_is_created_with_a_schema_when_absent() {
        let _sb = Sandbox::new();
        let target = paths::omp_dir().join("mcp.json");
        add_mcp_server("probe", "/bin/true", &[], &BTreeMap::new(), Some(&target)).unwrap();
        let data: Value = serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(data["$schema"], json!(MCP_SCHEMA));
        assert_eq!(
            data["mcpServers"]["probe"],
            json!({"type": "stdio", "command": "/bin/true"})
        );
    }

    #[test]
    fn mcp_wizard_does_nothing_on_yes() {
        let _sb = Sandbox::new();
        let target = paths::omp_dir().join("mcp.json");
        assert!(mcp_wizard(&Scripted::new(&[]), true, Some(&target)).is_none());
        assert!(!target.exists());
    }

    #[test]
    fn mcp_wizard_collects_a_server_from_the_terminal() {
        let _sb = Sandbox::new();
        let target = paths::omp_dir().join("mcp.json");
        let script = Scripted::new(&[
            ("add an MCP server", "y"),
            ("server name", "github"),
            ("command", "npx"),
            ("args", "-y @modelcontextprotocol/server-github"),
            ("env", "TOKEN=x"),
            ("add another", "n"),
        ]);

        let written = mcp_wizard(&script, false, Some(&target));
        assert_eq!(written.as_deref(), Some(target.as_path()));
        let data: Value = serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(data["mcpServers"]["github"]["command"], json!("npx"));
        assert_eq!(
            data["mcpServers"]["github"]["args"],
            json!(["-y", "@modelcontextprotocol/server-github"])
        );
        assert_eq!(data["mcpServers"]["github"]["env"], json!({"TOKEN": "x"}));
    }

    #[test]
    fn provider_and_model_are_one_step() {
        // The model list must be narrowed to the provider chosen just before it.
        let _sb = Sandbox::new();
        let script = Scripted::new(&[]);
        assert_eq!(
            run_with(
                &script,
                &deps(Some("/usr/bin/omp"), |_| catalog()),
                false,
                false,
                false
            ),
            0
        );

        let printed = script.printed.lock().unwrap().clone();
        let provider = printed
            .iter()
            .position(|line| line == "\nprovider:")
            .unwrap();
        let model = printed
            .iter()
            .position(|line| line == "\nmodel (zai):")
            .unwrap();
        assert!(provider < model);
        assert_eq!(window(&printed, provider), ["anthropic", "web", "zai"]);
        assert_eq!(
            window(&printed, model),
            ["zai/glm-5.1", "zai/glm-5.3-flash"]
        );
        let data = parse(&paths::config_file());
        assert_eq!(data["agent"]["model"], json!("zai/glm-5.1"));
    }

    #[test]
    fn the_default_approval_mode_reaches_a_human() {
        // Measured against omp 18.12: `always-ask` denies a write without asking anyone.
        let defaults = config::defaults();
        let agent = defaults["agent"].as_object().unwrap();
        assert_eq!(agent["yolo"], json!(false));
        assert_eq!(agent["approval_mode"], json!("write"));
    }

    #[test]
    fn a_secret_is_never_asked_for_in_yes_mode() {
        let _sb = Sandbox::new();
        assert_eq!(ask_secret("bot token", true), "");
    }

    #[test]
    fn normalise_token_keeps_only_the_token() {
        assert_eq!(normalise_token("  TELEGRAM_BOT_TOKEN=123:abc\n"), "123:abc");
        assert_eq!(normalise_token("bot123:abc"), "123:abc");
        assert_eq!(normalise_token("\"123:abc\""), "123:abc");
    }

    #[test]
    fn a_missing_catalog_still_writes_the_defaults() {
        let _sb = Sandbox::new();
        assert_eq!(
            run_with(
                &Scripted::new(&[]),
                &deps(Some("/usr/bin/omp"), |_| Catalog::default()),
                true,
                false,
                false
            ),
            0
        );
        let data = parse(&paths::config_file());
        assert_eq!(data["agent"]["thinking"], json!("xhigh"));
        assert_eq!(data["agent"]["mode"], json!("default"));
        assert_eq!(data["agent"]["model"], json!(""));
    }

    #[test]
    fn the_banner_names_mcp_servers_from_the_isolated_file_only() {
        // the banner used to read the developer's own ~/.omp/agent/mcp.json, so a result depended
        // on the machine; the sandbox's copy is empty until a test writes it
        let _sb = Sandbox::new();
        assert_eq!(mcp_file(), paths::omp_dir().join("mcp.json"));
        assert!(crate::engine::mcp_server_names().is_empty());
        add_mcp_server("probe", "/bin/true", &[], &BTreeMap::new(), None).expect("add");
        assert_eq!(
            crate::engine::mcp_server_names(),
            vec!["probe".to_string()]
        );
    }
}
