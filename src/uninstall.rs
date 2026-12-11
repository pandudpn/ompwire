//! `ompwire uninstall`: remove ompwire, and only ompwire.
//!
//! The agent's own state (`~/.omp`) is never touched — a transport that deleted the agent's
//! sessions and credentials on the way out would be a trap. What gets removed is what ompwire
//! itself created: its config (including the bot token), its state, its MCP installs, and the
//! installed binary.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::paths;
use crate::update::{Console, Terminal};

/// runtime files that sit in the config folder beside config.toml; --keep-config removes only these
pub const STATE_NAMES: [&str; 6] = [
    "cli",
    "files",
    "exports",
    "schedule-logs",
    "overrides.json",
    "serve.lock",
];
pub const GATEWAY_DEFINITION: [&str; 2] = ["gateway.toml", ".env"];

/// Where this install keeps its folders, so a test can move all of it at once.
#[derive(Debug, Clone)]
pub struct Layout {
    pub config: PathBuf,
    pub data: PathBuf,
    pub legacy_state: PathBuf,
    pub never_touch: Vec<PathBuf>,
    /// the `OMPWIRE_CONFIG_DIR` root when one is set: then the sandbox is the whole install
    pub sandbox: Option<PathBuf>,
}

/// `OMPWIRE_CONFIG_DIR` when one is set. A [`paths::Sandbox`] is not this: it moves the real
/// install for a test, and a real install still owns the systemd units.
fn env_sandbox() -> Option<PathBuf> {
    let value = std::env::var("OMPWIRE_CONFIG_DIR").unwrap_or_default();
    let value = value.trim().to_string();
    (!value.is_empty()).then(|| paths::expand(value))
}

impl Layout {
    pub fn system() -> Layout {
        let sandbox = env_sandbox();
        let data = match &sandbox {
            Some(root) => root.join("data"),
            None => paths::data_dir(),
        };
        Layout {
            config: paths::config_dir(),
            data,
            legacy_state: paths::legacy_state_dir(),
            never_touch: vec![paths::home().join(".omp")],
            sandbox,
        }
    }
}

/// Everything ompwire owns, with a note on what it holds.
///
/// Under `OMPWIRE_CONFIG_DIR` the sandbox is the whole install: state and data are looked for
/// inside it. Only redirecting the config once let a sandboxed uninstall wipe the real legacy
/// `~/.local/state` and `~/.local/share` of a live gateway.
pub fn targets_with(layout: &Layout, keep_config: bool) -> Vec<(PathBuf, String)> {
    let config = &layout.config;
    let mut plan: Vec<(PathBuf, String)> = Vec::new();
    if keep_config {
        // state lives inside the config folder, so it goes file by file and the definitions stay
        for name in STATE_NAMES {
            plan.push((
                config.join(name),
                "session ids, files, logs, approval override".to_string(),
            ));
        }
        let gateways = config.join("gateways");
        let mut entries: Vec<PathBuf> = Vec::new();
        if let Ok(dirs) = std::fs::read_dir(&gateways) {
            for dir in dirs.flatten() {
                if let Ok(children) = std::fs::read_dir(dir.path()) {
                    for child in children.flatten() {
                        entries.push(child.path());
                    }
                }
            }
        }
        entries.sort();
        for path in entries {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default();
            if GATEWAY_DEFINITION.contains(&name.as_str()) {
                continue;
            }
            let gateway = path
                .parent()
                .and_then(|parent| parent.file_name())
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default();
            plan.push((
                path,
                format!("gateway {gateway}: sessions, chat toggles, log"),
            ));
        }
    } else {
        plan.push((
            config.clone(),
            "config.toml, schedules, every gateway's folder (bot tokens, sessions, logs)"
                .to_string(),
        ));
    }
    plan.push((
        layout.data.clone(),
        "MCP server installs created by ompwire".to_string(),
    ));
    if layout.sandbox.is_none() {
        plan.push((
            layout.legacy_state.clone(),
            "state left by an install older than 0.18".to_string(),
        ));
    }
    plan.into_iter()
        .filter(|(path, _note)| path.exists())
        .collect()
}

pub fn targets(keep_config: bool) -> Vec<(PathBuf, String)> {
    targets_with(&Layout::system(), keep_config)
}

pub fn size_of(path: &Path) -> u64 {
    if path.is_file() {
        return std::fs::symlink_metadata(path)
            .map(|meta| meta.len())
            .unwrap_or(0);
    }
    let mut total = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let child = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&child) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(child);
            } else {
                total += meta.len();
            }
        }
    }
    total
}

pub fn human(size: u64) -> String {
    let mut value = size as f64;
    for unit in ["B", "K", "M", "G"] {
        if value < 1024.0 || unit == "G" {
            return if unit == "B" {
                format!("{value:.0}B")
            } else {
                format!("{value:.1}{unit}")
            };
        }
        value /= 1024.0;
    }
    format!("{size}B")
}

/// True when this pid is a supervised gateway rather than a stray one.
///
/// `start` refuses to launch a second poller because two pollers make Telegram answer 409
/// Conflict. The process the unit runs matches the same command line, so without this check a
/// machine whose gateway is healthy refuses to re-run `start` and tells the user to kill it.
pub fn under_systemd(pid: i32) -> bool {
    let Ok(cgroup) = std::fs::read_to_string(format!("/proc/{pid}/cgroup")) else {
        return false;
    };
    cgroup.contains("/ompwire") && cgroup.contains(".service")
}

fn scan_proc() -> String {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return String::new();
    };
    let mut rows: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(raw) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let command = String::from_utf8_lossy(&raw).replace('\0', " ");
        rows.push(format!("{name} {command}"));
    }
    rows.join("\n")
}

/// The command spellings a gateway has been started under: `gateway _run` today, `serve`,
/// `gateway run` and `python -m ompwire` from an install older than the Rust binary.
fn is_transport(command: &str) -> bool {
    command.contains("ompwire")
        && ["gateway _run", "gateway run", " serve", "-m ompwire"]
            .iter()
            .any(|spelling| command.contains(spelling))
}

/// Find running gateways without always trusting pgrep to be installed.
pub fn running_serves() -> Vec<(i32, String)> {
    let output = Command::new("pgrep")
        .args(["-af", "ompwire gateway _run"])
        .stdin(Stdio::null())
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).to_string())
        .unwrap_or_else(|_| scan_proc());

    parse_serves(
        &output,
        std::process::id() as i32,
        &under_systemd,
    )
}

/// A transport under systemd is supervised: restarting its unit is how it changes, not uninstall.
fn parse_serves(output: &str, me: i32, supervised: &dyn Fn(i32) -> bool) -> Vec<(i32, String)> {
    let mut found: Vec<(i32, String)> = Vec::new();
    for line in output.lines() {
        let Some((head, command)) = line.trim_start().split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(pid) = head.parse::<i32>() else {
            continue;
        };
        if pid == me || command.contains("pgrep") || command.contains("ompwire uninstall") {
            continue;
        }
        if !is_transport(command) || supervised(pid) {
            continue;
        }
        found.push((pid, command.trim().to_string()));
    }
    found
}

pub fn stop(pid: i32) -> bool {
    unsafe { libc::kill(pid, 15) == 0 }
}

/// The uninstall command for the installer that owns this copy, when it has one.
pub fn package_command() -> Vec<String> {
    package_for(&crate::update::install_mode())
}

fn package_for(mode: &str) -> Vec<String> {
    if mode == crate::update::CARGO {
        return vec![
            "cargo".to_string(),
            "uninstall".to_string(),
            "ompwire".to_string(),
        ];
    }
    Vec::new()
}

fn protected(layout: &Layout, path: &Path) -> bool {
    let resolved = resolve(path);
    layout.never_touch.iter().any(|guard| {
        let guard = resolve(guard);
        resolved == guard || resolved.starts_with(&guard)
    })
}

fn resolve(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| paths::expand(path))
}

/// What a removal needs from the machine; a test replaces all of it.
pub struct Hooks {
    pub serves: Box<dyn Fn() -> Vec<(i32, String)>>,
    pub stop: Box<dyn Fn(i32) -> bool>,
    pub package_command: Box<dyn Fn() -> Vec<String>>,
    pub remove_unit: Box<dyn Fn(&Path)>,
}

impl Default for Hooks {
    fn default() -> Hooks {
        Hooks {
            serves: Box::new(running_serves),
            stop: Box::new(stop),
            package_command: Box::new(package_command),
            remove_unit: Box::new(|unit| {
                crate::service::remove("telegram", false, Some(unit), true);
            }),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub yes: bool,
    pub keep_config: bool,
    pub force: bool,
    pub dry_run: bool,
}

pub fn run(options: &Options) -> i32 {
    run_with(options, &Layout::system(), &Hooks::default(), &mut Terminal)
}

pub fn run_with(
    options: &Options,
    layout: &Layout,
    hooks: &Hooks,
    console: &mut dyn Console,
) -> i32 {
    console.say("ompwire uninstall\n");
    if !options.dry_run && !options.yes {
        console.say("Pass --yes to actually remove, or --dry-run to only look.\n");
    }

    // systemd units are per user, not per sandbox: a sandboxed run must not stop the real gateway
    let mut units: Vec<PathBuf> = Vec::new();
    if layout.sandbox.is_none() {
        if let Ok(entries) = std::fs::read_dir(paths::unit_dir()) {
            for entry in entries.flatten() {
                let path = entry.path();
                let name = path
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_default();
                let known = name.starts_with("ompwire")
                    && (name.ends_with(".service") || name.ends_with(".timer"));
                if known {
                    units.push(path);
                }
            }
        }
        units.sort();
    }
    for unit in &units {
        if options.dry_run {
            console.say(&format!(
                "--   systemd unit would be disabled and removed: {}",
                unit.display()
            ));
        } else {
            (hooks.remove_unit)(unit);
        }
    }

    let plan = targets_with(layout, options.keep_config);
    let serves = (hooks.serves)();
    if !serves.is_empty() {
        console.say(&format!("--   {} running transport(s):", serves.len()));
        for (pid, command) in &serves {
            let shown: String = command.chars().take(90).collect();
            console.say(&format!("       {pid}  {shown}"));
        }
        if options.dry_run {
            console.say("     (a dry run only reports; use --force to stop them when removing)");
        } else if !options.force {
            console.say(
                "\nFAIL stop them first, or re-run with --force to stop them now.\n     A running \
                 gateway rewrites its state on exit, so removing it underneath\n     a live process \
                 leaves a half-written session store.",
            );
            return 1;
        }
    }

    if plan.is_empty() {
        console.say("ok   nothing to remove: no config, state or data directory found");
    }
    let mut total: u64 = 0;
    for (path, note) in &plan {
        if protected(layout, path) {
            console.say(&format!(
                "skip {} (protected: never touch the agent's own state)",
                path.display()
            ));
            continue;
        }
        let size = size_of(path);
        total += size;
        console.say(&format!(
            "     {}  {}\n       {note}",
            path.display(),
            human(size)
        ));
    }

    let mode = crate::update::install_mode();
    let command = (hooks.package_command)();
    let package = if !command.is_empty() {
        command.join(" ")
    } else if mode == crate::update::BINARY {
        std::env::current_exe()
            .map(|exe| exe.display().to_string())
            .unwrap_or_default()
    } else {
        "source checkout, not an installed tool".to_string()
    };
    console.say(&format!("\n     package: {package}"));

    if options.dry_run {
        console.say(&format!(
            "\ndry run: {} would be freed. Nothing was removed.",
            human(total)
        ));
        return 0;
    }

    if !options.yes {
        let answer = console
            .input("\nremove all of the above? [y/N]: ")
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        if answer != "y" && answer != "yes" {
            console.say("nothing removed");
            return 0;
        }
    }

    if !serves.is_empty() && options.force {
        for (pid, _command) in &serves {
            if (hooks.stop)(*pid) {
                console.say(&format!("     stopped {pid}"));
            } else {
                console.say(&format!("     could not stop {pid}"));
            }
        }
    }

    let mut freed: u64 = 0;
    for (path, _note) in &plan {
        if protected(layout, path) {
            continue;
        }
        let size = size_of(path);
        let removal = if path.is_dir() {
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_file(path)
        };
        if let Err(exc) = removal {
            console.say(&format!("FAIL could not remove {}: {exc}", path.display()));
            return 1;
        }
        freed += size;
        console.say(&format!("ok   removed {}", path.display()));
    }

    if options.keep_config {
        console.say(&format!(
            "ok   kept {} (config and token still on disk)",
            layout.config.display()
        ));
    }

    if !command.is_empty() {
        let joined = command.join(" ");
        let result = Command::new(&command[0])
            .args(&command[1..])
            .stdin(Stdio::null())
            .status();
        match result {
            Err(exc) => {
                console.say(&format!("FAIL package removal failed: {exc}"));
                return 1;
            }
            Ok(status) if status.success() => {
                console.say(&format!("ok   removed the installed package ({joined})"));
            }
            Ok(status) => {
                console.say(&format!(
                    "FAIL {joined} exited {}",
                    status.code().unwrap_or(1)
                ));
                return 1;
            }
        }
    } else if mode == crate::update::BINARY {
        match std::env::current_exe() {
            Ok(exe) => match std::fs::remove_file(&exe) {
                Ok(()) => console.say(&format!("ok   removed the binary ({})", exe.display())),
                Err(exc) => {
                    console.say(&format!("FAIL could not remove {}: {exc}", exe.display()));
                    return 1;
                }
            },
            Err(exc) => {
                console.say(&format!("FAIL could not find this binary: {exc}"));
                return 1;
            }
        }
    } else {
        console
            .say("--   running from a checkout: delete the directory yourself once you are done");
        console.say("     (this process is running from it, so it cannot remove itself)");
    }

    console.say(&format!(
        "\n{} freed. Left untouched: ~/.omp (agent state) and anything outside ompwire's own directories.",
        human(freed)
    ));
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;

    struct Fake {
        replies: Vec<String>,
        out: String,
        err: String,
    }

    impl Fake {
        fn new(replies: &[&str]) -> Fake {
            Fake {
                replies: replies.iter().map(|r| r.to_string()).collect(),
                out: String::new(),
                err: String::new(),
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
            if self.replies.is_empty() {
                None
            } else {
                Some(self.replies.remove(0))
            }
        }

        fn tty(&self) -> bool {
            true
        }
    }

    struct Fixture {
        layout: Layout,
        state: PathBuf,
        root: PathBuf,
    }

    /// One install: config, each gateway's definition and state, all in one folder.
    fn fixture(sandbox: &Sandbox) -> Fixture {
        let root = sandbox.path().join("machine");
        let config = root.join("config/ompwire");
        let data = root.join("share/ompwire");
        let bot = config.join("gateways/bot");
        std::fs::create_dir_all(&bot).expect("gateway dir");
        std::fs::write(config.join("config.toml"), "[acp]\n").expect("config");
        std::fs::write(bot.join("gateway.toml"), "type = \"telegram\"\n").expect("definition");
        std::fs::write(bot.join(".env"), "OMPWIRE_GATEWAY_BOT_TOKEN=123:abc\n").expect("token");
        std::fs::write(bot.join("sessions.db"), "x").expect("sessions");
        std::fs::create_dir_all(config.join("cli")).expect("cli dir");
        std::fs::write(config.join("cli/sessions.db"), "x").expect("cli store");
        std::fs::create_dir_all(data.join("mcp")).expect("data dir");
        std::fs::write(data.join("mcp/blob.bin"), vec![b'0'; 2048]).expect("blob");
        let state = bot.join("sessions.db");
        Fixture {
            layout: Layout {
                config,
                data,
                legacy_state: root.join("old/state/ompwire"),
                never_touch: vec![root.join("omp")],
                sandbox: None,
            },
            state,
            root,
        }
    }

    fn quiet() -> Hooks {
        Hooks {
            serves: Box::new(Vec::new),
            stop: Box::new(|_pid| true),
            package_command: Box::new(Vec::new),
            remove_unit: Box::new(|_unit| {}),
        }
    }

    #[test]
    fn targets_cover_config_state_and_data() {
        let sandbox = Sandbox::new();
        let fixture = fixture(&sandbox);
        let plan: Vec<PathBuf> = targets_with(&fixture.layout, false)
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        assert_eq!(
            plan,
            vec![fixture.layout.config.clone(), fixture.layout.data.clone()]
        );
    }

    #[test]
    fn keep_config_leaves_definitions_and_tokens_and_takes_the_state() {
        let sandbox = Sandbox::new();
        let fixture = fixture(&sandbox);
        let mut console = Fake::new(&[]);
        let options = Options {
            yes: true,
            keep_config: true,
            ..Default::default()
        };
        assert_eq!(
            run_with(&options, &fixture.layout, &quiet(), &mut console),
            0
        );
        let bot = fixture.layout.config.join("gateways/bot");
        assert!(fixture.layout.config.join("config.toml").is_file());
        assert!(bot.join("gateway.toml").is_file() && bot.join(".env").is_file());
        assert!(!fixture.state.exists() && !fixture.layout.config.join("cli").exists());
        assert!(!fixture.layout.data.exists());
    }

    #[test]
    fn dry_run_removes_nothing() {
        let sandbox = Sandbox::new();
        let fixture = fixture(&sandbox);
        let mut console = Fake::new(&[]);
        assert_eq!(
            run_with(
                &Options {
                    dry_run: true,
                    ..Default::default()
                },
                &fixture.layout,
                &quiet(),
                &mut console
            ),
            0
        );
        assert!(
            fixture.layout.config.is_dir()
                && fixture.state.is_file()
                && fixture.layout.data.is_dir()
        );
        assert!(console.out.contains("dry run") && console.out.contains("Nothing was removed"));
    }

    #[test]
    fn yes_removes_everything_ompwire_created() {
        let sandbox = Sandbox::new();
        let fixture = fixture(&sandbox);
        let mut console = Fake::new(&[]);
        assert_eq!(
            run_with(
                &Options {
                    yes: true,
                    ..Default::default()
                },
                &fixture.layout,
                &quiet(),
                &mut console
            ),
            0
        );
        assert!(!fixture.layout.config.exists());
        assert!(!fixture.state.exists());
        assert!(!fixture.layout.data.exists());
        assert!(console.out.contains("Left untouched: ~/.omp"));
    }

    #[test]
    fn declining_the_prompt_removes_nothing() {
        let sandbox = Sandbox::new();
        let fixture = fixture(&sandbox);
        let mut console = Fake::new(&["n"]);
        assert_eq!(
            run_with(&Options::default(), &fixture.layout, &quiet(), &mut console),
            0
        );
        assert!(fixture.layout.config.is_dir() && fixture.state.is_file());
        assert!(console.out.contains("nothing removed"));
    }

    #[test]
    fn a_running_transport_blocks_removal() {
        let sandbox = Sandbox::new();
        let fixture = fixture(&sandbox);
        let hooks = Hooks {
            serves: Box::new(|| vec![(4242, "ompwire gateway _run telegram".to_string())]),
            ..quiet()
        };
        let mut console = Fake::new(&[]);
        assert_eq!(
            run_with(
                &Options {
                    yes: true,
                    ..Default::default()
                },
                &fixture.layout,
                &hooks,
                &mut console
            ),
            1
        );
        assert!(fixture.layout.config.is_dir());
        assert!(console.out.contains("4242") && console.out.contains("--force"));
    }

    #[test]
    fn force_stops_the_transport_before_removing() {
        let sandbox = Sandbox::new();
        let fixture = fixture(&sandbox);
        let stopped: std::rc::Rc<std::cell::RefCell<Vec<i32>>> = Default::default();
        let record = std::rc::Rc::clone(&stopped);
        let hooks = Hooks {
            serves: Box::new(|| vec![(4242, "ompwire gateway _run telegram".to_string())]),
            stop: Box::new(move |pid| {
                record.borrow_mut().push(pid);
                true
            }),
            ..quiet()
        };
        let mut console = Fake::new(&[]);
        let options = Options {
            yes: true,
            force: true,
            ..Default::default()
        };
        assert_eq!(run_with(&options, &fixture.layout, &hooks, &mut console), 0);
        assert_eq!(*stopped.borrow(), vec![4242]);
    }

    #[test]
    fn agent_state_is_never_touched() {
        let sandbox = Sandbox::new();
        let fixture = fixture(&sandbox);
        let agent_dir = fixture.root.join("omp");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        std::fs::write(agent_dir.join("agent.db"), "credentials").expect("agent state");
        // an ompwire directory nested under the agent's home must be skipped, not deleted
        let nested = agent_dir.join("share");
        std::fs::create_dir_all(&nested).expect("nested");
        std::fs::write(nested.join("junk"), "x").expect("junk");
        let layout = Layout {
            data: nested.clone(),
            never_touch: vec![agent_dir.clone()],
            ..fixture.layout.clone()
        };

        let mut console = Fake::new(&[]);
        assert_eq!(
            run_with(
                &Options {
                    yes: true,
                    ..Default::default()
                },
                &layout,
                &quiet(),
                &mut console
            ),
            0
        );
        assert!(agent_dir.join("agent.db").is_file());
        assert!(console.out.contains("skip"));
    }

    #[test]
    fn package_command_follows_the_installer() {
        assert_eq!(package_for("cargo"), vec!["cargo", "uninstall", "ompwire"]);
        assert!(package_for("checkout").is_empty());
        assert!(package_for("binary").is_empty());
    }

    #[test]
    fn human_readable_sizes() {
        assert_eq!(human(512), "512B");
        assert_eq!(human(2048), "2.0K");
        assert_eq!(human(5 * 1024 * 1024), "5.0M");
    }

    #[test]
    fn every_generated_unit_is_removed_not_just_the_telegram_one() {
        let sandbox = Sandbox::new();
        let _fixture = fixture(&sandbox);
        let unit_dir = paths::unit_dir();
        std::fs::create_dir_all(&unit_dir).expect("unit dir");
        for name in [
            "ompwire-telegram.service",
            "ompwire-schedule-morning.service",
            "ompwire-schedule-morning.timer",
            "ompwire-other.service",
        ] {
            std::fs::write(unit_dir.join(name), "[Unit]\n").expect("unit");
        }
        let removed: std::rc::Rc<std::cell::RefCell<Vec<String>>> = Default::default();
        let record = std::rc::Rc::clone(&removed);
        let hooks = Hooks {
            remove_unit: Box::new(move |unit| {
                record
                    .borrow_mut()
                    .push(unit.file_name().unwrap().to_string_lossy().to_string());
            }),
            ..quiet()
        };
        let mut console = Fake::new(&[]);
        assert_eq!(
            run_with(
                &Options {
                    yes: true,
                    ..Default::default()
                },
                &Layout::system(),
                &hooks,
                &mut console
            ),
            0
        );
        let mut removed = removed.borrow().clone();
        removed.sort();
        assert_eq!(
            removed,
            vec![
                "ompwire-other.service",
                "ompwire-schedule-morning.service",
                "ompwire-schedule-morning.timer",
                "ompwire-telegram.service",
            ]
        );
    }

    #[test]
    fn a_sandboxed_run_never_reaches_the_real_install() {
        let sandbox = Sandbox::new();
        let root = sandbox.path().join("real");
        for name in ["real-config", "real-legacy", "real-data"] {
            std::fs::create_dir_all(root.join(name)).expect("dir");
        }
        let real_config = root.join("real-config");
        let real_legacy = root.join("real-legacy");
        let real_data = root.join("real-data");
        let sandbox_root = root.join("sandbox");
        std::fs::create_dir_all(&sandbox_root).expect("sandbox");
        let layout = Layout {
            config: sandbox_root.clone(),
            data: sandbox_root.join("data"),
            legacy_state: real_legacy.clone(),
            never_touch: Vec::new(),
            sandbox: Some(sandbox_root.clone()),
        };
        for keep in [false, true] {
            let paths: Vec<PathBuf> = targets_with(&layout, keep)
                .into_iter()
                .map(|(path, _note)| path)
                .collect();
            assert!(
                !paths.contains(&real_config)
                    && !paths.contains(&real_legacy)
                    && !paths.contains(&real_data)
            );
            assert!(paths.iter().all(|path| path.starts_with(&sandbox_root)));
        }
    }

    #[test]
    fn a_dry_run_only_reports_the_unit() {
        let sandbox = Sandbox::new();
        let _fixture = fixture(&sandbox);
        let unit = paths::unit_dir().join("ompwire-telegram.service");
        std::fs::create_dir_all(unit.parent().expect("parent")).expect("unit dir");
        std::fs::write(&unit, "[Service]\n").expect("unit");
        let mut console = Fake::new(&[]);

        assert_eq!(
            run_with(
                &Options {
                    dry_run: true,
                    force: true,
                    ..Default::default()
                },
                &Layout::system(),
                &quiet(),
                &mut console
            ),
            0
        );
        assert!(
            console.out.contains("would be disabled and removed"),
            "{}",
            console.out
        );
        assert!(unit.exists(), "a dry run removes nothing");
    }

    #[test]
    fn remove_disables_the_unit_before_deleting_files() {
        let sandbox = Sandbox::new();
        let fixture = fixture(&sandbox);
        let unit = paths::unit_dir().join("ompwire-telegram.service");
        std::fs::create_dir_all(unit.parent().expect("parent")).expect("unit dir");
        std::fs::write(&unit, "[Service]\n").expect("unit");
        let config = fixture.layout.config.clone();
        let seen: std::rc::Rc<std::cell::RefCell<Vec<bool>>> = Default::default();
        let record = std::rc::Rc::clone(&seen);
        let hooks = Hooks {
            remove_unit: Box::new(move |_unit| {
                // the unit is disabled while the files it runs against still exist
                record.borrow_mut().push(config.is_dir());
            }),
            ..quiet()
        };
        let mut console = Fake::new(&[]);

        assert_eq!(
            run_with(
                &Options {
                    yes: true,
                    force: true,
                    ..Default::default()
                },
                &fixture.layout,
                &hooks,
                &mut console
            ),
            0
        );
        assert_eq!(*seen.borrow(), vec![true]);
        assert!(!fixture.layout.config.exists());
    }

    #[test]
    fn a_process_under_systemd_is_not_a_stray_poller() {
        let found = parse_serves("4242 ompwire gateway _run telegram\n", 1, &|_pid| true);
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_hand_started_process_is_reported() {
        let found = parse_serves("4243 ompwire gateway _run telegram\n", 1, &|_pid| false);
        assert_eq!(
            found,
            vec![(4243, "ompwire gateway _run telegram".to_string())]
        );
    }
}
