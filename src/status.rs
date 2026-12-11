//! Port of src/ompwire/status.py: `ompwire status`.
//!
//! doctor answers "will it work?" and fails loudly. status answers "what is it set to, and is it
//! running?" — one screen, no handshake, so it stays fast enough to run casually.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::config::{self, Config};
use crate::gateways::{self, Gateway};
use crate::paths;

/// What status asks of the machine, as a seam: a test answers without touching systemd or the
/// network.
pub trait Host {
    /// `omp --version`, named with the path it came from.
    fn agent_version(&self, command: &str) -> String;
    /// (state, detail): systemd units first, then a bare process, then nothing running.
    fn gateway_state(&self) -> (String, String);
    /// The bot behind a credential, "@name" for Telegram, "+number" for WhatsApp.
    fn identity(&self, gateway: &Gateway) -> String;
    /// What systemd thinks of this gateway's unit.
    fn service_state(&self, gateway: &str) -> String;
    /// Which installer owns this copy.
    fn install_mode(&self) -> String;
}

pub struct Real;

impl Host for Real {
    fn agent_version(&self, command: &str) -> String {
        agent_version(command, 6.0)
    }

    fn gateway_state(&self) -> (String, String) {
        gateway_state()
    }

    fn identity(&self, gateway: &Gateway) -> String {
        gateways::identity(gateway)
    }

    fn service_state(&self, gateway: &str) -> String {
        crate::service::state(gateway)
    }

    fn install_mode(&self) -> String {
        crate::update::install_mode()
    }
}

fn config_file_path() -> PathBuf {
    paths::config_file()
}

/// `omp --version`, or why there is no version to name.
pub fn agent_version(command: &str, timeout: f64) -> String {
    let Some(path) = which::which(command).ok() else {
        return "not found".to_string();
    };
    let mut child = match Command::new(&path)
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return format!("{} (version unknown)", path.display()),
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs_f64(timeout);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return format!("{} (version unknown)", path.display());
            }
            Err(_) => return format!("{} (version unknown)", path.display()),
        }
    }
    let output = child.wait_with_output();
    let Ok(output) = output else {
        return format!("{} (version unknown)", path.display());
    };
    let text = if output.stdout.is_empty() {
        String::from_utf8_lossy(&output.stderr).into_owned()
    } else {
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    match text.trim().lines().next() {
        Some(line) if !line.is_empty() => format!("{line} ({})", path.display()),
        _ => format!("{} (no version output)", path.display()),
    }
}

/// (state, detail) — gateway units first, then a bare process, then nothing running.
pub fn gateway_state() -> (String, String) {
    gateway_state_from(
        crate::update::active_units(),
        crate::update::serving_processes(),
    )
}

fn gateway_state_from(units: Vec<String>, serves: Vec<(i32, String)>) -> (String, String) {
    if !units.is_empty() {
        return (
            "systemd".to_string(),
            format!(
                "{} gateway unit(s) active: {}",
                units.len(),
                units.join(", ")
            ),
        );
    }
    if !serves.is_empty() {
        let pids = serves
            .iter()
            .map(|(pid, _)| pid.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return (
            "process".to_string(),
            format!("running as pid {pids} (no systemd unit)"),
        );
    }
    ("stopped".to_string(), "not running".to_string())
}

/// One row per configured gateway: identity, allow list, service state.
fn gateway_rows(host: &dyn Host) -> Vec<(String, String)> {
    let items = match gateways::load() {
        Ok(items) => items,
        Err(exc) => return vec![("gateways".to_string(), format!("unreadable: {exc}"))],
    };
    if items.is_empty() {
        return vec![(
            "gateways".to_string(),
            "none (run `ompwire gateway start`)".to_string(),
        )];
    }
    let mut rows = Vec::new();
    for item in &items {
        let identity = if !gateways::ready(item) {
            if item.kind == "whatsapp" {
                "not linked".to_string()
            } else {
                "no credential".to_string()
            }
        } else {
            let found = host.identity(item);
            if found.is_empty() {
                "credential rejected".to_string()
            } else {
                found
            }
        };
        let allowed = if item.allowed.is_empty() {
            "no users".to_string()
        } else {
            item.allowed.join(", ")
        };
        rows.push((
            format!("gateway {}", item.name),
            format!(
                "{} · {identity} · users {allowed} · {}",
                item.kind,
                host.service_state(&item.name)
            ),
        ));
    }
    rows
}

fn sessions(store_path: &str) -> String {
    let path = paths::expand(store_path);
    if !path.is_file() {
        return format!("{store_path} (none yet)");
    }
    let store = match crate::store::SessionStore::open(&path) {
        Ok(store) => store,
        Err(exc) => return format!("{store_path} (unreadable: {exc})"),
    };
    let records = store.all();
    let _ = store.close();
    match records {
        Ok(records) if records.is_empty() => format!("{store_path} (no sessions yet)"),
        Ok(records) => format!("{} session(s) in {store_path}", records.len()),
        Err(exc) => format!("{store_path} (unreadable: {exc})"),
    }
}

fn log_line(config: &Config) -> String {
    let target = config.str("logging", "file", "");
    if target.is_empty() {
        return "no log file configured".to_string();
    }
    let path = paths::expand(&target);
    if !path.is_file() {
        return format!("{} (not created yet)", path.display());
    }
    let size = std::fs::metadata(&path).map(|data| data.len()).unwrap_or(0);
    format!("{} ({:.0} KiB)", path.display(), size as f64 / 1024.0)
}

pub fn collect(config_path: Option<&Path>) -> Vec<(String, String)> {
    collect_with(&Real, config_path)
}

pub fn collect_with(host: &dyn Host, config_path: Option<&Path>) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = Vec::new();
    rows.push(("version".to_string(), format!("ompwire {}", crate::VERSION)));
    let mode = host.install_mode();
    rows.push((
        "installed".to_string(),
        if mode.is_empty() {
            "unknown".to_string()
        } else {
            mode
        },
    ));

    let config = match config::load_config(config_path) {
        Ok(config) => config,
        Err(exc) => {
            // a config this broken is the one thing status must still name
            rows.push(("config".to_string(), format!("{exc}")));
            return rows;
        }
    };
    let config_file = config_path
        .map(Path::to_path_buf)
        .unwrap_or_else(config_file_path);
    rows.push((
        "config".to_string(),
        if config_file.is_file() {
            config_file.display().to_string()
        } else {
            format!("{} (missing: run ompwire setup)", config_file.display())
        },
    ));

    let command = config.str("acp", "command", "omp");
    rows.push(("agent".to_string(), host.agent_version(&command)));

    let model = config.str("agent", "model", "");
    rows.push((
        "model".to_string(),
        if model.is_empty() {
            "agent default".to_string()
        } else {
            model
        },
    ));
    let mode = config.str("agent", "mode", "");
    rows.push((
        "mode".to_string(),
        if mode.is_empty() {
            "agent default".to_string()
        } else {
            mode
        },
    ));
    let thinking = config.str("agent", "thinking", "");
    rows.push((
        "thinking".to_string(),
        if thinking.is_empty() {
            "agent default".to_string()
        } else {
            thinking
        },
    ));

    if config.bool("agent", "yolo", false) {
        rows.push(("approvals".to_string(), "yolo (bypassed)".to_string()));
    } else {
        rows.push((
            "approvals".to_string(),
            format!(
                "ask · agent mode {} · ompwire policy {}",
                config.str("agent", "approval_mode", "always-ask"),
                config::approval_policy(&config)
            ),
        ));
    }
    let cwd = config.str("agent", "cwd", "");
    rows.push((
        "cwd".to_string(),
        if cwd.is_empty() {
            paths::home().display().to_string()
        } else {
            cwd
        },
    ));
    rows.push(("persona".to_string(), config::persona_label(&config)));

    rows.extend(gateway_rows(host));

    rows.push((
        "mcp".to_string(),
        format!(
            "{} · omp's own mcp.json",
            crate::engine::mcp_label(&crate::engine::mcp_server_names())
        ),
    ));

    rows.push(("processes".to_string(), host.gateway_state().1));

    for (owner, store_file) in gateways::stores(Some(&config)).unwrap_or_default() {
        rows.push((
            format!("sessions {owner}"),
            sessions(&store_file.display().to_string()),
        ));
    }
    rows.push(("log".to_string(), log_line(&config)));
    rows
}

pub fn render(rows: &[(String, String)]) -> String {
    let width = rows
        .iter()
        .map(|(label, _)| label.chars().count())
        .max()
        .unwrap_or(0);
    rows.iter()
        .map(|(label, value)| format!("{label:<width$}  {value}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Always exits 0: status reports, doctor judges.
pub fn run(config_path: Option<&Path>) -> i32 {
    println!("{}", render(&collect(config_path)));
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;

    struct Fake {
        mode: String,
        identity: String,
        state: String,
        processes: String,
    }

    impl Host for Fake {
        fn agent_version(&self, _command: &str) -> String {
            "omp/9.9.9".to_string()
        }

        fn gateway_state(&self) -> (String, String) {
            ("stopped".to_string(), self.processes.clone())
        }

        fn identity(&self, _gateway: &Gateway) -> String {
            self.identity.clone()
        }

        fn service_state(&self, _gateway: &str) -> String {
            self.state.clone()
        }

        fn install_mode(&self) -> String {
            self.mode.clone()
        }
    }

    const CONFIG: &str = r#"[agent]
cwd = "/srv/app"
model = "zai/glm-5.1"
mode = "default"
thinking = "xhigh"
yolo = true
approval_mode = "always-ask"

[approval]
policy = "ask"

[session]
store = "{store}"

[logging]
file = "{log}"
"#;

    struct Fixture {
        _sandbox: Sandbox,
        config_file: PathBuf,
        store: PathBuf,
        log: PathBuf,
    }

    fn fixture() -> Fixture {
        let sandbox = Sandbox::new();
        let config_dir = paths::config_dir();
        std::fs::create_dir_all(&config_dir).expect("config dir");
        let store = sandbox.path().join("sessions.db");
        let log = sandbox.path().join("ompwire.log");
        std::fs::write(&log, "line\n").expect("log");
        let config_file = paths::config_file();
        std::fs::write(
            &config_file,
            CONFIG
                .replace("{store}", &store.display().to_string())
                .replace("{log}", &log.display().to_string()),
        )
        .expect("config");
        let gateway_dir = paths::gateway_dir("telegram");
        std::fs::create_dir_all(&gateway_dir).expect("gateway dir");
        std::fs::write(
            gateway_dir.join("gateway.toml"),
            "[gateway.telegram]\ntype = \"telegram\"\nenabled = true\n\
             allowed_users = [111, 222]\nhome_channel = 111\n",
        )
        .expect("definition");
        std::fs::write(gateway_dir.join(".env"), "TELEGRAM_BOT_TOKEN=111:tok\n")
            .expect("credential");
        Fixture {
            _sandbox: sandbox,
            config_file,
            store,
            log,
        }
    }

    fn fake() -> Fake {
        Fake {
            mode: "binary".to_string(),
            identity: "@test_bot".to_string(),
            state: "active".to_string(),
            processes: "not running".to_string(),
        }
    }

    fn row(rows: &[(String, String)], label: &str) -> String {
        rows.iter()
            .find(|(name, _)| name == label)
            .map(|(_, value)| value.clone())
            .unwrap_or_default()
    }

    #[test]
    fn status_shows_every_setting_that_decides_behaviour() {
        let fixture = fixture();
        let rows = collect_with(&fake(), Some(&fixture.config_file));

        assert_eq!(
            row(&rows, "gateway telegram"),
            "telegram · @test_bot · users 111, 222 · active"
        );
        assert_eq!(row(&rows, "model"), "zai/glm-5.1");
        assert_eq!(row(&rows, "thinking"), "xhigh");
        assert_eq!(row(&rows, "cwd"), "/srv/app");
        assert_eq!(row(&rows, "approvals"), "yolo (bypassed)");
        assert!(row(&rows, "mcp").ends_with("omp's own mcp.json"));
        assert!(row(&rows, "sessions cli").contains(&fixture.store.display().to_string()));
        assert!(row(&rows, "sessions telegram").contains("gateways/telegram/sessions.db"));
        assert!(row(&rows, "log").contains(&fixture.log.display().to_string()));
        assert_eq!(row(&rows, "processes"), "not running");
        assert!(!rows.iter().any(|(label, _)| label.contains("token")));
    }

    #[test]
    fn status_says_so_when_nobody_is_allowed() {
        let fixture = fixture();
        let definition = paths::gateway_dir("telegram").join("gateway.toml");
        let text = std::fs::read_to_string(&definition).expect("read");
        std::fs::write(
            &definition,
            text.replace("allowed_users = [111, 222]", "allowed_users = []"),
        )
        .expect("write");

        let rows = collect_with(&fake(), Some(&fixture.config_file));
        assert!(row(&rows, "gateway telegram").contains("users no users"));
    }

    #[test]
    fn status_says_how_to_add_a_gateway() {
        let fixture = fixture();
        std::fs::remove_dir_all(paths::gateways_dir()).expect("remove gateways");
        let rows = collect_with(&fake(), Some(&fixture.config_file));
        assert!(row(&rows, "gateways").contains("gateway start"));
    }

    #[test]
    fn status_exits_zero_and_prints_aligned_rows() {
        let fixture = fixture();
        assert_eq!(run(Some(&fixture.config_file)), 0);
    }

    #[test]
    fn render_pads_every_label_to_the_widest_one() {
        let rows = vec![
            ("a".to_string(), "1".to_string()),
            ("longer".to_string(), "2".to_string()),
        ];
        assert_eq!(render(&rows), "a       1\nlonger  2");
    }

    #[test]
    fn processes_row_counts_running_gateway_units() {
        let _sandbox = Sandbox::new();
        // the 0.9 single unit was not counted, so status said "not running" while both bots ran
        let (state, detail) = gateway_state_from(
            vec!["ompwire-telegram".to_string(), "ompwire-work".to_string()],
            Vec::new(),
        );
        assert_eq!(state, "systemd");
        assert!(detail.contains("ompwire-telegram") && detail.contains("ompwire-work"));
    }

    #[test]
    fn a_bare_process_is_named_with_its_pid() {
        let (state, detail) =
            gateway_state_from(Vec::new(), vec![(4242, "ompwire gateway _run".into())]);
        assert_eq!(state, "process");
        assert_eq!(detail, "running as pid 4242 (no systemd unit)");
    }

    #[test]
    fn nothing_running_says_so() {
        let (state, detail) = gateway_state_from(Vec::new(), Vec::new());
        assert_eq!(state, "stopped");
        assert_eq!(detail, "not running");
    }

    #[test]
    fn status_does_not_create_a_store_it_only_reads() {
        let sandbox = Sandbox::new();
        let target = sandbox.path().join("none").join("sessions.db");
        let text = sessions(&target.to_string_lossy());
        assert!(text.contains("none yet"), "{text}");
        assert!(!target.exists(), "reading a status must not create a store");
    }
}
