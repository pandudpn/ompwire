//! Gateways under systemd --user: one gateway, one unit, one process.
//!
//! A gateway only ever runs as a supervised service. There is no foreground mode to babysit, so
//! [`start`] writes the unit if it is missing, enables it, and starts it in one step; [`stop`]
//! turns it off again; [`remove`] takes the unit away. The unit is generated from the paths on
//! this machine, because a checked-in one cannot know where the command or the `.env` live.

use std::path::{Path, PathBuf};

use crate::paths;

/// One gateway, one unit name; `""` keeps the historical telegram default.
pub fn unit_name(gateway: &str) -> String {
    let gateway = if gateway.is_empty() {
        "telegram"
    } else {
        gateway
    };
    format!("ompwire-{gateway}.service")
}

pub fn unit_path(gateway: &str) -> PathBuf {
    paths::unit_dir().join(unit_name(gateway))
}

/// The result of one `systemctl --user` call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Outcome {
    /// What the user sees when a step fails: stderr when there is any, stdout otherwise.
    fn complaint(&self) -> String {
        if !self.stderr.trim().is_empty() {
            self.stderr.trim().to_string()
        } else {
            self.stdout.trim().to_string()
        }
    }
}

fn find_binary(binary: &str) -> Option<PathBuf> {
    which::which(binary).ok()
}

/// False in a sandbox and on a machine without a working `systemd --user`.
pub fn systemd_available() -> bool {
    #[cfg(test)]
    if let Some(value) = hooks::systemd_override() {
        return value;
    }
    if !paths::systemd_allowed() {
        return false;
    }
    if find_binary("systemctl").is_none() {
        return false;
    }
    let probe = run_systemctl(&["show-environment"], 10);
    probe.code == 0
}

/// Where the `ompwire` command is: on PATH, else this executable.
pub fn command_path() -> String {
    if let Some(found) = find_binary("ompwire") {
        return found.to_string_lossy().into_owned();
    }
    match std::env::current_exe() {
        Ok(path) => std::fs::canonicalize(&path)
            .unwrap_or(path)
            .to_string_lossy()
            .into_owned(),
        Err(_) => "ompwire".to_string(),
    }
}

/// The agent this machine is configured to launch.
pub fn agent_command() -> String {
    crate::config::load(crate::config::LoadOptions::default())
        .map(|config| config.str("acp", "command", "omp"))
        .unwrap_or_else(|_| "omp".to_string())
}

/// Where the agent actually is, on PATH or where the installer puts it.
///
/// A fresh install adds ~/.local/bin to the shell's rc files, which the current shell has not
/// read yet, so `which omp` answers nothing while omp sits right there. Probing the install
/// location is what makes `gateway start` work in the same shell that ran install.sh.
pub fn agent_binary(command: &str) -> Option<String> {
    if let Some(override_path) = paths::agent_override() {
        return override_path.map(|path| path.to_string_lossy().into_owned());
    }
    let command = if command.is_empty() {
        agent_command()
    } else {
        command.to_string()
    };
    crate::setup::agent_path(&command)
}

/// PATH for the unit.
///
/// A systemd user unit does not inherit the interactive shell's PATH. Without this the gateway
/// starts, then fails its first turn with "ACP command not found": the poller runs, and the agent
/// binary sits in ~/.local/bin, which systemd never had on its path. The directories holding the
/// binaries this install resolved come first, so the unit finds exactly what this shell found.
pub fn service_path(agent: &str) -> String {
    let mut dirs: Vec<String> = Vec::new();
    // The agent's directory first: ExecStart is already an absolute path to ompwire, so the agent
    // is the binary this PATH exists for.
    for binary in [agent_binary(agent).unwrap_or_default(), command_path()] {
        if binary.is_empty() {
            continue;
        }
        let parent = Path::new(&binary)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !parent.is_empty() && !dirs.contains(&parent) {
            dirs.push(parent);
        }
    }
    for directory in [
        paths::home().join(".local/bin"),
        paths::home().join(".bun/bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/usr/bin"),
        PathBuf::from("/bin"),
    ] {
        let text = directory.to_string_lossy().into_owned();
        if !dirs.contains(&text) {
            dirs.push(text);
        }
    }
    dirs.join(":")
}

/// The unit file, generated from this machine's paths. `path` overrides the computed PATH.
pub fn render_unit(
    exec_start: &str,
    env_file: &Path,
    workdir: &str,
    gateway: &str,
    path: &str,
) -> String {
    let gateway = if gateway.is_empty() {
        "telegram"
    } else {
        gateway
    };
    let path = if path.is_empty() {
        service_path("")
    } else {
        path.to_string()
    };
    format!(
        "[Unit]
Description=ompwire gateway: {gateway}
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
WorkingDirectory={workdir}
EnvironmentFile={env}
# The agent is not on systemd's default path, so the unit carries the one this install used.
Environment=PATH={path}
ExecStart={exec_start} gateway _run {gateway}
# Credentials live in {env} (chmod 600), loaded above rather than written
# into this unit. One gateway per unit: stopping this one leaves the others alone.
Restart=always
RestartSec=5
# One agent subprocess per conversation plus the poller; keep the cgroup honest.
MemoryMax=4G

[Install]
WantedBy=default.target
",
        env = env_file.display()
    )
}

/// The credential file a gateway's unit loads: its own, and only its own.
pub fn env_file_for(gateway: &str) -> PathBuf {
    crate::gateways::env_file(gateway)
}

/// The working directory the unit starts the gateway in.
pub fn workdir() -> String {
    let cwd = crate::config::load(crate::config::LoadOptions::default())
        .map(|config| config.str("agent", "cwd", ""))
        .unwrap_or_default();
    if cwd.is_empty() {
        paths::home().to_string_lossy().into_owned()
    } else {
        paths::expand(&cwd).to_string_lossy().into_owned()
    }
}

/// A pre-gateway install ran one unit, `ompwire.service`, that polled the same bot. Left in place
/// it is a second poller nobody sees: Telegram answers 409 and starts dropping updates. Remove it
/// the first time a per-gateway unit is written.
fn retire_legacy_unit(gateway: &str) -> Option<PathBuf> {
    let legacy = paths::unit_dir().join("ompwire.service");
    if !legacy.is_file() || unit_path(gateway) == legacy {
        return None;
    }
    if systemd_available() {
        systemctl(&["disable", "--now", "ompwire.service"]);
    }
    std::fs::remove_file(&legacy).ok()?;
    Some(legacy)
}

/// A token in its .env, or for WhatsApp a linked device. A gateway that is not defined here
/// (a hand-written unit) is judged by its .env, the only thing the unit itself would read.
fn connected(gateway: &str) -> bool {
    let items = crate::gateways::load().unwrap_or_default();
    if let Some(item) = items.iter().find(|item| item.name == gateway)
        && item.kind == "whatsapp"
    {
        return crate::gateways::ready(item);
    }
    env_file_for(gateway).is_file()
}

/// A unit that restarts a rejected token every 5 seconds is worse than no unit.
fn credential_works(gateway: &str) -> bool {
    #[cfg(test)]
    if let Some(value) = hooks::credential_override() {
        return value;
    }
    let items = match crate::gateways::load() {
        Ok(items) => items,
        // nothing readable to check: do not block on our own bug
        Err(_) => return true,
    };
    let Some(item) = items.iter().find(|item| item.name == gateway) else {
        // not a telegram gateway, or not defined here at all
        return true;
    };
    if item.kind != "telegram" {
        return true;
    }
    let token = crate::gateways::token(item);
    if token.is_empty() {
        return false;
    }
    !crate::setup::bot_identity(&token, 10.0).is_empty()
}

/// `systemctl --user <args>`, with the test seam `start` and friends are exercised through.
fn run_systemctl(args: &[&str], timeout: u64) -> Outcome {
    #[cfg(test)]
    if let Some(outcome) = hooks::systemctl(args) {
        return outcome;
    }
    let _ = timeout;
    match std::process::Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
    {
        Ok(output) => Outcome {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        },
        Err(exc) => Outcome {
            code: -1,
            stdout: String::new(),
            stderr: exc.to_string(),
        },
    }
}

fn systemctl(args: &[&str]) -> Outcome {
    run_systemctl(args, 60)
}

/// Running gateways that systemd does not supervise.
fn serving_processes() -> Vec<(i32, String)> {
    #[cfg(test)]
    if let Some(found) = hooks::serving_override() {
        return found;
    }
    crate::update::serving_processes()
}

fn step(args: &[String]) -> String {
    args.join(" ")
}

/// What `gateway start` says on a machine with no systemd --user: the one foreground path, named.
pub fn no_systemd_message(gateway: &str) -> String {
    format!(
        "FAIL systemd --user is not available on this machine, and a gateway only runs as a \
         service.\n\x20    On a machine without systemd --user, run it under whatever supervisor \
         you do have:\n\x20      ompwire gateway _run {gateway}   # foreground, for a container \
         or a process manager"
    )
}

/// Systemd owns the gateway: write the unit if needed, enable it, start it.
pub fn start(gateway: &str, force: bool, now: bool) -> i32 {
    let gateway = if gateway.is_empty() {
        "telegram"
    } else {
        gateway
    };
    if !systemd_available() {
        println!("{}", no_systemd_message(gateway));
        return 1;
    }

    let target = unit_path(gateway);
    if let Some(legacy) = retire_legacy_unit(gateway) {
        println!(
            "ok   removed the old single-gateway unit: {}",
            legacy.display()
        );
    }

    let running = serving_processes();
    if !running.is_empty() {
        let pids = running
            .iter()
            .map(|(pid, _)| pid.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        println!(
            "FAIL a gateway process is already running outside systemd (pid {pids}). Two pollers make Telegram answer 409 Conflict and drop updates.\n\
             \x20    stop it first (kill the pid), then `ompwire gateway start {gateway}`"
        );
        return 1;
    }

    let env_file = env_file_for(gateway);
    if !connected(gateway) {
        println!(
            "FAIL gateway '{gateway}' has no credential or linked device: run `ompwire gateway start {gateway}`"
        );
        return 1;
    }
    let agent = agent_binary("");
    if agent.is_none() {
        let command = agent_command();
        println!(
            "FAIL the agent ({command}) was not found, so the unit would start and then fail every turn.\n\
             \x20    install it:  curl -fsSL https://omp.sh/install | sh\n\
             \x20    then:        ompwire gateway start {gateway}"
        );
        if !force {
            return 1;
        }
        println!("     --force given: writing the unit anyway");
    }

    if !force && !credential_works(gateway) {
        println!(
            "FAIL the credential for '{gateway}' is not accepted by the platform. Restart=always would hammer it every 5 seconds.\n\
             \x20    replace it: ompwire gateway start {gateway}"
        );
        return 1;
    }

    if let Some(parent) = target.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if !env_file.is_file() {
        // a WhatsApp gateway has no token; systemd refuses a unit whose EnvironmentFile is
        // missing, so it gets an empty one it can own and later fill (OMPWIRE_* overrides)
        if let Some(parent) = env_file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::File::create(&env_file);
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&env_file, std::fs::Permissions::from_mode(0o600));
    }
    let body = render_unit(&command_path(), &env_file, &workdir(), gateway, "");
    if std::fs::write(&target, body).is_err() {
        println!("FAIL could not write {}", target.display());
        return 1;
    }
    println!("ok   unit written: {}", target.display());

    let enable = vec![
        "enable".to_string(),
        if now {
            "--now".to_string()
        } else {
            String::new()
        },
        unit_name(gateway),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>();
    let steps: Vec<Vec<String>> = vec![vec!["daemon-reload".to_string()], enable];
    for args in steps {
        let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
        let result = systemctl(&borrowed);
        if result.code != 0 {
            println!(
                "FAIL systemctl --user {}: {}",
                step(&args),
                result.complaint()
            );
            return 1;
        }
    }
    println!(
        "ok   {}: {}",
        if now {
            "started and enabled"
        } else {
            "enabled"
        },
        unit_name(gateway)
    );
    println!(
        "     logs:   journalctl --user -u {} -f",
        unit_name(gateway)
    );
    println!("     state:  ompwire gateway list");
    0
}

/// Take the unit away: stop it, disable it, delete the file.
pub fn remove(gateway: &str, keep_unit_file: bool, path: Option<&Path>, quiet: bool) -> i32 {
    let target = path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| unit_path(gateway));
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !target.is_file() {
        if !quiet {
            println!("--   no unit at {}, nothing to remove", target.display());
        }
        return 0;
    }
    if systemd_available() {
        let result = systemctl(&["disable", "--now", &name]);
        if result.code != 0 && !quiet {
            println!(
                "--   systemctl --user disable --now said: {}",
                result.complaint()
            );
        }
    }
    if !keep_unit_file {
        let _ = std::fs::remove_file(&target);
        if !quiet {
            println!("ok   removed {}", target.display());
        }
    }
    if systemd_available() {
        systemctl(&["daemon-reload"]);
    }
    0
}

/// What systemd thinks: active, inactive, failed, or no unit at all.
pub fn state(gateway: &str) -> String {
    if !unit_path(gateway).is_file() {
        return "no unit".to_string();
    }
    if !systemd_available() {
        return "no systemd".to_string();
    }
    let result = run_systemctl(&["is-active", &unit_name(gateway)], 15);
    let text = result.stdout.trim().to_string();
    if text.is_empty() {
        "unknown".to_string()
    } else {
        text
    }
}

/// Off now, and off at the next boot: a gateway that comes back by itself is a surprise.
pub fn stop(gateway: &str, disable: bool) -> i32 {
    if !systemd_available() {
        println!(
            "FAIL systemd --user is not available on this machine; nothing is running under it either"
        );
        return 1;
    }
    if !unit_path(gateway).is_file() {
        println!("--   no unit for '{gateway}', nothing to stop");
        return 0;
    }
    let mut steps: Vec<Vec<String>> = vec![vec!["stop".to_string(), unit_name(gateway)]];
    if disable {
        steps.push(vec!["disable".to_string(), unit_name(gateway)]);
    }
    for args in steps {
        let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
        let result = run_systemctl(&borrowed, 120);
        if result.code != 0 {
            println!(
                "FAIL systemctl --user {}: {}",
                step(&args),
                result.complaint()
            );
            return 1;
        }
    }
    println!(
        "ok   stopped{}: {}",
        if disable { " and disabled" } else { "" },
        unit_name(gateway)
    );
    0
}

pub fn restart(gateway: &str) -> i32 {
    let gateway = if gateway.is_empty() {
        "telegram"
    } else {
        gateway
    };
    if !systemd_available() {
        println!("FAIL systemd --user is not available on this machine");
        return 1;
    }
    let target = unit_path(gateway);
    if !target.is_file() {
        return start(gateway, false, true);
    }
    // Rewrite the unit before restarting it. The unit is generated from this machine's paths, so a
    // plain `systemctl restart` would keep running an old PATH or an old ExecStart written by a
    // previous version: the process restarts and the same bug restarts with it.
    let refreshed = render_unit(
        &command_path(),
        &env_file_for(gateway),
        &workdir(),
        gateway,
        "",
    );
    if std::fs::read_to_string(&target).unwrap_or_default() != refreshed {
        let _ = std::fs::write(&target, refreshed);
        println!("ok   unit refreshed: {}", target.display());
        let reload = systemctl(&["daemon-reload"]);
        if reload.code != 0 {
            println!(
                "FAIL systemctl --user daemon-reload: {}",
                reload.complaint()
            );
            return 1;
        }
    }
    let result = run_systemctl(&["restart", &unit_name(gateway)], 120);
    if result.code != 0 {
        println!(
            "FAIL systemctl --user restart {}: {}",
            unit_name(gateway),
            result.complaint()
        );
        return 1;
    }
    println!(
        "ok   restarted: {} is {}",
        unit_name(gateway),
        state(gateway)
    );
    0
}

#[cfg(test)]
mod hooks {
    use super::Outcome;
    use std::sync::Mutex;

    type Systemctl = Box<dyn FnMut(&[&str]) -> Outcome + Send>;

    #[derive(Default)]
    pub struct Hooks {
        pub systemd: Option<bool>,
        pub serving: Option<Vec<(i32, String)>>,
        pub credential: Option<bool>,
        pub systemctl: Option<Systemctl>,
    }

    static CURRENT: Mutex<Option<Hooks>> = Mutex::new(None);

    pub struct Installed {
        previous: Option<Hooks>,
    }

    impl Drop for Installed {
        fn drop(&mut self) {
            if let Ok(mut current) = CURRENT.lock() {
                *current = self.previous.take();
            }
        }
    }

    pub fn install(hooks: Hooks) -> Installed {
        let mut current = CURRENT
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = current.take();
        *current = Some(hooks);
        Installed { previous }
    }

    fn with<R>(read: impl FnOnce(&mut Hooks) -> R, default: R) -> R {
        let mut current = CURRENT
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match current.as_mut() {
            Some(hooks) => read(hooks),
            None => default,
        }
    }

    pub fn systemd_override() -> Option<bool> {
        with(|hooks| hooks.systemd, None)
    }

    pub fn serving_override() -> Option<Vec<(i32, String)>> {
        with(|hooks| hooks.serving.clone(), None)
    }

    pub fn credential_override() -> Option<bool> {
        with(|hooks| hooks.credential, None)
    }

    pub fn systemctl(args: &[&str]) -> Option<Outcome> {
        with(|hooks| hooks.systemctl.as_mut().map(|run| run(args)), None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;

    fn ok() -> Outcome {
        Outcome::default()
    }

    #[test]
    fn unit_is_generated_from_the_paths_on_this_machine() {
        let body = render_unit(
            "/home/you/.local/bin/ompwire",
            Path::new("/home/you/.config/ompwire/.env"),
            "/home/you",
            "telegram",
            "",
        );
        assert!(body.contains("ExecStart=/home/you/.local/bin/ompwire gateway _run telegram"));
        assert!(body.contains("Description=ompwire gateway: telegram"));
        assert!(body.contains("EnvironmentFile=/home/you/.config/ompwire/.env"));
        assert!(body.contains("WorkingDirectory=/home/you"));
        assert!(body.contains("Restart=always"));
        assert!(body.contains("[Install]") && body.contains("WantedBy=default.target"));
        // the token belongs in the env file, never in the unit
        assert!(!body.contains("TOKEN="));
    }

    #[test]
    fn each_gateway_gets_its_own_unit() {
        let _sb = Sandbox::new();
        assert_eq!(unit_name("telegram"), "ompwire-telegram.service");
        assert_eq!(unit_name("whatsapp"), "ompwire-whatsapp.service");
        assert_ne!(unit_path("telegram"), unit_path("whatsapp"));
    }

    #[test]
    fn the_unit_runs_only_its_own_gateway() {
        let body = render_unit("/usr/bin/ompwire", Path::new("/e"), "/w", "whatsapp", "");
        assert!(body.contains("gateway _run whatsapp"));
        assert!(!body.contains("telegram"));
    }

    #[test]
    fn the_rendered_unit_sets_that_path() {
        let unit = render_unit(
            "/home/you/.local/bin/ompwire",
            Path::new("/tmp/.env"),
            "/home/you",
            "telegram",
            "/a/bin:/usr/bin",
        );
        assert!(unit.contains("Environment=PATH=/a/bin:/usr/bin"));
    }

    #[test]
    fn start_refuses_when_a_gateway_is_running() {
        let _sb = Sandbox::new();
        let _hooks = hooks::install(hooks::Hooks {
            systemd: Some(true),
            serving: Some(vec![(4242, "python3 ompwire gateway _run telegram".into())]),
            ..Default::default()
        });
        assert_eq!(start("telegram", false, true), 1);
    }

    #[test]
    fn start_refuses_without_systemd() {
        let _sb = Sandbox::new();
        let _hooks = hooks::install(hooks::Hooks {
            systemd: Some(false),
            ..Default::default()
        });
        assert_eq!(start("telegram", false, true), 1);
    }

    #[test]
    fn start_writes_the_unit_and_enables_it() {
        let _sb = Sandbox::new();
        let env = paths::gateway_dir("telegram").join(".env");
        std::fs::create_dir_all(env.parent().unwrap()).unwrap();
        std::fs::write(&env, "TELEGRAM_BOT_TOKEN=x\n").unwrap();
        std::fs::create_dir_all(paths::config_dir()).unwrap();
        std::fs::write(
            paths::config_file(),
            "[agent]\ncwd = \"/home/you\"\n\n[acp]\ncommand = \"/home/you/.local/bin/omp\"\n",
        )
        .unwrap();
        let calls: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let recorded = calls.clone();
        let _hooks = hooks::install(hooks::Hooks {
            systemd: Some(true),
            serving: Some(Vec::new()),
            credential: Some(true),
            systemctl: Some(Box::new(move |args: &[&str]| {
                recorded.lock().unwrap().push(args.join(" "));
                ok()
            })),
        });

        assert_eq!(start("telegram", false, true), 0);
        let body = std::fs::read_to_string(unit_path("telegram")).unwrap();
        assert!(body.contains("gateway _run telegram"));
        let calls = calls.lock().unwrap().clone();
        assert!(calls.contains(&"daemon-reload".to_string()));
        assert!(calls.contains(&"enable --now ompwire-telegram.service".to_string()));
    }

    #[test]
    fn start_retires_the_old_single_gateway_unit() {
        let _sb = Sandbox::new();
        let legacy = paths::unit_dir().join("ompwire.service");
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, "[Service]\nExecStart=/usr/bin/ompwire serve\n").unwrap();
        let env = paths::gateway_dir("telegram").join(".env");
        std::fs::create_dir_all(env.parent().unwrap()).unwrap();
        std::fs::write(&env, "TELEGRAM_BOT_TOKEN=x\n").unwrap();
        std::fs::create_dir_all(paths::config_dir()).unwrap();
        std::fs::write(paths::config_file(), "[agent]\ncwd = \"/home/you\"\n").unwrap();
        let calls: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let recorded = calls.clone();
        let _hooks = hooks::install(hooks::Hooks {
            systemd: Some(true),
            serving: Some(Vec::new()),
            credential: Some(true),
            systemctl: Some(Box::new(move |args: &[&str]| {
                recorded.lock().unwrap().push(args.join(" "));
                ok()
            })),
        });

        assert_eq!(start("telegram", false, true), 0);
        assert!(!legacy.exists());
        assert!(
            calls
                .lock()
                .unwrap()
                .contains(&"disable --now ompwire.service".to_string())
        );
        assert!(unit_path("telegram").is_file());
    }

    #[test]
    fn start_rewrites_a_stale_unit() {
        let _sb = Sandbox::new();
        let unit = unit_path("telegram");
        std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
        std::fs::write(&unit, "[Service]\nExecStart=/old ompwire serve\n").unwrap();
        let env = paths::gateway_dir("telegram").join(".env");
        std::fs::create_dir_all(env.parent().unwrap()).unwrap();
        std::fs::write(&env, "TELEGRAM_BOT_TOKEN=x\n").unwrap();
        std::fs::create_dir_all(paths::config_dir()).unwrap();
        std::fs::write(paths::config_file(), "[agent]\ncwd = \"/home/you\"\n").unwrap();
        let _hooks = hooks::install(hooks::Hooks {
            systemd: Some(true),
            serving: Some(Vec::new()),
            credential: Some(true),
            systemctl: Some(Box::new(|_args: &[&str]| ok())),
        });

        assert_eq!(start("telegram", false, true), 0);
        let body = std::fs::read_to_string(&unit).unwrap();
        assert!(body.contains("gateway _run telegram"));
        assert!(!body.contains("ompwire serve"));
    }

    #[test]
    fn remove_disables_and_removes() {
        let _sb = Sandbox::new();
        let unit = unit_path("telegram");
        std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
        std::fs::write(&unit, "unit\n").unwrap();
        let calls: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let recorded = calls.clone();
        let _hooks = hooks::install(hooks::Hooks {
            systemd: Some(true),
            systemctl: Some(Box::new(move |args: &[&str]| {
                recorded.lock().unwrap().push(args.join(" "));
                ok()
            })),
            ..Default::default()
        });

        assert_eq!(remove("telegram", false, None, false), 0);
        assert!(!unit.exists());
        let calls = calls.lock().unwrap().clone();
        assert!(calls.contains(&"disable --now ompwire-telegram.service".to_string()));
    }

    #[test]
    fn remove_keeps_the_file_when_asked() {
        let _sb = Sandbox::new();
        let unit = unit_path("telegram");
        std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
        std::fs::write(&unit, "unit\n").unwrap();
        let _hooks = hooks::install(hooks::Hooks {
            systemd: Some(false),
            ..Default::default()
        });
        assert_eq!(remove("telegram", true, None, false), 0);
        assert!(unit.exists());
    }

    #[test]
    fn state_says_when_there_is_no_unit() {
        let _sb = Sandbox::new();
        assert_eq!(state("telegram"), "no unit");
    }

    #[test]
    fn the_unit_carries_the_directory_the_agent_was_found_in() {
        let sb = Sandbox::new();
        let agent = sb.path().join("bin/omp");
        std::fs::create_dir_all(agent.parent().unwrap()).unwrap();
        std::fs::write(&agent, "#!/bin/sh\n").unwrap();
        sb.set_agent(Some(agent.clone()));

        let path = service_path("omp");
        let parts: Vec<&str> = path.split(':').collect();
        assert_eq!(parts[0], agent.parent().unwrap().to_string_lossy());
        assert!(parts.contains(&"/usr/bin"));
        let unique: std::collections::BTreeSet<&str> = parts.iter().copied().collect();
        assert_eq!(parts.len(), unique.len());
    }

    #[test]
    fn a_stale_unit_is_rewritten_before_the_restart() {
        let _sb = Sandbox::new();
        let target = unit_path("telegram");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, "[Service]\nExecStart=old\n").unwrap();
        std::fs::create_dir_all(paths::config_dir()).unwrap();
        std::fs::write(paths::config_file(), "[agent]\ncwd = \"/home/you\"\n").unwrap();
        let calls: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let recorded = calls.clone();
        let _hooks = hooks::install(hooks::Hooks {
            systemd: Some(true),
            systemctl: Some(Box::new(move |args: &[&str]| {
                recorded.lock().unwrap().push(args.join(" "));
                ok()
            })),
            ..Default::default()
        });

        assert_eq!(restart("telegram"), 0);
        assert!(
            std::fs::read_to_string(&target)
                .unwrap()
                .contains("Environment=PATH=")
        );
        let calls = calls.lock().unwrap().clone();
        assert_eq!(calls[0], "daemon-reload");
        assert!(calls[1].starts_with("restart"));
    }

    #[test]
    fn a_missing_agent_is_refused_before_a_unit_is_written() {
        let sb = Sandbox::new();
        sb.set_agent(None);
        let env = paths::gateway_dir("telegram").join(".env");
        std::fs::create_dir_all(env.parent().unwrap()).unwrap();
        std::fs::write(&env, "TELEGRAM_BOT_TOKEN=x\n").unwrap();
        let _hooks = hooks::install(hooks::Hooks {
            systemd: Some(true),
            serving: Some(Vec::new()),
            credential: Some(true),
            ..Default::default()
        });

        assert_eq!(start("telegram", false, true), 1);
        assert!(!unit_path("telegram").exists());
    }

    #[test]
    fn force_writes_the_unit_anyway() {
        let sb = Sandbox::new();
        sb.set_agent(None);
        let env = paths::gateway_dir("telegram").join(".env");
        std::fs::create_dir_all(env.parent().unwrap()).unwrap();
        std::fs::write(&env, "TELEGRAM_BOT_TOKEN=x\n").unwrap();
        std::fs::create_dir_all(paths::config_dir()).unwrap();
        std::fs::write(paths::config_file(), "[agent]\ncwd = \"/home/you\"\n").unwrap();
        let _hooks = hooks::install(hooks::Hooks {
            systemd: Some(true),
            serving: Some(Vec::new()),
            credential: Some(true),
            systemctl: Some(Box::new(|_args: &[&str]| ok())),
        });

        assert_eq!(start("telegram", true, true), 0);
        assert!(unit_path("telegram").exists());
    }

    #[test]
    fn start_refuses_a_rejected_credential() {
        let _sb = Sandbox::new();
        let env = paths::gateway_dir("telegram").join(".env");
        std::fs::create_dir_all(env.parent().unwrap()).unwrap();
        std::fs::write(&env, "TELEGRAM_BOT_TOKEN=x\n").unwrap();
        let _hooks = hooks::install(hooks::Hooks {
            systemd: Some(true),
            serving: Some(Vec::new()),
            credential: Some(false),
            ..Default::default()
        });

        assert_eq!(start("telegram", false, true), 1);
        assert!(!unit_path("telegram").exists());
    }

    #[test]
    fn start_proceeds_when_the_credential_verifies() {
        let _sb = Sandbox::new();
        let env = paths::gateway_dir("telegram").join(".env");
        std::fs::create_dir_all(env.parent().unwrap()).unwrap();
        std::fs::write(&env, "TELEGRAM_BOT_TOKEN=x\n").unwrap();
        std::fs::create_dir_all(paths::config_dir()).unwrap();
        std::fs::write(paths::config_file(), "[agent]\ncwd = \"/home/you\"\n").unwrap();
        let _hooks = hooks::install(hooks::Hooks {
            systemd: Some(true),
            serving: Some(Vec::new()),
            credential: Some(true),
            systemctl: Some(Box::new(|_args: &[&str]| ok())),
        });

        assert_eq!(start("telegram", false, true), 0);
        assert!(unit_path("telegram").exists());
    }

    #[test]
    fn start_without_systemd_says_so() {
        // a gateway only runs as a unit, so no systemd means no gateway: say it plainly
        let _sb = Sandbox::new();
        let _hooks = hooks::install(hooks::Hooks {
            systemd: Some(false),
            ..Default::default()
        });
        assert_eq!(start("telegram", false, true), 1);
        let message = no_systemd_message("telegram");
        assert!(
            message.contains("systemd --user is not available"),
            "{message}"
        );
        assert!(message.contains("gateway _run telegram"), "{message}");
    }
}
