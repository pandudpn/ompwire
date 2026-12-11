//! Discovery for the two catalogs the chat exposes: login providers and skills.
//!
//! Both are read from omp itself rather than duplicated here, because omp owns the list:
//! providers come from its interactive login menu, authentication state from `omp auth export`
//! (provider names only, never the secrets), and skills from the SKILL.md files it loads.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::paths;

static ANSI_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[a-zA-Z]").unwrap());
static MENU_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*(\d+)\.\s+(.+?)\s*$").unwrap());

/// menu label -> oauth provider id, for the ones omp documents as ids. Anything not listed is
/// still selectable; it is driven through the menu instead of by id.
pub const PROVIDER_IDS: &[(&str, &str)] = &[
    ("ChatGPT Plus/Pro (Codex Subscription)", "openai-codex"),
    ("Anthropic (Claude Pro/Max)", "anthropic"),
    ("Z.AI (GLM Coding Plan)", "zai"),
    ("Z.AI (GLM Coding Plan · Sign in)", "zai"),
    ("Kimi Code", "kimi-code"),
    ("OpenRouter", "openrouter"),
    ("GitHub Copilot", "github-copilot"),
    ("Cursor (Claude, GPT, etc.)", "cursor"),
    ("Devin", "devin"),
    ("xAI API", "xai"),
    ("xAI Grok OAuth (SuperGrok or X Premium+)", "xai-oauth"),
    ("Ollama Cloud", "ollama-cloud"),
];

pub const SKILL_DIRS: &[&str] = &["~/.omp/agent/skills", "~/.omp/skills", ".omp/skills"];

/// The skill folders omp loads, as the strings [`list_skills`] takes. They stay `~`-relative so
/// [`paths::expand`] resolves them against the install in play (a sandbox's home in a test).
pub fn skill_dirs() -> Vec<String> {
    SKILL_DIRS.iter().map(|dir| (*dir).to_string()).collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Provider {
    pub index: u32,
    pub label: String,
    pub provider_id: String,
    pub logged_in: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
}

pub fn strip_ansi(text: &str) -> String {
    ANSI_RE.replace_all(text, "").into_owned()
}

/// Run a command on a pty and return what it printed before `timeout`.
pub fn run_pty(command: &[String], timeout: Duration, cwd: Option<&Path>) -> String {
    let Some(argv0) = command.first() else {
        return String::new();
    };
    let Ok(pty) = nix::pty::openpty(None, None) else {
        return String::new();
    };
    let master = pty.master;
    let slave = pty.slave;
    let (stdin, stdout, stderr) = match (slave.try_clone(), slave.try_clone(), slave.try_clone()) {
        (Ok(stdin), Ok(stdout), Ok(stderr)) => (stdin, stdout, stderr),
        _ => return String::new(),
    };
    let mut builder = Command::new(argv0);
    builder.args(&command[1..]);
    if let Some(cwd) = cwd {
        builder.current_dir(cwd);
    }
    builder
        .stdin(Stdio::from(stdin))
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    builder.process_group(0);
    let Ok(mut child) = builder.spawn() else {
        return String::new();
    };
    drop(slave);

    let mut out = Vec::new();
    let mut buffer = [0_u8; 8192];
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let mut poll = libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one pollfd we own, and the timeout is a plain integer.
        let ready = unsafe { libc::poll(&mut poll, 1, 200) };
        if ready <= 0 {
            if matches!(child.try_wait(), Ok(Some(_))) {
                break;
            }
            continue;
        }
        match nix::unistd::read(&master, &mut buffer) {
            Ok(0) => break,
            Ok(read) => out.extend_from_slice(&buffer[..read]),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    wait_bounded(&mut child, Duration::from_secs(5));
    strip_ansi(&String::from_utf8_lossy(&out))
}

/// Pull the numbered provider list out of `omp login`'s first screen.
pub fn parse_menu(text: &str) -> Vec<(u32, String)> {
    let mut items = Vec::new();
    let mut seen = BTreeSet::new();
    for caps in MENU_RE.captures_iter(text) {
        let Ok(index) = caps[1].parse::<u32>() else {
            continue;
        };
        let label = caps[2].trim().to_string();
        if seen.insert(index) {
            items.push((index, label));
        }
    }
    items
}

/// Provider ids with stored credentials. Secrets stay inside omp.
pub fn logged_in_providers(command: &str, timeout: Duration) -> BTreeSet<String> {
    let argv = [command.to_string(), "auth".into(), "export".into()];
    let Ok(captured) = capture_with_timeout(&argv, timeout) else {
        return BTreeSet::new();
    };
    if captured.code != Some(0) {
        return BTreeSet::new();
    }
    let Ok(payload) = serde_json::from_str::<Value>(&captured.stdout) else {
        return BTreeSet::new();
    };
    payload
        .get("credentials")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("provider"))
                .filter(|provider| crate::config::truthy(provider))
                .map(crate::config::value_text)
                .collect()
        })
        .unwrap_or_default()
}

/// provider -> (type, updated_at). Lets a re-login show up even when the name exists.
pub fn credential_snapshot() -> Option<BTreeMap<String, (String, String)>> {
    let path = paths::omp_dir().join("agent.db");
    path.is_file().then(|| credential_snapshot_at(&path))
}

/// The same snapshot from an explicit store, for tests and for a `[agent] credential_db`.
pub fn credential_snapshot_at(path: &Path) -> BTreeMap<String, (String, String)> {
    let path = paths::expand(path);
    let Ok(connection) = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return BTreeMap::new();
    };
    let _ = connection.busy_timeout(Duration::from_secs(5));
    let Ok(mut statement) = connection.prepare(
        "SELECT provider, credential_type, COALESCE(updated_at, '') FROM auth_credentials",
    ) else {
        return BTreeMap::new();
    };
    let Ok(rows) = statement.query_map([], |row| {
        Ok((
            sql_text(row.get_ref(0)?),
            sql_text(row.get_ref(1)?),
            sql_text(row.get_ref(2)?),
        ))
    }) else {
        return BTreeMap::new();
    };
    rows.filter_map(Result::ok)
        .map(|(provider, kind, updated)| (provider, (kind, updated)))
        .collect()
}

/// Python `str()` of one sqlite column.
fn sql_text(value: ValueRef<'_>) -> String {
    match value {
        ValueRef::Null => "None".into(),
        ValueRef::Integer(number) => number.to_string(),
        ValueRef::Real(number) => crate::config::python_float(number),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            String::from_utf8_lossy(bytes).into_owned()
        }
    }
}

/// The login menu plus which entries already hold credentials.
pub fn list_providers(command: &str) -> Vec<Provider> {
    let menu = parse_menu(&run_pty(
        &[command.to_string(), "login".into()],
        Duration::from_secs(9),
        None,
    ));
    let signed_in = logged_in_providers(command, Duration::from_secs(30));
    menu.into_iter()
        .map(|(index, label)| {
            let provider_id = provider_id(&label).to_string();
            let logged_in = !provider_id.is_empty() && signed_in.contains(&provider_id);
            Provider {
                index,
                label,
                provider_id,
                logged_in,
            }
        })
        .collect()
}

fn provider_id(label: &str) -> &'static str {
    PROVIDER_IDS
        .iter()
        .find(|(known, _)| *known == label)
        .map(|(_, id)| *id)
        .unwrap_or_default()
}

fn frontmatter(path: &Path) -> HashMap<String, String> {
    let Ok(text) = std::fs::read(path) else {
        return HashMap::new();
    };
    let text = String::from_utf8_lossy(&text).into_owned();
    let Some(rest) = text.strip_prefix("---") else {
        return HashMap::new();
    };
    let Some(end) = rest.find("\n---") else {
        return HashMap::new();
    };
    let mut fields = HashMap::new();
    for line in rest[..end].lines() {
        let (key, value) = line.split_once(':').unwrap_or(("", ""));
        if key.trim().is_empty() || value.trim().is_empty() {
            continue;
        }
        let value = value.trim().trim_matches(['"', '\'']).to_string();
        fields.insert(key.trim().to_lowercase(), value);
    }
    fields
}

/// Every SKILL.md omp can load, sorted by name.
pub fn list_skills(dirs: &[String], cwd: Option<&Path>) -> Vec<Skill> {
    let mut found: BTreeMap<String, Skill> = BTreeMap::new();
    for raw in dirs {
        let base = paths::expand(raw);
        let base = if base.is_absolute() {
            base
        } else {
            cwd.unwrap_or(Path::new(".")).join(base)
        };
        if !base.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&base) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path().join("SKILL.md");
            if !path.is_file() {
                continue;
            }
            let meta = frontmatter(&path);
            let fallback = path
                .parent()
                .and_then(Path::file_name)
                .map(|name| name.to_string_lossy().into_owned());
            let name = meta
                .get("name")
                .cloned()
                .unwrap_or_else(|| fallback.unwrap_or_default());
            if found.contains_key(&name) {
                continue;
            }
            let description = meta.get("description").cloned().unwrap_or_default();
            found.insert(
                name.clone(),
                Skill {
                    name,
                    description,
                    path,
                },
            );
        }
    }
    let mut skills: Vec<Skill> = found.into_values().collect();
    skills.sort_by_key(|skill| skill.name.to_lowercase());
    skills
}

/// `SKILL.md` text without its frontmatter, clipped to a chat-sized chunk.
pub fn skill_body(skill: &Skill, limit: usize) -> String {
    let text = match std::fs::read(&skill.path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(err) => return format!("could not read {}: {err}", skill.path.display()),
    };
    let text = match text.strip_prefix("---") {
        Some(rest) => match rest.find("\n---") {
            Some(end) => rest[end + 4..].to_string(),
            None => text,
        },
        None => text,
    };
    let text = text.trim();
    if text.chars().count() > limit {
        let kept: String = text.chars().take(limit).collect();
        return format!("{}\n\n… truncated", kept.trim_end());
    }
    text.to_string()
}

/// One captured subprocess: exit code, stdout, stderr.
pub(crate) struct Captured {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug)]
pub(crate) enum CaptureError {
    Spawn(io::Error),
    Timeout,
}

/// Run a command with its stdin closed, capturing both pipes, and kill it at `timeout`.
///
/// `std::process` has no deadline, so the pipes are drained by two threads while the parent polls
/// `try_wait`; a child that talks more than a pipe buffer can hold never deadlocks the caller.
pub(crate) fn capture_with_timeout(
    argv: &[String],
    timeout: Duration,
) -> Result<Captured, CaptureError> {
    let Some(program) = argv.first() else {
        return Err(CaptureError::Spawn(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty command",
        )));
    };
    let mut child = Command::new(program)
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(CaptureError::Spawn)?;
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(pipe) = out_pipe.as_mut() {
            let _ = io::Read::read_to_end(pipe, &mut bytes);
        }
        bytes
    });
    let err_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(pipe) = err_pipe.as_mut() {
            let _ = io::Read::read_to_end(pipe, &mut bytes);
        }
        bytes
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(_) => break None,
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_reader.join();
            let _ = err_reader.join();
            return Err(CaptureError::Timeout);
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    Ok(Captured {
        code: status.and_then(|status| status.code()),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

fn wait_bounded(child: &mut Child, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => {}
        }
        if Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;

    #[test]
    fn menu_parsing_keeps_order_and_drops_stray_numbers() {
        let screen = strip_ansi(
            "Select a provider:\r\n\r\n 1. ChatGPT Plus/Pro (Codex Subscription)\r\n\
             2. Anthropic (Claude Pro/Max)\r\n 3. Z.AI (GLM Coding Plan)\r\n",
        );
        assert_eq!(
            parse_menu(&screen),
            vec![
                (1, "ChatGPT Plus/Pro (Codex Subscription)".to_string()),
                (2, "Anthropic (Claude Pro/Max)".to_string()),
                (3, "Z.AI (GLM Coding Plan)".to_string()),
            ]
        );
        // a redrawn menu must not duplicate a row
        assert_eq!(parse_menu("1. one\n1. one again\n2. two").len(), 2);
    }

    #[test]
    fn ansi_codes_are_stripped() {
        assert_eq!(strip_ansi("\x1b[32mok\x1b[0m"), "ok");
    }

    #[test]
    fn skills_are_read_from_frontmatter() {
        let sandbox = Sandbox::new();
        let skill_dir = sandbox.path().join("demo");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo-skill\ndescription: A demo skill for tests\n---\n\n# Body\ntext\n",
        )
        .unwrap();
        let skills = list_skills(
            &[sandbox.path().to_string_lossy().into_owned()],
            Some(sandbox.path()),
        );
        assert_eq!(
            skills
                .iter()
                .map(|skill| skill.name.as_str())
                .collect::<Vec<_>>(),
            ["demo-skill"]
        );
        assert_eq!(skills[0].description, "A demo skill for tests");
        assert_eq!(skill_body(&skills[0], 12000), "# Body\ntext");
    }

    #[test]
    fn a_skill_without_frontmatter_takes_its_folder_name() {
        let sandbox = Sandbox::new();
        let folder = sandbox.path().join("bare");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("SKILL.md"), "# just a body\n").unwrap();
        let skills = list_skills(
            &[sandbox.path().to_string_lossy().into_owned()],
            Some(sandbox.path()),
        );
        assert_eq!(skills[0].name, "bare");
        assert_eq!(skills[0].description, "");
        assert_eq!(skill_body(&skills[0], 12000), "# just a body");
    }

    #[test]
    fn skill_body_truncates() {
        let sandbox = Sandbox::new();
        let path = sandbox.path().join("SKILL.md");
        std::fs::write(&path, "x".repeat(500)).unwrap();
        let body = skill_body(
            &Skill {
                name: "big".into(),
                description: String::new(),
                path,
            },
            100,
        );
        assert!(body.ends_with("… truncated"), "{body}");
        assert!(body.chars().count() < 200);
    }

    #[test]
    fn missing_skill_dir_is_not_fatal() {
        let sandbox = Sandbox::new();
        assert!(
            list_skills(
                &[sandbox.path().join("nope").to_string_lossy().into_owned()],
                None
            )
            .is_empty()
        );
    }

    #[test]
    fn credential_snapshot_sees_a_refreshed_credential() {
        let sandbox = Sandbox::new();
        let db = sandbox.path().join("agent.db");
        let connection = Connection::open(&db).unwrap();
        connection
            .execute("CREATE TABLE auth_credentials (provider TEXT, credential_type TEXT, updated_at TEXT, data TEXT)", [])
            .unwrap();
        connection
            .execute(
                "INSERT INTO auth_credentials VALUES ('anthropic','oauth','100','x')",
                [],
            )
            .unwrap();
        drop(connection);
        let before = credential_snapshot_at(&db);

        let connection = Connection::open(&db).unwrap();
        connection
            .execute(
                "UPDATE auth_credentials SET updated_at='200' WHERE provider='anthropic'",
                [],
            )
            .unwrap();
        drop(connection);
        let after = credential_snapshot_at(&db);

        assert_ne!(
            before, after,
            "a re-login must be visible even without a new name"
        );
        assert_eq!(after.keys().cloned().collect::<Vec<_>>(), ["anthropic"]);
        assert_eq!(after["anthropic"], ("oauth".to_string(), "200".to_string()));
    }

    #[test]
    fn a_missing_or_unreadable_store_is_an_empty_snapshot() {
        let sandbox = Sandbox::new();
        assert!(credential_snapshot_at(&sandbox.path().join("absent.db")).is_empty());
        let not_a_db = sandbox.path().join("plain.txt");
        std::fs::write(&not_a_db, "not sqlite").unwrap();
        assert!(credential_snapshot_at(&not_a_db).is_empty());
    }

    #[test]
    fn a_provider_id_maps_only_for_the_documented_labels() {
        assert_eq!(provider_id("Anthropic (Claude Pro/Max)"), "anthropic");
        assert_eq!(provider_id("Mystery"), "");
    }

    #[test]
    fn a_command_that_never_ends_is_killed_at_its_deadline() {
        let started = Instant::now();
        let captured = capture_with_timeout(
            &["sh".into(), "-c".into(), "exec sleep 30".into()],
            Duration::from_millis(300),
        );
        assert!(matches!(captured, Err(CaptureError::Timeout)));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_captured_command_keeps_both_streams() {
        let captured = capture_with_timeout(
            &[
                "sh".into(),
                "-c".into(),
                "printf out; printf err >&2; exit 3".into(),
            ],
            Duration::from_secs(5),
        )
        .expect("the command runs");
        assert_eq!(captured.code, Some(3));
        assert_eq!(captured.stdout, "out");
        assert_eq!(captured.stderr, "err");
    }

    #[test]
    fn run_pty_reads_a_tty_program_and_strips_its_colours() {
        let _sandbox = Sandbox::new();
        let out = run_pty(
            &[
                "sh".into(),
                "-c".into(),
                "printf '\\033[32mSelect a provider:\\033[0m\\n 1. One\\n'".into(),
            ],
            Duration::from_secs(3),
            None,
        );
        assert!(out.contains("Select a provider:"), "{out:?}");
        assert_eq!(parse_menu(&out), vec![(1, "One".to_string())]);
    }
}
